//! The backend on a real server: [`Client`] and [`Session`] over
//! `spoolframe-client-sdk` (P1-15, P1-19). The traits were shaped after the
//! SDK and carry the same protocol types, so this mostly passes calls
//! through and maps errors.
//!
//! The SDK runs its own tasks (mDNS discovery, a reconnect supervisor per
//! server) on the tokio runtime it was opened in. Every call here runs on
//! that runtime too, through its handle, so it does not matter which
//! runtime awaits the call.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use spoolframe_client_sdk as sdk;
use spoolframe_types::{
    ArtworkId, Item, Library, LibraryId, MediaId, MediaTracks, TrackPreferences,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tracing::Instrument as _;

use crate::backend::Reachability;
use crate::backend::{
    ArtworkSize, BackendError, BoxFuture, ChosenTracks, Client, ConnectionPath, ConnectionState,
    DeviceInfo, DeviceSignIn, DeviceSignInRequest, HomeScreen, Invite, PersonId, PinProof,
    PinState, PlaybackPlan, PlexLink, Profile, ProfileSignIn, SearchRequest, SearchResults,
    Selection, Server, ServerKey, Session,
};
use crate::backend::{
    DomainLookup, InviteKind, InviteLookup, InviteOrigin, InviteOutcome, InviteSpec, InviteSummary,
    LanServerInfo, MintedInvite,
};
use crate::backend::{
    DownloadEvent, DownloadOptionsInfo, DownloadSource, DownloadSpace, DownloadTracks, LibraryPage,
    LocalDownload, MetaScope, SyncedWatch,
};
use crate::backend::{
    EntryId, ItemDetail, Kinds, PlaySettings, PlaylistEdit, PlaylistEntry, PlaylistList,
    PlaylistNext, PlaylistPage, PlaylistSummary, PlaylistUpdate, ShareCandidatePage, Visibility,
};
use crate::backend::{
    FinishPasskeyRegistration, FinishPasskeySignIn, PasskeyCreation, PasskeyInfo, PasskeyRequest,
    TrackPreferencesInfo, Trust, TrustedProfile,
};
use crate::backend::{ItemFilter, ItemFilterValues, ItemSort};
use crate::backend::{SubtitleDownloaded, SubtitleSearch, SubtitleTiming};
use crate::storage::Storage;

/// A library page as the app takes it: its items, the count, and a meta
/// library's sources left out (`unavailable` is the Recently played
/// row's, never a library's).
fn library_page(page: sdk::ItemsPage) -> LibraryPage {
    LibraryPage {
        items: page.items,
        total: page.total,
        unavailable_sources: page.unavailable_sources,
    }
}

fn invite_kind(kind: sdk::InviteKind) -> InviteKind {
    match kind {
        sdk::InviteKind::CreateUser => InviteKind::CreateUser,
        sdk::InviteKind::PortableAccount => InviteKind::PortableAccount,
        sdk::InviteKind::Federation => InviteKind::Federation,
        _ => InviteKind::Unknown,
    }
}

/// The SDK's invite looked up, in the UI's types.
fn invite_lookup(lookup: sdk::InviteLookup) -> InviteLookup {
    InviteLookup {
        server: server(lookup.server),
        outcome: invite_outcome(lookup.outcome),
    }
}

fn invite_outcome(outcome: sdk::InviteOutcome) -> InviteOutcome {
    match outcome {
        sdk::InviteOutcome::Valid {
            kind,
            role,
            expires_at,
            inviter,
        } => InviteOutcome::Valid {
            kind: invite_kind(kind),
            role,
            expires_at,
            inviter,
        },
        sdk::InviteOutcome::Expired { at } => InviteOutcome::Expired { at },
        sdk::InviteOutcome::Used => InviteOutcome::Used,
        sdk::InviteOutcome::Revoked => InviteOutcome::Revoked,
        sdk::InviteOutcome::NoMatch => InviteOutcome::NoMatch,
        sdk::InviteOutcome::Unknown => InviteOutcome::Unknown,
    }
}

/// The SDK's invite to make; an unknown kind is never made, so it cannot
/// come from here.
fn sdk_invite_spec(spec: InviteSpec) -> sdk::InviteSpec {
    sdk::InviteSpec {
        kind: match spec.kind {
            InviteKind::CreateUser | InviteKind::Unknown => sdk::InviteKind::CreateUser,
            InviteKind::PortableAccount => sdk::InviteKind::PortableAccount,
            InviteKind::Federation => sdk::InviteKind::Federation,
        },
        note: spec.note,
        uses: spec.uses,
        expires_in: spec.expires_in,
        role: spec.role,
    }
}

fn minted_invite(made: sdk::MintedInvite) -> MintedInvite {
    MintedInvite {
        id: made.id.into_string(),
        kind: invite_kind(made.kind),
        code: made.code,
        link: made.link,
        share_link: made.share_link,
        copy_string: made.copy_string,
        expires_at: Some(made.expires_at),
        uses: Some(made.uses),
    }
}

/// The SDK lists only invites that still work: none is revoked.
fn invite_summary(invite: sdk::InviteSummary) -> InviteSummary {
    InviteSummary {
        id: invite.id.into_string(),
        kind: invite_kind(invite.kind),
        note: invite.note,
        uses: Some(invite.uses),
        used: invite.used,
        expires_at: Some(invite.expires_at),
        created_by: invite.created_by.display_name,
        created_by_username: invite.created_by.username,
        created_from: match invite.created_from {
            sdk::InviteOrigin::WebAdmin => InviteOrigin::WebAdmin,
            sdk::InviteOrigin::Cli => InviteOrigin::Cli,
            sdk::InviteOrigin::Device {
                name,
                platform,
                this_device,
            } => InviteOrigin::Device {
                name,
                platform,
                this_device,
            },
            _ => InviteOrigin::Unknown,
        },
        revoked: false,
    }
}

/// The identity a session is a guest with (P7-06). The server names a
/// guest's session by its identity, `portable:` and its hex, and an
/// account's by `local:`. A guest's own `portable` list is empty (P7-09),
/// so the identity is read from the id.
fn guest_identity(
    user: &sdk::UserSummary,
) -> Option<spoolframe_protocol::portable::PortableUserId> {
    user.user_id
        .as_str()
        .strip_prefix("portable:")
        .and_then(|hex| hex.parse().ok())
}

/// A tie as the UI keeps it: the server's Unix seconds as times.
fn tie(tie: sdk::PortableTie) -> crate::backend::Tie {
    let at = |secs: i64| std::time::UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64);
    crate::backend::Tie {
        id: tie.id,
        tied_at: at(tie.tied_at),
        last_used_at: tie.last_used_at.map(at),
    }
}

/// The SDK's errors, in the kinds the UI acts on.
pub fn backend_error(error: sdk::SdkError) -> BackendError {
    use sdk::SdkError as E;
    match error {
        E::Unreachable(what) => BackendError::Unreachable(what),
        E::TimedOut(what) => BackendError::TimedOut(what),
        E::PlaybackStopped => BackendError::PlaybackStopped,
        E::InvalidCredentials => BackendError::WrongCredentials,
        E::NoPassword => BackendError::NoPassword,
        E::RateLimited { retry_after } => BackendError::RateLimited(retry_after),
        E::SignInRequired => BackendError::SignInRequired,
        E::CannotPlay { reasons } => BackendError::CannotPlay(reasons),
        E::PlaybackExpired => BackendError::PlaybackExpired,
        E::NotFound(what) => BackendError::NotFound(what),
        E::NotPinned(id) => BackendError::NotPinned(id),
        E::IdentityChanged { saved, now, .. } => BackendError::IdentityChanged {
            saved: saved.to_string(),
            now: now.to_string(),
        },
        E::ServerIdChanged { saved, now, .. } => BackendError::ServerIdChanged {
            saved,
            now: now.to_string(),
        },
        E::Busy => BackendError::Busy,
        E::WanStreamsFull { max } => BackendError::WanStreamsFull { max },
        E::ProfileLocked => BackendError::ProfileLocked,
        E::NoOfflinePin => BackendError::NoOfflinePin,
        E::InvalidInput(why) => BackendError::InvalidInput(why),
        E::PlaybackRestarted { epoch } => BackendError::PlaybackRestarted { epoch },
        E::SubtitleNotReady { done_percent } => BackendError::SubtitleNotReady(done_percent),
        E::NotSetUp => BackendError::NotSetUp,
        E::PreviewsNotReady { done_percent } => BackendError::PreviewsNotReady(done_percent),
        E::NoPreviews => BackendError::NoPreviews,
        E::SignInDenied => BackendError::SignInDenied,
        E::SignInExpired => BackendError::SignInExpired,
        E::PlaybackFailed(why) => BackendError::Other(format!("the conversion failed: {why}")),
        E::Unavailable(message) => BackendError::Unavailable(message),
        E::RecentSignInRequired => BackendError::RecentSignInRequired,
        E::ServerFull => BackendError::ServerFull,
        E::LastSignInMethod => BackendError::LastSignInMethod,
        E::UpdateRequired { server_protocol } => BackendError::UpdateRequired { server_protocol },
        E::NotAnInvite => BackendError::NotAnInvite,
        E::DomainLookupFailed {
            domain,
            reason: sdk::DnsFailure::NoRecord,
        } => BackendError::NoDomainRecord(domain),
        E::DomainLookupFailed { domain, reason } => BackendError::DomainLookupFailed {
            domain,
            reason: reason.to_string(),
        },
        E::NotAnInviteCode => BackendError::NotAnInviteCode,
        E::InviteInvalid => BackendError::InviteInvalid,
        E::InviteExpired => BackendError::InviteExpired,
        E::InviteExhausted => BackendError::InviteExhausted,
        E::UsernameTaken => BackendError::UsernameTaken,
        E::AdminRequired => BackendError::AdminOnly,
        E::LastAdmin => BackendError::LastAdmin,
        E::PasswordChangeRequired => BackendError::PasswordChangeRequired,
        E::Unsupported { feature } => BackendError::Unsupported(feature),
        // An older server: what needs the request is hidden, as for a
        // feature it lacks.
        E::NotOnServer { request } => BackendError::Unsupported(request),
        E::FeatureOff { feature } => BackendError::Unsupported(feature.to_string()),
        E::PlaylistReadOnly => BackendError::PlaylistReadOnly,
        E::KindNotAllowed { kind } => BackendError::KindNotAllowed(kind),
        E::PlaylistConflict { revision } => BackendError::PlaylistConflict { revision },
        E::NotAllowed => BackendError::NotAllowed,
        E::ImageTooLarge {
            max_bytes,
            max_pixels,
        } => BackendError::ImageTooLarge {
            max_bytes,
            max_pixels,
        },
        E::ImageUnreadable => BackendError::ImageUnreadable,
        E::QuotaExhausted {
            whose,
            site,
            resets_at,
        } => BackendError::QuotaExhausted {
            whose,
            site,
            resets_at,
        },
        E::NoSubtitleSource => BackendError::NoSubtitleSource,
        E::DownloadNotReady => BackendError::DownloadNotReady,
        E::Downloads(why) => BackendError::Downloads(why),
        E::OriginOffline => BackendError::OriginOffline,
        E::UnknownServer(id) => BackendError::NotFound(id),
        E::UnknownIdentity(_) | E::Credential(_) | E::NotThisDevice | E::DeviceKeyRevoked => {
            BackendError::NotPaired
        }
        other => BackendError::Other(other.to_string()),
    }
}

/// The SDK's connection states, in the UI's words.
/// A link's state with why the SDK stopped dialling, if it did: a
/// disconnected link it stopped is [`ConnectionState::Stopped`].
pub fn link_state(state: sdk::ConnectionState, stopped: Option<sdk::SdkError>) -> ConnectionState {
    match (state, stopped) {
        (sdk::ConnectionState::Disconnected, Some(why)) => {
            ConnectionState::Stopped(backend_error(why))
        }
        (state, _) => connection_state(state),
    }
}

pub fn connection_state(state: sdk::ConnectionState) -> ConnectionState {
    match state {
        sdk::ConnectionState::Disconnected => ConnectionState::Closed,
        sdk::ConnectionState::Connecting => ConnectionState::Connecting,
        sdk::ConnectionState::Connected => ConnectionState::Connected,
        sdk::ConnectionState::Reconnecting { attempt } => ConnectionState::Reconnecting { attempt },
        sdk::ConnectionState::ServerRestarting { attempt } => {
            ConnectionState::ServerRestarting { attempt }
        }
        // A state a later SDK adds: dialling, as far as the app can tell.
        _ => ConnectionState::Connecting,
    }
}

fn server(entry: sdk::ServerEntry) -> Server {
    Server {
        key: ServerKey(entry.endpoint_id.to_string()),
        name: entry.name,
        addresses: entry.addrs.iter().map(SocketAddr::to_string).collect(),
        pinned: entry.pinned,
        fingerprint: entry.fingerprint,
        verified: entry.verified,
        on_network: entry.on_network,
        verified_at: entry.verified_at,
        last_connected_at: entry.last_connected_at,
        server_id: entry.server_id.map(String::from),
        advertised: entry
            .advertised_addrs
            .iter()
            .map(SocketAddr::to_string)
            .collect(),
        relays: entry.relays,
        advertised_at: entry.advertised_at,
        use_relays: entry.use_relays,
        relays_edited: entry.relays_edited,
    }
}

fn profile(session: &sdk::Session) -> Profile {
    let user = session.user();
    Profile {
        server: ServerKey(session.server().to_string()),
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        locked: user.locked,
        sign_in: ProfileSignIn::Automatic,
        trust: None,
    }
}

/// A profile on "Who's watching" as the app shows it, `by_passkey` when
/// its last sign-in here was a passkey. A trusted one opens by resuming,
/// a portable one with its identity, an ended one signs in again the way
/// it last did; only a session the server opens at start carries its
/// trust, for [`Profile::trust`]'s auto login.
pub fn listed_profile(
    server: &ServerKey,
    watching: sdk::WatchingProfile,
    by_passkey: bool,
) -> Profile {
    let trust = |user_id: String| Trust {
        user_id,
        pin_required: watching.pin_required,
        auto_login: watching.auto_login,
        by_passkey,
    };
    let (sign_in, trust) = match &watching.opens {
        sdk::ProfileOpens::Session(session) => (
            ProfileSignIn::Automatic,
            watching
                .auto_login
                .then(|| trust(session.user().user_id.to_string())),
        ),
        sdk::ProfileOpens::Trusted { user_id } => {
            (ProfileSignIn::Resume, Some(trust(user_id.to_string())))
        }
        sdk::ProfileOpens::Portable { identity } => (ProfileSignIn::Portable(*identity), None),
        sdk::ProfileOpens::SignIn {
            method: Some(sdk::SignInMethod::Passkey),
        } => (ProfileSignIn::Passkey, None),
        sdk::ProfileOpens::SignIn { .. } => (ProfileSignIn::Password, None),
    };
    Profile {
        server: server.clone(),
        username: watching.username,
        display_name: watching.display_name,
        locked: watching.locked,
        sign_in,
        trust,
    }
}

/// [`sdk::ProfileStore`], called on the SDK's runtime.
struct SdkProfileStore {
    store: sdk::ProfileStore,
    handle: Handle,
}

impl crate::backend::ProfileStore for SdkProfileStore {
    fn get<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BackendError>> {
        let (store, name) = (self.store.clone(), name.to_owned());
        Box::pin(on_runtime(
            &self.handle,
            async move { store.get(&name).await },
        ))
    }

    fn set<'a>(
        &'a self,
        name: &'a str,
        value: Option<Vec<u8>>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (store, name) = (self.store.clone(), name.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            store.set(&name, value).await
        }))
    }
}

/// The app's storage as the SDK's: four pass-throughs.
pub struct SdkStorage(pub Storage);

#[async_trait]
impl sdk::Storage for SdkStorage {
    async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, sdk::StorageError> {
        self.0
            .secret(key)
            .await
            .map_err(|e| sdk::StorageError(e.to_string()))
    }

    async fn set_secret(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), sdk::StorageError> {
        self.0
            .set_secret(key, value)
            .await
            .map_err(|e| sdk::StorageError(e.to_string()))
    }

    async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, sdk::StorageError> {
        self.0
            .data(key)
            .await
            .map_err(|e| sdk::StorageError(e.to_string()))
    }

    async fn set_data(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), sdk::StorageError> {
        self.0
            .set_data(key, value)
            .await
            .map_err(|e| sdk::StorageError(e.to_string()))
    }
}

/// Signed-in sessions by (server, username). `Client::session` is
/// synchronous and the SDK hands sessions out only from `profiles` and
/// `sign_in`, so those fill this; a session that turns out to be gone is
/// taken out.
type Sessions = Arc<Mutex<HashMap<(ServerKey, String), sdk::Session>>>;

/// `key` as the SDK's calls take it, read as iroh reads a key
/// ([`sdk::parse_server_key`]). Text that is not one is the SDK's
/// `UnknownServer`, as when the SDK read the text itself.
fn endpoint(key: &ServerKey) -> Result<sdk::EndpointKey, BackendError> {
    sdk::parse_server_key(&key.0).map_err(backend_error)
}

/// Runs `call` on the SDK's runtime and maps its error. A task that
/// panicked or was cancelled is an error too, never a hang.
async fn on_runtime<T, F>(handle: &Handle, call: F) -> Result<T, BackendError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, sdk::SdkError>> + Send + 'static,
{
    match handle.spawn(timed(call).in_current_span()).await {
        Ok(result) => result.map_err(backend_error),
        Err(e) => Err(BackendError::Other(format!("the call did not finish: {e}"))),
    }
}

/// `call`, with how long it waited for the runtime (`queue_us`, from now
/// to its first poll) as an event in the span it carries: the time spent
/// before the SDK even starts, which the span's own timing cannot tell
/// from the SDK's. Under the app's `spoolframe_perf` target, off unless
/// asked for.
fn timed<F: Future>(call: F) -> impl Future<Output = F::Output> {
    let queued = std::time::Instant::now();
    async move {
        tracing::trace!(
            target: "spoolframe_perf",
            queue_us = u64::try_from(queued.elapsed().as_micros()).unwrap_or(u64::MAX),
            "sdk.started"
        );
        call.await
    }
}

/// A call's outcome, for a span: its error's kind, never its text.
fn outcome<T>(result: &Result<T, BackendError>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(BackendError::SignInRequired) => "sign_in_required",
        Err(BackendError::InvalidInput(_)) => "invalid_input",
        Err(_) => "error",
    }
}

/// [`on_runtime`] for a call that stops when its future is dropped: a
/// wait the UI gives up on must not go on asking the server.
async fn on_runtime_until_dropped<T, F>(handle: &Handle, call: F) -> Result<T, BackendError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, sdk::SdkError>> + Send + 'static,
{
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = AbortOnDrop(handle.spawn(timed(call).in_current_span()));
    match (&mut task.0).await {
        Ok(result) => result.map_err(backend_error),
        Err(e) => Err(BackendError::Other(format!("the call did not finish: {e}"))),
    }
}

pub struct SdkClient {
    client: sdk::Client,
    handle: Handle,
    sessions: Sessions,
    states: Mutex<HashMap<ServerKey, watch::Sender<ConnectionState>>>,
    sign_outs: Mutex<HashMap<ServerKey, watch::Sender<u64>>>,
    servers_changed: watch::Sender<()>,
    identities: crate::identity::Identities,
}

impl SdkClient {
    /// Closes the SDK at quitting: its downloads stop, keeping where each
    /// got to (PX-38), then every connection.
    pub async fn close(&self) {
        self.client.close().await;
    }

    /// `handle` is the runtime `client` was opened in; it must outlive this.
    pub fn new(client: sdk::Client, handle: Handle) -> Self {
        let servers_changed = watch::Sender::new(());
        let mut changes = client.watch_servers();
        let forward = servers_changed.clone();
        handle.spawn(async move {
            while changes.changed().await {
                forward.send_replace(());
            }
        });
        // Keys on this computer through libfido2, and their names beside
        // the app's data (P7-08).
        let identities = crate::identity::Identities::new(
            client.portable(),
            Some(client.clone()),
            crate::paths::data_dir().map(|d| d.join("identity-keys.json")),
            Arc::new(|prompt, held| {
                Arc::new(crate::security_key::Fido2SecurityKey::new(prompt).avoiding(held))
                    as Arc<dyn sdk::SecurityKey>
            }),
            Some(handle.clone()),
        )
        .with_eraser(Arc::new(|prompt, ids| {
            crate::security_key::Fido2SecurityKey::new(prompt)
                .erase(&ids)
                .map_err(crate::security_key::sdk_error)
        }))
        .with_probe(Arc::new(|ids| {
            crate::security_key::plugged_in_holding(&ids).map_err(crate::security_key::sdk_error)
        }));
        Self {
            identities,
            client,
            handle,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            states: Mutex::new(HashMap::new()),
            sign_outs: Mutex::new(HashMap::new()),
            servers_changed,
        }
    }

    fn remember(&self, session: &sdk::Session) -> Profile {
        let profile = profile(session);
        self.sessions.lock().expect("never poisoned").insert(
            (profile.server.clone(), profile.username.clone()),
            session.clone(),
        );
        profile
    }
}

impl Client for SdkClient {
    fn servers(&self) -> BoxFuture<'_, Result<Vec<Server>, BackendError>> {
        let client = self.client.clone();
        Box::pin(async move {
            let entries = on_runtime(&self.handle, async move { client.servers().await }).await?;
            Ok(entries.into_iter().map(server).collect())
        })
    }

    fn add_address<'a>(
        &'a self,
        key: &'a ServerKey,
        address: &'a str,
    ) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let address: SocketAddr = address.parse().map_err(|_| {
                BackendError::Other(format!(
                    "{address:?} is not an address; write it as 192.168.1.20:7420"
                ))
            })?;
            let client = self.client.clone();
            let id = endpoint(key)?;
            // The SDK lists an address-only server once it has connected:
            // connecting checks the key and learns the name and fingerprint.
            // Nothing is saved until the user has checked the fingerprint.
            let entry = on_runtime(&self.handle, async move {
                client.add_address(&id, vec![address])?;
                client.connect(&id).await
            })
            .await?;
            Ok(server(entry))
        })
    }

    fn read_invite<'a>(&'a self, link: &'a str) -> BoxFuture<'a, Result<Invite, BackendError>> {
        Box::pin(async move {
            let (client, link) = (self.client.clone(), link.to_owned());
            let info =
                on_runtime(&self.handle, async move { client.read_invite(&link).await }).await?;
            Ok(Invite {
                key: ServerKey(info.endpoint_id.to_string()),
                fingerprint: info.fingerprint,
                name: info.name,
                addresses: info.addrs.iter().map(SocketAddr::to_string).collect(),
                relays: info.relays,
                has_code: info.has_code,
                expires_at: info.expires_at,
                role: info.role,
                saved: info.saved,
            })
        })
    }

    fn connect_invite<'a>(&'a self, link: &'a str) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let (client, link) = (self.client.clone(), link.to_owned());
            on_runtime(
                &self.handle,
                async move { client.connect_invite(&link).await },
            )
            .await
            .map(server)
        })
    }

    fn look_up_domain<'a>(
        &'a self,
        domain: &'a str,
    ) -> BoxFuture<'a, Result<DomainLookup, BackendError>> {
        Box::pin(async move {
            let (client, domain) = (self.client.clone(), domain.to_owned());
            let found = on_runtime(
                &self.handle,
                async move { client.look_up_domain(&domain).await },
            )
            .await?;
            Ok(DomainLookup {
                domain: found.domain,
                key: ServerKey(found.endpoint_id.to_string()),
                fingerprint: found.fingerprint,
                pkarr: found.pkarr,
            })
        })
    }

    fn look_up_invite<'a>(
        &'a self,
        link: &'a str,
    ) -> BoxFuture<'a, Result<InviteLookup, BackendError>> {
        Box::pin(async move {
            let (client, link) = (self.client.clone(), link.to_owned());
            on_runtime(
                &self.handle,
                async move { client.look_up_invite(&link).await },
            )
            .await
            .map(invite_lookup)
        })
    }

    fn look_up_invite_code<'a>(
        &'a self,
        key: &'a ServerKey,
        addresses: &'a [String],
        typed: &'a str,
    ) -> BoxFuture<'a, Result<InviteLookup, BackendError>> {
        Box::pin(async move {
            let (client, id, typed) = (self.client.clone(), endpoint(key)?, typed.to_owned());
            // Hints only: one that is not an address is left out, as the
            // SDK leaves out a link's.
            let addrs = addresses.iter().filter_map(|a| a.parse().ok()).collect();
            on_runtime(&self.handle, async move {
                client.look_up_invite_code(&id, addrs, &typed).await
            })
            .await
            .map(invite_lookup)
        })
    }

    fn lan_server_info<'a>(
        &'a self,
        key: &'a ServerKey,
    ) -> BoxFuture<'a, Result<LanServerInfo, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            let info = on_runtime(
                &self.handle,
                async move { client.lan_server_info(&id).await },
            )
            .await?;
            Ok(LanServerInfo {
                key: ServerKey(info.endpoint_id.to_string()),
                name: info.name,
                fingerprint: info.fingerprint,
                server_version: info.server_version,
                protocol_version: info.protocol_version,
                invite_only: info.invite_only,
            })
        })
    }

    fn identities(&self) -> crate::identity::Identities {
        self.identities.clone()
    }

    fn reachability<'a>(
        &'a self,
        key: &'a ServerKey,
    ) -> BoxFuture<'a, Result<Reachability, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move { client.reachability(&id).await }).await
        })
    }

    fn set_server_relays<'a>(
        &'a self,
        key: &'a ServerKey,
        relays: Option<bool>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move {
                client.set_server_relays(&id, relays).await
            })
            .await?;
            self.servers_changed.send_replace(());
            Ok(())
        })
    }

    fn set_server_relay_urls<'a>(
        &'a self,
        key: &'a ServerKey,
        relays: Vec<String>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move {
                client.set_server_relay_urls(&id, relays).await
            })
            .await?;
            self.servers_changed.send_replace(());
            Ok(())
        })
    }

    fn save_invite_server<'a>(
        &'a self,
        link: &'a str,
    ) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let (client, link) = (self.client.clone(), link.to_owned());
            let entry = on_runtime(&self.handle, async move {
                client.save_invite_server(&link).await
            })
            .await?;
            self.servers_changed.send_replace(());
            Ok(server(entry))
        })
    }

    fn redeem_invite<'a>(
        &'a self,
        link: &'a str,
        username: &'a str,
        display_name: Option<&'a str>,
        password: &'a str,
    ) -> BoxFuture<'a, Result<Profile, BackendError>> {
        Box::pin(async move {
            let client = self.client.clone();
            let (link, username, display_name, password) = (
                link.to_owned(),
                username.to_owned(),
                display_name.map(str::to_owned),
                password.to_owned(),
            );
            let session = on_runtime(&self.handle, async move {
                client
                    .redeem_invite(&link, &username, display_name.as_deref(), &password)
                    .await
            })
            .await?;
            self.servers_changed.send_replace(());
            Ok(self.remember(&session))
        })
    }

    fn connect<'a>(&'a self, key: &'a ServerKey) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move { client.connect(&id).await })
                .await
                .map(server)
        })
    }

    fn pin<'a>(
        &'a self,
        key: &'a ServerKey,
        verified: bool,
    ) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            let entry =
                on_runtime(&self.handle, async move { client.pin(&id, verified).await }).await?;
            self.servers_changed.send_replace(());
            Ok(server(entry))
        })
    }

    fn trust_new_identity<'a>(
        &'a self,
        saved: &'a ServerKey,
        now: &'a ServerKey,
    ) -> BoxFuture<'a, Result<Server, BackendError>> {
        Box::pin(async move {
            let (client, old, new) = (self.client.clone(), endpoint(saved)?, endpoint(now)?);
            let entry = on_runtime(&self.handle, async move {
                client.trust_new_identity(&old, &new).await
            })
            .await?;
            // The old key's sessions are gone with it.
            self.sessions
                .lock()
                .expect("never poisoned")
                .retain(|(server, _), _| server != saved);
            self.servers_changed.send_replace(());
            Ok(server(entry))
        })
    }

    fn forget<'a>(&'a self, key: &'a ServerKey) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move { client.forget(&id).await }).await?;
            self.sessions
                .lock()
                .expect("never poisoned")
                .retain(|(server, _), _| server != key);
            self.servers_changed.send_replace(());
            Ok(())
        })
    }

    fn resume(&self) -> BoxFuture<'_, ()> {
        let client = self.client.clone();
        Box::pin(async move {
            let _ = on_runtime(&self.handle, async move {
                client.resume().await;
                Ok::<_, sdk::SdkError>(())
            })
            .await;
        })
    }

    fn connection_path(&self, key: &ServerKey) -> ConnectionPath {
        // A malformed id has no connection either.
        endpoint(key)
            .ok()
            .and_then(|id| self.client.connection_path(&id).ok())
            .unwrap_or(ConnectionPath::Unknown)
    }

    fn forget_profile<'a>(
        &'a self,
        key: &'a ServerKey,
        username: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (client, id, name) = (self.client.clone(), endpoint(key)?, username.to_owned());
            on_runtime(&self.handle, async move {
                client.forget_profile(&id, &name).await
            })
            .await?;
            self.sessions
                .lock()
                .expect("never poisoned")
                .remove(&(key.clone(), username.to_owned()));
            Ok(())
        })
    }

    fn sign_out<'a>(&'a self, key: &'a ServerKey) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(&self.handle, async move {
                for session in client.profiles(&id).await? {
                    session.sign_out().await?;
                }
                // Those whose sessions had ended have no session to sign
                // out; their names go too.
                for saved in client.saved_profiles(&id).await? {
                    client.forget_profile(&id, &saved.username).await?;
                }
                Ok::<_, sdk::SdkError>(())
            })
            .await?;
            self.sessions
                .lock()
                .expect("never poisoned")
                .retain(|(server, _), _| server != key);
            Ok(())
        })
    }

    fn profiles<'a>(
        &'a self,
        key: &'a ServerKey,
    ) -> BoxFuture<'a, Result<Vec<Profile>, BackendError>> {
        Box::pin(async move {
            let client = self.client.clone();
            let id = endpoint(key)?;
            let (watching, passkeys) = on_runtime(&self.handle, async move {
                let watching = client.whos_watching(&id).await?;
                // "Remembered · passkey": the SDK's trusted profile does not
                // say how it last signed in; the saved sign-in does.
                let passkeys: Vec<String> = client
                    .saved_profiles(&id)
                    .await?
                    .into_iter()
                    .filter(|s| s.method == Some(sdk::SignInMethod::Passkey))
                    .map(|s| s.username)
                    .collect();
                Ok::<_, sdk::SdkError>((watching, passkeys))
            })
            .await?;
            // Only what is saved here, and none of it opens: as when the
            // sessions could not be asked.
            if watching.offline {
                return Err(BackendError::Unreachable("The server".into()));
            }
            // Sessions the SDK no longer has were ended; drop them here too.
            self.sessions
                .lock()
                .expect("never poisoned")
                .retain(|(server, _), _| server != key);
            Ok(watching
                .profiles
                .into_iter()
                .map(|watching| {
                    if let sdk::ProfileOpens::Session(session) = &watching.opens {
                        self.remember(session);
                    }
                    let by_passkey = passkeys.contains(&watching.username);
                    listed_profile(key, watching, by_passkey)
                })
                .collect())
        })
    }

    fn sign_in<'a>(
        &'a self,
        key: &'a ServerKey,
        username: &'a str,
        password: &'a str,
        remember: bool,
    ) -> BoxFuture<'a, Result<Profile, BackendError>> {
        Box::pin(async move {
            let client = self.client.clone();
            let (id, username, password) =
                (endpoint(key)?, username.to_owned(), password.to_owned());
            let session = on_runtime(&self.handle, async move {
                client.sign_in(&id, &username, &password, remember).await
            })
            .await?;
            Ok(self.remember(&session))
        })
    }

    fn sign_in_portable<'a>(
        &'a self,
        key: &'a ServerKey,
        identity: spoolframe_protocol::portable::PortableUserId,
    ) -> BoxFuture<'a, Result<Profile, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            let session = on_runtime(&self.handle, async move {
                client.sign_in_portable(&id, identity).await
            })
            .await?;
            Ok(self.remember(&session))
        })
    }

    fn trusted_profiles<'a>(
        &'a self,
        key: &'a ServerKey,
    ) -> BoxFuture<'a, Result<Vec<TrustedProfile>, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            on_runtime(
                &self.handle,
                async move { client.trusted_profiles(&id).await },
            )
            .await
        })
    }

    fn resume_profile<'a>(
        &'a self,
        key: &'a ServerKey,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Profile, BackendError>> {
        Box::pin(async move {
            let (client, id, user) = (
                self.client.clone(),
                endpoint(key)?,
                sdk::UserId::from(user_id),
            );
            let session = on_runtime(&self.handle, async move {
                client.resume_profile(&id, &user).await
            })
            .await?;
            Ok(self.remember(&session))
        })
    }

    fn begin_passkey_sign_in<'a>(
        &'a self,
        key: &'a ServerKey,
        username: Option<&'a str>,
    ) -> BoxFuture<'a, Result<PasskeyRequest, BackendError>> {
        Box::pin(async move {
            let (client, id, username) = (
                self.client.clone(),
                endpoint(key)?,
                username.map(str::to_owned),
            );
            on_runtime(&self.handle, async move {
                client.begin_passkey_sign_in(&id, username.as_deref()).await
            })
            .await
        })
    }

    fn finish_passkey_sign_in<'a>(
        &'a self,
        key: &'a ServerKey,
        signed: FinishPasskeySignIn,
        remember: bool,
    ) -> BoxFuture<'a, Result<Profile, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            let session = on_runtime(&self.handle, async move {
                client.finish_passkey_sign_in(&id, signed, remember).await
            })
            .await?;
            Ok(self.remember(&session))
        })
    }

    fn begin_device_sign_in<'a>(
        &'a self,
        key: &'a ServerKey,
        remember: bool,
    ) -> BoxFuture<'a, Result<DeviceSignIn, BackendError>> {
        Box::pin(async move {
            let (client, id) = (self.client.clone(), endpoint(key)?);
            let begun = on_runtime(&self.handle, async move {
                client.begin_device_sign_in(&id, remember).await
            })
            .await?;
            Ok(DeviceSignIn {
                server: key.clone(),
                remember: begun.remember,
                display_code: begun.display_code.clone(),
                web_url: begun.web_url.clone(),
                expires_in: begun.expires_in,
                request: Arc::new(begun),
            })
        })
    }

    fn await_device_sign_in<'a>(
        &'a self,
        sign_in: &'a DeviceSignIn,
    ) -> BoxFuture<'a, Result<(Profile, Option<bool>), BackendError>> {
        Box::pin(async move {
            let begun = sign_in
                .request
                .downcast_ref::<sdk::DeviceSignIn>()
                .ok_or_else(|| BackendError::Other("a sign-in begun elsewhere".into()))?
                .clone();
            let client = self.client.clone();
            let session = on_runtime_until_dropped(&self.handle, async move {
                client.await_device_sign_in(&begun).await
            })
            .await?;
            let remembered = session.remembered();
            Ok((self.remember(&session), remembered))
        })
    }

    fn session(&self, profile: &Profile) -> Result<Arc<dyn Session>, BackendError> {
        let key = (profile.server.clone(), profile.username.clone());
        let session = self
            .sessions
            .lock()
            .expect("never poisoned")
            .get(&key)
            .cloned()
            .ok_or(BackendError::SignInRequired)?;
        Ok(Arc::new(SdkSession {
            client: self.client.clone(),
            session,
            handle: self.handle.clone(),
            sessions: self.sessions.clone(),
            key,
        }))
    }

    fn signed_out(&self, key: &ServerKey) -> watch::Receiver<u64> {
        let mut sign_outs = self.sign_outs.lock().expect("never poisoned");
        if let Some(sender) = sign_outs.get(key) {
            return sender.subscribe();
        }
        let sender = watch::Sender::new(0);
        let receiver = sender.subscribe();
        match endpoint(key).and_then(|id| self.client.signed_out(&id).map_err(backend_error)) {
            Ok(mut watch) => {
                let forward = sender.clone();
                self.handle.spawn(async move {
                    while watch.next().await.is_some() {
                        forward.send_modify(|n| *n += 1);
                    }
                });
            }
            Err(e) => tracing::warn!(error = %e, "cannot watch for sign-outs"),
        }
        sign_outs.insert(key.clone(), sender);
        receiver
    }

    fn connection(&self, key: &ServerKey) -> watch::Receiver<ConnectionState> {
        let mut states = self.states.lock().expect("never poisoned");
        if let Some(sender) = states.get(key) {
            return sender.subscribe();
        }
        let sender = watch::Sender::new(ConnectionState::Closed);
        let receiver = sender.subscribe();
        match endpoint(key).and_then(|id| self.client.state(&id).map_err(backend_error)) {
            Ok(mut watch) => {
                let forward = sender.clone();
                self.handle.spawn(async move {
                    forward.send_replace(link_state(watch.current(), watch.stopped()));
                    while let Some(state) = watch.changed().await {
                        forward.send_replace(link_state(state, watch.stopped()));
                    }
                });
            }
            // A server the SDK does not know stays Closed.
            Err(e) => tracing::warn!(error = %e, server = %key.short(), "no connection state"),
        }
        states.insert(key.clone(), sender);
        receiver
    }

    fn servers_changed(&self) -> watch::Receiver<()> {
        self.servers_changed.subscribe()
    }

    fn playlist_events(&self) -> tokio::sync::broadcast::Receiver<crate::backend::PlaylistEvent> {
        self.client.playlist_events()
    }

    fn subtitle_timing_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::backend::SubtitleTimingEvent> {
        self.client.subtitle_timing_events()
    }

    fn watch_events(&self) -> tokio::sync::broadcast::Receiver<crate::backend::WatchEvent> {
        self.client.watch_events()
    }

    fn set_download_profile(&self, server: &str, user_id: &str) {
        // The server as a download names it, so always a key; text that
        // is not one names no download, and is left out. Only its shape is
        // read: nothing is dialled.
        match server.parse::<sdk::EndpointKey>() {
            Ok(server) => self
                .client
                .downloads()
                .set_profile(&server, &sdk::UserId::from(user_id)),
            Err(e) => tracing::warn!(error = %e, "not a server's key: no download profile set"),
        }
    }

    fn download_profile_locked(&self) -> bool {
        self.client.downloads().profile_locked()
    }

    fn unlock_downloads_offline<'a>(
        &'a self,
        pin: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (downloads, pin) = (self.client.downloads(), pin.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.unlock_offline(&pin).await
        }))
    }

    fn downloads(&self) -> BoxFuture<'_, Vec<LocalDownload>> {
        // Reads the manifests on disk.
        Box::pin(async move {
            let downloads = self.client.downloads();
            self.handle
                .spawn_blocking(move || downloads.list())
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "cannot list the downloads");
                    Vec::new()
                })
        })
    }

    fn download<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move { downloads.get(&key) }))
    }

    fn pause_download<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.pause(&key).await
        }))
    }

    fn resume_download<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.resume(&key).await
        }))
    }

    fn retry_download<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.retry(&key).await
        }))
    }

    fn cancel_download<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.cancel(&key).await
        }))
    }

    fn delete_download<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.delete(&key).await
        }))
    }

    fn download_space(&self) -> BoxFuture<'_, Result<DownloadSpace, BackendError>> {
        let downloads = self.client.downloads();
        Box::pin(on_runtime(&self.handle, async move { downloads.space() }))
    }

    fn record_download_position<'a>(
        &'a self,
        key: &'a str,
        position: Duration,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.record_position(&key, position).await
        }))
    }

    fn set_download_watched<'a>(
        &'a self,
        key: &'a str,
        watched: bool,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (downloads, key) = (self.client.downloads(), key.to_owned());
        Box::pin(on_runtime(&self.handle, async move {
            downloads.set_watched(&key, watched).await
        }))
    }

    fn libraries_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::backend::LibrariesChanged> {
        self.client.libraries_events()
    }

    fn profile_events(&self) -> tokio::sync::broadcast::Receiver<crate::backend::ProfileEvent> {
        self.client.profile_events()
    }

    fn profile_store(
        &self,
        server: &ServerKey,
        username: &str,
    ) -> Arc<dyn crate::backend::ProfileStore> {
        Arc::new(SdkProfileStore {
            // The key as the app spells it, as before the SDK took a typed key.
            store: self.client.profile_store_as_spelled(&server.0, username),
            handle: self.handle.clone(),
        })
    }

    fn download_events(&self) -> tokio::sync::broadcast::Receiver<DownloadEvent> {
        self.client.download_events()
    }

    fn downloads_running(&self) -> tokio::sync::watch::Receiver<usize> {
        self.client.downloads().watch_running()
    }
}

pub struct SdkSession {
    client: sdk::Client,
    session: sdk::Session,
    handle: Handle,
    sessions: Sessions,
    key: (ServerKey, String),
}

impl SdkSession {
    /// Runs a call on the session; if the session turns out to be gone,
    /// forgets it, so "Who's watching" no longer offers it.
    ///
    /// Its span, `sdk.call` with the operation's name in `op`, is made only
    /// inside another: a call that is part of an interaction is named in
    /// its trace, while the many no span covers (a grid's artwork) do not
    /// each start a trace of their own. Hand-made for that condition, which
    /// `#[instrument]` cannot express.
    async fn call<T, F, Fut>(&self, op: &'static str, call: F) -> Result<T, BackendError>
    where
        T: Send + 'static,
        F: FnOnce(sdk::Session) -> Fut,
        Fut: Future<Output = Result<T, sdk::SdkError>> + Send + 'static,
    {
        let span = if tracing::Span::current().is_none() {
            tracing::Span::none()
        } else {
            tracing::trace_span!(
                target: "spoolframe_perf",
                "sdk.call",
                op,
                outcome = tracing::field::Empty,
            )
        };
        let result = on_runtime(&self.handle, call(self.session.clone()))
            .instrument(span.clone())
            .await;
        span.record("outcome", outcome(&result));
        if matches!(result, Err(BackendError::SignInRequired)) {
            self.sessions
                .lock()
                .expect("never poisoned")
                .remove(&self.key);
        }
        result
    }
}

impl Session for SdkSession {
    fn activate(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        let client = self.client.clone();
        Box::pin(self.call("activate", move |s| async move {
            client.activate_profile(&s).await.map(|_| ())
        }))
    }

    fn home(&self) -> BoxFuture<'_, Result<HomeScreen, BackendError>> {
        Box::pin(self.call("home", |s| async move { s.home().await }))
    }

    fn libraries(&self) -> BoxFuture<'_, Result<Vec<Library>, BackendError>> {
        Box::pin(self.call("libraries", |s| async move { s.libraries().await }))
    }

    fn items<'a>(
        &'a self,
        library: &'a LibraryId,
        offset: u32,
        limit: u32,
    ) -> BoxFuture<'a, Result<LibraryPage, BackendError>> {
        let library = library.clone();
        Box::pin(self.call("items", move |s| async move {
            let page = s.items(&library, offset, limit).await?;
            Ok(library_page(page))
        }))
    }

    fn items_sorted<'a>(
        &'a self,
        library: &'a LibraryId,
        offset: u32,
        limit: u32,
        sort: Option<ItemSort>,
        filter: Option<&'a ItemFilter>,
    ) -> BoxFuture<'a, Result<LibraryPage, BackendError>> {
        let (library, filter) = (library.clone(), filter.cloned());
        Box::pin(self.call("items_sorted", move |s| async move {
            let page = s
                .items_sorted(&library, offset, limit, sort, filter)
                .await?;
            Ok(library_page(page))
        }))
    }

    fn item_filter_values<'a>(
        &'a self,
        library: &'a LibraryId,
        scope: Option<MetaScope>,
    ) -> BoxFuture<'a, Result<ItemFilterValues, BackendError>> {
        let library = library.clone();
        Box::pin(self.call("item_filter_values", move |s| async move {
            s.item_filter_values_in(&library, scope).await
        }))
    }

    fn item<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<(Item, Vec<Item>), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("item", move |s| async move {
            let detail = s.item(&id).await?;
            // An album plays in the order its page shows.
            Ok((detail.item, crate::discs::in_order(detail.children)))
        }))
    }

    /// The item's scrub previews (P3-13). Dropped with the SDK 0.17 move
    /// (b1d3185) and left to the trait's default, which says the server
    /// has none: the scrub bar showed no frames against any real server.
    fn previews<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<crate::backend::Previews, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("previews", move |s| async move { s.previews(&id).await }))
    }

    fn item_detail<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<ItemDetail, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("item_detail", move |s| async move {
            let detail = s.item(&id).await?;
            Ok(ItemDetail {
                item: detail.item,
                children: crate::discs::in_order(detail.children),
                playlists: detail.playlists,
                liked: detail.liked,
                liked_children: detail.liked_children,
                copies: detail.copies,
                show_type: detail.show_type,
            })
        }))
    }

    fn search<'a>(
        &'a self,
        request: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<SearchResults, BackendError>> {
        let request = request.clone();
        Box::pin(self.call("search", move |s| async move { s.search(request).await }))
    }

    fn person_items<'a>(
        &'a self,
        person: &'a PersonId,
        offset: u32,
        limit: u32,
    ) -> BoxFuture<'a, Result<(Vec<Item>, u32), BackendError>> {
        let person = person.clone();
        Box::pin(self.call("person_items", move |s| async move {
            s.person_items(&person, offset, limit)
                .await
                .map(|page| (page.items, page.total))
        }))
    }

    fn tracks<'a>(&'a self, id: &'a MediaId) -> BoxFuture<'a, Result<MediaTracks, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("tracks", move |s| async move { s.tracks(&id).await }))
    }

    fn playback_plan<'a>(
        &'a self,
        id: &'a MediaId,
        selection: Option<Selection>,
    ) -> BoxFuture<'a, Result<(PlaybackPlan, Option<ChosenTracks>), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("playback_plan", move |s| async move {
            let plan = s.playback_plan(&id, selection).await?;
            Ok((plan.plan, plan.chosen))
        }))
    }

    fn artwork<'a>(
        &'a self,
        id: &'a ArtworkId,
        size: ArtworkSize,
    ) -> BoxFuture<'a, Result<Vec<u8>, BackendError>> {
        let id = id.clone();
        Box::pin(self.call(
            "artwork",
            move |s| async move { s.artwork(&id, size).await },
        ))
    }

    fn backdrop<'a>(
        &'a self,
        id: &'a ArtworkId,
        size: ArtworkSize,
    ) -> BoxFuture<'a, Result<crate::backend::Backdrop, BackendError>> {
        let id = id.clone();
        Box::pin(self.call(
            "backdrop",
            move |s| async move { s.backdrop(&id, size).await },
        ))
    }

    fn smart_crop(&self) -> bool {
        self.session.experimental().smart_crop
    }

    /// The server's own answer, in order, specials first. A server without
    /// `October2026` refuses it (`FeatureOff`, so `Unsupported`) and the
    /// episode has no Next.
    fn next_episode<'a>(
        &'a self,
        episode: &'a spoolframe_types::Episode,
    ) -> BoxFuture<'a, Result<Option<Item>, BackendError>> {
        Box::pin(async move {
            let id = episode.id.clone();
            self.call("next_episode", move |s| async move {
                s.feature::<sdk::gate::October2026>()?
                    .next_episode(&id, sdk::NextMode::InOrder, true)
                    .await
            })
            .await
        })
    }

    fn web_url(&self) -> Option<String> {
        self.session.web_url()
    }

    fn connection_path(&self) -> ConnectionPath {
        self.session.connection_path()
    }

    fn link_rate(&self) -> Option<u64> {
        self.session.link_rate()
    }

    fn mark_watched<'a>(&'a self, id: &'a MediaId) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call(
            "mark_watched",
            move |s| async move { s.mark_watched(&id).await },
        ))
    }

    fn mark_unwatched<'a>(&'a self, id: &'a MediaId) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("mark_unwatched", move |s| async move {
            s.mark_unwatched(&id).await
        }))
    }

    fn hide_from_continue<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("hide_from_continue", move |s| async move {
            s.hide_from_continue(&id).await
        }))
    }

    fn unhide_from_continue<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("unhide_from_continue", move |s| async move {
            s.unhide_from_continue(&id).await
        }))
    }
    fn track_preferences(&self) -> BoxFuture<'_, Result<TrackPreferencesInfo, BackendError>> {
        Box::pin(self.call("track_preferences", |s| async move {
            s.track_preferences().await
        }))
    }

    fn set_track_preferences<'a>(
        &'a self,
        preferences: &'a TrackPreferences,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let preferences = preferences.clone();
        Box::pin(self.call("set_track_preferences", move |s| async move {
            s.set_track_preferences(&preferences).await
        }))
    }

    fn set_track_override<'a>(
        &'a self,
        id: &'a MediaId,
        selection: Selection,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("set_track_override", move |s| async move {
            s.set_track_override(&id, selection).await
        }))
    }

    fn clear_track_override<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = id.clone();
        Box::pin(self.call("clear_track_override", move |s| async move {
            s.clear_track_override(&id).await
        }))
    }

    fn unlock<'a>(&'a self, pin: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let pin = pin.to_owned();
        Box::pin(self.call("unlock", move |s| async move { s.unlock(&pin).await }))
    }

    fn pin(&self) -> BoxFuture<'_, Result<Option<PinState>, BackendError>> {
        Box::pin(self.call(
            "pin",
            |s| async move { s.whoami().await.map(|user| user.pin) },
        ))
    }

    fn set_pin<'a>(
        &'a self,
        pin: &'a str,
        proof: Option<PinProof>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let pin = pin.to_owned();
        Box::pin(self.call(
            "set_pin",
            move |s| async move { s.set_pin(&pin, proof).await },
        ))
    }

    fn clear_pin(&self, proof: PinProof) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call(
            "clear_pin",
            move |s| async move { s.clear_pin(proof).await },
        ))
    }

    fn plex_link(&self) -> BoxFuture<'_, Result<Option<PlexLink>, BackendError>> {
        Box::pin(self.call("plex_link", |s| async move { s.plex_link().await }))
    }

    fn confirm_password<'a>(
        &'a self,
        password: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let password = password.to_owned();
        Box::pin(self.call("confirm_password", move |s| async move {
            s.confirm_password(&password).await
        }))
    }

    fn begin_confirm_passkey(&self) -> BoxFuture<'_, Result<PasskeyRequest, BackendError>> {
        Box::pin(self.call("begin_confirm_passkey", |s| async move {
            s.begin_confirm_passkey().await
        }))
    }

    fn finish_confirm_passkey(
        &self,
        signed: FinishPasskeySignIn,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call("finish_confirm_passkey", move |s| async move {
            s.finish_confirm_passkey(signed).await
        }))
    }

    fn is_admin(&self) -> bool {
        self.session.user().role.is_admin()
    }

    fn user_id(&self) -> String {
        self.session.user().user_id.to_string()
    }

    fn password_change_required(&self) -> bool {
        self.session.password_change_required()
    }

    fn change_password<'a>(
        &'a self,
        current: &'a str,
        new: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (current, new) = (current.to_owned(), new.to_owned());
        Box::pin(self.call("change_password", move |s| async move {
            s.change_password(&current, &new).await
        }))
    }

    fn create_invite(&self, spec: InviteSpec) -> BoxFuture<'_, Result<MintedInvite, BackendError>> {
        let spec = sdk_invite_spec(spec);
        Box::pin(async move {
            self.call(
                "create_invite",
                |s| async move { s.create_invite(spec).await },
            )
            .await
            .map(minted_invite)
        })
    }

    fn invites(&self) -> BoxFuture<'_, Result<Vec<InviteSummary>, BackendError>> {
        Box::pin(async move {
            self.call("invites", |s| async move { s.invites().await })
                .await
                .map(|invites| invites.into_iter().map(invite_summary).collect())
        })
    }

    fn revoke_invite<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = sdk::InviteId::from(id);
        Box::pin(self.call("revoke_invite", move |s| async move {
            s.revoke_invite(&id).await
        }))
    }

    fn guest_identity(&self) -> Option<spoolframe_protocol::portable::PortableUserId> {
        guest_identity(self.session.user())
    }

    fn tie_info(&self) -> BoxFuture<'_, Result<Vec<crate::backend::Tie>, BackendError>> {
        Box::pin(async move {
            self.call("tie_info", |s| async move { s.tie_info().await })
                .await
                .map(|ties| ties.into_iter().map(tie).collect())
        })
    }

    fn tie(
        &self,
        identity: spoolframe_protocol::portable::PortableUserId,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call("tie", move |s| async move { s.tie(identity).await }))
    }

    fn untie(
        &self,
        identity: spoolframe_protocol::portable::PortableUserId,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call("untie", move |s| async move { s.untie(identity).await }))
    }

    fn leave_server(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        // The SDK drops this profile itself once the server has let go,
        // and forgets the server with its last profile here.
        Box::pin(self.call("leave_server", |s| async move { s.leave_server().await }))
    }

    fn can_leave(&self) -> bool {
        self.session.can_leave()
    }

    fn can_leave_now(&self) -> BoxFuture<'_, Result<bool, BackendError>> {
        Box::pin(self.call("can_leave_now", |s| async move { s.can_leave_now().await }))
    }

    fn like<'a>(
        &'a self,
        items: &'a [MediaId],
    ) -> BoxFuture<'a, Result<PlaylistSummary, BackendError>> {
        let items = items.to_vec();
        Box::pin(self.call("like", move |s| async move { s.like(&items).await }))
    }

    fn unlike<'a>(
        &'a self,
        items: &'a [MediaId],
    ) -> BoxFuture<'a, Result<PlaylistSummary, BackendError>> {
        let items = items.to_vec();
        Box::pin(self.call("unlike", move |s| async move { s.unlike(&items).await }))
    }

    fn search_subtitles<'a>(
        &'a self,
        id: &'a MediaId,
        language: Option<&'a str>,
    ) -> BoxFuture<'a, Result<SubtitleSearch, BackendError>> {
        let (id, language) = (id.clone(), language.map(str::to_owned));
        Box::pin(self.call("search_subtitles", move |s| async move {
            s.search_subtitles(&id, language.as_deref()).await
        }))
    }

    fn download_subtitle<'a>(
        &'a self,
        id: &'a MediaId,
        result: &'a str,
    ) -> BoxFuture<'a, Result<SubtitleDownloaded, BackendError>> {
        let (id, result) = (id.clone(), result.to_owned());
        Box::pin(self.call("download_subtitle", move |s| async move {
            s.download_subtitle(&id, &result).await
        }))
    }

    fn sync_subtitle<'a>(
        &'a self,
        id: &'a MediaId,
        track: u32,
    ) -> BoxFuture<'a, Result<SubtitleTiming, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("sync_subtitle", move |s| async move {
            s.sync_subtitle(&id, track).await
        }))
    }

    fn use_original_subtitle_timing<'a>(
        &'a self,
        id: &'a MediaId,
        track: u32,
    ) -> BoxFuture<'a, Result<SubtitleTiming, BackendError>> {
        let id = id.clone();
        Box::pin(
            self.call("use_original_subtitle_timing", move |s| async move {
                s.use_original_subtitle_timing(&id, track).await
            }),
        )
    }

    fn set_subtitle_offset<'a>(
        &'a self,
        id: &'a MediaId,
        track: u32,
        offset_ms: i64,
    ) -> BoxFuture<'a, Result<SubtitleTiming, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("set_subtitle_offset", move |s| async move {
            s.set_subtitle_offset(&id, track, offset_ms).await
        }))
    }

    fn remove_subtitle_download<'a>(
        &'a self,
        id: &'a MediaId,
        download: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (id, download) = (id.clone(), sdk::SubtitleDownloadId::from(download));
        Box::pin(self.call("remove_subtitle_download", move |s| async move {
            s.remove_subtitle_download(&id, &download).await
        }))
    }

    fn share_candidates<'a>(
        &'a self,
        id: &'a str,
        query: &'a str,
        offset: u32,
        limit: u32,
    ) -> BoxFuture<'a, Result<ShareCandidatePage, BackendError>> {
        let (id, query) = (sdk::PlaylistId::from(id), query.to_owned());
        Box::pin(self.call("share_candidates", move |s| async move {
            s.share_candidates(&id, &query, offset, limit).await
        }))
    }

    fn recently_played(
        &self,
        kinds: Option<Kinds>,
        offset: u32,
        limit: u32,
    ) -> BoxFuture<'_, Result<(Vec<Item>, u32), BackendError>> {
        Box::pin(self.call("recently_played", move |s| async move {
            let page = s.recently_played(kinds, offset, limit).await?;
            Ok((page.items, page.total))
        }))
    }

    fn recently_played_row(
        &self,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<crate::backend::RecentCard>, BackendError>> {
        Box::pin(self.call("recently_played_row", move |s| async move {
            s.feature::<sdk::gate::RecentlyPlayedRow>()?
                .recently_played_row(limit)
                .await
        }))
    }

    fn recently_played_preferences(
        &self,
    ) -> BoxFuture<'_, Result<crate::backend::RecentlyPlayedPreferences, BackendError>> {
        Box::pin(self.call("recently_played_preferences", |s| async move {
            s.feature::<sdk::gate::RecentlyPlayedRow>()?
                .recently_played_preferences()
                .await
        }))
    }

    fn show_episodes<'a>(
        &'a self,
        show: &'a MediaId,
    ) -> BoxFuture<'a, Result<crate::backend::ShowEpisodes, BackendError>> {
        let show = show.clone();
        Box::pin(self.call("show_episodes", move |s| async move {
            s.feature::<sdk::gate::MetaLibraries>()?
                .show_episodes(&show)
                .await
        }))
    }

    fn set_episode_order<'a>(
        &'a self,
        show: &'a MediaId,
        order: crate::backend::EpisodeOrder,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let show = show.clone();
        Box::pin(self.call("set_episode_order", move |s| async move {
            s.feature::<sdk::gate::MetaLibraries>()?
                .set_episode_order(&show, order)
                .await
        }))
    }

    fn set_recently_played_preferences(
        &self,
        preferences: crate::backend::RecentlyPlayedPreferences,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(
            self.call("set_recently_played_preferences", move |s| async move {
                s.feature::<sdk::gate::RecentlyPlayedRow>()?
                    .set_recently_played_preferences(preferences)
                    .await
            }),
        )
    }

    fn playlists(&self) -> BoxFuture<'_, Result<PlaylistList, BackendError>> {
        Box::pin(self.call("playlists", |s| async move { s.playlists().await }))
    }

    fn playlist<'a>(
        &'a self,
        id: &'a str,
        offset: u32,
        limit: u32,
    ) -> BoxFuture<'a, Result<PlaylistPage, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("playlist", move |s| async move {
            s.playlist(&id, offset, limit).await
        }))
    }

    fn create_playlist<'a>(
        &'a self,
        name: &'a str,
        kinds: Kinds,
        visibility: Visibility,
    ) -> BoxFuture<'a, Result<PlaylistSummary, BackendError>> {
        let name = name.to_owned();
        Box::pin(self.call("create_playlist", move |s| async move {
            s.create_playlist(&name, kinds, visibility).await
        }))
    }

    fn update_playlist<'a>(
        &'a self,
        id: &'a str,
        update: PlaylistUpdate,
    ) -> BoxFuture<'a, Result<PlaylistSummary, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("update_playlist", move |s| async move {
            s.update_playlist(&id, update).await
        }))
    }

    fn edit_playlist<'a>(
        &'a self,
        id: &'a str,
        revision: u64,
        edits: Vec<PlaylistEdit>,
    ) -> BoxFuture<'a, Result<u64, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        // The revision only, for now: the entries an add made (`added`)
        // are not used yet.
        Box::pin(self.call("edit_playlist", move |s| async move {
            s.edit_playlist(&id, revision, edits)
                .await
                .map(|edited| edited.revision)
        }))
    }

    fn delete_playlist<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("delete_playlist", move |s| async move {
            s.delete_playlist(&id).await
        }))
    }

    fn set_playlist_art<'a>(
        &'a self,
        id: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<ArtworkId, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("set_playlist_art", move |s| async move {
            s.set_playlist_art(&id, bytes).await
        }))
    }

    fn remove_playlist_art<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<PlaylistSummary, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("remove_playlist_art", move |s| async move {
            s.remove_playlist_art(&id).await
        }))
    }

    fn pin_playlist<'a>(
        &'a self,
        id: &'a str,
        position: u32,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("pin_playlist", move |s| async move {
            s.pin_playlist(&id, position).await
        }))
    }

    fn unpin_playlist<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("unpin_playlist", move |s| async move {
            s.unpin_playlist(&id).await
        }))
    }

    fn dismiss_pin_notes(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call("dismiss_pin_notes", |s| async move {
            s.dismiss_pin_notes().await
        }))
    }

    fn play_playlist<'a>(
        &'a self,
        id: &'a str,
        from: Option<EntryId>,
        settings: PlaySettings,
    ) -> BoxFuture<'a, Result<Option<PlaylistNext>, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("play_playlist", move |s| async move {
            s.play_playlist(&id, from, settings).await
        }))
    }

    fn next_in_playlist<'a>(
        &'a self,
        id: &'a str,
        after: EntryId,
    ) -> BoxFuture<'a, Result<Option<PlaylistNext>, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("next_in_playlist", move |s| async move {
            s.next_in_playlist(&id, after).await
        }))
    }

    fn upcoming_in_playlist<'a>(
        &'a self,
        id: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<Vec<PlaylistEntry>, BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("upcoming_in_playlist", move |s| async move {
            s.upcoming_in_playlist(&id, limit).await
        }))
    }

    fn set_playlist_settings<'a>(
        &'a self,
        id: &'a str,
        settings: PlaySettings,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = sdk::PlaylistId::from(id);
        Box::pin(self.call("set_playlist_settings", move |s| async move {
            s.set_playlist_settings(&id, settings).await
        }))
    }

    fn download_options<'a>(
        &'a self,
        id: &'a MediaId,
    ) -> BoxFuture<'a, Result<DownloadOptionsInfo, BackendError>> {
        let id = id.clone();
        Box::pin(self.call("download_options", move |s| async move {
            s.download_options(&id).await
        }))
    }

    fn start_download<'a>(
        &'a self,
        id: &'a MediaId,
        source: DownloadSource,
        tracks: DownloadTracks,
    ) -> BoxFuture<'a, Result<LocalDownload, BackendError>> {
        let (id, downloads) = (id.clone(), self.client.downloads());
        Box::pin(self.call("start_download", move |s| async move {
            downloads.start(&s, &id, source, tracks).await
        }))
    }

    fn federation(&self) -> bool {
        self.session.experimental().federation
    }

    fn search_hits<'a>(
        &'a self,
        request: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<SearchResults<crate::backend::SearchHit>, BackendError>> {
        let request = request.clone();
        // The SDK refuses hits without federation, sending nothing: then
        // this server's own items, each its own hit.
        let federated = self.federation();
        Box::pin(self.call("search_hits", move |s| async move {
            if federated {
                return s.search_hits(request).await;
            }
            let results = s.search(request).await?;
            Ok(results.map(|item| crate::backend::SearchHit {
                play_from: item.id().clone(),
                origin: None,
                also_on: Vec::new(),
                item,
            }))
        }))
    }

    fn set_play_from<'a>(
        &'a self,
        title: &'a MediaId,
        from: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (title, from) = (title.clone(), from.map(str::to_owned));
        Box::pin(self.call("set_play_from", move |s| async move {
            // Sent as the app holds it, as before the SDK took a typed id.
            s.set_play_from(&title, from.as_deref().map(sdk::ServerRef::Text))
                .await
        }))
    }

    fn player_session(&self) -> Option<sdk::PlayerSession> {
        Some(sdk::PlayerSession::for_session(self.session.clone()))
    }

    fn catalog_changes(&self) -> crate::backend::CatalogChanges {
        let changes = self.session.catalog_changes();
        crate::backend::CatalogChanges::new(futures::stream::unfold(
            changes,
            |mut changes| async move { changes.recv().await.map(|change| (change.key, changes)) },
        ))
    }

    fn sync_download_watch(&self) -> BoxFuture<'_, Result<Vec<SyncedWatch>, BackendError>> {
        let downloads = self.client.downloads();
        Box::pin(self.call("sync_download_watch", move |s| async move {
            downloads.sync_watch(&s).await
        }))
    }

    fn begin_passkey_registration(&self) -> BoxFuture<'_, Result<PasskeyCreation, BackendError>> {
        Box::pin(self.call("begin_passkey_registration", |s| async move {
            s.begin_passkey_registration().await
        }))
    }

    fn finish_passkey_registration(
        &self,
        made: FinishPasskeyRegistration,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(
            self.call("finish_passkey_registration", move |s| async move {
                s.finish_passkey_registration(made).await
            }),
        )
    }

    fn passkeys(&self) -> BoxFuture<'_, Result<Vec<PasskeyInfo>, BackendError>> {
        Box::pin(self.call("passkeys", |s| async move { s.passkeys().await }))
    }

    fn rename_passkey<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let (id, name) = (spoolframe_protocol::CredentialId::from(id), name.to_owned());
        Box::pin(self.call("rename_passkey", move |s| async move {
            s.rename_passkey(&id, &name).await
        }))
    }

    fn remove_passkey<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let id = spoolframe_protocol::CredentialId::from(id);
        Box::pin(self.call("remove_passkey", move |s| async move {
            s.remove_passkey(&id).await
        }))
    }

    fn devices(&self) -> BoxFuture<'_, Result<Vec<DeviceInfo>, BackendError>> {
        Box::pin(self.call("devices", |s| async move { s.devices().await }))
    }

    fn set_pin_required<'a>(
        &'a self,
        device: Option<&'a str>,
        required: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let device = device.map(str::to_owned);
        Box::pin(self.call("set_pin_required", move |s| async move {
            // Sent as the app holds it, as before the SDK took a typed key.
            s.set_pin_required(device.as_deref().map(sdk::DeviceRef::Text), required)
                .await
        }))
    }
    fn lookup_device_sign_in<'a>(
        &'a self,
        code: &'a str,
    ) -> BoxFuture<'a, Result<DeviceSignInRequest, BackendError>> {
        let code = code.to_owned();
        Box::pin(self.call("lookup_device_sign_in", move |s| async move {
            s.lookup_device_sign_in(&code).await
        }))
    }

    fn approve_device_sign_in<'a>(
        &'a self,
        code: &'a str,
        remember: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let code = code.to_owned();
        Box::pin(self.call("approve_device_sign_in", move |s| async move {
            s.approve_device_sign_in(&code, remember).await
        }))
    }

    fn set_device_trust<'a>(
        &'a self,
        device: Option<&'a str>,
        trusted: bool,
        auto_login: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let device = device
                .map(|d| {
                    d.parse::<sdk::EndpointKey>()
                        .map_err(|e| BackendError::InvalidInput(format!("the device's key: {e}")))
                })
                .transpose()?;
            self.call("set_device_trust", move |s| async move {
                s.set_device_trust(device.as_ref(), trusted, auto_login)
                    .await
            })
            .await
        })
    }

    fn forget_device<'a>(&'a self, device: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let device = device.to_owned();
        Box::pin(self.call("forget_device", move |s| async move {
            // Sent as the app holds it, as before the SDK took a typed key.
            s.forget_device(sdk::DeviceRef::Text(&device)).await
        }))
    }

    fn sign_out(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.call("sign_out", |s| async move { s.sign_out().await }))
    }

    fn deny_device_sign_in<'a>(&'a self, code: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
        let code = code.to_owned();
        Box::pin(self.call("deny_device_sign_in", move |s| async move {
            s.deny_device_sign_in(&code).await
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(byte: u8) -> spoolframe_protocol::portable::PortableUserId {
        spoolframe_protocol::portable::PortableUserId::from_bytes([byte; 32]).unwrap()
    }

    fn user(user_id: &str, portable: Option<u8>) -> sdk::UserSummary {
        sdk::UserSummary {
            user_id: user_id.into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            role: spoolframe_types::Role::Consumer,
            locked: false,
            pin: None,
            portable: portable
                .map(|b| sdk::PortableTie {
                    id: id(b),
                    tied_at: 0,
                    last_used_at: None,
                })
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn a_session_signed_in_as_the_identity_is_a_guest_with_it() {
        // A guest's own list is empty (P7-09): the id names the identity.
        let guest = user(&format!("portable:{}", "07".repeat(32)), None);
        assert_eq!(guest_identity(&guest), Some(id(7)));
    }

    #[test]
    fn an_account_tied_to_an_identity_is_no_guest() {
        assert_eq!(guest_identity(&user("local:0192f1c4", Some(7))), None);
    }

    /// PX-46: off the home network, the server plays only so many at once.
    #[test]
    fn too_many_streams_outside_the_home_says_how_many_and_what_to_do() {
        assert_eq!(
            backend_error(sdk::SdkError::WanStreamsFull { max: 2 }).to_string(),
            "Too many people are watching from outside the server’s home right now (it \
             allows 2 at once). Try again when someone stops, or watch at home."
        );
    }

    /// An invite made with the server's CLI names no username; the list
    /// shows its display name.
    #[test]
    fn a_cli_invite_is_listed_by_its_makers_name_without_a_username() {
        let listed = invite_summary(sdk::InviteSummary {
            id: "inv".into(),
            kind: sdk::InviteKind::CreateUser,
            note: None,
            role: spoolframe_types::Role::Consumer,
            uses: 2,
            used: 1,
            expires_at: std::time::UNIX_EPOCH,
            created_at: std::time::UNIX_EPOCH,
            created_by: sdk::InviteCreator {
                display_name: "server CLI".into(),
                username: None,
            },
            created_from: sdk::InviteOrigin::Cli,
        });
        assert_eq!(
            (
                listed.created_by,
                listed.created_by_username,
                listed.created_from,
                listed.uses,
                listed.revoked
            ),
            (
                "server CLI".to_owned(),
                None,
                InviteOrigin::Cli,
                Some(2),
                false
            )
        );
    }

    /// A kind or a place from a newer server is listed as unknown, not
    /// taken for one this build knows.
    #[test]
    fn a_newer_servers_kind_and_origin_are_unknown() {
        assert_eq!(invite_kind(sdk::InviteKind::Unknown), InviteKind::Unknown);
    }

    #[test]
    fn not_being_the_admin_is_admin_only() {
        assert_eq!(
            backend_error(sdk::SdkError::AdminRequired),
            BackendError::AdminOnly
        );
    }

    /// Not an Other: the app greys Leave out for it rather than toasting.
    #[test]
    fn the_last_admin_leaving_is_last_admin() {
        assert_eq!(
            backend_error(sdk::SdkError::LastAdmin),
            BackendError::LastAdmin
        );
    }

    fn watching(opens: sdk::ProfileOpens) -> sdk::WatchingProfile {
        sdk::WatchingProfile {
            username: "sam".into(),
            display_name: "Sam".into(),
            opens,
            locked: false,
            pin_required: false,
            pin_digits: None,
            auto_login: false,
            last: false,
            admin: false,
        }
    }

    #[test]
    fn a_remembered_profile_last_in_by_passkey_still_says_passkey() {
        let trusted = watching(sdk::ProfileOpens::Trusted {
            user_id: "u-sam".into(),
        });
        let listed = listed_profile(&ServerKey("home".into()), trusted, true);
        assert!(listed.trust.is_some_and(|t| t.by_passkey));
    }

    #[test]
    fn a_remembered_profile_resumes_as_its_user() {
        let trusted = watching(sdk::ProfileOpens::Trusted {
            user_id: "u-sam".into(),
        });
        let listed = listed_profile(&ServerKey("home".into()), trusted, false);
        assert_eq!(
            (listed.sign_in, listed.trust.map(|t| t.user_id)),
            (ProfileSignIn::Resume, Some("u-sam".to_owned()))
        );
    }

    #[test]
    fn an_ended_sign_in_by_passkey_offers_a_passkey_again() {
        let ended = watching(sdk::ProfileOpens::SignIn {
            method: Some(sdk::SignInMethod::Passkey),
        });
        assert_eq!(
            listed_profile(&ServerKey("home".into()), ended, false).sign_in,
            ProfileSignIn::Passkey
        );
    }

    #[test]
    fn an_ended_sign_in_with_no_method_asks_for_the_password() {
        let ended = watching(sdk::ProfileOpens::SignIn { method: None });
        assert_eq!(
            listed_profile(&ServerKey("home".into()), ended, false).sign_in,
            ProfileSignIn::Password
        );
    }

    #[test]
    fn a_remembered_profile_the_server_opens_at_start_says_so() {
        let auto = sdk::WatchingProfile {
            auto_login: true,
            ..watching(sdk::ProfileOpens::Trusted {
                user_id: "u-sam".into(),
            })
        };
        let listed = listed_profile(&ServerKey("home".into()), auto, false);
        assert!(listed.trust.is_some_and(|t| t.auto_login));
    }

    #[test]
    fn plain_errors_keep_their_meaning() {
        assert_eq!(
            [
                sdk::SdkError::PreviewsNotReady { done_percent: 40 },
                sdk::SdkError::NoPreviews,
                sdk::SdkError::NotSetUp,
                sdk::SdkError::SignInDenied,
                sdk::SdkError::SignInExpired,
                sdk::SdkError::InvalidCredentials,
            ]
            .map(backend_error),
            [
                BackendError::PreviewsNotReady(40),
                BackendError::NoPreviews,
                BackendError::NotSetUp,
                BackendError::SignInDenied,
                BackendError::SignInExpired,
                BackendError::WrongCredentials,
            ]
        );
    }

    #[test]
    fn a_changed_server_id_keeps_both_ids() {
        assert_eq!(
            backend_error(sdk::SdkError::ServerIdChanged {
                endpoint_id: sdk::EndpointKey::from_bytes([0x44; 32]),
                saved: "k7f3q2m4x9pq8z2a".into(),
                now: sdk::ServerId::parse("w4n7b2r6t3kq7x5m").unwrap(),
            }),
            BackendError::ServerIdChanged {
                saved: "k7f3q2m4x9pq8z2a".into(),
                now: "w4n7b2r6t3kq7x5m".into(),
            }
        );
    }

    #[test]
    fn a_dropped_session_asks_for_sign_in() {
        assert_eq!(
            backend_error(sdk::SdkError::SignInRequired),
            BackendError::SignInRequired
        );
    }

    #[test]
    fn the_servers_unavailable_becomes_unavailable() {
        assert_eq!(
            backend_error(sdk::SdkError::Unavailable("Plex is down".into())),
            BackendError::Unavailable("Plex is down".into())
        );
    }

    #[test]
    fn playlist_refusals_keep_their_kind() {
        use spoolframe_protocol::playlists::ItemKind;
        assert_eq!(
            [
                sdk::SdkError::Unsupported {
                    feature: "spoolframe:playlists".into()
                },
                sdk::SdkError::PlaylistReadOnly,
                sdk::SdkError::KindNotAllowed {
                    kind: ItemKind::Movie
                },
                sdk::SdkError::PlaylistConflict { revision: 9 },
                sdk::SdkError::NotOnServer {
                    request: "UpcomingInPlaylist".into(),
                },
                sdk::SdkError::FeatureOff {
                    feature: sdk::Feature::October2026,
                },
            ]
            .map(backend_error),
            [
                BackendError::Unsupported("spoolframe:playlists".into()),
                BackendError::PlaylistReadOnly,
                BackendError::KindNotAllowed(ItemKind::Movie),
                BackendError::PlaylistConflict { revision: 9 },
                BackendError::Unsupported("UpcomingInPlaylist".into()),
                BackendError::Unsupported("spoolframe:october-2026".into()),
            ]
        );
    }

    #[test]
    fn cover_refusals_keep_their_kind() {
        assert_eq!(
            [
                sdk::SdkError::NotAllowed,
                sdk::SdkError::ImageTooLarge {
                    max_bytes: 20 << 20,
                    max_pixels: 40_000_000,
                },
                sdk::SdkError::ImageUnreadable,
            ]
            .map(backend_error),
            [
                BackendError::NotAllowed,
                BackendError::ImageTooLarge {
                    max_bytes: 20 << 20,
                    max_pixels: 40_000_000,
                },
                BackendError::ImageUnreadable,
            ]
        );
    }

    #[test]
    fn a_picture_too_large_says_the_limits_in_mb_and_megapixels() {
        let refused = BackendError::ImageTooLarge {
            max_bytes: 20 << 20,
            max_pixels: 40_000_000,
        };
        assert_eq!(
            refused.to_string(),
            "That picture is too large: at most 20 MB and 40 megapixels."
        );
    }

    #[test]
    fn a_used_up_quota_keeps_whose_where_and_when() {
        assert_eq!(
            backend_error(sdk::SdkError::QuotaExhausted {
                whose: spoolframe_types::QuotaOf::Account,
                site: Some("subdl".into()),
                resets_at: Some(1_760_054_400),
            }),
            BackendError::QuotaExhausted {
                whose: spoolframe_types::QuotaOf::Account,
                site: Some("subdl".into()),
                resets_at: Some(1_760_054_400),
            }
        );
    }

    #[test]
    fn a_users_own_quota_has_no_site() {
        assert_eq!(
            backend_error(sdk::SdkError::QuotaExhausted {
                whose: spoolframe_types::QuotaOf::User,
                site: None,
                resets_at: None,
            }),
            BackendError::QuotaExhausted {
                whose: spoolframe_types::QuotaOf::User,
                site: None,
                resets_at: None,
            }
        );
    }

    #[test]
    fn a_server_without_a_subtitle_site_is_its_own_error() {
        assert_eq!(
            backend_error(sdk::SdkError::NoSubtitleSource),
            BackendError::NoSubtitleSource
        );
    }

    #[test]
    fn a_download_not_ready_on_the_server_is_its_own_error() {
        assert_eq!(
            backend_error(sdk::SdkError::DownloadNotReady),
            BackendError::DownloadNotReady
        );
    }

    /// Offline with nothing to check a PIN against (PX-60): its own
    /// error, for "Connect to the server to unlock", not a wrong PIN.
    #[test]
    fn no_offline_pin_is_its_own_error() {
        assert_eq!(
            backend_error(sdk::SdkError::NoOfflinePin),
            BackendError::NoOfflinePin
        );
    }

    #[test]
    fn a_downloads_directory_that_fails_keeps_its_message() {
        assert_eq!(
            backend_error(sdk::SdkError::Downloads("no space left".into())),
            BackendError::Downloads("no space left".into())
        );
    }

    #[test]
    fn another_server_error_keeps_its_message() {
        assert_eq!(
            backend_error(sdk::SdkError::Server("internal server error".into())),
            BackendError::Other("server: internal server error".into())
        );
    }

    #[test]
    fn rate_limits_keep_their_wait() {
        let wait = Duration::from_secs(30);
        assert_eq!(
            backend_error(sdk::SdkError::RateLimited { retry_after: wait }),
            BackendError::RateLimited(wait)
        );
    }

    #[test]
    fn a_disconnected_server_shows_as_closed() {
        assert_eq!(
            connection_state(sdk::ConnectionState::Disconnected),
            ConnectionState::Closed
        );
    }

    #[test]
    fn a_refused_protocol_says_to_update_with_the_servers_revision() {
        assert_eq!(
            backend_error(sdk::SdkError::UpdateRequired {
                server_protocol: Some(9)
            }),
            BackendError::UpdateRequired {
                server_protocol: Some(9)
            }
        );
    }

    /// Each refusal of an invite stays its own kind: the join flow draws
    /// one screen per kind (P6-01).
    #[test]
    fn invite_refusals_keep_their_kind() {
        for (sdk, backend) in [
            (sdk::SdkError::NotAnInvite, BackendError::NotAnInvite),
            (
                sdk::SdkError::NotAnInviteCode,
                BackendError::NotAnInviteCode,
            ),
            (sdk::SdkError::InviteInvalid, BackendError::InviteInvalid),
            (sdk::SdkError::InviteExpired, BackendError::InviteExpired),
            (
                sdk::SdkError::InviteExhausted,
                BackendError::InviteExhausted,
            ),
            (sdk::SdkError::UsernameTaken, BackendError::UsernameTaken),
        ] {
            assert_eq!(backend_error(sdk), backend);
        }
    }

    /// A link the SDK stopped dialling says why, in place of a plain
    /// disconnect, so the app does not show it as about to reconnect.
    #[test]
    fn a_link_the_sdk_stopped_says_why() {
        assert_eq!(
            link_state(
                sdk::ConnectionState::Disconnected,
                Some(sdk::SdkError::UpdateRequired {
                    server_protocol: None
                })
            ),
            ConnectionState::Stopped(BackendError::UpdateRequired {
                server_protocol: None
            })
        );
        assert_eq!(
            link_state(sdk::ConnectionState::Disconnected, None),
            ConnectionState::Closed
        );
    }

    #[test]
    fn reconnecting_keeps_its_attempt() {
        assert_eq!(
            connection_state(sdk::ConnectionState::Reconnecting { attempt: 3 }),
            ConnectionState::Reconnecting { attempt: 3 }
        );
    }
}
