//! The main window. It opens on "Choose a server" (or straight on "Who's
//! watching" for the server used last), then shows the library: a sidebar
//! of Home, Search, the libraries and playlists with the user's pinned
//! ones, and a navigation stack on the right. The
//! stack's root is the page the sidebar picks; a card pushes its item's page
//! on top, with a Back button and swipe-back.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use relm4::{Component, ComponentParts, ComponentSender};
use spoolframe_linux_core::backend::Copies;
use spoolframe_linux_core::backend::{
    BackendError, ChosenTracks, Client, ConnectionState, DomainLookup, EntryId, HomeScreen, Invite,
    InviteLookup, ItemDetail, Kinds, LanServerInfo, Liked, Person, PlaySettings, PlaylistEdit,
    PlaylistEvent, PlaylistList, PlaylistNext, PlaylistPage, PlaylistRef, PlaylistSummary,
    PlaylistUpdate, Profile, ProfileChange, ProfileEvent, ProfileSignIn, RecentlyPlayedPreferences,
    SearchScope, Selection, Server, ServerKey, Session, TrackPreferencesInfo, Visibility,
};
use spoolframe_linux_core::backend::{
    DownloadEvent, DownloadOptionsInfo, DownloadSource, DownloadSpace, DownloadTracks,
    LocalDownload,
};
use spoolframe_linux_core::playlists::{self as playlist_rules, PinNotesShown};
use spoolframe_linux_core::theme::Theme;
use spoolframe_types::{
    Album, Artist, Item, Library, LibraryId, LibraryKind, MediaId, MediaTracks, Season, Show,
    TrackPreferences,
};
use tracing::Instrument as _;

use crate::artwork::Art;
use crate::minibar::MiniBar;
use crate::mpris::Mpris;
use crate::passkey_dialog::{self, PasskeySignIn};
use crate::playback::{Change, LocalItem, Playback, Playlist};
use crate::playlists::{Mode, PlaylistView};
use crate::queue::Queued;
use crate::remote_sign_in::{self, RemoteSignIn, Via};
use crate::saved_queue::SavedQueue;
use crate::search::{self, SearchPage};
use crate::settings::Settings;
use crate::sidebar::{PinnedActions, Row, Sidebar};
use crate::theme::ThemeApplier;
use crate::views::{Cards, Enqueue};
use crate::{
    library, nowplaying, pages, pin, player, playlists, preferences, sidebar, start, views,
};
use spoolframe_linux_core::artcache::ArtworkCache;
use spoolframe_linux_core::backend::CatalogKey;
#[cfg(test)]
use spoolframe_linux_core::backend::RecentCard;
use spoolframe_linux_core::history::RowCard;

/// A password or PIN in a message. Msg derives Debug, and Relm4 records
/// each message in a tracing span: this keeps them out of logs.
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// What the app starts with.
pub struct Init {
    pub client: Arc<dyn Client>,
    /// The device's artwork cache, if it could be opened.
    pub artwork_cache: Option<Arc<ArtworkCache>>,
    /// Telemetry export, which Settings › Telemetry sets (Proposal 3).
    pub export: Arc<crate::telemetry_export::Export>,
}

/// What to play, before a session is attached: see [`Playlist`].
#[derive(Debug)]
pub struct PlayRequest {
    pub items: Vec<Item>,
    pub index: usize,
    pub from: Option<Duration>,
    /// `None` lets the server choose from the user's preferences.
    pub selection: Option<Selection>,
    pub tracks: Option<MediaTracks>,
    /// The album the tracks are from, for its cover and name.
    pub album: Option<Album>,
    /// Shuffle on from the start (an album's Shuffle button).
    pub shuffle: bool,
    /// The quality chosen on the item page (P6-06); `None` for the one
    /// preferred in Settings.
    pub quality: Option<spoolframe_client_sdk::PlaybackQuality>,
    /// The server's playlist it plays from (PX-40), with the settings it
    /// was started with; anything else played leaves it.
    pub playlist: Option<crate::saved_queue::PlaylistResume>,
}

impl PlayRequest {
    fn one(
        item: Item,
        from: Option<Duration>,
        selection: Option<Selection>,
        tracks: Option<MediaTracks>,
    ) -> Self {
        Self {
            items: vec![item],
            index: 0,
            from,
            selection,
            tracks,
            album: None,
            shuffle: false,
            quality: Default::default(),
            playlist: None,
        }
    }

    /// At the quality the viewer chose before playing (P6-06), if any.
    fn at_quality(mut self, quality: Option<spoolframe_client_sdk::PlaybackQuality>) -> Self {
        self.quality = quality;
        self
    }
}

pub struct App {
    client: Arc<dyn Client>,
    artwork_cache: Option<Arc<ArtworkCache>>,
    /// The signed-in user's session, once a profile is chosen.
    session: Option<Arc<dyn Session>>,
    /// The server being used, once one is chosen.
    server: Option<Server>,
    /// The profile in use, once one is entered.
    profile: Option<Profile>,
    /// Settings, while open: opening it again brings it forward.
    settings_window: Option<glib::WeakRef<adw::Window>>,
    /// The locked profile whose PIN the pad asks for (P2-08).
    unlocking: Option<Profile>,
    /// A PIN or a sign-in is with the server: another is not sent.
    unlock_in_flight: bool,
    profile_scope: spoolframe_client_sdk::ProfileScope,
    shutdown_calls: Vec<tokio::task::JoinHandle<()>>,
    sign_in_in_flight: bool,
    /// What the root page shows (or is about to).
    root: Root,
    /// The root page's load in flight: aborted by the next sidebar choice
    /// or search, so a late answer never replaces a newer page.
    root_load: Option<glib::JoinHandle<()>>,
    libraries: Vec<Library>,
    settings: Settings,
    /// Telemetry export, for its Settings page.
    export: Arc<crate::telemetry_export::Export>,
    theme: ThemeApplier,
    /// Given to every card: opens its item, loads its artwork.
    cards: Rc<Cards>,
    /// Follows the connection to the server in use; replaced on switching.
    connection_watch: Option<glib::JoinHandle<()>>,
    /// The server signing this device out (PX-10): back to "Who's
    /// watching" at once.
    sign_out_watch: Option<glib::JoinHandle<()>>,
    /// What plays, shown full or in the bar; dropping it stops it.
    playback: Option<Rc<Playback>>,
    /// The play queue (P1-23) while no playback holds it: kept from the
    /// one stopped last, for the next one.
    queued: Vec<Queued>,
    /// Where the profile's queue is saved, once a profile is chosen.
    saved_queue: Option<Rc<SavedQueue>>,
    /// The session's libraries as far as fetched, kept between visits.
    library_cache: Option<Rc<library::Cache>>,
    /// The library open last, for search's default scope (P3-09).
    library: Option<Library>,
    /// Whether the server used last has been opened already. It may be
    /// heard only on a later listing; it is opened once, not on every
    /// change after.
    opened_last_server: bool,
    /// What each server heard on this network said of itself (its name,
    /// release, and whether it is invite only), for its row; and every
    /// one asked, answered or not, so each is asked once a run.
    lan_info: HashMap<ServerKey, LanServerInfo>,
    lan_asked: HashSet<ServerKey>,
    /// The saved server the last try could not reach, and what this device
    /// knows of reaching it: Choose a server's banner.
    unreachable: Option<(Server, spoolframe_linux_core::backend::Reachability)>,
    /// The first listing of profiles this run is yet to come: the one that
    /// opens at start is opened from it, past Who's watching (P4-02).
    starting: bool,
    /// A remembered profile the server would not resume: Who's watching
    /// says it needs a sign-in, once.
    needs_sign_in: Option<Profile>,
    /// The item whose page is loading: a second click on it while it loads
    /// opens nothing more, and the page of an item clicked before it is
    /// dropped when it arrives, so only the last click opens a page.
    opening: Option<MediaId>,
    /// The item playing, for pages that mark it (an album's track list).
    now_playing: tokio::sync::watch::Sender<Option<MediaId>>,
    /// The playlists the user sees (PX-40), once listed; never on a server
    /// without them.
    playlists: Option<PlaylistList>,
    playlist_browser: std::cell::RefCell<Option<playlists::PlaylistBrowser>>,
    /// Pin notes shown already, so a list read again shows none twice.
    pin_notes: PinNotesShown,
    /// Hears the server's playlist changes for the profile in use.
    playlist_watch: Option<glib::JoinHandle<()>>,
    /// Hears the server's subtitle timing changes (PX-03).
    timing_watch: Option<glib::JoinHandle<()>>,
    /// The playlist whose page is loading, pushed already: only the last
    /// asked for fills its page.
    opening_playlist: Option<OpeningPlaylist>,
    /// The playlist page pushed, if one is.
    shown_playlist: Option<ShownPlaylist>,
    /// What a pinned row's menu and a drag in Pinned do.
    pinned_actions: Rc<PinnedActions>,
    /// The item "Add to playlist" was asked for while the list loads.
    pending_add: Option<Box<Item>>,
    /// Hears the SDK's changes to the catalog reads of the profile in use.
    catalog_watch: Option<glib::JoinHandle<()>>,
    /// The item whose page is loading, as it was opened: what a redraw of
    /// the page opens again.
    opening_item: Option<Item>,
    /// The item page on top, and what it read: a change to one of those
    /// reads draws it again.
    shown_item: Option<ShownItem>,
    /// The item page being drawn again: its new page replaces it.
    redrawing: Option<(MediaId, glib::WeakRef<adw::NavigationPage>)>,
    /// A subtitle track just downloaded from the item's page (PX-02):
    /// its next drawing shows it picked.
    picked_subtitle: Option<(MediaId, u32)>,
    /// The downloads of the profile shown (PX-60), every profile's before
    /// one is: listed at start and again for each profile, and kept by
    /// their events, with or without a server.
    downloads: Vec<LocalDownload>,
    /// The profiles known to have downloads here, from what was listed:
    /// the offline page's choice.
    holders: Vec<crate::downloads::Holder>,
    /// Bumped each time another profile is shown: a listing asked for
    /// before is the last profile's, and dropped.
    listing: u64,
    /// The profile whose downloads the SDK shows, once one is: an event
    /// of another, sent before the switch, is dropped.
    shown_holder: Option<crate::downloads::Holder>,
    /// The PIN that unlocked the profile's downloads with no server, for
    /// its session's unlock once it is reached (PX-60). Memory only.
    offline_pin: crate::downloads::OfflinePin,
    /// The Downloads page, while it is the sidebar's choice.
    downloads_page: Option<Rc<crate::downloads::DownloadsPage>>,
    /// The Download actions of the item pages on the stack, changed in
    /// place by their downloads' events.
    item_downloads: Vec<Rc<crate::downloads::ItemDownload>>,
    /// The Downloads page is over the window with no server (PX-38):
    /// Choose a server's listings leave it be.
    offline: bool,
    /// What closing the window does while downloads run (PX-38), read by
    /// the window's close handler.
    closing: Rc<std::cell::RefCell<crate::closing::Closing>>,
    /// Holds the app while the window is hidden for downloads to finish.
    hold: Option<gtk::gio::ApplicationHoldGuard>,
    window: glib::WeakRef<adw::ApplicationWindow>,
}

/// An item page on the stack.
struct ShownItem {
    /// What opened it.
    item: Item,
    /// The items whose reads it shows.
    reads: Vec<MediaId>,
    page: glib::WeakRef<adw::NavigationPage>,
}

/// Where a playlist's page goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaylistPlace {
    /// Over the sidebar's choice (or All playlists); the item pages over
    /// it are dropped, as the sidebar drops them.
    Library,
    /// Over the item page it was opened from (a show's playlist tab), so
    /// Back returns there, on the season it was on.
    OverItem,
}

/// A playlist's page on the stack: its view, refilled in place when the
/// playlist changes.
struct ShownPlaylist {
    view: Rc<PlaylistView>,
    body: adw::Bin,
    page: adw::NavigationPage,
    place: PlaylistPlace,
    /// Shown in the editor.
    editing: bool,
}

/// A playlist's page pushed at the click, before its entries are in: the
/// server can take seconds over a long playlist's first read, and a click
/// that changes nothing until then looks lost.
struct OpeningPlaylist {
    id: String,
    body: adw::Bin,
    page: adw::NavigationPage,
    place: PlaylistPlace,
}

/// How a playlist is asked to play.
#[derive(Debug, Clone, Copy)]
pub enum PlaylistPlay {
    Music {
        from: Option<EntryId>,
        settings: PlaySettings,
    },
    Random {
        settings: PlaySettings,
    },
    /// From its page: from an entry or the user's place, with the
    /// settings the page shows.
    Page {
        from: Option<EntryId>,
        settings: PlaySettings,
    },
    /// From a menu: at the user's place with their kept settings, shuffled
    /// or not.
    Menu {
        shuffle: bool,
    },
}

/// The most entries the server sends at once.
use spoolframe_client_sdk::PLAYLIST_PAGE;

/// The tag of a playlist's page on the stack.
const PLAYLIST_TAG: &str = "playlist";

/// The tag of All playlists (Browse all) on the stack.
const PLAYLIST_BROWSER_TAG: &str = "playlist-browser";

/// The sidebar's choice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Home,
    Search,
    Library,
    Playlists,
    Downloads,
}

pub struct AppWidgets {
    /// "servers", "profiles", "library", or "not-set-up" in its place.
    screens: gtk::Stack,
    /// What shows where the library would be on a server whose admin has
    /// not finished setup (P3-10).
    not_set_up: start::NotSetUp,
    /// The PIN pad on the profiles screen, while it shows (P2-08).
    pin_pad: Option<Rc<pin::Pad>>,
    servers: adw::Bin,
    profiles: adw::Bin,
    toasts: adw::ToastOverlay,
    profile_avatar: adw::Avatar,
    profile_name: gtk::Label,
    profile_server: gtk::Label,
    /// Says when the connection is not up.
    banner: adw::Banner,
    /// A library's Sort menu and Filters button, in the root header while
    /// it shows.
    library_controls: adw::Bin,
    /// A library's name and count, then its active filter's chips, over
    /// its grid.
    library_bar: adw::Bin,
    /// Around the bar and the scrolled content: a library's Filters pane
    /// is its sidebar, at the right; empty and closed elsewhere.
    library_pane: adw::OverlaySplitView,
    /// The root header's title, at its start.
    root_title: gtk::Label,
    /// The root page's header bar: search puts its field there.
    root_header: adw::HeaderBar,
    sign_in: Option<start::SignIn>,
    remote_sign_in: Option<Rc<RemoteSignIn>>,
    passkey_sign_in: Option<Rc<PasskeySignIn>>,
    add_server: Option<start::AddServer>,
    /// "Add a server" from an invite (P6-01), while it is open.
    invite: Option<Rc<crate::invite::InviteDialog>>,
    sidebar: Sidebar,
    /// "New playlist", in the root header while Playlists shows.
    new_playlist: gtk::Button,
    /// The panel beside the sidebar, and the window's stack over both.
    layers: Layers,
    /// What plays while the player is minimized, under the library.
    mini_bar: Rc<MiniBar>,
    /// The desktop's Now Playing and media keys (P1-24).
    mpris: Rc<Mpris>,
    /// Checks the connections after a wake or a network change.
    _wake: crate::wake::Wake,
    /// The root page's scrolled area: `content`, or a library's grid,
    /// which must be the scrolled child itself to load row by row.
    scroller: gtk::ScrolledWindow,
    content: gtk::Box,
    /// The search page (P3-09), made for the profile on first use.
    search: Option<Rc<SearchPage>>,
}

#[derive(Debug)]
pub enum Msg {
    ShowServers,
    /// Settings forgot a saved server.
    ServerForgotten(ServerKey),
    /// The profile in use left a server others keep here (C7).
    ProfileLeft(ServerKey),
    ChooseServer(Server),
    /// Why a server can't be reached: the Details dialog.
    ReachabilityDetails(Server),
    /// The Relays dialog of a saved server, from Details.
    ServerRelays(Server),
    /// "Add a server": from an invite link (P6-01), pasted, or opened
    /// from the desktop when given one.
    OpenAddServer(Option<String>),
    /// "Use invite" on a server on this network: its invite's code, typed
    /// in, or a link.
    UseInviteAt(Server),
    /// Ask a server what an invite's code is, before joining.
    LookUpInvite(crate::invite::Lookup),
    /// The way without an invite: a server's key and an address.
    OpenAddServerByKey,
    /// Connect to the server a domain named, once its fingerprint showed.
    ConnectDomainServer(ServerKey),
    AddServer(String, String),
    /// Read the invite link pasted; nothing is sent.
    ReadInvite(String),
    /// Connect to the server an invite names, for its fingerprint.
    ConnectInvite(String),
    /// Save the server an invite names, without an account.
    SaveInviteServer(String),
    /// Make the account an invite offers: the link, username, display
    /// name and password.
    JoinInvite(String, String, Option<String>, Secret),
    /// Sign in to a server an invite saved.
    SignInToInvited(Server),
    ChooseProfile(Profile),
    /// The PIN typed for the locked profile being chosen (P2-08).
    Unlock(Secret),
    /// From the PIN pad: back to "Who's watching", or to the password.
    BackToProfiles,
    ForgotPin,
    OpenSignIn,
    /// Who's watching › Sign in: an account, or your identity (P7-08).
    OpenSignInChoice,
    /// Sign in to the server shown as this portable identity.
    SignInPortable(spoolframe_protocol::portable::PortableUserId),
    /// Sign in again as a profile whose session the server ended.
    SignInAs(String),
    /// Drop a profile kept on this device.
    ForgetProfile(Profile),
    /// "Sign out Alice?" for a profile on Who's watching, or the one
    /// watching when None (P4-02).
    AskSignOut(Option<Profile>),
    /// Signs a profile out here, which forgets this computer for it.
    SignOutProfile(Profile),
    /// Ask a server that was not set up for its catalog again (P3-10).
    RetryCatalog,
    /// Sign in by approving on a phone (P3-05) or in the browser (P3-06).
    OpenRemoteSignIn(Via, bool),
    /// Sign in with a passkey (P3-19), narrowed to a typed username.
    OpenPasskeySignIn(Option<String>, bool),
    /// The browser sign-in has no page to open: the server has no web
    /// address.
    BrowserSignInUnavailable,
    SubmitSignIn(String, Secret, bool),
    /// Back to "Who's watching" from the library.
    SwitchProfile,
    /// A sidebar row was picked.
    Select(Row),
    /// A playlist's page (PX-40).
    OpenPlaylist(String),
    /// The page of playlist `id` that failed to load, read again.
    RetryPlaylist(String),
    BrowsePlaylists,
    /// A playlist's page over the item page on top: a show's playlist
    /// tab's, so Back returns to the show.
    OpenPlaylistOver(String),
    /// Its entries from this offset on: Show more.
    MorePlaylist(String, u32),
    PlayPlaylist(String, PlaylistPlay),
    PlaylistSettings(String, PlaySettings),
    /// The playback's playlist modes changed: its page, if shown, shows
    /// them.
    SyncPlaylistSettings,
    /// Pin a playlist last (`true`), or unpin it.
    PinPlaylist(String, bool),
    /// The pinned one at the first index dropped on the second's row.
    DropPin(usize, usize),
    /// "New playlist", from the section or for an item to go in.
    NewPlaylist(Option<Box<Item>>),
    CreatePlaylist(String, Kinds, Visibility, Option<Box<Item>>),
    /// "Add to playlist…" on an item's menu.
    AddToPlaylist(Box<Item>),
    /// Add the item to the playlist with this id and name.
    AddItemTo(String, String, Box<Item>),
    /// Undo: take out the entries an add made.
    UndoAdd(String, Vec<EntryId>),
    /// The shown playlist into the editor (`true`) or out of it.
    EditPlaylist(bool),
    /// Done in the editor, with a new name if one was typed.
    FinishEdit(Option<String>),
    EditEntries(String, u64, Vec<PlaylistEdit>),
    UpdatePlaylist(String, PlaylistUpdate),
    DeletePlaylist(String),
    /// The editor's Choose a picture… (PX-53): the file chooser for
    /// playlist `id`'s cover.
    ChooseCover(String),
    /// A picture picked for playlist `id`'s cover, to upload.
    SetCover(String, Vec<u8>),
    RemoveCover(String),
    /// A line to show in a toast, from work done off the update.
    Toast(String),
    /// A subtitle track's timing changed on a server (PX-03).
    SubtitleTiming(Box<spoolframe_linux_core::backend::SubtitleTimingEvent>),
    /// Search for subtitles (PX-02) for an item page's item, by its id and
    /// name.
    FindSubtitles(MediaId, String),
    /// A subtitle downloaded from an item page: its track, to show picked.
    SubtitleDownloaded(MediaId, u32),
    /// Removes item `id`'s downloaded track `download`.
    RemoveDownload(MediaId, String),
    /// This computer's downloads (PX-38), listed afresh.
    DownloadsListed(u64, Vec<LocalDownload>),
    /// Download events were missed: list them again.
    ListDownloads,
    LocalDownloadChanged(Box<LocalDownload>),
    /// A download was cancelled or deleted, by its key.
    LocalDownloadRemoved(String),
    /// How many downloads run now, every profile's (the SDK's count).
    DownloadsRunning(usize),
    /// "Download" on an item's page: what may be downloaded of it.
    OpenDownloadPicker(Box<Item>),
    StartDownload(MediaId, DownloadSource, DownloadTracks),
    /// A download's button, on its key.
    DownloadAct(String, crate::downloads::Act),
    /// This computer's downloads with no server (PX-38): from Choose a
    /// server, or its banner when the server can't be reached.
    OpenOfflineDownloads,
    /// The offline Downloads page shows this profile's (PX-60).
    ShowDownloadsOf(crate::downloads::Holder),
    /// The PIN typed on the Downloads page of a locked profile (PX-60).
    UnlockDownloads(Secret),
    /// What the PIN did: sent to the server (`true`) or checked here.
    DownloadsUnlocked(Secret, bool, Result<(), BackendError>),
    /// The window was closed while downloads run: what now?
    AskClose,
    Closing(crate::closing::Answer),
    PlaylistChanged(Box<PlaylistEvent>),
    /// A kept catalog read came back different from what was shown.
    CatalogChanged(Box<CatalogKey>),
    /// Playlist changes were missed: read everything shown again.
    PlaylistsLagged,
    /// A server's libraries changed (P8-02): a paired server came or went,
    /// or shared or stopped sharing a library. Listed again, with Home.
    LibrariesChanged,
    /// Watch state changed on another of the user's devices, as a server
    /// told; missed ones count as a change to everything shown.
    WatchedElsewhere(Option<String>),
    /// The title (any copy's id) plays from this paired server, or from
    /// this one (`None`), from now on (P8-05).
    PlayFrom(MediaId, Option<String>),
    /// The playlist with this id played to its end.
    PlaylistFinished(String),
    /// A person a search found: their items.
    OpenPerson(Box<Person>),
    Open(Box<Item>),
    Play(Box<PlayRequest>),
    /// A track, an album or an artist's albums to the play queue (P1-23).
    Enqueue(Box<Item>, Enqueue),
    /// Tracks of a known album to the play queue.
    EnqueueTracks(Vec<Item>, Option<Album>, Enqueue),
    SetWatched(MediaId, bool),
    /// An anime read in this order from now on, on every device.
    SetEpisodeOrder(MediaId, spoolframe_linux_core::backend::EpisodeOrder),
    /// Likes (`true`) or un-likes tracks or albums (PX-43); the hearts as
    /// they were before the tap, for a refusal.
    Like(Vec<MediaId>, spoolframe_client_sdk::Pending),
    /// Asks for a track's heart, for the bar.
    AskHeart(MediaId),
    /// Remember these tracks for the item (an episode: its series).
    RememberTracks(MediaId, Selection),
    /// Forget them, and reopen the item's page with the server's choice.
    ForgetTracks(Box<Item>),
    SetTrackPreferences(Box<TrackPreferences>),
    /// Save what Home's Recently played row shows, then show Home again.
    SetRecentlyPlayedPreferences(RecentlyPlayedPreferences),
    ConnectionChanged(ConnectionState),
    /// The client's server list changed (a server heard on the LAN).
    ServersChanged,
    /// Settings, on This computer or a server's page.
    OpenSettings(crate::settings_window::Open),
    /// Settings on the page of the server in use (the account menu).
    OpenServerSettings,
    SetTheme(Theme),
    /// The quality playback starts at (P6-06).
    SetPreferredQuality(spoolframe_client_sdk::PlaybackQuality),
    /// Skip intros without asking (P2-10).
    SetSkipIntros(bool),
    SetShowHdr(bool),
    /// Relays on or off (P6-03), from the next start.
    SetUseRelays(bool),
    /// The playback engine, from the next start.
    SetEngine(crate::playback_backend::Engine),
    /// Telemetry settings applied from their page: kept for the next start.
    KeepTelemetry(crate::telemetry_config::Config),
    /// The session ended under the screen (signed out elsewhere, or its
    /// password changed): back to "Who's watching".
    SessionEnded,
    /// A signed-in user's profile changed, as the SDK told; `None` when
    /// changes were missed.
    ProfileChanged(Option<Box<ProfileEvent>>),
    /// Settings › a server stopped remembering this computer, which
    /// ended the session here (P4-01).
    StoppedRemembering,
    SetShowDiagnostics(bool),
    SetPageSize(u32),
    SetTextureCacheMib(u32),
    /// Leave the full player and keep playing in the bar.
    MinimizePlayer,
    /// Take a card out of its home row (`true`), or put it back (`false`,
    /// from the toast's Undo).
    HideFromContinue(Box<Item>, views::Shelf, bool),
    /// Connect to `server` and show its fingerprint; `true` when it is a
    /// saved server being verified.
    CheckServer(Server, bool),
    /// Save `server`: verified (It matches) or not (Skip); then, unless it
    /// was being verified, go on to "Who's watching".
    PinServer(Server, bool, bool),
    /// Replace a saved server's pin with the key that answered for it.
    TrustIdentity(ServerKey, ServerKey),
    /// Forget a saved server: its server id changed (PX-14), and only
    /// adding it again can trust it.
    RemoveServer(ServerKey),
    /// Back to the full player from the bar.
    ExpandPlayer,
    StopPlayback,
    /// The user chose this volume: kept for the next playback and start.
    VolumeChosen(f64),
}

/// How many search results to show.
/// The most of a person's items listed.
const PERSON_ITEMS: u32 = 200;

/// A season with its episodes.
type SeasonEpisodes = (Season, Vec<Item>);

#[derive(Debug)]
pub struct Completion {
    token: spoolframe_client_sdk::ProfileToken,
    loaded: Loaded,
}

impl Completion {
    fn accept(self) -> Option<Loaded> {
        self.token.accept(self.loaded)
    }
}

#[derive(Debug)]
pub enum Loaded {
    Servers(Result<Vec<Server>, BackendError>),
    ServerAdded(Result<Server, BackendError>),
    /// What a domain's record names (RFC-003), for the domain typed.
    DomainFound(String, Result<DomainLookup, BackendError>),
    /// What a pasted link says, for the link it was read from (P6-01).
    InviteRead(String, Result<Invite, BackendError>),
    /// What an invite's code is, for the link it was looked up by.
    InviteLookedUp(String, Result<InviteLookup, BackendError>),
    /// What a server on this network said of itself.
    LanServerInfo(ServerKey, Result<LanServerInfo, BackendError>),
    /// Who answered for an invite.
    InviteConnected(Result<Server, BackendError>),
    /// The server an invite names, saved.
    InviteServerSaved(Result<Server, BackendError>),
    /// The account an invite made, signed in, with the username asked.
    InviteJoined(String, Result<Profile, BackendError>),
    /// A server connected for its fingerprint check (P1-21); the flag says
    /// whether it is a saved server being verified.
    Checked(Server, bool, Result<Server, BackendError>),
    /// The user decided at the check; the flag as for `Checked`.
    Pinned(bool, Result<Server, BackendError>),
    /// A card was taken out of its row (`true`) or put back.
    Hidden(Box<Item>, views::Shelf, bool, Result<(), BackendError>),
    /// What an enqueued item stands for: tracks, grouped by album.
    Enqueued(Enqueue, Result<Vec<AlbumTracks>, BackendError>),
    /// The user trusted a server's new identity (P1-13).
    Trusted(Result<Server, BackendError>),
    ServerRemoved(ServerKey, Result<(), BackendError>),
    Profiles(Server, Result<Vec<Profile>, BackendError>),
    /// What this device knows of reaching a server the last try did not:
    /// for the banner, or for the Details dialog.
    Unreachable(
        Server,
        Result<spoolframe_linux_core::backend::Reachability, BackendError>,
    ),
    ReachabilityDetails(
        Server,
        Result<spoolframe_linux_core::backend::Reachability, BackendError>,
    ),
    ProfileForgotten(Server, Result<(), BackendError>),
    /// A profile signed out, from Who's watching or the sidebar (P4-02).
    ProfileSignedOut(Server, Result<(), BackendError>),
    /// A remembered profile opened without a password, or why not; its
    /// username, to sign in again.
    Resumed(Box<Profile>, Result<Profile, BackendError>),
    SignedIn(Result<Profile, BackendError>),
    /// A sign-in as a portable identity (P7-08).
    PortableSignedIn(Result<Profile, BackendError>),
    /// Signed in with a one-time password an admin set (c86e6d3a): the
    /// user chooses their own before anything else. The one just typed,
    /// to send as the current one.
    MustChangePassword(Box<Profile>, Option<Secret>),
    Libraries(Result<Vec<Library>, BackendError>),
    /// Home, with what was played lately: the server's row, or the albums
    /// of the tracks played (PX-52); none when it could not be had.
    /// Home, the Recently played row, and the kinds of the shows its
    /// episodes are of (P9-12).
    Home(
        Result<
            (
                HomeScreen,
                Recent,
                std::collections::HashMap<MediaId, crate::show_order::ShowKind>,
            ),
            BackendError,
        >,
    ),
    Person(Box<Person>, Result<(Vec<Item>, u32), BackendError>),
    /// A movie or episode, what it belongs to (an episode's show), and its
    /// tracks for the pickers; the playlists holding it, and where it is
    /// from with its title's copies (P8-05).
    Playable(
        Item,
        (Option<String>, crate::show_order::ShowKind),
        Result<MediaTracks, BackendError>,
        Option<ChosenTracks>,
        Option<Box<Item>>,
        (Vec<PlaylistRef>, Option<Box<Copies>>),
    ),
    /// A show, its seasons with their episodes, the season to open on
    /// ("Go to season"), if one was asked for, the playlists holding
    /// it, and how its type lists the episodes (P9-12).
    Show(
        Show,
        Result<Vec<SeasonEpisodes>, BackendError>,
        Option<MediaId>,
        Vec<PlaylistRef>,
        crate::show_order::ShowKind,
    ),
    Artist(Artist, Result<Vec<Item>, BackendError>, Vec<PlaylistRef>),
    /// An album, its artist's name and its tracks, the playlists holding
    /// it, and which tracks are liked (PX-43; `None` without Liked).
    Album(
        Album,
        Result<(String, Vec<Item>), BackendError>,
        Vec<PlaylistRef>,
        Option<Vec<MediaId>>,
    ),
    /// A like or un-like answered, with the tap it was, to put back on a
    /// refusal.
    Liked(
        Result<PlaylistSummary, BackendError>,
        spoolframe_client_sdk::Pending,
    ),
    /// A track's heart the bar asked for.
    Heart(MediaId, Result<Option<Liked>, BackendError>),
    WatchChanged(Result<(), BackendError>),
    /// A change the user does not need to hear about unless it failed.
    Saved(Result<(), BackendError>),
    TracksForgotten(Box<Item>, Result<(), BackendError>),
    /// The user's track preferences, for Settings opening on `Open`, and
    /// what the Recently played row shows, from a server with the row.
    Preferences(
        crate::settings_window::Open,
        Result<TrackPreferencesInfo, BackendError>,
        Option<RecentlyPlayedPreferences>,
    ),
    /// The Recently played row's preferences, saved.
    RowPreferencesSaved(Result<(), BackendError>),
    /// What the server said to the PIN typed for a locked profile.
    Unlocked(Box<Profile>, Result<(), BackendError>),
    Activated(u64, Box<Profile>, Result<(), BackendError>),
    Playlists(Result<PlaylistList, BackendError>),
    /// A playlist's first page: for its page to open, or (`true`) to
    /// refill the one shown.
    PlaylistPage(String, bool, Result<PlaylistPage, BackendError>),
    /// A further page of its entries.
    PlaylistMore(String, Result<PlaylistPage, BackendError>),
    /// A playlist made, and the item to add to it, if it was made for one.
    PlaylistCreated(Result<PlaylistSummary, BackendError>, Option<Box<Item>>),
    /// An item added to a playlist (id, name): the entries it made.
    Added(
        String,
        String,
        Box<Item>,
        Result<Vec<EntryId>, BackendError>,
    ),
    /// A playlist's entries changed: its new revision.
    PlaylistEdited(String, Result<u64, BackendError>),
    PlaylistUpdated(String, Result<PlaylistSummary, BackendError>),
    /// A playlist's cover set or taken away (PX-53).
    CoverChanged(String, Result<(), BackendError>),
    /// A downloaded subtitle removed (PX-02).
    DownloadRemoved(Result<(), BackendError>),
    /// What may be downloaded of an item (PX-38), and the room here.
    DownloadOptions(
        Box<Item>,
        Result<DownloadOptionsInfo, BackendError>,
        Option<DownloadSpace>,
    ),
    DownloadStarted(Result<Box<LocalDownload>, BackendError>),
    /// A playlist deleted, by name.
    PlaylistDeleted(String, Result<(), BackendError>),
    /// The profile's libraries' sort and filter, read from its store.
    LibraryChoices(Box<crate::saved_choices::SavedChoices>),
    /// The profile's queue from the last run, read from its store.
    SavedQueue(Option<Box<crate::saved_queue::Restored>>),
    PinChanged(Result<(), BackendError>),
    /// What the server picked to play first from playlist (id, name), and
    /// the settings it was asked to play with.
    PlaylistStarted(
        String,
        String,
        Result<Option<(PlaylistNext, PlaySettings)>, BackendError>,
    ),
}

impl Loaded {
    /// Whether the session behind this answer is gone. Any session call
    /// can find out; the app then asks the user to sign in again.
    fn sign_in_required(&self) -> bool {
        self.session_error() == Some(&BackendError::SignInRequired)
    }

    /// Whether the session may do nothing until the password an admin
    /// reset is changed (c86e6d3a).
    fn password_change_required(&self) -> bool {
        self.session_error() == Some(&BackendError::PasswordChangeRequired)
    }

    /// Whether the profile turned out locked mid-session (P2-08): another
    /// profile used the connection, or the requirement was just turned on
    /// from elsewhere. The app asks for the PIN again.
    fn profile_locked(&self) -> bool {
        self.session_error() == Some(&BackendError::ProfileLocked)
    }

    /// The item an item page's answer is for: what [`App::open_item`] was
    /// asked to open (a season's show page answers for the season).
    fn opened(&self) -> Option<&MediaId> {
        match self {
            Loaded::Playable(item, ..) => Some(item.id()),
            Loaded::Show(show, _, open, ..) => Some(open.as_ref().unwrap_or(&show.id)),
            Loaded::Artist(artist, ..) => Some(&artist.id),
            Loaded::Album(album, ..) => Some(&album.id),
            _ => None,
        }
    }

    /// The error of an answer that comes from the profile's session.
    fn session_error(&self) -> Option<&BackendError> {
        match self {
            Loaded::Activated(_, _, Err(e))
            | Loaded::Playable(_, _, Err(e), _, _, _)
            | Loaded::Libraries(Err(e))
            | Loaded::Home(Err(e))
            | Loaded::Person(_, Err(e))
            | Loaded::Show(_, Err(e), ..)
            | Loaded::Artist(_, Err(e), _)
            | Loaded::Album(_, Err(e), _, _)
            | Loaded::Liked(Err(e), _)
            | Loaded::Heart(_, Err(e))
            | Loaded::WatchChanged(Err(e))
            | Loaded::Hidden(_, _, _, Err(e))
            | Loaded::Enqueued(_, Err(e))
            | Loaded::Saved(Err(e))
            | Loaded::TracksForgotten(_, Err(e))
            | Loaded::Preferences(_, Err(e), _)
            | Loaded::RowPreferencesSaved(Err(e))
            | Loaded::Playlists(Err(e))
            | Loaded::PlaylistPage(_, _, Err(e))
            | Loaded::PlaylistMore(_, Err(e))
            | Loaded::PlaylistCreated(Err(e), _)
            | Loaded::Added(_, _, _, Err(e))
            | Loaded::PlaylistEdited(_, Err(e))
            | Loaded::PlaylistUpdated(_, Err(e))
            | Loaded::CoverChanged(_, Err(e))
            | Loaded::DownloadRemoved(Err(e))
            | Loaded::DownloadOptions(_, Err(e), _)
            | Loaded::DownloadStarted(Err(e))
            | Loaded::PlaylistDeleted(_, Err(e))
            | Loaded::PinChanged(Err(e))
            | Loaded::PlaylistStarted(_, _, Err(e)) => Some(e),
            _ => None,
        }
    }
}

impl Component for App {
    type Init = Init;
    type Input = Msg;
    type Output = ();
    type CommandOutput = Completion;
    type Root = adw::ApplicationWindow;
    type Widgets = AppWidgets;

    fn init_root() -> Self::Root {
        adw::ApplicationWindow::builder()
            .title("Spoolframe")
            .default_width(1280)
            .default_height(800)
            .build()
    }

    fn init(
        Init {
            client,
            artwork_cache,
            export,
        }: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        // How late the main loop runs, while performance spans are asked
        // for (Proposal 3); it beats for as long as the app does.
        let _beat = crate::perf::heartbeat();
        // And what the window draws, to tell a redraw of its own apart.
        crate::perf::watch_frames(&root);
        let settings = Settings::load();
        let theme = ThemeApplier::new();
        theme.apply(settings.theme());

        let sidebar = Sidebar::new({
            let sender = sender.clone();
            Rc::new(move |row| sender.input(Msg::Select(row)))
        });
        let pinned_actions = Rc::new(PinnedActions {
            play: {
                let sender = sender.clone();
                Rc::new(move |id, shuffle| {
                    sender.input(Msg::PlayPlaylist(id, PlaylistPlay::Menu { shuffle }))
                })
            },
            unpin: {
                let sender = sender.clone();
                Rc::new(move |id| sender.input(Msg::PinPlaylist(id, false)))
            },
            dropped: {
                let sender = sender.clone();
                Rc::new(move |from, to| sender.input(Msg::DropPin(from, to)))
            },
        });
        sidebar.fill(
            sidebar::rows(&[], &Default::default(), sidebar::Playlists::Off, true),
            (&[], ""),
            &[],
            &pinned_actions,
            None,
        );
        // Who is watching, at the foot of the sidebar; it switches profile.
        let profile_avatar = adw::Avatar::new(34, None, true);
        profile_avatar.add_css_class("sidebar-avatar");
        let profile_name = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let profile_server = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        let names = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        names.append(&profile_name);
        names.append(&profile_server);
        let profile_body = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        profile_body.append(&profile_avatar);
        profile_body.append(&names);
        profile_body.append(&gtk::Image::from_icon_name(crate::icons::DOWN));
        let profile_button = gtk::Button::builder()
            .child(&profile_body)
            .tooltip_text("Account")
            .css_classes(["flat", "sidebar-profile"])
            .build();
        // Settings, beside who is watching: the boards have no menu in
        // the header.
        let preferences_button = gtk::Button::builder()
            .icon_name(crate::icons::SET_UP)
            .tooltip_text("Settings")
            .action_name("win.settings")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        profile_button.set_hexpand(true);
        let profile_foot = gtk::Box::builder()
            .spacing(4)
            .css_classes(["sidebar-foot"])
            .build();
        profile_foot.append(&profile_button);
        profile_foot.append(&preferences_button);
        // The account menu, as the LinuxTrustStates board has it.
        {
            let (switch, sign_out) = (sender.clone(), sender.clone());
            let menu = crate::views::menu_popover(vec![
                vec![
                    crate::views::MenuEntry::new("Switch profile", crate::icons::DOWN, move || {
                        switch.input(Msg::SwitchProfile)
                    }),
                    // On this server's page (LinuxSettingsEntry 4).
                    crate::views::MenuEntry::new("Settings", crate::icons::SET_UP, {
                        let sender = sender.clone();
                        move || sender.input(Msg::OpenServerSettings)
                    }),
                ],
                vec![crate::views::MenuEntry {
                    destructive: true,
                    ..crate::views::MenuEntry::new("Sign out", crate::icons::SIGN_OUT, move || {
                        sign_out.input(Msg::AskSignOut(None))
                    })
                }],
            ]);
            menu.set_parent(&profile_button);
            menu.set_position(gtk::PositionType::Top);
            profile_button.connect_clicked(move |_| menu.popup());
        }
        // The mark and the wordmark head the sidebar.
        let brand = gtk::Box::builder().spacing(10).build();
        brand.append(&crate::logo::mark(26));
        brand.append(&crate::logo::wordmark());
        // At the start, not centred, as designed.
        let sidebar_header = adw::HeaderBar::builder()
            .title_widget(&adw::Bin::new())
            .build();
        sidebar_header.pack_start(&brand);
        let sidebar_toolbar = views::toolbar(
            &sidebar_header,
            &[],
            &gtk::ScrolledWindow::builder()
                .child(&sidebar.list)
                .vexpand(true)
                .build(),
        );
        sidebar_toolbar.add_bottom_bar(&profile_foot);
        let sidebar_page = adw::NavigationPage::builder()
            .title("Spoolframe")
            .child(&sidebar_toolbar)
            .build();

        // The main menu, as in every libadwaita app; its items are window
        // actions.
        let settings_action = gtk::gio::SimpleAction::new("settings", None);
        {
            let sender = sender.clone();
            settings_action.connect_activate(move |_, _| {
                sender.input(Msg::OpenSettings(
                    crate::settings_window::Open::ThisComputer,
                ))
            });
        }
        root.add_action(&settings_action);
        relm4::main_application().set_accels_for_action("win.settings", &["<Control>comma"]);
        // The page's title at the start, as designed, not centred: a
        // title widget that fills the header, its text at the left.
        let root_title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .margin_start(16)
            .css_classes(["title"])
            .build();
        let header = adw::HeaderBar::builder().title_widget(&root_title).build();
        let new_playlist = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name(crate::icons::ADD)
                    .label("New playlist")
                    .build(),
            )
            .visible(false)
            .css_classes(["suggested-action"])
            .build();
        {
            let sender = sender.clone();
            new_playlist.connect_clicked(move |_| sender.input(Msg::NewPlaylist(None)));
        }
        header.pack_end(&new_playlist);
        let library_controls = adw::Bin::new();
        header.pack_end(&library_controls);
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            // 32 between rows, less the room each row keeps for a lifted
            // card's shadow.
            .spacing(32 - views::LIFT_BELOW)
            .margin_top(28)
            .margin_bottom(28)
            .margin_start(28)
            .margin_end(28)
            .build();
        let banner = adw::Banner::new("");
        banner.set_use_markup(false);
        let scroller = gtk::ScrolledWindow::builder()
            .child(&content)
            .vexpand(true)
            .build();
        // A library's name, count and chips over its grid: the grid
        // scrolls on its own (it loads as it goes), so they stay above it.
        let library_bar = adw::Bin::new();
        let library_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        library_column.append(&library_bar);
        library_column.append(&scroller);
        // The Filters pane at the right, as the boards have it: beside the
        // grid, which stays in view; over it in a narrow window.
        let library_pane = filters_pane(&library_column);
        let root_toolbar = views::toolbar(&header, &[banner.upcast_ref()], &library_pane);
        let root_page = adw::NavigationPage::builder()
            .title("Home")
            .child(&root_toolbar)
            .build();
        root_page
            .bind_property("title", &root_title, "label")
            .sync_create()
            .build();
        let layers = Layers::new(&sidebar_page, &root_page);
        let split = layers.split.clone();
        // Short of room for the grid beside it, the Filters pane goes over
        // the grid. Added first: of the breakpoints that match, the last
        // added applies, and the narrow one collapses the pane too.
        let middling = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 1000sp").expect("a valid condition"),
        );
        middling.add_setter(&library_pane, "collapsed", Some(&true.to_value()));
        root.add_breakpoint(middling);
        // A narrow window shows one pane at a time, sidebar or content.
        let narrow = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 760sp").expect("a valid condition"),
        );
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        narrow.add_setter(&library_pane, "collapsed", Some(&true.to_value()));
        root.add_breakpoint(narrow);
        // Collapsed, picking a row goes on to its pane.
        sidebar.list.connect_row_activated(glib::clone!(
            #[weak]
            split,
            move |_, _| split.set_show_content(true)
        ));
        // Breakpoints need a smallest size to measure against.
        root.set_size_request(360, 480);

        let servers = adw::Bin::new();
        let profiles = adw::Bin::new();
        // Each screen is as wide as it needs: a stack is as wide as its
        // widest child by default, so in a narrow window the library's
        // width pushed "Who's watching" off centre.
        let screens = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        screens.add_named(&servers, Some("servers"));
        screens.add_named(&profiles, Some("profiles"));
        let not_set_up = start::NotSetUp::new(
            {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::RetryCatalog))
            },
            {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::ShowServers))
            },
        );
        screens.add_named(&not_set_up.page, Some("not-set-up"));
        let mini_bar = MiniBar::new(
            {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::ExpandPlayer))
            },
            {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::StopPlayback))
            },
        );
        let wake = {
            let client = client.clone();
            crate::wake::watch(Rc::new(move || {
                let client = client.clone();
                relm4::spawn(async move { client.resume().await });
            }))
        };
        let mpris = Mpris::start(
            {
                let (sender, window) = (sender.clone(), root.clone());
                Rc::new(move || {
                    window.present();
                    sender.input(Msg::ExpandPlayer);
                })
            },
            {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::StopPlayback))
            },
            {
                let window = root.clone();
                Rc::new(move || window.close())
            },
        );
        // Space plays and pauses what plays, wherever the focus is (the
        // library, the player, Now Playing), except where Space types (a
        // search entry, a dialog field).
        let space_keys = {
            let keys = gtk::EventControllerKey::builder()
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            let bar = mini_bar.clone();
            keys.connect_key_pressed(move |keys, key, _, modifiers| {
                let typing = keys
                    .widget()
                    .and_then(|w| w.root())
                    .and_then(|root| root.focus())
                    .is_some_and(|focus| focus.is::<gtk::Text>() || focus.is::<gtk::TextView>());
                if key == gtk::gdk::Key::space
                    && crate::player::plain(modifiers)
                    && !typing
                    && bar.toggle()
                {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            keys
        };
        // On the window's stack, so it hears the player too.
        layers.window_stack.add_controller(space_keys);
        layers.hide_under_player(&mini_bar.revealer);
        let shell = gtk::Box::new(gtk::Orientation::Vertical, 0);
        shell.append(&layers.window_stack);
        shell.append(&mini_bar.revealer);
        screens.add_named(&shell, Some("library"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&screens));
        root.set_content(Some(&toasts));
        // Closed while downloads run, the window asks first (PX-38).
        let closing = Rc::new(std::cell::RefCell::new(crate::closing::Closing::default()));
        {
            let (closing, sender) = (closing.clone(), sender.clone());
            root.connect_close_request(move |_| match closing.borrow().on_close() {
                crate::closing::OnClose::Close => glib::Propagation::Proceed,
                crate::closing::OnClose::Ask => {
                    sender.input(Msg::AskClose);
                    glib::Propagation::Stop
                }
            });
        }

        let model = App {
            client,
            artwork_cache,
            session: None,
            server: None,
            profile: None,
            settings_window: None,
            unlocking: None,
            unlock_in_flight: false,
            profile_scope: spoolframe_client_sdk::ProfileScope::default(),
            shutdown_calls: Vec::new(),
            sign_in_in_flight: false,
            root: Root::Home,
            root_load: None,
            libraries: Vec::new(),
            settings,
            export,
            theme,
            cards: Rc::new(Cards {
                open: open_with(&sender),
                art: None,
                set_watched: None,
                hide: None,
                enqueue: None,
                open_person: None,
                add_to_playlist: None,
                hearts: None,
                servers: Default::default(),
                shows: Default::default(),
            }),
            connection_watch: None,
            sign_out_watch: None,
            playback: None,
            queued: Vec::new(),
            saved_queue: None,
            library_cache: None,
            library: None,
            opened_last_server: false,
            lan_info: HashMap::new(),
            lan_asked: HashSet::new(),
            unreachable: None,
            starting: true,
            needs_sign_in: None,
            opening: None,
            now_playing: tokio::sync::watch::Sender::new(None),
            playlists: None,
            playlist_browser: Default::default(),
            pin_notes: PinNotesShown::default(),
            playlist_watch: None,
            timing_watch: None,
            opening_playlist: None,
            shown_playlist: None,
            pinned_actions,
            pending_add: None,
            catalog_watch: None,
            opening_item: None,
            shown_item: None,
            redrawing: None,
            picked_subtitle: None,
            downloads: Vec::new(),
            holders: Vec::new(),
            listing: 0,
            shown_holder: None,
            offline_pin: Default::default(),
            downloads_page: None,
            item_downloads: Vec::new(),
            offline: false,
            closing,
            hold: None,
            window: root.downgrade(),
        };
        // Downloads are this computer's, not a session's: heard from the
        // start, whoever signs in, and listed once heard so none is missed.
        model.watch_downloads(&sender);
        model.watch_libraries(&sender);
        model.watch_profiles(&sender);
        model.watch_watch_state(&sender);
        model.list_downloads(&sender);
        model.load_servers(&sender);
        // Invite links the desktop opened before the window was up.
        for link in opened::listen(sender.clone()) {
            sender.input(Msg::OpenAddServer(Some(link)));
        }
        // Discovery hears servers a moment after the client opens, so the
        // first list is often empty; it is listed again on each change.
        let mut changes = model.client.servers_changed();
        let changed = sender.clone();
        glib::spawn_future_local(async move {
            while changes.changed().await.is_ok() {
                changed.input(Msg::ServersChanged);
            }
        });
        ComponentParts {
            model,
            widgets: AppWidgets {
                screens,
                servers,
                profiles,
                not_set_up,
                toasts,
                profile_avatar,
                profile_name,
                profile_server,
                banner,
                library_controls,
                library_bar,
                library_pane,
                root_title,
                root_header: header.clone(),
                sign_in: None,
                remote_sign_in: None,
                passkey_sign_in: None,
                pin_pad: None,
                add_server: None,
                invite: None,
                sidebar,
                new_playlist,
                layers,
                mini_bar,
                mpris,
                _wake: wake,
                scroller,
                content,
                search: None,
            },
        }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        msg: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match msg {
            Msg::RetryCatalog => {
                widgets.screens.set_visible_child_name("library");
                self.load_libraries(&sender);
                self.load_home(&sender);
            }
            Msg::ShowServers => {
                self.invalidate_session();
                self.leave_offline(widgets);
                widgets.screens.set_visible_child_name("servers");
                self.load_servers(&sender);
            }
            // The one in use: back to choosing a server. Another: the
            // picker lists without it.
            Msg::ServerForgotten(key) => {
                if self.server.as_ref().is_some_and(|s| s.key == key) {
                    self.server = None;
                    sender.input(Msg::ShowServers);
                } else {
                    sender.input(Msg::ServersChanged);
                }
            }
            // Its session ended with the leave, and the server stays for
            // the others: back to Who's watching on it. Settings says so.
            Msg::ProfileLeft(key) => {
                if let Some(server) = self.server.clone().filter(|s| s.key == key) {
                    self.invalidate_session();
                    self.stop_playback(widgets);
                    self.queued.clear();
                    self.load_profiles(server, &sender);
                }
            }
            // Listed again only while the picker shows; elsewhere the
            // list is fetched fresh when the picker opens.
            Msg::ServersChanged => {
                if widgets.screens.visible_child_name().as_deref() == Some("servers") {
                    self.load_servers(&sender);
                }
            }
            // A server not saved yet has its fingerprint checked first.
            Msg::ChooseServer(server) if server.pinned => self.load_profiles(server, &sender),
            Msg::ChooseServer(server) => {
                // Tried again: the banner goes, and comes back if it fails.
                self.unreachable = None;
                self.leave_offline(widgets);
                sender.input(Msg::CheckServer(server, false));
            }
            Msg::ReachabilityDetails(server) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let reach = client.reachability(&server.key).await;
                    Loaded::ReachabilityDetails(server, reach)
                });
            }
            Msg::ServerRelays(server) => {
                crate::server_relays::dialog(crate::server_relays::Needs {
                    client: self.client.clone(),
                    server,
                    app_relays: self.settings.use_relays(),
                    changed: Rc::new(|| {}),
                })
                .present(Some(root));
            }
            Msg::HideFromContinue(item, shelf, hide) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = if hide {
                        session.hide_from_continue(item.id()).await
                    } else {
                        session.unhide_from_continue(item.id()).await
                    };
                    Loaded::Hidden(item, shelf, hide, done)
                });
            }
            Msg::CheckServer(server, verifying) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let checked = client.connect(&server.key).await;
                    Loaded::Checked(server, verifying, checked)
                });
            }
            Msg::PinServer(server, verified, verifying) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::Pinned(verifying, client.pin(&server.key, verified).await)
                });
            }
            Msg::TrustIdentity(saved, now) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::Trusted(client.trust_new_identity(&saved, &now).await)
                });
            }
            Msg::RemoveServer(key) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let removed = client.forget(&key).await;
                    Loaded::ServerRemoved(key, removed)
                });
            }
            Msg::OpenAddServer(link) => {
                let dialog = crate::invite::InviteDialog::new(invite_actions(&sender), None);
                dialog.dialog.present(Some(root));
                if let Some(link) = link {
                    dialog.set_link(&link);
                }
                widgets.invite = Some(dialog);
            }
            Msg::UseInviteAt(server) => {
                let dialog =
                    crate::invite::InviteDialog::new(invite_actions(&sender), Some(server));
                dialog.dialog.present(Some(root));
                widgets.invite = Some(dialog);
            }
            Msg::ReadInvite(link) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let read = client.read_invite(&link).await;
                    Loaded::InviteRead(link, read)
                });
            }
            Msg::LookUpInvite(lookup) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let looked = match &lookup {
                        crate::invite::Lookup::Link(link) => client.look_up_invite(link).await,
                        crate::invite::Lookup::Code {
                            server,
                            addresses,
                            code,
                            ..
                        } => client.look_up_invite_code(server, addresses, code).await,
                    };
                    Loaded::InviteLookedUp(lookup.link().to_owned(), looked)
                });
            }
            Msg::ConnectInvite(link) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::InviteConnected(client.connect_invite(&link).await)
                });
            }
            Msg::SaveInviteServer(link) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::InviteServerSaved(client.save_invite_server(&link).await)
                });
            }
            Msg::JoinInvite(link, username, display_name, Secret(password)) => {
                let client = self.client.clone();
                self.command(&sender, async move {
                    let joined = client
                        .redeem_invite(&link, &username, display_name.as_deref(), &password)
                        .await;
                    Loaded::InviteJoined(username, joined)
                });
            }
            Msg::SignInToInvited(server) => self.load_profiles(server, &sender),
            Msg::OpenAddServerByKey => {
                let submit: Rc<dyn Fn(String, String)> = {
                    let sender = sender.clone();
                    Rc::new(move |key, address| sender.input(Msg::AddServer(key, address)))
                };
                let connect: Rc<dyn Fn(ServerKey)> = {
                    let sender = sender.clone();
                    Rc::new(move |key| sender.input(Msg::ConnectDomainServer(key)))
                };
                let dialog = start::AddServer::new(submit, connect);
                dialog.dialog.present(Some(root));
                widgets.add_server = Some(dialog);
            }
            // A domain needs no address: its record names the server, and
            // its fingerprint shows before anything is dialled.
            Msg::AddServer(text, _)
                if matches!(
                    start::server_input(&text),
                    Some(start::ServerInput::Domain(_))
                ) =>
            {
                let Some(start::ServerInput::Domain(domain)) = start::server_input(&text) else {
                    return;
                };
                if let Some(dialog) = &widgets.add_server {
                    dialog.set_busy(true);
                }
                let client = self.client.clone();
                self.command(&sender, async move {
                    let found = client.look_up_domain(&domain).await;
                    Loaded::DomainFound(domain, found)
                });
            }
            Msg::ConnectDomainServer(key) => {
                if let Some(dialog) = &widgets.add_server {
                    dialog.set_busy(true);
                }
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::ServerAdded(client.connect(&key).await)
                });
            }
            Msg::AddServer(key, address) => {
                if let Some(dialog) = &widgets.add_server {
                    if key.is_empty() || address.is_empty() {
                        return dialog.refuse("Both the key and an address are needed.");
                    }
                    dialog.set_busy(true);
                }
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::ServerAdded(client.add_address(&ServerKey(key), &address).await)
                });
            }
            Msg::ChooseProfile(profile) if profile.sign_in == ProfileSignIn::Password => {
                sender.input(Msg::SignInAs(profile.username))
            }
            // Last in with a passkey: offered one again.
            Msg::ChooseProfile(profile) if profile.sign_in == ProfileSignIn::Passkey => {
                sender.input(Msg::OpenPasskeySignIn(Some(profile.username), false))
            }
            // Last in as their identity: in again with no password (P7-08).
            Msg::ChooseProfile(Profile {
                sign_in: ProfileSignIn::Portable(identity),
                ..
            }) => sender.input(Msg::SignInPortable(identity)),
            // Remembered: opened without a password (P4-01).
            Msg::ChooseProfile(profile) if profile.sign_in == ProfileSignIn::Resume => {
                let Some(trust) = profile.trust.clone() else {
                    return sender.input(Msg::SignInAs(profile.username));
                };
                let client = self.client.clone();
                self.command(&sender, async move {
                    let resumed = client.resume_profile(&profile.server, &trust.user_id).await;
                    Loaded::Resumed(Box::new(profile), resumed)
                });
            }
            Msg::ChooseProfile(profile) if profile.locked => {
                self.ask_pin(profile, widgets, &sender)
            }
            Msg::ChooseProfile(profile) => self.enter(profile, widgets, &sender),
            Msg::Unlock(Secret(pin)) => {
                // One try at a time: a held Enter repeats, and each wrong
                // try counts towards the ten that end the session.
                if self.unlock_in_flight {
                    return;
                }
                let Some(profile) = self.unlocking.clone() else {
                    return;
                };
                let session = match self.client.session(&profile) {
                    Ok(session) => session,
                    Err(e) => return toast(widgets, &e),
                };
                self.stop_playback(widgets);
                // Shown before it is unlocked, so the unlock opens its
                // downloads too (PX-60); shown after, they would lock again.
                let holder = crate::downloads::Holder {
                    server: profile.server.0.clone(),
                    user_id: session.user_id(),
                    username: profile.username.clone(),
                };
                self.show_downloads_of(holder, &sender);
                let pending = std::mem::take(&mut self.shutdown_calls);
                self.unlock_in_flight = true;
                self.command(&sender, async move {
                    for call in pending {
                        let _ = call.await;
                    }
                    let unlocked = async {
                        session.activate().await?;
                        session.unlock(&pin).await
                    }
                    .await;
                    Loaded::Unlocked(Box::new(profile), unlocked)
                });
            }
            Msg::BackToProfiles => {
                self.invalidate_session();
                self.unlocking = None;
                widgets.pin_pad = None;
                match self.server.clone() {
                    Some(server) => self.load_profiles(server, &sender),
                    None => sender.input(Msg::ShowServers),
                }
            }
            Msg::ForgotPin => sender.input(Msg::OpenSignIn),
            Msg::ForgetProfile(profile) => {
                let Some(server) = self.server.clone() else {
                    return;
                };
                let client = self.client.clone();
                self.command(&sender, async move {
                    let forgotten = client
                        .forget_profile(&profile.server, &profile.username)
                        .await;
                    Loaded::ProfileForgotten(server, forgotten)
                });
            }
            Msg::AskSignOut(profile) => {
                let Some(profile) = profile.or_else(|| self.profile.clone()) else {
                    return;
                };
                let name = profile.display_name.clone();
                let sign_out: Rc<dyn Fn()> = {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::SignOutProfile(profile.clone())))
                };
                start::sign_out_confirm(&name, sign_out).present(Some(root));
            }
            Msg::SignOutProfile(profile) => {
                let Some(server) = self.server.clone() else {
                    return;
                };
                // The one watching leaves the library first.
                let watching = self
                    .profile
                    .as_ref()
                    .is_some_and(|p| p.server == profile.server && p.username == profile.username);
                if watching {
                    self.stop_playback(widgets);
                    self.invalidate_session();
                }
                let client = self.client.clone();
                self.command(&sender, async move {
                    let signed_out = async {
                        // A remembered profile has no session here until it
                        // is resumed; resuming is what signing out ends.
                        let profile = match (&profile.trust, profile.sign_in) {
                            (Some(trust), ProfileSignIn::Resume) => {
                                client
                                    .resume_profile(&profile.server, &trust.user_id)
                                    .await?
                            }
                            _ => profile,
                        };
                        client.session(&profile)?.sign_out().await
                    }
                    .await;
                    Loaded::ProfileSignedOut(server, signed_out)
                });
            }
            Msg::OpenSignIn => sender.input(Msg::SignInAs(String::new())),
            Msg::OpenSignInChoice => {
                let Some(server) = &self.server else { return };
                let sign_in: Rc<dyn Fn(spoolframe_protocol::portable::PortableUserId)> = {
                    let sender = sender.clone();
                    Rc::new(move |id| sender.input(Msg::SignInPortable(id)))
                };
                let account: Rc<dyn Fn()> = {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::OpenSignIn))
                };
                crate::identity_sign_in::open(
                    root,
                    crate::identity_sign_in::Needs {
                        identities: self.client.identities(),
                        server: server.key.0.clone(),
                        server_name: server.name.clone(),
                        sign_in,
                        account,
                    },
                );
            }
            Msg::SignInPortable(identity) => {
                if self.sign_in_in_flight {
                    return;
                }
                let Some(server) = self.server.clone() else {
                    return;
                };
                self.sign_in_in_flight = true;
                let client = self.client.clone();
                self.command(&sender, async move {
                    Loaded::PortableSignedIn(client.sign_in_portable(&server.key, identity).await)
                });
            }
            Msg::SignInAs(username) => {
                let Some(server) = &self.server else { return };
                let submit: Rc<dyn Fn(String, String, bool)> = {
                    let sender = sender.clone();
                    Rc::new(move |u, p, remember| {
                        sender.input(Msg::SubmitSignIn(u, Secret(p), remember))
                    })
                };
                let elsewhere: Rc<dyn Fn(Via, bool)> = {
                    let sender = sender.clone();
                    Rc::new(move |via, remember| sender.input(Msg::OpenRemoteSignIn(via, remember)))
                };
                let passkey: Rc<dyn Fn(Option<String>, bool)> = {
                    let sender = sender.clone();
                    Rc::new(move |username, remember| {
                        sender.input(Msg::OpenPasskeySignIn(username, remember))
                    })
                };
                let dialog = start::SignIn::new(server, submit, elsewhere, passkey);
                if !username.is_empty() {
                    dialog.fill_username(&username);
                }
                dialog.dialog.present(Some(root));
                widgets.sign_in = Some(dialog);
            }
            Msg::OpenRemoteSignIn(via, remember) => {
                let Some(server) = &self.server else { return };
                let token = self.profile_scope.token();
                let ends = remote_sign_in::Ends {
                    // An approval ends as a password sign-in does.
                    done: {
                        let sender = sender.clone();
                        Rc::new(move |profile| {
                            sender.command_sender().emit(Completion {
                                token: token.clone(),
                                loaded: Loaded::SignedIn(Ok(profile)),
                            })
                        })
                    },
                    no_web: {
                        let sender = sender.clone();
                        Rc::new(move || sender.input(Msg::BrowserSignInUnavailable))
                    },
                    open: {
                        let window = root.downgrade();
                        Rc::new(move |url| crate::browser::open(url, window.upgrade().as_ref()))
                    },
                };
                let screen = RemoteSignIn::new(self.client.clone(), server, via, remember, ends);
                screen.dialog.present(Some(root));
                widgets.remote_sign_in = Some(screen);
            }
            Msg::OpenPasskeySignIn(username, remember) => {
                let Some(server) = &self.server else { return };
                let token = self.profile_scope.token();
                let ends = passkey_dialog::Ends {
                    // A passkey sign-in ends as a password sign-in does.
                    done: {
                        let sender = sender.clone();
                        Rc::new(move |profile| {
                            sender.command_sender().emit(Completion {
                                token: token.clone(),
                                loaded: Loaded::SignedIn(Ok(profile)),
                            })
                        })
                    },
                };
                let screen =
                    PasskeySignIn::new(self.client.clone(), server, username, remember, ends);
                screen.dialog.present(Some(root));
                widgets.passkey_sign_in = Some(screen);
            }
            Msg::BrowserSignInUnavailable => {
                if let Some(dialog) = &widgets.sign_in {
                    dialog.refuse(
                        "This server has no web address, so it cannot sign you in through \
                         a browser. Sign in with your password.",
                    );
                }
            }
            Msg::SubmitSignIn(username, Secret(password), remember) => {
                // Enter in the password field still sends while one is out.
                if self.sign_in_in_flight {
                    return;
                }
                let Some(server) = self.server.clone() else {
                    return;
                };
                self.sign_in_in_flight = true;
                if let Some(dialog) = &widgets.sign_in {
                    dialog.set_busy(true);
                }
                let client = self.client.clone();
                self.command(&sender, async move {
                    let signed_in = client
                        .sign_in(&server.key, &username, &password, remember)
                        .await;
                    if let Ok(profile) = &signed_in
                        && client
                            .session(profile)
                            .is_ok_and(|s| s.password_change_required())
                    {
                        return Loaded::MustChangePassword(
                            Box::new(profile.clone()),
                            Some(Secret(password)),
                        );
                    }
                    Loaded::SignedIn(signed_in)
                });
            }
            Msg::SwitchProfile => {
                self.offline_pin.forget();
                self.invalidate_session();
                if let Some(server) = self.server.clone() {
                    self.load_profiles(server, &sender);
                }
            }
            Msg::Select(Row::Home) => {
                widgets.new_playlist.set_visible(false);
                self.select_root(Root::Home);
                plain_header(widgets);
                self.library = None;
                widgets.layers.to_root();
                self.load_home(&sender);
                // Not when there is no session to load them from.
                if self.session.is_some() {
                    home_loading(widgets);
                }
            }
            Msg::Select(Row::Search) => {
                widgets.new_playlist.set_visible(false);
                self.select_root(Root::Search);
                widgets.layers.to_root();
                widgets.layers.root_page.set_title("Search");
                show_content(widgets);
                clear(&widgets.content);
                if widgets.search.is_none() {
                    widgets.search = self.search_page(&sender);
                }
                let Some(page) = widgets.search.clone() else {
                    return;
                };
                // Only scopes of the libraries this person sees (P9-12).
                page.offer(&library_kinds(&self.libraries));
                // The field sits in the header bar while search shows.
                widgets.root_header.set_title_widget(Some(&page.head));
                widgets.content.append(&page.widget);
                // Opened from a library: its kind is the scope.
                match &self.library {
                    Some(library) => page.open(scope_of(library.kind), Some(library.title.clone())),
                    None => page.open(SearchScope::All, None),
                }
            }
            Msg::Select(Row::Playlists) => {
                widgets.new_playlist.set_visible(true);
                self.select_root(Root::Playlists);
                plain_header(widgets);
                self.library = None;
                widgets.layers.to_root();
                widgets.layers.root_page.set_title("Playlists");
                show_content(widgets);
                clear(&widgets.content);
                // What was listed last at once, then what the server has.
                self.show_playlists(widgets, &sender);
                self.load_playlists(&sender);
            }
            Msg::Select(Row::Downloads) => {
                widgets.new_playlist.set_visible(false);
                self.select_root(Root::Downloads);
                plain_header(widgets);
                self.library = None;
                widgets.layers.to_root();
                widgets.layers.root_page.set_title("Downloads");
                show_content(widgets);
                clear(&widgets.content);
                let page = crate::downloads::DownloadsPage::new(
                    self.client.clone(),
                    download_acts(&sender),
                    download_unlock(&sender),
                );
                if let Some(profile) = &self.profile {
                    page.set_name(&profile.display_name);
                }
                page.fill(&self.downloads);
                widgets.content.append(&page.widget);
                self.downloads_page = Some(page);
            }
            Msg::Select(Row::Pinned(id)) => {
                self.open_playlist(id, PlaylistPlace::Library, widgets, &sender)
            }
            Msg::Select(Row::NothingPinned) => {}
            // A server's heading folds or unfolds its libraries (P8).
            Msg::Select(Row::Server(key)) => {
                widgets
                    .sidebar
                    .folds
                    .borrow_mut()
                    .toggle(&key, &self.libraries);
                self.fill_sidebar(widgets);
            }
            Msg::Select(Row::Library(index)) => {
                let Some(library) = self.libraries.get(index).cloned() else {
                    return;
                };
                let Some(cache) = self.library_cache.clone() else {
                    return;
                };
                widgets.new_playlist.set_visible(false);
                self.select_root(Root::Library);
                plain_header(widgets);
                self.library = Some(library.clone());
                widgets.layers.to_root();
                // A paired server's: "Bob's Media › Movies" (Browse).
                widgets
                    .layers
                    .root_page
                    .set_title(&crate::federation::library_title(&library));
                show_content(widgets);
                clear(&widgets.content);
                // Pulsing blank posters until the first page arrives, so
                // the library does not land on an empty page all at once.
                let skeleton =
                    views::grid(&library.title, (0..18).map(|_| views::placeholder_card()));
                skeleton.add_css_class("loading");
                widgets.content.append(&skeleton);
                // A newer choice in the sidebar aborts this one.
                let content = widgets.content.clone();
                let slots = library::Slots {
                    scroller: widgets.scroller.clone(),
                    controls: widgets.library_controls.clone(),
                    bar: widgets.library_bar.clone(),
                    pane: widgets.library_pane.clone(),
                    toasts: widgets.toasts.clone(),
                };
                let cards = self.cards.clone();
                let root = tracing::trace_span!(
                    target: "spoolframe_perf",
                    parent: None,
                    "library.interaction",
                    interaction_id = crate::perf::interaction_id(),
                    cause = crate::perf::Cause::Open.as_str(),
                    experiment = crate::perf::experiments().label.as_str(),
                    outcome = tracing::field::Empty,
                );
                // Begun in the root, and held while it opens: the frame
                // probe holds it on until the first frame.
                let interaction = root.in_scope(crate::perf::begin);
                self.root_load = Some(glib::spawn_future_local(
                    async move {
                        let _interaction = interaction;
                        // The grid goes in the scroller, its name and chips
                        // over it, the menus in the header and the filters
                        // in the pane.
                        let opened = cache.open(library, cards, slots).await;
                        tracing::Span::current()
                            .record("outcome", if opened.is_ok() { "ok" } else { "error" });
                        if let Err(e) = opened {
                            clear(&content);
                            content.append(&error_status(&e, None));
                        }
                    }
                    .instrument(root),
                ));
            }
            Msg::OpenPlaylist(id) => {
                self.open_playlist(id, PlaylistPlace::Library, widgets, &sender)
            }
            Msg::RetryPlaylist(id) => {
                if let Some(opening) = &self.opening_playlist
                    && opening.id == id
                {
                    opening
                        .body
                        .set_child(Some(&playlists::loading(&opening.page.title())));
                    self.load_opening_playlist(id, &sender);
                }
            }
            Msg::BrowsePlaylists => self.show_playlist_list(widgets, &sender, true),
            Msg::OpenPlaylistOver(id) => {
                self.open_playlist(id, PlaylistPlace::OverItem, widgets, &sender)
            }
            Msg::MorePlaylist(id, offset) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let page = session.playlist(&id, offset, PLAYLIST_PAGE).await;
                    Loaded::PlaylistMore(id, page)
                });
            }
            Msg::PlaylistSettings(id, settings) => {
                if let Some(playback) = &self.playback
                    && playback.plays_playlist(&id)
                {
                    playback.set_playlist_settings(settings);
                }
            }
            Msg::SyncPlaylistSettings => self.sync_playlist_view(),
            Msg::PlayPlaylist(id, how) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                let name = self
                    .playlists
                    .iter()
                    .flat_map(|list| &list.playlists)
                    .find(|p| p.id == id)
                    .map(|p| p.name.clone())
                    .or_else(|| {
                        let shown = self.shown_playlist.as_ref()?;
                        (shown.view.id == id).then(|| shown.view.name.clone())
                    })
                    .unwrap_or_else(|| "the playlist".to_owned());
                self.command(&sender, async move {
                    let started = async {
                        let (from, settings) = match how {
                            // The page's settings, shuffle as well as repeat:
                            // what plays now may be something else entirely.
                            PlaylistPlay::Page { from, settings }
                            | PlaylistPlay::Music { from, settings } => (from, settings),
                            PlaylistPlay::Random { settings } => {
                                let random = |n: u32| {
                                    gtk::glib::random_int_range(0, n.min(i32::MAX as u32) as i32)
                                        as u32
                                };
                                let Some(entry) =
                                    playlist_rules::random_entry(session.as_ref(), &id, random)
                                        .await?
                                else {
                                    return Ok(None);
                                };
                                (
                                    Some(entry),
                                    PlaySettings {
                                        shuffle: true,
                                        ..settings
                                    },
                                )
                            }
                            // The user's own settings, kept by the server
                            // with their place.
                            PlaylistPlay::Menu { shuffle } => {
                                let page = session.playlist(&id, 0, 1).await?;
                                let kept = playlist_rules::play_settings(
                                    page.playlist.kinds,
                                    page.settings,
                                );
                                (None, PlaySettings { shuffle, ..kept })
                            }
                        };
                        let next = session.play_playlist(&id, from, settings).await?;
                        Ok(next.map(|next| (next, settings)))
                    }
                    .await;
                    Loaded::PlaylistStarted(id, name, started)
                });
            }
            Msg::PinPlaylist(id, pin) => {
                let (Some(session), Some(list)) = (self.playlist_session(), &mut self.playlists)
                else {
                    return;
                };
                // Shown at once; the server's list follows.
                let position = list.new_pin_position();
                if pin {
                    playlist_rules::with_pin_at(&mut list.playlists, &id.as_str().into(), position);
                } else if let Some(playlist) = list.playlists.iter_mut().find(|p| p.id == id) {
                    playlist.pinned = None;
                }
                self.fill_sidebar(widgets);
                self.command(&sender, async move {
                    let done = match pin {
                        true => session.pin_playlist(&id, position).await,
                        false => session.unpin_playlist(&id).await,
                    };
                    Loaded::PinChanged(done)
                });
            }
            Msg::DropPin(from, to) => {
                let (Some(session), Some(list)) = (self.playlist_session(), &mut self.playlists)
                else {
                    return;
                };
                let Some((id, position)) = playlist_rules::pin_drop(&list.pinned(), from, to)
                else {
                    return;
                };
                playlist_rules::with_pin_at(&mut list.playlists, &id.as_str().into(), position);
                self.fill_sidebar(widgets);
                self.command(&sender, async move {
                    Loaded::PinChanged(session.pin_playlist(&id, position).await)
                });
            }
            Msg::NewPlaylist(item) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                // Made for an item: its kind ticked to begin with.
                let preset = item
                    .as_ref()
                    .map(|i| playlist_rules::kinds_for(i.id().kind()))
                    .unwrap_or_default();
                let create: Rc<dyn Fn(String, Kinds, Visibility)> = {
                    let sender = sender.clone();
                    Rc::new(move |name, kinds, visibility| {
                        sender.input(Msg::CreatePlaylist(name, kinds, visibility, item.clone()))
                    })
                };
                playlists::new_playlist_dialog(root, session.is_admin(), preset, create);
            }
            Msg::CreatePlaylist(name, kinds, visibility, item) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let made = session.create_playlist(&name, kinds, visibility).await;
                    Loaded::PlaylistCreated(made, item)
                });
            }
            Msg::AddToPlaylist(item) => {
                if self.playlist_session().is_none() {
                    return;
                }
                match &self.playlists {
                    Some(_) => self.add_dialog(*item, &sender, root),
                    // Asked for before the list came: it opens when it does.
                    None => {
                        self.pending_add = Some(item);
                        self.load_playlists(&sender);
                    }
                }
            }
            Msg::AddItemTo(id, name, item) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let added = playlist_rules::add_item(session.as_ref(), &id, item.id()).await;
                    Loaded::Added(id, name, item, added)
                });
            }
            Msg::UndoAdd(id, entries) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let done =
                        playlist_rules::remove_entries(session.as_ref(), &id, &entries).await;
                    Loaded::PlaylistEdited(id, done)
                });
            }
            Msg::EditPlaylist(on) => {
                let Some(id) = self.shown_playlist_id(widgets) else {
                    return;
                };
                if let Some(shown) = &mut self.shown_playlist {
                    shown.editing = on;
                }
                self.reload_playlist(id, &sender);
            }
            Msg::FinishEdit(name) => {
                if let (Some(name), Some(id)) = (name, self.shown_playlist_id(widgets)) {
                    sender.input(Msg::UpdatePlaylist(
                        id,
                        PlaylistUpdate {
                            name: Some(name),
                            ..PlaylistUpdate::default()
                        },
                    ));
                }
                sender.input(Msg::EditPlaylist(false));
            }
            Msg::EditEntries(id, revision, edits) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let done =
                        playlist_rules::edit_retrying(session.as_ref(), &id, revision, edits).await;
                    Loaded::PlaylistEdited(id, done)
                });
            }
            Msg::UpdatePlaylist(id, update) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = session.update_playlist(&id, update).await;
                    Loaded::PlaylistUpdated(id, done)
                });
            }
            Msg::ChooseCover(id) => {
                let sender = sender.clone();
                glib::spawn_future_local(async move {
                    let opened = gtk::gio::spawn_blocking(|| {
                        crate::file_helper::open_image("Choose a cover")
                    })
                    .await
                    .unwrap_or_else(|_| Err("the open stopped".to_owned()));
                    match opened {
                        Ok(Some(file)) => sender.input(Msg::SetCover(id, file.bytes)),
                        Ok(None) => {}
                        Err(e) => sender.input(Msg::Toast(sentence(&e))),
                    }
                });
            }
            Msg::Toast(text) => toast_text(widgets, &text),
            Msg::SubtitleTiming(event) => {
                let ours = self
                    .server
                    .as_ref()
                    .is_some_and(|s| s.key.0 == event.server.to_string());
                if let (true, Some(playback)) = (ours, &self.playback) {
                    playback.timing_changed(&event.id, event.track, event.timing);
                }
            }
            Msg::FindSubtitles(id, title) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                let picked: Rc<dyn Fn(u32)> = {
                    let (sender, id) = (sender.clone(), id.clone());
                    Rc::new(move |track| sender.input(Msg::SubtitleDownloaded(id.clone(), track)))
                };
                crate::subtitle_search::present(
                    root,
                    crate::subtitle_search::Search {
                        session,
                        item: id,
                        title,
                        server: self.server_name(),
                        picked,
                    },
                );
            }
            Msg::SubtitleDownloaded(id, track) => {
                self.picked_subtitle = Some((id, track));
                self.redraw_item(&sender);
            }
            Msg::RemoveDownload(id, download) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::DownloadRemoved(session.remove_subtitle_download(&id, &download).await)
                });
            }
            Msg::DownloadsListed(listing, listed) => {
                // Whose downloads there are, from any listing: the first,
                // of every profile's, may come after a profile is shown.
                let had = self.has_downloads();
                self.holders =
                    crate::downloads::holders(std::mem::take(&mut self.holders), &listed);
                if listing != self.listing {
                    return;
                }
                self.downloads = listed;
                self.forget_holder_if_empty();
                if let Some(page) = &self.downloads_page {
                    page.fill(&self.downloads);
                }
                self.show_item_downloads();
                self.offer_downloads(had, &sender);
            }
            Msg::ListDownloads => self.list_downloads(&sender),
            Msg::DownloadsRunning(running) => self.downloads_running(running),
            Msg::LocalDownloadChanged(download) => {
                self.download_event(DownloadEvent::Changed(*download), &sender)
            }
            Msg::LocalDownloadRemoved(key) => {
                self.download_event(DownloadEvent::Removed { key }, &sender)
            }
            Msg::OpenOfflineDownloads => self.open_offline(widgets, &sender),
            Msg::ShowDownloadsOf(holder) => {
                if let Some(page) = &self.downloads_page {
                    page.set_name(&holder.username);
                }
                self.show_downloads_of(holder, &sender)
            }
            // With the profile's session, the server checks the PIN, which
            // opens the downloads too; with none, the SDK checks it here.
            Msg::UnlockDownloads(Secret(pin)) => {
                let session = self.session.clone().filter(|_| !self.offline);
                let online = session.is_some();
                let client = self.client.clone();
                let unlocked = relm4::spawn(async move {
                    let unlocked = match session {
                        Some(session) => session.unlock(&pin).await,
                        None => client.unlock_downloads_offline(&pin).await,
                    };
                    (pin, unlocked)
                });
                let sender = sender.clone();
                glib::spawn_future_local(async move {
                    if let Ok((pin, unlocked)) = unlocked.await {
                        sender.input(Msg::DownloadsUnlocked(Secret(pin), online, unlocked));
                    }
                });
            }
            Msg::DownloadsUnlocked(Secret(pin), online, Ok(())) => {
                // The server's side is still locked: its session's unlock
                // takes the same PIN once reached.
                if !online && let Some(shown) = self.settings.download_profile() {
                    self.offline_pin.keep(shown, pin);
                }
                self.list_downloads(&sender);
            }
            Msg::DownloadsUnlocked(_, online, Err(e)) => {
                if let Some(page) = &self.downloads_page {
                    page.refused(&e, online);
                }
            }
            Msg::AskClose => {
                let sender = sender.clone();
                crate::closing::ask(
                    root,
                    self.closing.borrow().running(),
                    Rc::new(move |answer| sender.input(Msg::Closing(answer))),
                );
            }
            // Hidden, the app runs on for the downloads alone: what plays
            // stops, as it would have with the window closed.
            Msg::Closing(crate::closing::Answer::Keep) => {
                let kept = self.closing.borrow_mut().keep();
                match kept {
                    crate::closing::Kept::Close => return root.close(),
                    crate::closing::Kept::Hold => {
                        self.hold = Some(relm4::main_application().hold());
                    }
                    crate::closing::Kept::Held => {}
                }
                self.stop_playback(widgets);
                root.set_visible(false);
            }
            Msg::Closing(crate::closing::Answer::Quit) => {
                self.closing.borrow_mut().quit();
                root.close();
            }
            Msg::DownloadAct(key, crate::downloads::Act::Play) => {
                if let Some(download) = self.downloads.iter().find(|d| d.key == key).cloned() {
                    let from = crate::downloads::resume_point(&download.watch);
                    self.play_local(&download, from, None, widgets, &sender);
                }
            }
            Msg::OpenDownloadPicker(item) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                let client = self.client.clone();
                self.command(&sender, async move {
                    let options = session.download_options(item.id()).await;
                    // The footer goes without the room if it cannot be read.
                    let space = client.download_space().await.ok();
                    Loaded::DownloadOptions(item, options, space)
                });
            }
            Msg::StartDownload(id, source, tracks) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::DownloadStarted(
                        session
                            .start_download(&id, source, tracks)
                            .await
                            .map(Box::new),
                    )
                });
            }
            // On this computer, no session needed; what changes comes back
            // as the download's event.
            Msg::DownloadAct(key, act) => {
                use crate::downloads::Act;
                let client = self.client.clone();
                let acted = relm4::spawn(async move {
                    match act {
                        // Played by the app, above.
                        Act::Play => Ok(()),
                        Act::Pause => client.pause_download(&key).await.map(drop),
                        Act::Resume => client.resume_download(&key).await.map(drop),
                        Act::Retry => client.retry_download(&key).await.map(drop),
                        Act::Cancel | Act::Dismiss => client.cancel_download(&key).await,
                        Act::Delete => client.delete_download(&key).await,
                    }
                });
                let sender = sender.clone();
                glib::spawn_future_local(async move {
                    if let Ok(Err(e)) = acted.await {
                        sender.input(Msg::Toast(sentence(&e.to_string())));
                    }
                });
            }
            Msg::SetCover(id, bytes) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                if let Err(e) = playlists::cover_check(&bytes) {
                    return toast_text(widgets, &playlists::cover_refusal(&e));
                }
                self.command(&sender, async move {
                    let done = session.set_playlist_art(&id, bytes).await.map(|_| ());
                    Loaded::CoverChanged(id, done)
                });
            }
            Msg::RemoveCover(id) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = session.remove_playlist_art(&id).await.map(|_| ());
                    Loaded::CoverChanged(id, done)
                });
            }
            Msg::DeletePlaylist(id) => {
                let Some(session) = self.playlist_session() else {
                    return;
                };
                // Left at once; its Gone event then finds no page to leave.
                let name = match self.shown_playlist.take() {
                    Some(shown) if shown.view.id == id => {
                        leave_playlist(widgets, &shown);
                        shown.view.name.clone()
                    }
                    other => {
                        self.shown_playlist = other;
                        String::new()
                    }
                };
                self.command(&sender, async move {
                    Loaded::PlaylistDeleted(name, session.delete_playlist(&id).await)
                });
            }
            Msg::PlaylistChanged(event) => {
                let Some(server) = &self.server else { return };
                // The playlist playing: what comes up in it may have moved.
                if event.server.to_string() == server.key.0
                    && let spoolframe_linux_core::backend::PlaylistChange::Changed { id, .. } =
                        &event.change
                    && let Some(playback) = &self.playback
                {
                    playback.playlist_changed(id.as_str());
                }
                let shown = self.shown_playlist_id(widgets);
                let refresh = playlist_rules::refresh_for(&event, &server.key.0, shown.as_deref());
                if refresh.list {
                    self.load_playlists(&sender);
                }
                if refresh.page
                    && let Some(id) = shown
                {
                    self.reload_playlist(id, &sender);
                }
                if refresh.page_gone
                    && let Some(gone) = self.shown_playlist.take()
                {
                    leave_playlist(widgets, &gone);
                    toast_text(
                        widgets,
                        &format!(
                            "{} was deleted or is no longer shared with you.",
                            gone.view.name
                        ),
                    );
                }
            }
            Msg::PlaylistFinished(id) => {
                if self.shown_playlist_id(widgets).as_ref() == Some(&id) {
                    self.reload_playlist(id, &sender);
                }
            }
            Msg::PlayFrom(title, from) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::Saved(session.set_play_from(&title, from.as_deref()).await)
                });
            }
            Msg::LibrariesChanged => {
                self.load_libraries(&sender);
                self.load_home(&sender);
            }
            Msg::WatchedElsewhere(server) => {
                let Some(shown_server) = &self.server else {
                    return;
                };
                if server.is_some_and(|server| server != shown_server.key.0) {
                    return;
                }
                // The SDK forgot what it kept of them before telling.
                for refresh in refresh_for_watch(&self.shown(widgets)) {
                    match refresh {
                        Refresh::Home => self.load_home(&sender),
                        Refresh::Item => self.redraw_item(&sender),
                        _ => {}
                    }
                }
            }
            Msg::PlaylistsLagged => {
                if let Some(playback) = &self.playback
                    && let Some(playing) = playback.playing_from()
                {
                    playback.playlist_changed(&playing.id);
                }
                self.load_playlists(&sender);
                if let Some(id) = self.shown_playlist_id(widgets) {
                    self.reload_playlist(id, &sender);
                }
            }
            Msg::CatalogChanged(key) => self.catalog_changed(&key, widgets, &sender),
            Msg::OpenPerson(person) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let items = session.person_items(&person.id, 0, PERSON_ITEMS).await;
                    Loaded::Person(person, items)
                });
            }
            Msg::Open(item) => self.open_item(*item, &sender),
            Msg::Play(request) => {
                // A film or an episode downloaded here plays from its file,
                // with or without the server (PX-38).
                if let Some(download) = self.downloaded(&request).cloned() {
                    let from = crate::downloads::start_from(&download.watch, request.from);
                    let selection = request.selection.map(|s| download.file_selection(s));
                    return self.play_local(&download, from, selection, widgets, &sender);
                }
                let Some(session) = self.session.clone() else {
                    return;
                };
                let PlayRequest {
                    items,
                    index,
                    from,
                    selection,
                    tracks,
                    album,
                    shuffle,
                    quality,
                    playlist,
                } = *request;
                // A new context keeps the queue, as Spotify does.
                self.stop_playback(widgets);
                match Playback::start(Playlist {
                    session,
                    items,
                    index,
                    queued: std::mem::take(&mut self.queued),
                    from,
                    selection,
                    tracks,
                    album,
                    quality: quality.unwrap_or_else(|| self.settings.preferred_quality()),
                    display: Some(crate::capabilities::display(self.settings.show_hdr())),
                    from_playlist: playlist,
                }) {
                    Ok(playback) => {
                        if shuffle {
                            playback.toggle_shuffle();
                        }
                        self.attach_playback(&playback, widgets, &sender);
                        // Video opens the player; music keeps the page it
                        // was started from, playing in the bar.
                        if playback.is_video() {
                            widgets
                                .layers
                                .cover(&player_page(&playback, &sender, &self.cards));
                        }
                        self.playback = Some(playback);
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "cannot build the player");
                        toast_text(widgets, &format!("Cannot play: {e}"));
                    }
                }
            }
            Msg::MinimizePlayer => {
                widgets.layers.close_player();
                self.refresh_home(&sender);
                // A subtitle found while it played is the item's now; the
                // page under the player read its tracks before.
                self.redraw_item(&sender);
            }
            Msg::ExpandPlayer => {
                if let Some(playback) = &self.playback
                    && !widgets.layers.showing_player()
                {
                    widgets
                        .layers
                        .cover(&player_page(playback, &sender, &self.cards));
                }
            }
            Msg::VolumeChosen(volume) => self.settings.set_volume(volume),
            Msg::StopPlayback => {
                self.stop_playback(widgets);
                self.refresh_home(&sender);
                self.redraw_item(&sender);
            }
            Msg::Enqueue(item, at) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::Enqueued(at, tracks_of(session.as_ref(), *item).await)
                });
            }
            Msg::EnqueueTracks(items, album, at) => {
                self.enqueue(vec![(items, album)], at, widgets, &sender)
            }
            Msg::Like(items, tap) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = match tap.likes {
                        true => session.like(&items).await,
                        false => session.unlike(&items).await,
                    };
                    Loaded::Liked(done, tap)
                });
            }
            Msg::AskHeart(id) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let liked = session.item_detail(&id).await.map(|d| d.liked);
                    Loaded::Heart(id, liked)
                });
            }
            Msg::SetWatched(id, watched) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = if watched {
                        session.mark_watched(&id).await
                    } else {
                        session.mark_unwatched(&id).await
                    };
                    Loaded::WatchChanged(done)
                });
            }
            Msg::SetEpisodeOrder(show, order) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::Saved(session.set_episode_order(&show, order).await)
                });
            }
            Msg::ConnectionChanged(state) => show_connection(widgets, self.server.as_ref(), &state),
            Msg::RememberTracks(id, selection) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::Saved(session.set_track_override(&id, selection).await)
                });
            }
            Msg::ForgetTracks(item) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    let done = session.clear_track_override(item.id()).await;
                    Loaded::TracksForgotten(item, done)
                });
            }
            Msg::SetTrackPreferences(preferences) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::Saved(session.set_track_preferences(&preferences).await)
                });
            }
            Msg::SetRecentlyPlayedPreferences(preferences) => {
                let Some(session) = self.session.clone() else {
                    return;
                };
                self.command(&sender, async move {
                    Loaded::RowPreferencesSaved(
                        session.set_recently_played_preferences(preferences).await,
                    )
                });
            }
            Msg::OpenServerSettings => {
                let open = match &self.server {
                    Some(server) => crate::settings_window::Open::Server(server.key.clone()),
                    None => crate::settings_window::Open::ThisComputer,
                };
                sender.input(Msg::OpenSettings(open));
            }
            Msg::OpenSettings(open) => {
                if let Some(window) = self.settings_window.as_ref().and_then(|w| w.upgrade()) {
                    return window.present();
                }
                match self.session.clone() {
                    // The server's page shows the user's track preferences
                    // and the Recently played row's, from the server.
                    Some(session) => self.command(&sender, async move {
                        let (tracks, recent) = tokio::join!(
                            session.track_preferences(),
                            row_preferences(session.as_ref())
                        );
                        Loaded::Preferences(open, tracks, recent)
                    }),
                    None => self.open_settings(None, None, open, &sender, root),
                }
            }
            Msg::SetTheme(theme) => {
                self.theme.apply(theme);
                self.settings.set_theme(theme);
            }
            Msg::SetSkipIntros(on) => {
                self.settings.set_skip_intros(on);
                if let Some(playback) = &self.playback {
                    playback.set_skip_intros(on);
                }
            }
            Msg::SetShowDiagnostics(on) => self.settings.set_show_diagnostics(on),
            Msg::SetPageSize(size) => self.settings.set_page_size(size),
            Msg::SetTextureCacheMib(mib) => self.settings.set_texture_cache_mib(mib),
            Msg::SessionEnded => self.signed_out(widgets, &sender),
            Msg::ProfileChanged(event) => {
                // The profile in use, while its session is: once left or
                // locked, a second word of the same change does nothing.
                let shown = self
                    .session
                    .as_ref()
                    .zip(self.profile.as_ref())
                    .map(|(session, profile)| (profile.server.0.clone(), session.user_id()));
                let listed = self
                    .server
                    .as_ref()
                    .filter(|_| {
                        self.unlocking.is_none()
                            && widgets.screens.visible_child_name().as_deref() == Some("profiles")
                    })
                    .map(|server| server.key.0.as_str());
                let shown = shown.as_ref().map(|(s, u)| (s.as_str(), u.as_str()));
                match profile_action(event.as_deref(), shown, listed) {
                    ProfileAction::Nothing => {}
                    ProfileAction::Leave => self.signed_out(widgets, &sender),
                    ProfileAction::Lock => self.locked_mid_session(widgets, &sender),
                    ProfileAction::ChangePassword => {
                        if let Some(profile) = self.profile.clone() {
                            self.password_change_mid_session(profile, &sender, root);
                        }
                    }
                    ProfileAction::ListProfiles => {
                        if let Some(server) = self.server.clone() {
                            self.load_profiles(server, &sender);
                        }
                    }
                }
            }
            Msg::StoppedRemembering => {
                self.invalidate_session();
                self.stop_playback(widgets);
                self.queued.clear();
                toast_text(
                    widgets,
                    "This computer no longer remembers you. Sign in again to watch.",
                );
                if let Some(server) = self.server.clone() {
                    self.load_profiles(server, &sender);
                }
            }
            Msg::SetShowHdr(on) => {
                // Told with each playback (PGPU-06): the queue playing now
                // starts its next item with it.
                self.settings.set_show_hdr(on);
                if let Some(playback) = &self.playback {
                    playback.set_display(Some(crate::capabilities::display(on)));
                }
                toast_text(
                    widgets,
                    if on {
                        "HDR on · from the next thing you play"
                    } else {
                        "HDR off · from the next thing you play"
                    },
                );
            }
            Msg::KeepTelemetry(config) => {
                // Applied already: only keeping it can fail here.
                if let Err(e) = self.settings.set_telemetry(&config) {
                    tracing::warn!(error = %e, "telemetry settings not saved");
                    toast_text(
                        widgets,
                        "Telemetry settings apply for this run only: they could not be saved",
                    );
                }
            }
            Msg::SetEngine(engine) => {
                // The server is told what this client plays as the SDK
                // opens, from the engine chosen then: kept for the next
                // start, never swapped under a playback.
                let said = match self.settings.set_engine(engine) {
                    Ok(()) => format!(
                        "Playback engine: {} · applies when Spoolframe next starts",
                        engine.label()
                    ),
                    Err(e) => {
                        tracing::warn!(error = %e, ?engine, "the engine was not saved");
                        format!(
                            "Playback engine: {} could not be saved · the next start keeps the one before",
                            engine.label()
                        )
                    }
                };
                toast_text(widgets, &said);
            }
            Msg::SetUseRelays(on) => {
                // The SDK's endpoint is made with or without relays.
                self.settings.set_use_relays(on);
                toast_text(
                    widgets,
                    if on {
                        "Relays on · applies when Spoolframe next starts"
                    } else {
                        "Relays off · applies when Spoolframe next starts"
                    },
                );
            }
            Msg::SetPreferredQuality(quality) => {
                // For playbacks started from now on; the one playing keeps
                // its own, which its Quality menu changes.
                self.settings.set_preferred_quality(quality);
            }
        }
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        loaded: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        let Some(loaded) = loaded.accept() else {
            return;
        };
        // A page for an item no longer the one being opened is dropped:
        // a later click asked for another.
        if let Some(id) = loaded.opened() {
            if self.opening.as_ref() != Some(id) {
                return;
            }
            self.opening = None;
        }
        if let Loaded::Activated(generation, ..) = &loaded
            && *generation != self.profile_scope.generation()
        {
            return;
        }
        // The answer is in: the next try may go.
        match &loaded {
            Loaded::SignedIn(_) | Loaded::PortableSignedIn(_) | Loaded::MustChangePassword(..) => {
                self.sign_in_in_flight = false
            }
            Loaded::Unlocked(..) => self.unlock_in_flight = false,
            _ => {}
        }
        if loaded.password_change_required() {
            let profile = match &loaded {
                Loaded::Activated(_, profile, _) => Some((**profile).clone()),
                _ => self.profile.clone(),
            };
            if let Some(profile) = profile {
                return self.password_change_mid_session(profile, &sender, root);
            }
        }
        if loaded.sign_in_required() {
            return self.signed_out(widgets, &sender);
        }
        if loaded.profile_locked() {
            return self.locked_mid_session(widgets, &sender);
        }
        let cards = self.cards.clone();
        let cards = cards.as_ref();
        match loaded {
            Loaded::Servers(Ok(servers)) => {
                // Open on the server used last, if this device still knows it.
                let last = self.settings.server();
                if self.server.is_none()
                    && !self.opened_last_server
                    && let Some(server) = servers.iter().find(|s| Some(&s.key.0) == last.as_ref())
                {
                    self.opened_last_server = true;
                    self.load_profiles(server.clone(), &sender);
                }
                // What each server newly heard on this network says of
                // itself: one connect each, with only Hello sent.
                for server in servers.iter().filter(|s| s.on_network) {
                    if self.lan_asked.insert(server.key.clone()) {
                        let (client, key) = (self.client.clone(), server.key.clone());
                        self.command(&sender, async move {
                            let info = client.lan_server_info(&key).await;
                            Loaded::LanServerInfo(key, info)
                        });
                    }
                }
                let use_invite: start::Choose<Server> = {
                    let sender = sender.clone();
                    Rc::new(move |s| sender.input(Msg::UseInviteAt(s)))
                };
                let choose: start::Choose<Server> = {
                    let sender = sender.clone();
                    Rc::new(move |s| sender.input(Msg::ChooseServer(s)))
                };
                let add: Rc<dyn Fn()> = {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::OpenAddServer(None)))
                };
                let verify: start::Choose<Server> = {
                    let sender = sender.clone();
                    Rc::new(move |s| sender.input(Msg::CheckServer(s, true)))
                };
                let set_relays: Rc<dyn Fn(bool)> = {
                    let sender = sender.clone();
                    Rc::new(move |on| sender.input(Msg::SetUseRelays(on)))
                };
                // They play with no server: offered here while there are any.
                let downloads = self.has_downloads().then(|| -> Rc<dyn Fn()> {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::OpenOfflineDownloads))
                });
                let unreachable = self.unreachable.as_ref().map(|(server, reach)| {
                    let now = std::time::SystemTime::now();
                    start::Unreachable {
                        key: server.key.clone(),
                        name: server.name.clone(),
                        line: crate::reachability::tried_line(reach, now),
                        details: {
                            let (sender, server) = (sender.clone(), server.clone());
                            Rc::new(move || sender.input(Msg::ReachabilityDetails(server.clone())))
                        },
                        try_again: {
                            let (sender, server) = (sender.clone(), server.clone());
                            Rc::new(move || sender.input(Msg::ChooseServer(server.clone())))
                        },
                        downloads: downloads.clone(),
                    }
                });
                widgets.servers.set_child(Some(&start::servers(
                    &servers,
                    (&choose, &verify),
                    start::Nearby {
                        info: &self.lan_info,
                        use_invite: &use_invite,
                    },
                    &add,
                    (self.settings.use_relays(), &set_relays),
                    unreachable.as_ref(),
                    downloads.as_ref(),
                )));
                if self.server.is_none() && !self.offline {
                    widgets.screens.set_visible_child_name("servers");
                }
            }
            Loaded::Servers(Err(e)) => toast(widgets, &e),
            Loaded::ServerAdded(Ok(server)) => {
                if let Some(dialog) = widgets.add_server.take() {
                    dialog.dialog.close();
                }
                self.load_servers(&sender);
                if server.pinned {
                    self.load_profiles(server, &sender);
                } else {
                    // Connected and learned its fingerprint: check it.
                    check_fingerprint(&server, false, &sender, root);
                }
            }
            Loaded::InviteRead(link, read) => {
                if let Some(dialog) = &widgets.invite {
                    dialog.read(&link, read);
                }
            }
            Loaded::InviteLookedUp(link, looked) => {
                if let Some(dialog) = &widgets.invite {
                    dialog.looked_up(&link, looked);
                }
            }
            // Its row is drawn again with what it said; one that did not
            // answer keeps what the network heard.
            Loaded::LanServerInfo(key, Ok(info)) => {
                self.lan_info.insert(key, info);
                self.load_servers(&sender);
            }
            Loaded::LanServerInfo(key, Err(e)) => {
                tracing::debug!(server = %key.short(), error = %e, "no Hello from a server on this network");
            }
            // A key claiming a saved server's id: the identity alert, as
            // for any connect.
            Loaded::InviteConnected(Err(e @ BackendError::IdentityChanged { .. })) => {
                if let Some(dialog) = widgets.invite.take() {
                    dialog.dialog.close();
                }
                server_error(widgets, None, &e, &sender, root);
            }
            Loaded::InviteConnected(answer) => {
                if let Some(dialog) = &widgets.invite {
                    dialog.connected(answer);
                }
            }
            Loaded::InviteServerSaved(answer) => {
                if answer.is_ok() {
                    self.load_servers(&sender);
                }
                if let Some(dialog) = &widgets.invite {
                    dialog.saved(answer);
                }
            }
            Loaded::InviteJoined(_, Ok(profile)) => {
                let server = widgets.invite.take().and_then(|dialog| {
                    dialog.dialog.close();
                    dialog.server()
                });
                self.load_servers(&sender);
                if server.is_some() {
                    self.server = server;
                }
                self.enter(profile, widgets, &sender);
            }
            Loaded::InviteJoined(username, Err(e)) => {
                if let Some(dialog) = &widgets.invite {
                    dialog.join_refused(&e, &username);
                }
            }
            Loaded::DomainFound(domain, found) => match (found, &widgets.add_server) {
                (Ok(found), Some(dialog)) => dialog.found(&found),
                (Ok(_), None) => {}
                // A domain a saved server was added by now names another
                // key: both codes, and only an explicit Trust takes it.
                (Err(BackendError::IdentityChanged { saved, now }), _) => {
                    if let Some(dialog) = widgets.add_server.take() {
                        dialog.dialog.close();
                    }
                    let trust: Rc<dyn Fn()> = {
                        let (sender, saved, now) = (sender.clone(), saved.clone(), now.clone());
                        Rc::new(move || {
                            sender.input(Msg::TrustIdentity(
                                ServerKey(saved.clone()),
                                ServerKey(now.clone()),
                            ))
                        })
                    };
                    start::identity_changed(&domain, &saved, &now, None, trust).present(Some(root));
                }
                (Err(e), Some(dialog)) => dialog.refuse(&start::domain_refusal(&e)),
                (Err(e), None) => toast(widgets, &e),
            },
            Loaded::ServerAdded(Err(e)) => match &widgets.add_server {
                Some(dialog) if !matches!(e, BackendError::IdentityChanged { .. }) => {
                    dialog.refuse(&e.to_string())
                }
                _ => {
                    if let Some(dialog) = widgets.add_server.take() {
                        dialog.dialog.close();
                    }
                    server_error(widgets, None, &e, &sender, root);
                }
            },
            Loaded::Checked(_, verifying, Ok(server)) => {
                check_fingerprint(&server, verifying, &sender, root)
            }
            Loaded::Checked(server, _, Err(e)) => {
                server_error(widgets, Some(&server), &e, &sender, root)
            }
            Loaded::Pinned(verifying, Ok(server)) => {
                self.load_servers(&sender);
                if verifying {
                    toast_text(widgets, &format!("{} is verified", server.name));
                    if self.server.as_ref().is_some_and(|s| s.key == server.key) {
                        self.server = Some(server);
                    }
                } else {
                    self.load_profiles(server, &sender);
                }
            }
            Loaded::Pinned(_, Err(e)) => server_error(widgets, None, &e, &sender, root),
            Loaded::Hidden(item, shelf, hide, Ok(())) => {
                self.load_home(&sender);
                if hide {
                    let title = views::Facts::of(&item).caption();
                    // Markup off before the title: a builder sets the title
                    // first, and "Crime & Punishment" failed to parse.
                    let toast = adw::Toast::builder()
                        .use_markup(false)
                        .button_label("Undo")
                        .build();
                    toast.set_title(&format!("{title} removed from {}", shelf.name()));
                    let sender = sender.clone();
                    toast.connect_button_clicked(move |_| {
                        sender.input(Msg::HideFromContinue(item.clone(), shelf, false))
                    });
                    widgets.toasts.add_toast(toast);
                }
            }
            Loaded::Hidden(_, _, _, Err(e)) => toast(widgets, &e),
            Loaded::Activated(generation, profile, result) => {
                if generation != self.profile_scope.generation() {
                    return;
                }
                match result {
                    Ok(()) => self.enter_active(*profile, widgets, &sender),
                    Err(e) => toast(widgets, &e),
                }
            }
            Loaded::Unlocked(profile, Ok(())) => {
                self.unlocking = None;
                widgets.pin_pad = None;
                let profile = Profile {
                    locked: false,
                    ..*profile
                };
                self.enter(profile, widgets, &sender);
            }
            Loaded::Unlocked(_, Err(e)) => self.pin_refused(&e, widgets, &sender),
            Loaded::Enqueued(at, Ok(groups)) => self.enqueue(groups, at, widgets, &sender),
            Loaded::Enqueued(_, Err(e)) => toast(widgets, &e),
            Loaded::Trusted(Ok(server)) => {
                self.load_servers(&sender);
                self.load_profiles(server, &sender);
            }
            Loaded::Trusted(Err(e)) => toast(widgets, &e),
            Loaded::ServerRemoved(key, Ok(())) => {
                if self.server.as_ref().is_some_and(|s| s.key == key) {
                    self.invalidate_session();
                    self.server = None;
                }
                self.load_servers(&sender);
                widgets.screens.set_visible_child_name("servers");
            }
            Loaded::ServerRemoved(_, Err(e)) => toast(widgets, &e),
            Loaded::ProfileForgotten(server, Ok(())) => self.load_profiles(server, &sender),
            Loaded::ProfileForgotten(_, Err(e)) => toast(widgets, &e),
            Loaded::ProfileSignedOut(server, signed_out) => {
                if let Err(e) = signed_out {
                    toast(widgets, &e);
                }
                self.load_profiles(server, &sender);
            }
            Loaded::Resumed(_, Ok(profile)) if profile.locked => {
                self.ask_pin(profile, widgets, &sender)
            }
            Loaded::Resumed(_, Ok(profile)) => self.enter(profile, widgets, &sender),
            // Trust lapsed, was removed, or the account was disabled: the
            // server does not say which, so one message for all, and the
            // profile leaves the picker as the list is asked again.
            Loaded::Resumed(profile, Err(BackendError::SignInRequired)) => {
                self.needs_sign_in = Some(*profile);
                if let Some(server) = self.server.clone() {
                    self.load_profiles(server, &sender);
                }
            }
            Loaded::Resumed(_, Err(e)) => toast(widgets, &e),
            Loaded::LibraryChoices(choices) => {
                if let Some(cache) = &self.library_cache {
                    cache.choices_read(*choices);
                }
            }
            Loaded::SavedQueue(Some(restored)) => {
                self.restore_queue_read(*restored, widgets, &sender)
            }
            Loaded::SavedQueue(None) => {}
            Loaded::Profiles(server, Ok(profiles)) => {
                let choose: start::Choose<Profile> = {
                    let sender = sender.clone();
                    Rc::new(move |p| sender.input(Msg::ChooseProfile(p)))
                };
                let sign_in: Rc<dyn Fn()> = {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::OpenSignInChoice))
                };
                let back: Rc<dyn Fn()> = {
                    let sender = sender.clone();
                    Rc::new(move || sender.input(Msg::ShowServers))
                };
                let forget: start::Choose<Profile> = {
                    let sender = sender.clone();
                    Rc::new(move |p| sender.input(Msg::ForgetProfile(p)))
                };
                let sign_out: start::Choose<Profile> = {
                    let sender = sender.clone();
                    Rc::new(move |p| sender.input(Msg::AskSignOut(Some(p))))
                };
                let sign_in_as: start::Choose<Profile> = {
                    let sender = sender.clone();
                    Rc::new(move |p| sender.input(Msg::SignInAs(p.username)))
                };
                let path: Rc<dyn Fn() -> Option<&'static str>> = {
                    let (client, key) = (self.client.clone(), server.key.clone());
                    Rc::new(move || {
                        spoolframe_linux_core::format::path_chip(client.connection_path(&key))
                    })
                };
                let needs_sign_in = self.needs_sign_in.take();
                widgets.profiles.set_child(Some(&start::profiles(
                    &server,
                    &profiles,
                    &start::ProfileActions {
                        choose,
                        forget,
                        sign_out,
                        sign_in_as,
                    },
                    needs_sign_in.as_ref(),
                    &sign_in,
                    &back,
                    path,
                )));
                widgets.screens.set_visible_child_name("profiles");
                self.server = Some(server);
                let opens_at_start = std::mem::take(&mut self.starting)
                    .then(|| start::opens_at_start(&profiles))
                    .flatten();
                if let Some(profile) = opens_at_start {
                    // Past Who's watching; Switch profile still leads to it.
                    sender.input(Msg::ChooseProfile(profile.clone()));
                } else if profiles.is_empty() && needs_sign_in.is_none() {
                    // Nobody signed in here yet: go straight to signing in.
                    sender.input(Msg::OpenSignIn);
                }
            }
            Loaded::Profiles(
                server,
                Err(BackendError::Unreachable(_) | BackendError::TimedOut(_)),
            ) if server.pinned => {
                tracing::warn!(server = %server.name, "cannot reach the server");
                let client = self.client.clone();
                self.command(&sender, async move {
                    let reach = client.reachability(&server.key).await;
                    Loaded::Unreachable(server, reach)
                });
                widgets.screens.set_visible_child_name("servers");
            }
            Loaded::Unreachable(server, Ok(reach)) => {
                self.unreachable = Some((server, reach));
                self.load_servers(&sender);
            }
            Loaded::Unreachable(server, Err(e)) => {
                tracing::warn!(server = %server.name, error = %e, "no reachability for it");
                toast_text(widgets, &format!("{} can’t be reached.", server.name));
            }
            Loaded::ReachabilityDetails(server, Ok(reach)) => {
                let relays: Rc<dyn Fn()> = {
                    let (sender, server) = (sender.clone(), server.clone());
                    Rc::new(move || sender.input(Msg::ServerRelays(server.clone())))
                };
                let try_again: Rc<dyn Fn()> = {
                    let (sender, server) = (sender.clone(), server.clone());
                    Rc::new(move || sender.input(Msg::ChooseServer(server.clone())))
                };
                crate::reachability::dialog(
                    &reach,
                    self.settings.use_relays(),
                    crate::reachability::Actions { relays, try_again },
                )
                .present(Some(root));
            }
            Loaded::ReachabilityDetails(_, Err(e)) => toast(widgets, &e),
            Loaded::Profiles(server, Err(e)) => {
                tracing::warn!(server = %server.name, error = %e, "cannot list profiles");
                server_error(widgets, Some(&server), &e, &sender, root);
                widgets.screens.set_visible_child_name("servers");
            }
            Loaded::MustChangePassword(profile, one_time) => {
                if let Some(dialog) = widgets.sign_in.take() {
                    dialog.dialog.close();
                }
                self.must_change_password(*profile, one_time.map(|Secret(s)| s), &sender, root);
            }
            Loaded::SignedIn(Ok(profile)) => {
                if let Some(phone) = widgets.remote_sign_in.take() {
                    phone.dialog.close();
                }
                if let Some(passkey) = widgets.passkey_sign_in.take() {
                    passkey.dialog.close();
                }
                if let Some(dialog) = widgets.sign_in.take() {
                    dialog.dialog.close();
                }
                self.enter(profile, widgets, &sender);
            }
            Loaded::PortableSignedIn(Ok(profile)) => self.enter(profile, widgets, &sender),
            Loaded::PortableSignedIn(Err(e)) => {
                let server = self
                    .server
                    .as_ref()
                    .map_or_else(|| "this server".to_owned(), |s| s.name.clone());
                let (heading, body) = portable_refusal(&e, &server);
                let alert = adw::AlertDialog::new(Some(&heading), Some(&body));
                alert.add_response("ok", "OK");
                if e == BackendError::NotPaired {
                    alert.add_response("pair", "Sign in with your identity");
                    alert.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
                    let sender = sender.clone();
                    alert.connect_response(Some("pair"), move |_, _| {
                        sender.input(Msg::OpenSignInChoice)
                    });
                }
                alert.present(Some(root));
            }
            Loaded::SignedIn(Err(e)) => match &widgets.sign_in {
                Some(dialog) => dialog.refuse(&e.to_string()),
                None => toast(widgets, &e),
            },
            Loaded::Libraries(Ok(libraries)) => {
                // A library a paired server stopped sharing says so, and
                // that the places in it stay (States 2).
                let home = self.cards.servers.home();
                for gone in crate::federation::unshared(&self.libraries, &libraries) {
                    toast_text(widgets, &crate::federation::unshared_text(&gone, &home));
                }
                self.cards.servers.learn(&libraries);
                // Fetched ahead, so opening one rarely waits.
                if let Some(cache) = &self.library_cache {
                    for library in &libraries {
                        cache.prefetch(library.clone());
                    }
                }
                self.libraries = libraries;
                self.fill_sidebar(widgets);
                if let Some(search) = &widgets.search {
                    search.offer(&library_kinds(&self.libraries));
                }
                // The library open: gone, the window goes to Home; else its
                // sources and filters follow the sharing (P9-12).
                if self.root == Root::Library
                    && let Some(open) = &self.library
                {
                    match still_listed(open, &self.libraries) {
                        false => {
                            widgets.sidebar.select(&Row::Home);
                            sender.input(Msg::Select(Row::Home));
                        }
                        true => {
                            if let Some(cache) = &self.library_cache {
                                cache.refresh_shown();
                            }
                        }
                    }
                }
            }
            // Signed in, but the admin has not finished setup: its own
            // page, where the library would be.
            Loaded::Libraries(Err(BackendError::NotSetUp))
            | Loaded::Home(Err(BackendError::NotSetUp)) => {
                if let Some(server) = &self.server {
                    widgets.not_set_up.show(server);
                }
                widgets.screens.set_visible_child_name("not-set-up");
            }
            Loaded::Libraries(Err(e)) => show_error(widgets, "Home", &e, home_again(&sender)),
            Loaded::Home(Ok((home, recent, kinds))) => {
                cards.shows.learn(kinds);
                let mut rows = Vec::new();
                // A row with nothing in it is left out, not shown empty.
                if !home.continue_watching.is_empty() {
                    rows.push(views::row(
                        "Continue watching",
                        home.continue_watching.iter().map(|i| {
                            let card =
                                views::continue_card(i, cards, views::Shelf::ContinueWatching);
                            // A library no longer shared (P8-02): shown, its
                            // place kept, but not played.
                            if home.unavailable.contains(i.id()) {
                                card.set_sensitive(false);
                                card.set_tooltip_text(Some("No longer shared with you"));
                            }
                            card
                        }),
                    ));
                }
                if !home.next_up.is_empty() {
                    rows.push(views::row(
                        "Next up",
                        home.next_up
                            .iter()
                            .map(|i| views::continue_card(i, cards, views::Shelf::NextUp)),
                    ));
                }
                // Each paired server's row (P8-02, Home), its badge by the
                // heading; one turned off, or with nothing, is left out.
                for row in home
                    .servers
                    .iter()
                    .filter(|r| r.shown && !r.items.is_empty())
                {
                    let badge = crate::federation_view::badge(&row.server, false);
                    rows.push(views::row_with(
                        &format!("New on {}", row.server.name),
                        Some(badge.upcast_ref()),
                        row.items.iter().map(|i| views::poster_card(i, cards)),
                    ));
                }
                match recent {
                    // The server's row (SDK 0.17.5), as the user has it
                    // show music, shows and films; empty, it is left out.
                    Recent::Row(row) if !row.is_empty() => {
                        let actions = playlist_list_actions(&sender);
                        rows.push(views::row(
                            "Recently played",
                            row.into_iter().map(|card| match card {
                                RowCard::Item(item) => views::poster_card(&item, cards),
                                RowCard::Playlist(playlist) => {
                                    playlists::card(&playlist, &actions, cards.art.as_ref())
                                }
                            }),
                        ));
                    }
                    // From a server without it: albums, as the board has
                    // the row; a track card would only play that one track.
                    Recent::Albums(albums) if !albums.is_empty() => {
                        rows.push(views::row(
                            "Recently played music",
                            albums
                                .into_iter()
                                .map(|a| views::poster_card(&Item::Album(a), cards)),
                        ));
                    }
                    _ => {}
                }
                if !home.recently_added.is_empty() {
                    rows.push(views::row(
                        "Recently added",
                        home.recently_added
                            .iter()
                            .map(|i| views::poster_card(i, cards)),
                    ));
                }
                show(widgets, "Home", rows);
            }
            Loaded::Home(Err(e)) => show_error(widgets, "Home", &e, home_again(&sender)),
            Loaded::Person(person, Ok((items, total))) => push(
                widgets,
                &person.name,
                &views::grid(
                    &match total {
                        1 => "1 item".to_owned(),
                        n => format!("{n} items"),
                    },
                    items.iter().map(|i| views::poster_card(i, cards)),
                ),
            ),
            Loaded::Person(person, Err(e)) => push_error(widgets, &person.name, &e, None),
            Loaded::Playable(item, (context, kind), tracks, chosen, next, (refs, copies)) => {
                // An episode names itself as its show's kind says, here
                // and on the cards from now on.
                if let Item::Episode(e) = &item {
                    cards
                        .shows
                        .learn(std::iter::once((e.show_id.clone(), kind)).collect());
                }
                // An episode's page is titled with its season, as designed;
                // a Periodic show's with its show, never a season.
                let title = match &item {
                    Item::Episode(e) => {
                        match (cards.shows.of(&e.show_id), &e.show_title, &context) {
                            (crate::show_order::ShowKind::Periodic, Some(show), _)
                            | (crate::show_order::ShowKind::Periodic, None, Some(show)) => {
                                show.clone()
                            }
                            _ => views::season_name(e.season),
                        }
                    }
                    other => views::Facts::of(other).title,
                };
                // The page opens without pickers if the tracks cannot be
                // had; playback then takes the server's choice.
                let tracks = tracks
                    .inspect_err(|e| tracing::warn!(error = %e, "no track list"))
                    .ok();
                // What plays (P8-05): the item, or the copy picked for its
                // title; a pick on the page changes it at once.
                let playing = Rc::new(RefCell::new(crate::federation::playing_copy(
                    &item,
                    copies.as_deref(),
                )));
                let play: pages::Play = {
                    let (sender, playing, tracks) =
                        (sender.clone(), playing.clone(), tracks.clone());
                    Rc::new(move |from, selection, quality| {
                        let item = playing.borrow().clone();
                        sender.input(Msg::Play(Box::new(
                            PlayRequest::one(item, from, selection, tracks.clone())
                                .at_quality(quality),
                        )))
                    })
                };
                let server = self.cards.servers.of(item.id());
                let notes =
                    self.item_notes(&item, server.as_ref(), copies.as_deref(), &playing, &sender);
                // An offline server's copy is browsed, not played (States
                // 1); with another copy picked, that one plays.
                let playable = self
                    .cards
                    .servers
                    .of(playing.borrow().id())
                    .is_none_or(|s| s.online);
                // A paired item's place is said by the notes; its context
                // is where it is shared from (Item).
                let context = match (&item, &server) {
                    (Item::Movie(_), Some(server)) => Some(crate::federation::shared_by(
                        &server.name,
                        crate::federation::library_of(&item, &self.libraries),
                    )),
                    _ => context,
                };
                let id = item.id().clone();
                let actions = pages::PlayableActions {
                    play,
                    quality: self.settings.preferred_quality(),
                    set_watched: {
                        let (sender, id) = (sender.clone(), id.clone());
                        Rc::new(move |watched| sender.input(Msg::SetWatched(id.clone(), watched)))
                    },
                    remember: {
                        let (sender, id) = (sender.clone(), id.clone());
                        Rc::new(move |selection| {
                            sender.input(Msg::RememberTracks(id.clone(), selection))
                        })
                    },
                    forget: {
                        let (sender, item) = (sender.clone(), item.clone());
                        Rc::new(move || sender.input(Msg::ForgetTracks(Box::new(item.clone()))))
                    },
                    subtitles: self.subtitle_actions(&item, &sender),
                };
                // Download is offered with a server (PX-38); downloads
                // already made show on the Downloads page either way. Not
                // for a paired server's item: the boards offer none.
                let download = (self.session.is_some() && server.is_none()).then(|| {
                    let open: Rc<dyn Fn()> = {
                        let (sender, item) = (sender.clone(), item.clone());
                        Rc::new(move || {
                            sender.input(Msg::OpenDownloadPicker(Box::new(item.clone())))
                        })
                    };
                    crate::downloads::ItemDownload::new(id.clone(), open, download_acts(&sender))
                });
                if let Some(download) = &download {
                    download.show(crate::downloads::for_item(&self.downloads, &id));
                }
                let kind_shown = match &item {
                    Item::Episode(e) => cards.shows.of(&e.show_id),
                    _ => Default::default(),
                };
                let body = pages::playable(
                    &item,
                    context.as_deref(),
                    tracks.as_ref(),
                    chosen.as_ref(),
                    actions,
                    pages::Under {
                        next: next.as_deref(),
                        playlists: self.playlist_rows(&refs, &sender).as_ref(),
                        download: download.as_deref(),
                        notes: notes.as_ref().map(|n| n.upcast_ref()),
                        playable,
                        show_kind: &kind_shown,
                    },
                    cards,
                );
                self.push_item(widgets, &title, &body, reads_of_playable(&item));
                // Those of pages gone from the stack go with them.
                self.item_downloads.retain(|d| d.in_window());
                self.item_downloads.extend(download);
            }
            Loaded::Show(show, Ok(seasons), open, refs, kind) => {
                cards
                    .shows
                    .learn(std::iter::once((show.id.clone(), kind.clone())).collect());
                let actions = pages::ShowActions {
                    play: {
                        let sender = sender.clone();
                        Rc::new(move |item, from| {
                            sender.input(Msg::Play(Box::new(PlayRequest::one(
                                item, from, None, None,
                            ))))
                        })
                    },
                    set_watched: {
                        let sender = sender.clone();
                        Rc::new(move |id, watched| sender.input(Msg::SetWatched(id, watched)))
                    },
                    set_order: {
                        let (sender, id) = (sender.clone(), show.id.clone());
                        Rc::new(move |order| sender.input(Msg::SetEpisodeOrder(id.clone(), order)))
                    },
                };
                let body = pages::show(
                    &show,
                    &seasons,
                    open.as_ref(),
                    actions,
                    self.playlist_tabs(&refs, &sender),
                    cards,
                    kind,
                );
                self.push_item(
                    widgets,
                    &show.title,
                    &body,
                    std::iter::once(show.id.clone())
                        .chain(seasons.iter().map(|(season, _)| season.id.clone()))
                        .collect(),
                );
            }
            Loaded::Show(show, Err(e), ..) => {
                if self.redraw_failed(&e) {
                    return;
                }
                let title = show.title.clone();
                push_error(widgets, &title, &e, Some((Item::Show(show), &sender)))
            }
            Loaded::Artist(artist, Ok(albums), refs) => {
                let body = pages::artist(
                    &artist,
                    &albums,
                    self.playlist_rows(&refs, &sender).as_ref(),
                    cards,
                );
                self.push_item(widgets, &artist.name, &body, vec![artist.id.clone()]);
            }
            Loaded::Artist(artist, Err(e), _) => {
                if self.redraw_failed(&e) {
                    return;
                }
                let title = artist.name.clone();
                push_error(widgets, &title, &e, Some((Item::Artist(artist), &sender)))
            }
            Loaded::Album(album, Ok((artist, tracks)), refs, liked) => {
                // The page's hearts start as the server has them.
                if let (Some(hearts), Some(liked)) = (&cards.hearts, liked) {
                    hearts.learn(
                        tracks
                            .iter()
                            .map(|t| (t.id().clone(), liked.contains(t.id()))),
                    );
                }
                let play: pages::PlayTracks = {
                    let (sender, album) = (sender.clone(), album.clone());
                    Rc::new(move |items, index, shuffle| {
                        sender.input(Msg::Play(Box::new(PlayRequest {
                            items,
                            index,
                            from: None,
                            selection: None,
                            tracks: None,
                            album: Some(album.clone()),
                            shuffle,
                            quality: Default::default(),
                            playlist: None,
                        })))
                    })
                };
                let enqueue: pages::EnqueueTracks = {
                    let (sender, album) = (sender.clone(), album.clone());
                    Rc::new(move |items, at| {
                        sender.input(Msg::EnqueueTracks(items, Some(album.clone()), at))
                    })
                };
                let body = pages::album(
                    &album,
                    &artist,
                    &tracks,
                    pages::AlbumActions { play, enqueue },
                    self.now_playing.subscribe(),
                    self.playlist_rows(&refs, &sender).as_ref(),
                    cards,
                );
                self.push_item(
                    widgets,
                    &album.title,
                    &body,
                    vec![album.id.clone(), album.artist_id.clone()],
                );
            }
            Loaded::Album(album, Err(e), _, _) => {
                if self.redraw_failed(&e) {
                    return;
                }
                let title = album.title.clone();
                push_error(widgets, &title, &e, Some((Item::Album(album), &sender)))
            }
            // Home shows watch state (Continue watching, Next up): show it
            // again, if it is what is on screen.
            Loaded::WatchChanged(Ok(())) => {
                if self.on_home(widgets) {
                    self.load_home(&sender);
                }
            }
            // The change may have gone through before its answer was lost:
            // Home shows what the server has now.
            Loaded::WatchChanged(Err(BackendError::TimedOut(_) | BackendError::Unreachable(_))) => {
                toast_text(widgets, "The server didn't answer; showing what it has now");
                if self.root == Root::Home {
                    self.load_home(&sender);
                }
            }
            Loaded::WatchChanged(Err(e)) => toast(widgets, &e),
            Loaded::Saved(Ok(())) => {}
            Loaded::Saved(Err(e)) => toast(widgets, &e),
            Loaded::TracksForgotten(item, Ok(())) => {
                toast_text(widgets, "Back to your default tracks");
                // Reopen the page so its pickers show the server's choice.
                widgets.layers.stack.pop();
                self.open_item(*item, &sender);
            }
            Loaded::TracksForgotten(_, Err(e)) => toast(widgets, &e),
            Loaded::Playlists(Ok(list)) => {
                // Once per note: the server keeps it until a device says
                // it was shown.
                if let Some(text) =
                    playlist_rules::pin_note_text(&self.pin_notes.fresh(&list.pin_notes))
                    && let Some(session) = self.playlist_session()
                {
                    toast_text(widgets, &text);
                    self.command(&sender, async move {
                        Loaded::Saved(session.dismiss_pin_notes().await)
                    });
                }
                if let Some(shown) = &self.shown_playlist
                    && let Some(playlist) = list.playlists.iter().find(|p| p.id == shown.view.id)
                {
                    shown.view.set_pinned(playlist.pinned.is_some());
                }
                if widgets
                    .layers
                    .stack
                    .find_page(PLAYLIST_BROWSER_TAG)
                    .is_some()
                    && let Some(browser) = self.playlist_browser.borrow().as_ref()
                {
                    browser.update(&list.playlists);
                }
                self.playlists = Some(list);
                self.fill_sidebar(widgets);
                if self.root == Root::Playlists {
                    self.show_playlists(widgets, &sender);
                }
                if let Some(item) = self.pending_add.take() {
                    self.add_dialog(*item, &sender, root);
                }
            }
            Loaded::Playlists(Err(e)) => {
                if self.root == Root::Playlists {
                    let sender = sender.clone();
                    let retry = Rc::new(move || sender.input(Msg::Select(Row::Playlists)));
                    show_error(widgets, "Playlists", &e, retry);
                } else {
                    tracing::warn!(error = %e, "cannot list playlists");
                }
            }
            Loaded::PlaylistPage(id, true, Ok(page)) => {
                if let Some(shown) = &mut self.shown_playlist
                    && shown.view.id == id
                {
                    let mode = match shown.editing {
                        true => Mode::Edit {
                            admin: self.session.as_ref().is_some_and(|s| s.is_admin()),
                        },
                        false => Mode::View,
                    };
                    let view = PlaylistView::new(
                        &page,
                        playlist_actions(&id, &sender, self.session.as_ref()),
                        self.cards.clone(),
                        mode,
                    );
                    shown.body.set_child(Some(&view.widget));
                    shown.page.set_title(&page.playlist.name);
                    shown.view = view;
                }
            }
            Loaded::PlaylistPage(id, false, Ok(page)) => {
                let Some(opening) = self.opening_playlist.take_if(|o| o.id == id) else {
                    return;
                };
                // Gone back from while it loaded: nothing left to fill.
                if !opening_shown(&widgets.layers, &opening) {
                    return;
                }
                let view = PlaylistView::new(
                    &page,
                    playlist_actions(&id, &sender, self.session.as_ref()),
                    self.cards.clone(),
                    Mode::View,
                );
                opening.body.set_child(Some(&view.widget));
                opening.page.set_title(&page.playlist.name);
                self.shown_playlist = Some(ShownPlaylist {
                    view,
                    body: opening.body,
                    page: opening.page,
                    place: opening.place,
                    editing: false,
                });
                self.sync_playlist_view();
            }
            Loaded::PlaylistPage(id, false, Err(e)) => {
                // Said on the page it was to fill, with a way to ask again;
                // kept, so that a retry fills the same page.
                if let Some(opening) = self.opening_playlist.take_if(|o| o.id == id)
                    && opening_shown(&widgets.layers, &opening)
                {
                    let retry = {
                        let sender = sender.clone();
                        Rc::new(move || sender.input(Msg::RetryPlaylist(id.clone())))
                    };
                    opening.body.set_child(Some(&error_status(&e, Some(retry))));
                    self.opening_playlist = Some(opening);
                }
            }
            Loaded::PlaylistPage(_, true, Err(e)) => toast(widgets, &e),
            Loaded::PlaylistMore(id, Ok(page)) => {
                if let Some(shown) = &self.shown_playlist
                    && shown.view.id == id
                {
                    shown.view.append(&page);
                }
            }
            Loaded::PlaylistMore(_, Err(e)) => toast(widgets, &e),
            Loaded::PlaylistCreated(Ok(made), item) => {
                self.load_playlists(&sender);
                match item {
                    // Made from an item's "Add to playlist": it goes in.
                    Some(item) => sender.input(Msg::AddItemTo(made.id.into(), made.name, item)),
                    None => {
                        self.open_playlist(made.id.into(), PlaylistPlace::Library, widgets, &sender)
                    }
                }
            }
            Loaded::PlaylistCreated(Err(e), _) => toast(widgets, &e),
            Loaded::Added(id, name, _, Ok(entries)) => {
                let toast = adw::Toast::builder()
                    .use_markup(false)
                    .button_label("Undo")
                    .build();
                toast.set_title(&format!("Added to {name}"));
                let sender = sender.clone();
                toast.connect_button_clicked(move |_| {
                    sender.input(Msg::UndoAdd(id.clone(), entries.clone()))
                });
                widgets.toasts.add_toast(toast);
            }
            Loaded::Added(_, name, item, Err(e)) => {
                toast_text(widgets, &playlist_rules::add_refusal(&e, &item, &name))
            }
            Loaded::PlaylistEdited(id, done) => {
                match done {
                    // The retry was refused too: only the user can sort it
                    // out, with what the server has now.
                    Err(e @ BackendError::PlaylistConflict { .. }) => {
                        let alert = adw::AlertDialog::new(Some(&e.to_string()), None);
                        alert.add_responses(&[("cancel", "Cancel"), ("reload", "Reload")]);
                        alert.set_response_appearance("reload", adw::ResponseAppearance::Suggested);
                        alert.set_close_response("cancel");
                        let sender = sender.clone();
                        alert.connect_response(Some("reload"), move |_, _| {
                            sender.input(Msg::PlaylistsLagged)
                        });
                        alert.present(Some(root));
                    }
                    Err(e) => toast(widgets, &e),
                    Ok(_) => {}
                }
                if self.shown_playlist_id(widgets).as_ref() == Some(&id) {
                    self.reload_playlist(id, &sender);
                }
            }
            Loaded::PlaylistUpdated(id, done) => {
                if let Err(e) = done {
                    toast(widgets, &e);
                }
                self.load_playlists(&sender);
                if self.shown_playlist_id(widgets).as_ref() == Some(&id) {
                    self.reload_playlist(id, &sender);
                }
            }
            Loaded::DownloadRemoved(done) => {
                if let Err(e) = done {
                    toast(widgets, &e);
                }
                self.redraw_item(&sender);
            }
            Loaded::DownloadOptions(item, Ok(options), space) => {
                let start: Rc<dyn Fn(DownloadSource, DownloadTracks)> = {
                    let (sender, id) = (sender.clone(), item.id().clone());
                    Rc::new(move |source, tracks| {
                        sender.input(Msg::StartDownload(id.clone(), source, tracks))
                    })
                };
                crate::download_dialog::present(
                    root,
                    crate::download_dialog::Picker {
                        title: views::Facts::of(&item).title,
                        options,
                        space,
                        start,
                    },
                );
            }
            Loaded::DownloadOptions(_, Err(e), _) | Loaded::DownloadStarted(Err(e)) => {
                toast(widgets, &e)
            }
            // Its event says the same; shown now in case it came first.
            Loaded::DownloadStarted(Ok(download)) => {
                self.download_event(DownloadEvent::Changed(*download), &sender)
            }
            Loaded::CoverChanged(id, done) => {
                if let Err(e) = done {
                    toast_text(widgets, &playlists::cover_refusal(&e));
                }
                self.load_playlists(&sender);
                if self.shown_playlist_id(widgets).as_ref() == Some(&id) {
                    self.reload_playlist(id, &sender);
                }
            }
            Loaded::PlaylistDeleted(name, done) => {
                match done {
                    Ok(()) if !name.is_empty() => toast_text(widgets, &format!("Deleted {name}")),
                    Ok(()) => {}
                    Err(e) => toast(widgets, &e),
                }
                self.load_playlists(&sender);
            }
            Loaded::PinChanged(done) => {
                if let Err(e) = done {
                    toast(widgets, &e);
                }
                // The server's order, over the one shown before it answered.
                self.load_playlists(&sender);
            }
            // The entry the server picked plays, from where the user
            // stopped in it; the playback asks the server for each next.
            Loaded::PlaylistStarted(id, name, Ok(Some((next, settings)))) => {
                if let Some(hearts) = &cards.hearts
                    && matches!(next.item, Item::Track(_))
                {
                    hearts.learn([(next.item.id().clone(), next.liked)]);
                }
                let from = playlist_rules::resume_from(&next.item);
                let playing = playlist_rules::Playing {
                    id,
                    name,
                    entry: next.entry,
                };
                sender.input(Msg::Play(Box::new(PlayRequest {
                    playlist: Some(crate::saved_queue::PlaylistResume {
                        playing,
                        settings: Some(settings),
                    }),
                    ..PlayRequest::one(next.item, from, None, None)
                })));
            }
            Loaded::PlaylistStarted(_, name, Ok(None)) => {
                toast_text(widgets, &format!("Nothing in {name} can play now."))
            }
            Loaded::PlaylistStarted(_, _, Err(e)) => toast(widgets, &e),
            // Liked changed: its page, if shown, and the list hear of it
            // by the playlist event that follows.
            Loaded::Liked(Ok(_), _) => {}
            Loaded::Liked(Err(e), tap) => {
                let what = if tap.likes {
                    "Not liked"
                } else {
                    "Still liked"
                };
                if let Some(hearts) = &cards.hearts {
                    hearts.refused(tap);
                }
                toast_text(widgets, &format!("{what}: {e}"));
            }
            Loaded::Heart(id, Ok(liked)) => {
                if let Some(hearts) = &cards.hearts {
                    hearts.learn([(id, liked == Some(Liked::All))]);
                }
            }
            // The bar's heart stays empty; the track plays on.
            Loaded::Heart(_, Err(e)) => tracing::debug!(error = %e, "no heart for the bar"),
            Loaded::Preferences(open, result, recent) => {
                // Without the server's preferences, Settings still opens.
                let tracks = result
                    .inspect_err(|e| tracing::warn!(error = %e, "no track preferences"))
                    .ok();
                self.open_settings(tracks, recent, open, &sender, root);
            }
            // Home shows the row as it now is, if it is what is on screen.
            Loaded::RowPreferencesSaved(Ok(())) => {
                if self.on_home(widgets) {
                    self.load_home(&sender);
                }
            }
            Loaded::RowPreferencesSaved(Err(e)) => toast(widgets, &e),
        }
    }
}

impl App {
    /// Settings, built and shown, open on `open`.
    fn open_settings(
        &mut self,
        tracks: Option<TrackPreferencesInfo>,
        recent: Option<RecentlyPlayedPreferences>,
        open: crate::settings_window::Open,
        sender: &ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        let set_theme: Rc<dyn Fn(Theme)> = {
            let sender = sender.clone();
            Rc::new(move |theme| sender.input(Msg::SetTheme(theme)))
        };
        let set_tracks: preferences::SetTracks = {
            let sender = sender.clone();
            Rc::new(move |p| sender.input(Msg::SetTrackPreferences(Box::new(p))))
        };
        let set_recent: preferences::SetRecent = {
            let sender = sender.clone();
            Rc::new(move |p| sender.input(Msg::SetRecentlyPlayedPreferences(p)))
        };
        let servers = preferences::Servers {
            client: self.client.clone(),
            current: self.server.clone(),
            user: self.profile.as_ref().map(|p| p.display_name.clone()),
            verify: {
                let sender = sender.clone();
                Rc::new(move |server| sender.input(Msg::CheckServer(server, true)))
            },
            use_server: {
                let sender = sender.clone();
                Rc::new(move |server| sender.input(Msg::ChooseServer(server)))
            },
            add: {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::ShowServers))
            },
            forgotten: {
                let sender = sender.clone();
                Rc::new(move |key| sender.input(Msg::ServerForgotten(key)))
            },
            left: {
                let sender = sender.clone();
                Rc::new(move |key| sender.input(Msg::ProfileLeft(key)))
            },
            app_relays: self.settings.use_relays(),
        };
        let set_quality: preferences::SetQuality = {
            let sender = sender.clone();
            Rc::new(move |quality| sender.input(Msg::SetPreferredQuality(quality)))
        };
        let set_skip_intros: preferences::SetSkipIntros = {
            let sender = sender.clone();
            Rc::new(move |on| sender.input(Msg::SetSkipIntros(on)))
        };
        let set_show_hdr: preferences::SetSkipIntros = {
            let sender = sender.clone();
            Rc::new(move |on| sender.input(Msg::SetShowHdr(on)))
        };
        let set_use_relays: preferences::SetSkipIntros = {
            let sender = sender.clone();
            Rc::new(move |on| sender.input(Msg::SetUseRelays(on)))
        };
        let set_show_diagnostics: preferences::SetSkipIntros = {
            let sender = sender.clone();
            Rc::new(move |on| sender.input(Msg::SetShowDiagnostics(on)))
        };
        let telemetry = crate::telemetry_page::Telemetry {
            export: self.export.clone(),
            config: self.settings.telemetry(),
            keep: {
                let sender = sender.clone();
                Rc::new(move |config| sender.input(Msg::KeepTelemetry(config)))
            },
        };
        let signed = self.signed(sender).map(|profile| preferences::Signed {
            profile,
            tracks: tracks.map(|tracks| (tracks, set_tracks)),
            recent: recent.map(|recent| (recent, set_recent)),
        });
        let window = crate::settings_window::window(
            root,
            crate::settings_window::Needs {
                theme: self.settings.theme(),
                set_theme,
                servers,
                signed,
                device: preferences::Device {
                    quality: self.settings.preferred_quality(),
                    set_quality,
                    show_hdr: self.settings.show_hdr(),
                    set_show_hdr,
                    use_relays: self.settings.use_relays(),
                    set_use_relays,
                    skip_intros: self.settings.skip_intros(),
                    set_skip_intros,
                    show_diagnostics: self.settings.show_diagnostics(),
                    set_show_diagnostics,
                    // As kept now; one edited into the file since the
                    // start that this build lacks shows as the running one.
                    engine: self
                        .settings
                        .engine()
                        .unwrap_or_else(|_| crate::playback_backend::chosen()),
                    running_engine: crate::playback_backend::chosen(),
                    set_engine: {
                        let sender = sender.clone();
                        Rc::new(move |engine| sender.input(Msg::SetEngine(engine)))
                    },
                    page_size: self.settings.page_size(),
                    set_page_size: {
                        let sender = sender.clone();
                        Rc::new(move |size| sender.input(Msg::SetPageSize(size)))
                    },
                    texture_cache_mib: self.settings.texture_cache_mib(),
                    set_texture_cache_mib: {
                        let sender = sender.clone();
                        Rc::new(move |mib| sender.input(Msg::SetTextureCacheMib(mib)))
                    },
                    telemetry: Some(telemetry),
                },
            },
            open,
        );
        window.present();
        self.settings_window = Some(window.downgrade());
    }

    fn load_servers(&self, sender: &ComponentSender<Self>) {
        let client = self.client.clone();
        self.command(
            sender,
            async move { Loaded::Servers(client.servers().await) },
        );
    }

    fn load_profiles(&self, server: Server, sender: &ComponentSender<Self>) {
        let client = self.client.clone();
        self.command(sender, async move {
            let profiles = client.profiles(&server.key).await;
            Loaded::Profiles(server, profiles)
        });
    }

    /// Opens the library as `profile`: its own session on the same
    /// connection, a fresh sidebar and Home.
    /// The session in use may do nothing until its password is changed:
    /// what it was asked for is dropped, so the dialog opens once.
    fn password_change_mid_session(
        &mut self,
        profile: Profile,
        sender: &ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        self.invalidate_session();
        self.must_change_password(profile, None, sender, root);
    }

    /// "Choose a new password" over everything; then the profile opens,
    /// or Sign out signs it out.
    fn must_change_password(
        &self,
        profile: Profile,
        one_time: Option<String>,
        sender: &ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        let session = match self.client.session(&profile) {
            Ok(session) => session,
            Err(e) => {
                tracing::warn!(error = %e, "no session to change the password in");
                return;
            }
        };
        let server = self
            .server
            .as_ref()
            .filter(|s| s.key == profile.server)
            .map_or_else(|| "this server".to_owned(), |s| s.name.clone());
        let done: Rc<dyn Fn()> = {
            let (sender, profile) = (sender.clone(), profile.clone());
            Rc::new(move || sender.input(Msg::ChooseProfile(profile.clone())))
        };
        let sign_out: Rc<dyn Fn()> = {
            let (sender, profile) = (sender.clone(), profile.clone());
            Rc::new(move || sender.input(Msg::SignOutProfile(profile.clone())))
        };
        crate::password_change::open(
            root,
            crate::password_change::Needs {
                session,
                name: profile.display_name.clone(),
                server,
                one_time,
                done,
                sign_out,
            },
        );
    }

    fn enter(
        &mut self,
        profile: Profile,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        self.stop_playback(widgets);
        let pending = std::mem::take(&mut self.shutdown_calls);
        let session = match self.client.session(&profile) {
            Ok(session) => session,
            Err(e) => return toast(widgets, &e),
        };
        self.invalidate_session();
        let generation = self.profile_scope.generation();
        self.command(sender, async move {
            for call in pending {
                let _ = call.await;
            }
            Loaded::Activated(generation, Box::new(profile), session.activate().await)
        });
    }

    fn enter_active(
        &mut self,
        profile: Profile,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let session: Arc<dyn Session> = match self.client.session(&profile) {
            Ok(session) => session,
            Err(e) => return toast(widgets, &e),
        };
        self.shown_item = None;
        self.redrawing = None;
        self.cards = Rc::new(Cards {
            open: open_with(sender),
            art: Some(Art::new(
                session.clone(),
                profile.server.clone(),
                self.artwork_cache.clone(),
            )),
            set_watched: Some({
                let sender = sender.clone();
                Rc::new(move |id, watched| sender.input(Msg::SetWatched(id, watched)))
            }),
            hide: Some({
                let sender = sender.clone();
                Rc::new(move |item, shelf| {
                    sender.input(Msg::HideFromContinue(Box::new(item), shelf, true))
                })
            }),
            enqueue: Some({
                let sender = sender.clone();
                Rc::new(move |item, at| sender.input(Msg::Enqueue(Box::new(item), at)))
            }),
            open_person: Some({
                let sender = sender.clone();
                Rc::new(move |person| sender.input(Msg::OpenPerson(Box::new(person))))
            }),
            add_to_playlist: Some({
                let sender = sender.clone();
                Rc::new(move |item| sender.input(Msg::AddToPlaylist(Box::new(item))))
            }),
            // New for each session: one's hearts are not another's.
            hearts: Some({
                let (like, ask) = (sender.clone(), sender.clone());
                crate::hearts::Hearts::new(
                    Rc::new(move |items, tap| like.input(Msg::Like(items, tap))),
                    Rc::new(move |id| ask.input(Msg::AskHeart(id))),
                )
            }),
            // This server's paired ones (P8), as its libraries name them.
            servers: {
                let servers = Rc::new(crate::federation::Servers::default());
                if let Some(server) = &self.server {
                    servers.set_home(&server.name);
                }
                servers
            },
            shows: Default::default(),
        });
        // Its downloads are the ones shown now (PX-60): picked, switched
        // to, or opened at start.
        let holder = crate::downloads::Holder {
            server: profile.server.0.clone(),
            user_id: session.user_id(),
            username: profile.username.clone(),
        };
        self.show_downloads_of(holder, sender);
        // Read from the profile's store; until then, libraries open plain.
        self.library_cache = Some(library::Cache::new(session.clone(), Default::default()));
        let choices =
            crate::saved_choices::SavedChoices::for_profile(self.client.as_ref(), &profile);
        self.command(sender, async move {
            Loaded::LibraryChoices(Box::new(choices.await))
        });
        self.session = Some(session);
        self.profile = Some(profile.clone());
        self.settings.set_server(&profile.server.0);
        widgets.profile_avatar.set_text(Some(&profile.display_name));
        widgets.profile_name.set_label(&profile.display_name);
        self.watch_connection(&profile.server, sender);
        self.watch_playlists(sender);
        self.watch_catalog(sender);
        self.watch_subtitle_timing(sender);
        self.libraries.clear();
        self.playlists = None;
        self.playlist_browser.borrow_mut().take();
        self.pin_notes = PinNotesShown::default();
        self.shown_playlist = None;
        self.opening_playlist = None;
        widgets.new_playlist.set_visible(false);
        self.fill_sidebar(widgets);
        // Home is where the profile opens, whatever the last one picked.
        widgets.sidebar.select(&Row::Home);
        self.select_root(Root::Home);
        plain_header(widgets);
        // The next profile has its own searches.
        widgets.search = None;
        self.library = None;
        self.stop_playback(widgets);
        self.offline = false;
        // The queue was the last profile's; this one's comes back paused.
        self.queued.clear();
        self.saved_queue = Some(Rc::new(SavedQueue::for_profile(
            self.client.as_ref(),
            &profile,
        )));
        self.restore_queue(sender);
        widgets.layers.to_root();
        widgets.layers.uncover();
        widgets.screens.set_visible_child_name("library");
        self.load_libraries(sender);
        self.load_playlists(sender);
        self.load_home(sender);
        home_loading(widgets);
    }

    /// Hears the server's playlist changes for the session in use,
    /// replacing the watch on the last one. None on a server without
    /// playlists.
    fn watch_playlists(&mut self, sender: &ComponentSender<Self>) {
        if let Some(watch) = self.playlist_watch.take() {
            watch.abort();
        }
        if self.playlist_session().is_none() {
            return;
        }
        let mut events = self.client.playlist_events();
        let sender = sender.clone();
        self.playlist_watch = Some(glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match events.recv().await {
                    Ok(event) => sender.input(Msg::PlaylistChanged(Box::new(event))),
                    Err(RecvError::Lagged(_)) => sender.input(Msg::PlaylistsLagged),
                    Err(RecvError::Closed) => break,
                }
            }
        }));
    }

    /// Hears a server's libraries change (P8-02), for as long as the app
    /// runs: the paired servers' come with the server's own, and change
    /// as those servers come and go. Missed changes list them again too.
    fn watch_libraries(&self, sender: &ComponentSender<Self>) {
        let mut events = self.client.libraries_events();
        let sender = sender.clone();
        glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            while let Ok(_) | Err(RecvError::Lagged(_)) = events.recv().await {
                sender.input(Msg::LibrariesChanged);
            }
        });
    }

    /// Hears profiles change (removed, a PIN, a session ended, a new
    /// password needed), for as long as the app runs.
    fn watch_profiles(&self, sender: &ComponentSender<Self>) {
        let mut events = self.client.profile_events();
        let sender = sender.clone();
        glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match events.recv().await {
                    Ok(event) => sender.input(Msg::ProfileChanged(Some(Box::new(event)))),
                    Err(RecvError::Lagged(_)) => sender.input(Msg::ProfileChanged(None)),
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    /// Hears watch state change on the user's other devices, for as long
    /// as the app runs.
    fn watch_watch_state(&self, sender: &ComponentSender<Self>) {
        let mut events = self.client.watch_events();
        let sender = sender.clone();
        glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match events.recv().await {
                    Ok(event) => {
                        sender.input(Msg::WatchedElsewhere(Some(event.server.to_string())))
                    }
                    Err(RecvError::Lagged(_)) => sender.input(Msg::WatchedElsewhere(None)),
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    /// Hears this computer's downloads change (PX-38), for as long as the
    /// app runs; missed changes list them all again.
    fn watch_downloads(&self, sender: &ComponentSender<Self>) {
        let mut running = self.client.downloads_running();
        let counts = sender.clone();
        glib::spawn_future_local(async move {
            loop {
                counts.input(Msg::DownloadsRunning(*running.borrow_and_update()));
                if running.changed().await.is_err() {
                    break;
                }
            }
        });
        let mut events = self.client.download_events();
        let (sender, client) = (sender.clone(), self.client.clone());
        glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match events.recv().await {
                    Ok(DownloadEvent::Changed(download)) => {
                        sender.input(Msg::LocalDownloadChanged(Box::new(download)))
                    }
                    Ok(DownloadEvent::Removed { key }) => {
                        sender.input(Msg::LocalDownloadRemoved(key))
                    }
                    // Found damaged and being downloaded again: as a
                    // change of that download, read as it is now.
                    Ok(DownloadEvent::Damaged { key }) => {
                        let client = client.clone();
                        let read = relm4::spawn(async move { client.download(&key).await });
                        match read.await {
                            Ok(Ok(download)) => {
                                sender.input(Msg::LocalDownloadChanged(Box::new(download)))
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "a damaged download cannot be read")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "a damaged download's read failed")
                            }
                        }
                    }
                    // Music is not downloaded here; watch state synced from
                    // here shows at the pages' next read.
                    Ok(DownloadEvent::MusicChanged(_) | DownloadEvent::WatchSynced { .. }) => {}
                    Err(RecvError::Lagged(_)) => sender.input(Msg::ListDownloads),
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    /// Lists the downloads of the profile shown, from disk: no server is
    /// needed.
    fn list_downloads(&self, sender: &ComponentSender<Self>) {
        let (client, listing) = (self.client.clone(), self.listing);
        let listed = relm4::spawn(async move { client.downloads().await });
        let sender = sender.clone();
        glib::spawn_future_local(async move {
            if let Ok(listed) = listed.await {
                sender.input(Msg::DownloadsListed(listing, listed));
            }
        });
    }

    /// The downloads are `holder`'s from now on (PX-60): the SDK lists
    /// theirs, sends their events and keeps their watch, and they are what
    /// the Downloads page shows with no server at the next start.
    fn show_downloads_of(
        &mut self,
        holder: crate::downloads::Holder,
        sender: &ComponentSender<Self>,
    ) {
        self.client
            .set_download_profile(&holder.server, &holder.user_id);
        self.settings.set_download_profile(&holder);
        self.offline_pin.shown(&holder);
        // Known until its listing says it has none.
        if !self.holders.contains(&holder) {
            self.holders.push(holder.clone());
        }
        self.shown_holder = Some(holder);
        // The last profile's rows go at once, not when the listing comes:
        // until then they could still be played.
        self.downloads.clear();
        if let Some(page) = &self.downloads_page {
            page.fill(&self.downloads);
        }
        self.show_item_downloads();
        self.listing += 1;
        self.list_downloads(sender);
    }

    /// Downloads to offer with no server: the profile shown's, or another
    /// profile's seen listed.
    fn has_downloads(&self) -> bool {
        !self.downloads.is_empty() || !self.holders.is_empty()
    }

    /// The profile shown has no downloads left (and is not merely locked):
    /// it is no longer offered offline.
    fn forget_holder_if_empty(&mut self) {
        if !self.downloads.is_empty() || self.client.download_profile_locked() {
            return;
        }
        if let Some(shown) = self.settings.download_profile() {
            self.holders.retain(|h| *h != shown);
        }
    }

    /// One download changed or went: the list, the Downloads page and the
    /// item pages showing it follow, each in place.
    fn download_event(&mut self, event: DownloadEvent, sender: &ComponentSender<Self>) {
        let had = self.has_downloads();
        if let DownloadEvent::Changed(download) = &event {
            self.holders = crate::downloads::holders(
                std::mem::take(&mut self.holders),
                std::slice::from_ref(download),
            );
        }
        if !crate::downloads::is_shown(&event, self.shown_holder.as_ref()) {
            return;
        }
        crate::downloads::apply(&mut self.downloads, &event);
        if let Some(page) = &self.downloads_page {
            page.apply(&event);
        }
        self.show_item_downloads();
        self.offer_downloads(had, sender);
    }

    /// Closing follows how many downloads run, every profile's: the
    /// SDK goes on with a profile's downloads after another is shown, and
    /// quitting would stop them. Once none does, the app
    /// kept in the background for them lets go, and a hidden window
    /// closes, which quits as closing it would have.
    fn downloads_running(&mut self, running: usize) {
        if !self.closing.borrow_mut().downloads(running) {
            return;
        }
        tracing::info!("the downloads finished; the app is no longer kept running");
        self.hold = None;
        if let Some(window) = self.window.upgrade()
            && !window.is_visible()
        {
            window.close();
        }
    }

    /// Choose a server offers the downloads while there are any: listed
    /// again when the first comes or the last goes.
    fn offer_downloads(&self, had: bool, sender: &ComponentSender<Self>) {
        if had != self.has_downloads() && self.server.is_none() {
            self.load_servers(sender);
        }
    }

    /// The film or episode `request` plays, when the profile downloaded it
    /// here: it plays from the file (PX-38). A playlist's entry plays from
    /// the server, which moves the playlist on.
    fn downloaded(&self, request: &PlayRequest) -> Option<&LocalDownload> {
        match (request.items.as_slice(), &request.playlist) {
            ([item @ (Item::Movie(_) | Item::Episode(_))], None) => {
                crate::downloads::playable_here(&self.downloads, item.id())
            }
            _ => None,
        }
    }

    /// Plays `download` from its file (PX-38), from `from`, with the
    /// file's tracks `selection`: with or without a server.
    fn play_local(
        &mut self,
        download: &LocalDownload,
        from: Option<Duration>,
        selection: Option<Selection>,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let Some(item) = LocalItem::of(download, self.client.clone()) else {
            return toast_text(widgets, "This download isn’t finished yet");
        };
        self.stop_playback(widgets);
        let display = Some(crate::capabilities::display(self.settings.show_hdr()));
        match Playback::play_local(item, from, selection, display) {
            Ok(playback) => {
                self.attach_playback(&playback, widgets, sender);
                widgets
                    .layers
                    .cover(&player_page(&playback, sender, &self.cards));
                self.playback = Some(playback);
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot build the player");
                toast_text(widgets, &format!("Cannot play: {e}"));
            }
        }
    }

    /// The Downloads page over the window, with no server (PX-38): what
    /// one profile downloaded plays, and what was watched waits to be
    /// sent. The profile is the one shown last, if it has downloads here
    /// (PX-60); the others with downloads are offered on the banner.
    fn open_offline(&mut self, widgets: &mut AppWidgets, sender: &ComponentSender<Self>) {
        self.stop_playback(widgets);
        let shown =
            crate::downloads::offline_holder(&self.holders, self.settings.download_profile());
        if let Some(holder) = shown.clone() {
            self.show_downloads_of(holder, sender);
        }
        let page = crate::downloads::DownloadsPage::new(
            self.client.clone(),
            download_acts(sender),
            download_unlock(sender),
        );
        if let Some(shown) = &shown {
            page.set_name(&shown.username);
        }
        let (heading, try_now): (String, Rc<dyn Fn()>) = match &self.unreachable {
            Some((server, _)) => {
                let (sender, server) = (sender.clone(), server.clone());
                (
                    format!("{} can’t be reached", server.name),
                    Rc::new(move || sender.input(Msg::ChooseServer(server.clone()))),
                )
            }
            None => {
                let sender = sender.clone();
                (
                    "Not connected to a server".to_owned(),
                    Rc::new(move || sender.input(Msg::ShowServers)),
                )
            }
        };
        let choose: Rc<dyn Fn(crate::downloads::Holder)> = {
            let sender = sender.clone();
            Rc::new(move |holder| sender.input(Msg::ShowDownloadsOf(holder)))
        };
        page.set_offline(crate::downloads::Offline {
            heading,
            try_now,
            profiles: self.holders.clone(),
            shown,
            choose,
        });
        // What was listed for the profile before; its own listing follows.
        page.fill(&self.downloads);
        let back: Rc<dyn Fn()> = {
            let sender = sender.clone();
            Rc::new(move || sender.input(Msg::ShowServers))
        };
        widgets.layers.uncover();
        widgets
            .layers
            .cover(&crate::downloads::offline_page(&page, back));
        widgets.screens.set_visible_child_name("library");
        self.downloads_page = Some(page);
        self.offline = true;
    }

    /// Leaves the Downloads page shown with no server, and what it plays.
    fn leave_offline(&mut self, widgets: &mut AppWidgets) {
        if !std::mem::take(&mut self.offline) {
            return;
        }
        self.stop_playback(widgets);
        self.downloads_page = None;
        widgets.layers.uncover();
    }

    /// Each item page's Download action, as the downloads are now.
    fn show_item_downloads(&mut self) {
        self.item_downloads.retain(|d| d.in_window());
        for shown in &self.item_downloads {
            shown.show(crate::downloads::for_item(&self.downloads, &shown.item));
        }
    }

    /// Hears subtitle timing changes (PX-03) while there is a session: the
    /// playing item's subtitle is read again when its timing changes. A
    /// missed one is only a subtitle shown as before.
    fn watch_subtitle_timing(&mut self, sender: &ComponentSender<Self>) {
        if let Some(watch) = self.timing_watch.take() {
            watch.abort();
        }
        if self.session.is_none() {
            return;
        }
        let mut events = self.client.subtitle_timing_events();
        let sender = sender.clone();
        self.timing_watch = Some(glib::spawn_future_local(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match events.recv().await {
                    Ok(event) => sender.input(Msg::SubtitleTiming(Box::new(event))),
                    Err(RecvError::Lagged(missed)) => {
                        tracing::debug!(missed, "subtitle timing changes missed");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }));
    }

    /// The playlist page shown with the modes of the playback playing
    /// it, when one does: they are the user's latest.
    fn sync_playlist_view(&self) {
        if let (Some(shown), Some(playback)) = (&self.shown_playlist, &self.playback)
            && playback.plays_playlist(&shown.view.id)
            && let Some(settings) = playback.playlist_settings()
        {
            shown.view.set_play_settings(settings);
        }
    }

    /// The session playlists are read and changed through: none with no
    /// server, when no playlist is shown.
    fn playlist_session(&self) -> Option<Arc<dyn Session>> {
        self.session.clone()
    }

    /// The sidebar for the libraries and playlists known now.
    fn fill_sidebar(&self, widgets: &AppWidgets) {
        let listed = self.playlists.as_ref();
        let state = match (self.playlist_session(), listed) {
            (None, _) => sidebar::Playlists::Off,
            (Some(_), None) => sidebar::Playlists::Loading,
            (Some(_), Some(list)) => sidebar::Playlists::Listed(list),
        };
        let folds = widgets.sidebar.folds.borrow().clone();
        let home = self.cards.servers.home();
        widgets.sidebar.fill(
            // Downloads are this computer's: their row is always there.
            sidebar::rows(&self.libraries, &folds, state, true),
            (&self.libraries, &home),
            listed.map_or(&[], |list| list.playlists.as_slice()),
            &self.pinned_actions,
            self.cards.art.as_ref(),
        );
    }

    fn load_playlists(&self, sender: &ComponentSender<Self>) {
        let Some(session) = self.playlist_session() else {
            return;
        };
        self.command(sender, async move {
            Loaded::Playlists(session.playlists().await)
        });
    }

    /// The Playlists section from the list known now, if it is known.
    fn show_playlists(&self, widgets: &AppWidgets, sender: &ComponentSender<Self>) {
        self.show_playlist_list(widgets, sender, false);
    }

    fn show_playlist_list(
        &self,
        widgets: &AppWidgets,
        sender: &ComponentSender<Self>,
        browse: bool,
    ) {
        let Some(list) = &self.playlists else { return };
        let actions = playlist_list_actions(sender);
        if browse {
            let browser = playlists::browse(&list.playlists, &actions, self.cards.art.as_ref());
            let body = &browser.widget;
            body.set_margin_start(28);
            body.set_margin_end(28);
            body.set_margin_top(24);
            body.set_margin_bottom(28);
            let page = pages::page("All playlists", body);
            page.set_tag(Some(PLAYLIST_BROWSER_TAG));
            widgets.layers.push(&page);
            self.playlist_browser.replace(Some(browser));
            return;
        }
        let browse = {
            let sender = sender.clone();
            Rc::new(move || sender.input(Msg::BrowsePlaylists))
        };
        show(
            widgets,
            "Playlists",
            playlists::section(list, &actions, self.cards.art.as_ref(), browse),
        );
    }

    /// A movie's or an episode's federation notes (P8, Item and States):
    /// how a paired server's item plays, where the place is kept, and its
    /// title's copies to play from. A pick plays from that copy at once,
    /// and the server remembers it for the title.
    fn item_notes(
        &self,
        item: &Item,
        server: Option<&spoolframe_linux_core::backend::LibraryServer>,
        copies: Option<&Copies>,
        playing: &Rc<RefCell<Item>>,
        sender: &ComponentSender<Self>,
    ) -> Option<gtk::Box> {
        let choices = copies
            .map(|c| crate::federation::choices(item.id(), c))
            .unwrap_or_default();
        let pick: Rc<dyn Fn(Option<String>)> = {
            let (sender, item, playing) = (sender.clone(), item.clone(), playing.clone());
            let choices = choices.clone();
            Rc::new(move |from| {
                let Some(choice) = choices
                    .iter()
                    .find(|c| c.server.as_ref().map(|s| s.server_id.as_str()) == from.as_deref())
                else {
                    return;
                };
                let picked = Copies {
                    origin: None,
                    also_on: Vec::new(),
                    play_from: choice.id.clone(),
                };
                playing.replace(crate::federation::playing_copy(&item, Some(&picked)));
                sender.input(Msg::PlayFrom(item.id().clone(), from));
            })
        };
        let home = self.cards.servers.home();
        let facts = views::Facts::of(item);
        crate::federation_view::item_notes(crate::federation_view::ItemNotes {
            server,
            home: &home,
            position: facts.position(),
            title: &facts.title,
            choices,
            pick,
        })
    }

    /// An item page's Playlists: those holding it, if any and the server
    /// has playlists. Choosing one opens its page, as the boards link it;
    /// its menu plays it from the user's place.
    fn playlist_rows(
        &self,
        refs: &[PlaylistRef],
        sender: &ComponentSender<Self>,
    ) -> Option<gtk::Widget> {
        let refs = playlists::shown_refs(refs)?;
        let play: Rc<dyn Fn(String)> = {
            let sender = sender.clone();
            Rc::new(move |id| {
                sender.input(Msg::PlayPlaylist(id, PlaylistPlay::Menu { shuffle: false }))
            })
        };
        let open: Rc<dyn Fn(String)> = {
            let sender = sender.clone();
            Rc::new(move |id| sender.input(Msg::OpenPlaylist(id)))
        };
        Some(playlists::refs_section(
            refs,
            &playlists::RefActions { open, play },
            self.cards.art.as_ref(),
        ))
    }

    /// A show page's playlist tabs (PX-40): those holding any of its
    /// episodes, if any. A tab opens the
    /// playlist's page over the show's, as the boards link it, so Back
    /// returns to the show.
    fn playlist_tabs(
        &self,
        refs: &[PlaylistRef],
        sender: &ComponentSender<Self>,
    ) -> Option<pages::ShowPlaylists> {
        let refs = playlists::shown_refs(refs)?.to_vec();
        let open: Rc<dyn Fn(String)> = {
            let sender = sender.clone();
            Rc::new(move |id| sender.input(Msg::OpenPlaylistOver(id)))
        };
        Some(pages::ShowPlaylists { refs, open })
    }

    /// What the item page's subtitle picker does with subtitle sites
    /// (PX-02), with a server to search them: a film's or an episode's.
    /// A track just downloaded for this item is shown picked, once.
    fn subtitle_actions(
        &mut self,
        item: &Item,
        sender: &ComponentSender<Self>,
    ) -> Option<pages::SubtitleActions> {
        let picked = self
            .picked_subtitle
            .take()
            .filter(|(id, _)| id == item.id())
            .map(|(_, track)| track);
        self.session.as_ref()?;
        let id = item.id().clone();
        Some(pages::SubtitleActions {
            find: {
                let (sender, id) = (sender.clone(), id.clone());
                let title = views::Facts::of(item).title;
                Rc::new(move || sender.input(Msg::FindSubtitles(id.clone(), title.clone())))
            },
            remove: {
                let sender = sender.clone();
                Rc::new(move |download| sender.input(Msg::RemoveDownload(id.clone(), download)))
            },
            picked,
        })
    }

    /// The server's name, as the app shows it.
    fn server_name(&self) -> String {
        self.server
            .as_ref()
            .map_or_else(|| "the server".to_owned(), |s| s.name.clone())
    }

    /// "Add to playlist" for `item`, from the list known now.
    fn add_dialog(
        &self,
        item: Item,
        sender: &ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        let Some(list) = &self.playlists else { return };
        let rows = playlists::add_rows(&list.playlists, item.id().kind());
        let add: Rc<dyn Fn(String, String)> = {
            let (sender, item) = (sender.clone(), item.clone());
            Rc::new(move |id, name| sender.input(Msg::AddItemTo(id, name, Box::new(item.clone()))))
        };
        let new: Rc<dyn Fn()> = {
            let (sender, item) = (sender.clone(), item.clone());
            Rc::new(move || sender.input(Msg::NewPlaylist(Some(Box::new(item.clone())))))
        };
        playlists::add_dialog(root, &item, rows, add, new, self.cards.art.as_ref());
    }

    /// Loads a playlist's first page, then pushes its page in `place`.
    /// Pushes playlist `id`'s page at once, saying it loads, and fills it
    /// once its first page is in.
    fn open_playlist(
        &mut self,
        id: String,
        place: PlaylistPlace,
        widgets: &AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        if self.playlist_session().is_none() {
            return;
        }
        // Asked again while its page says it loads: that load fills it.
        if self
            .opening_playlist
            .as_ref()
            .is_some_and(|o| o.id == id && opening_shown(&widgets.layers, o))
        {
            return;
        }
        // Named from the list while it loads, if the list is in.
        let name = self
            .playlists
            .iter()
            .flat_map(|list| &list.playlists)
            .find(|playlist| playlist.id == id)
            .map_or("Playlist", |playlist| playlist.name.as_str());
        let body = adw::Bin::builder().child(&playlists::loading(name)).build();
        let page = pages::page(name, &body);
        // One playlist page at a time. The one shown before keeps no tag,
        // which is one per stack; under an item page it is left as it was.
        if let Some(old) = self.shown_playlist.take() {
            old.page.set_tag(None);
        }
        if let Some(old) = self.opening_playlist.take() {
            old.page.set_tag(None);
        }
        page.set_tag(Some(PLAYLIST_TAG));
        push_playlist(&widgets.layers, &page, place);
        self.opening_playlist = Some(OpeningPlaylist {
            id: id.clone(),
            body,
            page,
            place,
        });
        self.load_opening_playlist(id, sender);
    }

    /// Reads the first page of playlist `id`, for the page pushed for it.
    fn load_opening_playlist(&self, id: String, sender: &ComponentSender<Self>) {
        let Some(session) = self.playlist_session() else {
            return;
        };
        self.command(sender, async move {
            let page = session.playlist(&id, 0, PLAYLIST_PAGE).await;
            Loaded::PlaylistPage(id, false, page)
        });
    }

    /// The page shown for playlist `id`, read again in place.
    fn reload_playlist(&self, id: String, sender: &ComponentSender<Self>) {
        let Some(session) = self.playlist_session() else {
            return;
        };
        self.command(sender, async move {
            let page = session.playlist(&id, 0, PLAYLIST_PAGE).await;
            Loaded::PlaylistPage(id, true, page)
        });
    }

    /// The playlist whose page is on the stack, if one is: popped, it is
    /// no longer there to find.
    fn shown_playlist_id(&self, widgets: &AppWidgets) -> Option<String> {
        let shown = self.shown_playlist.as_ref()?;
        let on_stack = widgets.layers.stack.find_page(PLAYLIST_TAG)?;
        (on_stack == shown.page).then(|| shown.view.id.clone())
    }

    /// Follows the connection to `server` and shows its state, replacing
    /// the watch on the previous server.
    fn watch_connection(&mut self, server: &ServerKey, sender: &ComponentSender<Self>) {
        if let Some(watch) = self.connection_watch.take() {
            watch.abort();
        }
        if let Some(watch) = self.sign_out_watch.take() {
            watch.abort();
        }
        let mut sign_outs = self.client.signed_out(server);
        sign_outs.mark_unchanged();
        let ended = sender.clone();
        self.sign_out_watch = Some(glib::spawn_future_local(async move {
            while sign_outs.changed().await.is_ok() {
                ended.input(Msg::SessionEnded);
            }
        }));
        let mut states = self.client.connection(server);
        let sender = sender.clone();
        self.connection_watch = Some(glib::spawn_future_local(async move {
            loop {
                let state = states.borrow_and_update().clone();
                sender.input(Msg::ConnectionChanged(state));
                if states.changed().await.is_err() {
                    break;
                }
            }
        }));
    }

    /// Shows `playback` in the bar and to the desktop, and saves its queue
    /// as it changes.
    fn attach_playback(
        &self,
        playback: &Rc<Playback>,
        widgets: &AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        playback.set_server_name(&self.server_name());
        playback.set_servers(self.cards.servers.clone());
        // An item that failed because the server went away (a restart for
        // an update) starts again once the SDK has it back.
        if !playback.is_local()
            && let Some(profile) = &self.profile
        {
            playback.follow_connection(self.client.connection(&profile.server));
        }
        playback.set_skip_intros(self.settings.skip_intros());
        // Each playback's engine starts at full volume: it plays at the
        // one last chosen, and a new choice is kept for the next.
        let chosen = sender.clone();
        playback.keep_volume(self.settings.volume(), move |volume| {
            chosen.input(Msg::VolumeChosen(volume));
        });
        // A queued item that cannot play is passed over with a word, not
        // a stop (P1-23).
        // Music has no page that shows an error (the video player does):
        // a track that cannot play says so in a toast.
        let toasts = widgets.toasts.clone();
        let stop = sender.clone();
        let weak = Rc::downgrade(playback);
        let now_playing = self.now_playing.clone();
        now_playing.send_replace(playback.current().map(|i| i.id().clone()));
        playback.subscribe(move |change| {
            match change {
                Change::Modes { .. } => {
                    if weak
                        .upgrade()
                        .is_some_and(|p| p.playlist_settings().is_some())
                    {
                        stop.input(Msg::SyncPlaylistSettings);
                    }
                }
                Change::Item(item) => {
                    now_playing.send_replace(Some(item.id().clone()));
                }
                Change::Skipped(message) | Change::TrackFailed(message) => {
                    toasts.add_toast(crate::markup::toast(message))
                }
                // Nothing plays it again: the player and the bar close.
                Change::SignedOut => stop.input(Msg::SessionEnded),
                Change::Stopped => {
                    toasts.add_toast(crate::markup::toast(
                        "Playback was stopped by the server's admin",
                    ));
                    stop.input(Msg::StopPlayback);
                }
                Change::Failed(error) if weak.upgrade().is_some_and(|p| !p.is_video()) => {
                    toasts.add_toast(crate::markup::toast(&format!("Cannot play: {error}")));
                }
                // The server cleared the place: its page, if shown, says
                // Play again.
                Change::PlaylistFinished(playing) => {
                    toasts.add_toast(crate::markup::toast(&playing.finished_text()));
                    stop.input(Msg::PlaylistFinished(playing.id.clone()));
                }
                _ => {}
            }
            true
        });
        // A download plays alone, from this computer: not a queue to keep.
        if let Some(saved) = self.saved_queue.clone()
            && !playback.is_local()
        {
            save_queue_on_changes(playback, saved);
        }
        widgets.mini_bar.attach(playback, &self.cards);
        widgets.mpris.attach(playback, self.cards.art.clone());
    }

    /// Reads the profile's queue from the last run, for [`Self::restore_queue_read`].
    fn restore_queue(&self, sender: &ComponentSender<Self>) {
        let Some(saved) = &self.saved_queue else {
            return;
        };
        let load = saved.load();
        self.command(sender, async move {
            Loaded::SavedQueue(load.await.map(Box::new))
        });
    }

    /// Brings back the profile's queue from the last run, paused in the
    /// bar, unless something plays already.
    fn restore_queue_read(
        &mut self,
        (queue, at, playlist): crate::saved_queue::Restored,
        widgets: &AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if queue.current().is_none() || self.playback.is_some() {
            return;
        }
        let display = Some(crate::capabilities::display(self.settings.show_hdr()));
        let quality = self.settings.preferred_quality();
        match Playback::restore(session, queue, at, playlist, display, quality) {
            Ok(playback) => {
                self.attach_playback(&playback, widgets, sender);
                self.playback = Some(playback);
            }
            Err(e) => tracing::warn!(error = %e, "cannot restore the queue"),
        }
    }

    /// Puts `groups` (tracks with their album) in the play queue. With
    /// nothing playing they start playing: there is no queue to see
    /// without a player.
    fn enqueue(
        &mut self,
        groups: Vec<AlbumTracks>,
        at: Enqueue,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        if groups.iter().all(|(items, _)| items.is_empty()) {
            return;
        }
        let Some(playback) = &self.playback else {
            let album = match groups.as_slice() {
                [(_, album)] => album.clone(),
                _ => None,
            };
            let items = groups.into_iter().flat_map(|(items, _)| items).collect();
            sender.input(Msg::Play(Box::new(PlayRequest {
                items,
                index: 0,
                from: None,
                selection: None,
                tracks: None,
                album,
                shuffle: false,
                quality: Default::default(),
                playlist: None,
            })));
            return;
        };
        match at {
            // Each group to the front, last first, so they play in order.
            Enqueue::Next => {
                for (items, album) in groups.into_iter().rev() {
                    playback.play_next(items, album);
                }
                toast_text(widgets, "Playing next");
            }
            Enqueue::Last => {
                for (items, album) in groups {
                    playback.add_to_queue(items, album);
                }
                toast_text(widgets, "Added to queue");
            }
        }
    }

    /// Stops what plays, closing the full player and the bar.
    fn stop_playback(&mut self, widgets: &mut AppWidgets) {
        if let Some(playback) = self.playback.take() {
            // A paired server's item (P8-03, States 5): its place is this
            // server's, and resumes anywhere.
            if let (Some((_, _, home)), Some(item)) = (playback.remote_path(), playback.current())
                && playback.position() > Duration::ZERO
            {
                let title = views::Facts::of(&item).title;
                toast_text(widgets, &crate::federation::kept_toast(&title, &home));
            }
            // A download plays alone: the queue from before waits for the
            // next playback.
            if !playback.is_local() {
                self.queued = playback.carry();
            }
            self.shutdown_calls.retain(|call| !call.is_finished());
            let calls = playback.stop_waitable();
            match self.session.clone().filter(|_| playback.is_local()) {
                Some(session) => self.shutdown_calls.push(sync_watch_after(calls, session)),
                None => self.shutdown_calls.extend(calls),
            }
        }
        widgets.mini_bar.detach();
        widgets.mpris.detach();
        self.now_playing.send_replace(None);
        widgets.layers.close_player();
    }

    /// Whether Home is what the window shows, nothing over it.
    fn on_home(&self, widgets: &AppWidgets) -> bool {
        self.root == Root::Home && widgets.layers.on_top(&widgets.layers.root_page)
    }

    /// Hears the SDK's catalog changes for the session in use, replacing
    /// the watch on the last one.
    fn watch_catalog(&mut self, sender: &ComponentSender<Self>) {
        if let Some(watch) = self.catalog_watch.take() {
            watch.abort();
        }
        let Some(session) = &self.session else { return };
        let mut changes = session.catalog_changes();
        let sender = sender.clone();
        self.catalog_watch = Some(glib::spawn_future_local(async move {
            while let Some(key) = changes.recv().await {
                sender.input(Msg::CatalogChanged(Box::new(key)));
            }
        }));
    }

    /// A kept read came back different: the page showing it reads it
    /// again ([`refresh_for`]), and gets the value the SDK just kept, so
    /// no other re-read follows.
    fn catalog_changed(
        &mut self,
        key: &CatalogKey,
        widgets: &AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        match refresh_for(key, &self.shown(widgets)) {
            None => {}
            Some(Refresh::Home) => self.load_home(sender),
            Some(Refresh::Libraries) => self.load_libraries(sender),
            Some(Refresh::LibraryValues) => {
                if let Some(cache) = &self.library_cache {
                    cache.refresh_shown();
                }
            }
            Some(Refresh::LibraryPage(library, offset)) => {
                if let Some(cache) = &self.library_cache {
                    cache.changed(&library, offset);
                }
            }
            Some(Refresh::Item) => self.redraw_item(sender),
            Some(Refresh::Playlists) => self.load_playlists(sender),
            Some(Refresh::Playlist(id)) => self.reload_playlist(id, sender),
        }
    }

    /// What shows now, for [`refresh_for`].
    fn shown(&self, widgets: &AppWidgets) -> Shown {
        let item_on_top = self.shown_item.as_ref().filter(|shown| {
            self.opening.is_none()
                && shown
                    .page
                    .upgrade()
                    .is_some_and(|page| widgets.layers.on_top(&page))
        });
        Shown {
            library: self
                .library
                .as_ref()
                .filter(|_| self.root == Root::Library)
                .map(|library| library.id.clone()),
            home: self.on_home(widgets),
            playlist: self.shown_playlist_id(widgets),
            item: item_on_top.map(|shown| shown.reads.clone()),
        }
    }

    /// Opens the item page on top again; its new page replaces it.
    fn redraw_item(&mut self, sender: &ComponentSender<Self>) {
        let Some(shown) = &self.shown_item else {
            return;
        };
        let Some(page) = shown.page.upgrade() else {
            return;
        };
        let item = shown.item.clone();
        let id = item.id().clone();
        self.open_item(item, sender);
        self.redrawing = Some((id, page.downgrade()));
    }

    /// An item page loaded: pushed, or in place of the page it draws
    /// again (without the slide, so it reads as the same page changing).
    /// A redraw of a page no longer on top is dropped.
    fn push_item(
        &mut self,
        widgets: &AppWidgets,
        title: &str,
        body: &impl IsA<gtk::Widget>,
        reads: Vec<MediaId>,
    ) {
        let Some(item) = self.opening_item.take() else {
            return push(widgets, title, body);
        };
        let stack = &widgets.layers.stack;
        let redraw = self.redrawing.take().filter(|(id, _)| id == item.id());
        if let Some((_, old)) = &redraw {
            let Some(old) = old.upgrade() else { return };
            if stack.visible_page().as_ref() != Some(&old) {
                return;
            }
            stack.set_animate_transitions(false);
            stack.pop();
            push(widgets, title, body);
            stack.set_animate_transitions(true);
        } else {
            push(widgets, title, body);
        }
        self.shown_item = stack.visible_page().map(|page| ShownItem {
            item,
            reads,
            page: page.downgrade(),
        });
    }

    /// A redraw that did not load leaves the page as it was; `true` when
    /// `error` was one.
    fn redraw_failed(&mut self, error: &BackendError) -> bool {
        let Some((id, _)) = self.redrawing.take() else {
            return false;
        };
        if self
            .opening_item
            .take()
            .is_some_and(|item| item.id() == &id)
        {
            tracing::debug!(error = %error, "item page not drawn again");
            return true;
        }
        false
    }

    /// Home again, if it shows: Continue watching moved with what played.
    fn refresh_home(&mut self, sender: &ComponentSender<Self>) {
        self.load_home(sender);
    }

    /// The search page for the profile in use.
    fn search_page(&self, sender: &ComponentSender<Self>) -> Option<Rc<SearchPage>> {
        let (session, profile, server) = (
            self.session.clone()?,
            self.profile.as_ref()?,
            self.server.as_ref()?,
        );
        let play: Rc<dyn Fn(Item)> = {
            let sender = sender.clone();
            Rc::new(move |item| {
                // Where it stopped, as Resume on its page plays from.
                let from = views::Facts::of(&item).position();
                sender.input(Msg::Play(Box::new(PlayRequest::one(
                    item, from, None, None,
                ))));
            })
        };
        let open_person: Rc<dyn Fn(Person)> = {
            let sender = sender.clone();
            Rc::new(move |person| sender.input(Msg::OpenPerson(Box::new(person))))
        };
        let shuffle: Rc<dyn Fn(Vec<Item>)> = {
            let sender = sender.clone();
            Rc::new(move |items: Vec<Item>| {
                // From a random one, the rest shuffled by the queue, as an
                // album's Shuffle does.
                let index = glib::random_int_range(0, items.len().max(1) as i32) as usize;
                sender.input(Msg::Play(Box::new(PlayRequest {
                    items,
                    index,
                    from: None,
                    selection: None,
                    tracks: None,
                    album: None,
                    shuffle: true,
                    quality: Default::default(),
                    playlist: None,
                })));
            })
        };
        Some(SearchPage::new(search::Needs {
            session,
            cards: self.cards.clone(),
            play,
            open_person,
            signed_out: {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::SessionEnded))
            },
            shuffle,
            server: server.name.clone(),
            profile: profile.display_name.clone(),
            recent: search::RecentSearches::for_profile(profile),
        }))
    }

    /// The profile in use, for Preferences → Profile.
    fn signed(&self, sender: &ComponentSender<Self>) -> Option<crate::profile_page::Signed> {
        let (session, server, profile) = (
            self.session.clone()?,
            self.server.as_ref()?,
            self.profile.as_ref()?,
        );
        Some(crate::profile_page::Signed {
            session,
            server: server.clone(),
            server_key: server.key.0.clone(),
            server_name: server.name.clone(),
            display_name: profile.display_name.clone(),
            username: profile.username.clone(),
            left: {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::StoppedRemembering))
            },
            switch_profile: {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::SwitchProfile))
            },
            sign_out: {
                let sender = sender.clone();
                Rc::new(move || sender.input(Msg::AskSignOut(None)))
            },
        })
    }

    /// Asks for `profile`'s PIN on the profiles screen, before anything of
    /// it shows (P2-08).
    fn ask_pin(
        &mut self,
        profile: Profile,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        self.invalidate_session();
        self.unlock_in_flight = false;
        let server_name = self.server.as_ref().map_or("", |s| s.name.as_str());
        let unlock: Rc<dyn Fn(String)> = {
            let sender = sender.clone();
            Rc::new(move |pin| sender.input(Msg::Unlock(Secret(pin))))
        };
        let back: Rc<dyn Fn()> = {
            let sender = sender.clone();
            Rc::new(move || sender.input(Msg::BackToProfiles))
        };
        let forgot: Rc<dyn Fn()> = {
            let sender = sender.clone();
            Rc::new(move || sender.input(Msg::ForgotPin))
        };
        let pad = pin::pad(&profile, server_name, unlock, forgot, back);
        widgets.profiles.set_child(Some(&pad.widget));
        widgets.screens.set_visible_child_name("profiles");
        widgets.pin_pad = Some(pad);
        // Its downloads were unlocked with no server (PX-60): that PIN
        // unlocks the session too, once, and a refusal shows on the pad.
        let given = self
            .offline_pin
            .take_for(&profile.server.0, &profile.username);
        self.unlocking = Some(profile);
        if let Some(pin) = given {
            sender.input(Msg::Unlock(Secret(pin)));
        }
    }

    /// What the server said no to a PIN with, on the pad.
    fn pin_refused(
        &mut self,
        error: &BackendError,
        widgets: &mut AppWidgets,
        sender: &ComponentSender<Self>,
    ) {
        let Some(pad) = widgets.pin_pad.clone() else {
            return;
        };
        match error {
            BackendError::WrongCredentials => pad.wrong(),
            BackendError::RateLimited(wait) => pad.reject(&format!(
                "Too many tries. Try again in {} s.",
                wait.as_secs().max(1)
            )),
            // The tenth wrong PIN in a row ended the session here: the
            // password, from "Who's watching".
            BackendError::SignInRequired => {
                toast_text(
                    widgets,
                    "Too many wrong PINs. Sign in again with your password.",
                );
                sender.input(Msg::BackToProfiles);
            }
            other => pad.reject(&other.to_string()),
        }
    }

    /// The profile in use turned out locked: what plays stops, and the
    /// PIN is asked for before the library comes back.
    fn locked_mid_session(&mut self, widgets: &mut AppWidgets, sender: &ComponentSender<Self>) {
        self.stop_playback(widgets);
        match self.profile.clone() {
            Some(profile) => self.ask_pin(
                Profile {
                    locked: true,
                    ..profile
                },
                widgets,
                sender,
            ),
            None => self.signed_out(widgets, sender),
        }
    }

    /// The session is gone: back to "Who's watching", where the profile
    /// can be signed in again.
    fn signed_out(&mut self, widgets: &mut AppWidgets, sender: &ComponentSender<Self>) {
        self.invalidate_session();
        // A player still open would keep playing behind "Who's watching".
        self.stop_playback(widgets);
        self.queued.clear();
        // Signed out elsewhere, a password changed, a session revoked:
        // it is no fault here, so it reads as news, not an error.
        toast_text(
            widgets,
            "You were signed out on this device. Sign in again.",
        );
        if let Some(server) = self.server.clone() {
            self.load_profiles(server, sender);
        } else {
            sender.input(Msg::ShowServers);
        }
    }

    fn invalidate_session(&mut self) {
        self.profile_scope.invalidate();
        self.session = None;
        self.opening = None;
        self.unlock_in_flight = false;
        self.sign_in_in_flight = false;
        if let Some(load) = self.root_load.take() {
            load.abort();
        }
        if let Some(watch) = self.playlist_watch.take() {
            watch.abort();
        }
        if let Some(watch) = self.catalog_watch.take() {
            watch.abort();
        }
        if let Some(watch) = self.timing_watch.take() {
            watch.abort();
        }
    }

    fn command(
        &self,
        sender: &ComponentSender<Self>,
        load: impl std::future::Future<Output = Loaded> + Send + 'static,
    ) {
        let token = self.profile_scope.token();
        sender.oneshot_command(async move {
            Completion {
                token,
                loaded: load.await,
            }
        });
    }

    fn load_libraries(&self, sender: &ComponentSender<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        self.command(sender, async move {
            Loaded::Libraries(session.libraries().await)
        });
    }

    /// Home, if it is the sidebar's choice: asked for by Undo from
    /// another page, it would replace that page.
    fn load_home(&mut self, sender: &ComponentSender<Self>) {
        if self.root != Root::Home {
            return;
        }
        let Some(session) = self.session.clone() else {
            return;
        };
        self.load_root(sender, async move {
            let (home, recent) = tokio::join!(session.home(), recently_played(session.as_ref()));
            let home = match home {
                Ok(home) => {
                    let episodes: Vec<&Item> =
                        home.continue_watching.iter().chain(&home.next_up).collect();
                    let kinds = crate::show_order::kinds_of(session.as_ref(), &episodes).await;
                    Ok((home, recent, kinds))
                }
                Err(e) => Err(e),
            };
            Loaded::Home(home)
        });
    }

    /// A new sidebar choice: the last one's load, if still going, is
    /// aborted.
    fn select_root(&mut self, root: Root) {
        self.root = root;
        if let Some(load) = self.root_load.take() {
            // Its span ends unfinished: the trace shows the work left.
            tracing::trace!(target: "spoolframe_perf", "root.load_aborted");
            load.abort();
        }
        // Made again each time it is chosen.
        self.downloads_page = None;
    }

    /// Loads the root page's content on the runtime and hands the answer
    /// to `update_cmd`, unless the next sidebar choice aborts it first.
    fn load_root(
        &mut self,
        sender: &ComponentSender<Self>,
        load: impl std::future::Future<Output = Loaded> + Send + 'static,
    ) {
        if let Some(old) = self.root_load.take() {
            old.abort();
        }
        let token = self.profile_scope.token();
        let (task, sender) = (relm4::spawn(load), sender.clone());
        self.root_load = Some(glib::spawn_future_local(async move {
            if let Ok(loaded) = task.await {
                sender.command_sender().emit(Completion { token, loaded });
            }
        }));
    }

    /// Loads what the item's page needs, then pushes the page.
    fn open_item(&mut self, item: Item, sender: &ComponentSender<Self>) {
        let Some(backend) = self.session.clone() else {
            return;
        };
        // A track plays; anything else opens a page once its load is in.
        if !matches!(item, Item::Track(_)) {
            if self.opening.as_ref() == Some(item.id()) {
                return;
            }
            self.opening = Some(item.id().clone());
            self.opening_item = Some(item.clone());
            // Opened anew: a redraw asked for before is dropped.
            self.redrawing = None;
        }
        match item {
            Item::Movie(ref m) => {
                let id = m.id.clone();
                self.command(sender, async move {
                    // The card's copy may be from before the last
                    // playback: Resume would start from where it was then.
                    let ((item, refs), tracks, chosen) = tokio::join!(
                        fresh(backend.as_ref(), item),
                        backend.tracks(&id),
                        server_choice(backend.as_ref(), &id),
                    );
                    Loaded::Playable(item, (None, Default::default()), tracks, chosen, None, refs)
                });
            }
            Item::Episode(ref e) => {
                let (id, show, episode) = (e.id.clone(), e.show_id.clone(), e.clone());
                self.command(sender, async move {
                    let ((item, refs), show_detail, tracks, chosen, next) = tokio::join!(
                        fresh(backend.as_ref(), item),
                        backend.item_detail(&show),
                        backend.tracks(&id),
                        server_choice(backend.as_ref(), &id),
                        backend.next_episode(&episode),
                    );
                    // "Next episode" is a convenience: none if it cannot be had.
                    let next = next.ok().flatten().map(Box::new);
                    // The show's title is context, not essential: the page
                    // opens without it if the show cannot be loaded.
                    // Its type names the episode: by date, or by number.
                    let (context, show_type) = match show_detail {
                        Ok(ItemDetail {
                            item: Item::Show(s),
                            show_type,
                            ..
                        }) => (Some(s.title), show_type),
                        _ => (None, None),
                    };
                    let kind =
                        crate::show_order::kind_for(backend.as_ref(), &show, show_type).await;
                    Loaded::Playable(item, (context, kind), tracks, chosen, next, refs)
                });
            }
            Item::Show(show) => self.command(sender, async move {
                let (show, seasons, refs, kind) = show_with_seasons(backend.as_ref(), show).await;
                Loaded::Show(show, seasons, None, refs, kind)
            }),
            // A season opens its show's page, on that season's tab.
            Item::Season(season) => self.command(sender, async move {
                let show = Show {
                    id: season.show_id.clone(),
                    title: season.show_title.clone().unwrap_or_default(),
                    year: None,
                    summary: None,
                    artwork: Vec::new(),
                    content_rating: None,
                    genres: Vec::new(),
                    season_count: None,
                    cast: Vec::new(),
                    last_aired: None,
                    merge: Default::default(),
                };
                let (show, seasons, refs, kind) = show_with_seasons(backend.as_ref(), show).await;
                Loaded::Show(show, seasons, Some(season.id), refs, kind)
            }),
            // The artist and the album as the server has them: one opened
            // from a track's menu carries only its ID.
            Item::Artist(artist) => self.command(sender, async move {
                match backend.item_detail(&artist.id).await {
                    Ok(ItemDetail {
                        item: Item::Artist(full),
                        children,
                        playlists,
                        ..
                    }) => Loaded::Artist(full, Ok(children), playlists),
                    Ok(detail) => Loaded::Artist(artist, Ok(detail.children), detail.playlists),
                    Err(e) => Loaded::Artist(artist, Err(e), Vec::new()),
                }
            }),
            Item::Album(album) => self.command(sender, async move {
                let (album, tracks, refs, liked) = match backend.item_detail(&album.id).await {
                    Ok(ItemDetail {
                        item: Item::Album(full),
                        children,
                        playlists,
                        liked,
                        liked_children,
                        ..
                    }) => (full, Ok(children), playlists, liked.map(|_| liked_children)),
                    Ok(detail) => (
                        album,
                        Ok(detail.children),
                        detail.playlists,
                        detail.liked.map(|_| detail.liked_children),
                    ),
                    Err(e) => (album, Err(e), Vec::new(), None),
                };
                let loaded = async {
                    let tracks = tracks?;
                    let artist = match &album.artist_name {
                        Some(name) => name.clone(),
                        None => match backend.item(&album.artist_id).await?.0 {
                            Item::Artist(a) => a.name,
                            other => other.id().to_string(),
                        },
                    };
                    Ok((artist, tracks))
                }
                .await;
                Loaded::Album(album, loaded, refs, liked)
            }),
            // A track found by search plays on its own.
            Item::Track(_) => sender.input(Msg::Play(Box::new(PlayRequest::one(
                item, None, None, None,
            )))),
        }
    }
}

/// How often the position is saved with the queue while playing; the queue
/// itself is saved on every change.
const SAVE_POSITION_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Saves the queue and position whenever what plays changes, on pause,
/// and every few seconds while playing. Music only, for now (P1-23): a
/// film started from the library leaves the music saved last alone.
///
/// The changes a step makes come together (the item, then the queue;
/// the modes, then the queue), so they are saved once, when the main
/// loop is next idle; a pause is saved at once.
fn save_queue_on_changes(playback: &Rc<Playback>, saved: Rc<SavedQueue>) {
    let weak = Rc::downgrade(playback);
    let last = Rc::new(std::cell::Cell::new(std::time::Instant::now()));
    let pending = Rc::new(std::cell::Cell::new(false));
    let since = last.clone();
    let save = Rc::new(move |playback: &Playback| {
        if !playback.is_video() {
            saved.save(
                &playback.snapshot(),
                playback.position(),
                playback.playlist_resume(),
            );
        }
        last.set(std::time::Instant::now());
    });
    playback.subscribe(move |change| {
        let Some(playback) = weak.upgrade() else {
            return false;
        };
        match change {
            Change::Playing(false) => save(&playback),
            Change::Position { .. } if since.get().elapsed() >= SAVE_POSITION_EVERY => {
                save(&playback)
            }
            Change::Item(_) | Change::Queue | Change::Modes { .. } if !pending.replace(true) => {
                let (weak, pending, save) = (weak.clone(), pending.clone(), save.clone());
                gtk::glib::idle_add_local_once(move || {
                    pending.set(false);
                    if let Some(playback) = weak.upgrade() {
                        save(&playback);
                    }
                });
            }
            _ => {}
        }
        true
    });
}

/// Tracks, with the album they are from (for the cover and name).
type AlbumTracks = (Vec<Item>, Option<Album>);

/// The tracks an item stands for in the play queue, grouped by album, in
/// album order: a track (with its album, for the cover), an album, or each
/// of an artist's albums.
/// The kinds of library listed, this server's and the paired ones'.
fn library_kinds(libraries: &[Library]) -> Vec<spoolframe_types::LibraryKind> {
    let mut kinds: Vec<_> = libraries.iter().map(|l| l.kind).collect();
    kinds.dedup();
    kinds
}

/// Whether library `open` is still among `libraries` after they changed:
/// a source no longer shared can take a whole meta library with it
/// (P9-12), and the window then goes to Home.
fn still_listed(open: &Library, libraries: &[Library]) -> bool {
    libraries.iter().any(|l| l.id == open.id)
}

/// A show as the server has it (an item opened from an episode carries
/// only its ID and title), and its seasons with their episodes.
/// A show, its seasons with their episodes, and the playlists holding any
/// of them.
async fn show_with_seasons(
    backend: &dyn Session,
    show: Show,
) -> (
    Show,
    Result<Vec<SeasonEpisodes>, BackendError>,
    Vec<PlaylistRef>,
    crate::show_order::ShowKind,
) {
    use crate::show_order::ShowKind;
    let (full, children, refs, show_type) = match backend.item_detail(&show.id).await {
        Ok(ItemDetail {
            item: Item::Show(full),
            children,
            playlists,
            show_type,
            ..
        }) => (full, children, playlists, show_type),
        Ok(detail) => (show, detail.children, detail.playlists, detail.show_type),
        Err(e) => return (show, Err(e), Vec::new(), ShowKind::Regular),
    };
    let mut seasons = Vec::new();
    for child in children {
        if let Item::Season(season) = child {
            // The seasons' own reads need only their episodes.
            match backend.item(&season.id).await {
                Ok((_, episodes)) => seasons.push((season, episodes)),
                Err(e) => return (full, Err(e), refs, ShowKind::Regular),
            }
        }
    }
    // An anime's absolute numbers and the order the user reads it in:
    // without them it is listed by season, as a regular show.
    let episodes = match show_type {
        Some(spoolframe_linux_core::backend::ShowType::Anime) => {
            match backend.show_episodes(&full.id).await {
                Ok(episodes) => Some(episodes),
                Err(e) => {
                    tracing::warn!(error = %e, "an anime's episode order not read");
                    None
                }
            }
        }
        _ => None,
    };
    (full, Ok(seasons), refs, ShowKind::of(show_type, episodes))
}

/// An item's page's own read: the item, what is under it, and where the
/// server has playlists (PX-40), those the user sees that hold it. An
/// older server is asked as before and holds it in none.
/// What shows now, for [`refresh_for`].
struct Shown {
    /// Home, with nothing over it.
    home: bool,
    /// The library open, when its page shows.
    library: Option<LibraryId>,
    /// The playlist whose page is on its stack.
    playlist: Option<String>,
    /// What the item page on top read, unless another page is loading.
    item: Option<Vec<MediaId>>,
}

/// What reads again when a kept catalog read changes.
#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    Home,
    Libraries,
    LibraryPage(LibraryId, u32),
    /// The library open's sorts and filters, and its page made again
    /// with them.
    LibraryValues,
    /// The item page on top, drawn again.
    Item,
    Playlists,
    Playlist(String),
}

/// What reads again for a change to `key`, given what `shown`: only what
/// shows it. The libraries and a library's fetched pages are kept by the
/// sidebar and the grids, shown or not, whatever their order.
fn refresh_for(key: &CatalogKey, shown: &Shown) -> Option<Refresh> {
    match key {
        CatalogKey::Home => shown.home.then_some(Refresh::Home),
        CatalogKey::Libraries => Some(Refresh::Libraries),
        // Whatever its order: the SDK words it its own way, and the pages
        // held for the library ([`Cache::changed`]) are all read again.
        CatalogKey::Items {
            library, offset, ..
        } => Some(Refresh::LibraryPage(library.clone(), *offset)),
        CatalogKey::Item(id) => shown
            .item
            .as_ref()
            .is_some_and(|reads| reads.contains(id))
            .then_some(Refresh::Item),
        CatalogKey::Playlists => Some(Refresh::Playlists),
        CatalogKey::Playlist { id, .. } => (shown.playlist.as_deref() == Some(id.as_str()))
            .then(|| Refresh::Playlist(id.to_string())),
        // Any scope's: the page reads its own scope's again, and is made
        // again only if they differ from what it shows.
        CatalogKey::FilterValues { library, .. } => {
            (shown.library.as_ref() == Some(library)).then_some(Refresh::LibraryValues)
        }
    }
}

/// What reads again when watch state changed on another device: Home and
/// the item page on top, whatever items it named. A season's or show's
/// id stands for its episodes, which no page's reads list, and these
/// changes are rare.
fn refresh_for_watch(shown: &Shown) -> Vec<Refresh> {
    let home = shown.home.then_some(Refresh::Home);
    let item = shown.item.is_some().then_some(Refresh::Item);
    home.into_iter().chain(item).collect()
}

/// The Filters pane at the right of `content`, as the boards have it:
/// beside the grid, which stays in view; over it in a narrow window.
fn filters_pane(content: &impl IsA<gtk::Widget>) -> adw::OverlaySplitView {
    adw::OverlaySplitView::builder()
        .content(content)
        .sidebar_position(gtk::PackType::End)
        .show_sidebar(false)
        // Pinned: only Filters shows it. Unpinned, libadwaita shows it
        // whenever the window widens past the breakpoint, empty on Home.
        .pin_sidebar(true)
        .min_sidebar_width(320.0)
        .max_sidebar_width(320.0)
        .build()
}

/// What an episode's or movie's page reads: the item, and an episode's
/// show for its title.
fn reads_of_playable(item: &Item) -> Vec<MediaId> {
    match item {
        Item::Episode(episode) => vec![episode.id.clone(), episode.show_id.clone()],
        other => vec![other.id().clone()],
    }
}

async fn tracks_of(session: &dyn Session, item: Item) -> Result<Vec<AlbumTracks>, BackendError> {
    match item {
        Item::Track(ref track) => {
            // The album is for the cover and name only.
            let album = match session.item(&track.album_id).await {
                Ok((Item::Album(album), _)) => Some(album),
                _ => None,
            };
            Ok(vec![(vec![item], album)])
        }
        Item::Album(album) => {
            let tracks = session.item(&album.id).await?.1;
            Ok(vec![(tracks, Some(album))])
        }
        Item::Artist(artist) => {
            let mut groups = Vec::new();
            for child in session.item(&artist.id).await?.1 {
                if let Item::Album(album) = child {
                    let tracks = session.item(&album.id).await?.1;
                    groups.push((tracks, Some(album)));
                }
            }
            Ok(groups)
        }
        _ => Ok(Vec::new()),
    }
}

/// `item` as the server has it now, with its watch state; the copy given
/// when the server cannot say.
async fn fresh(
    session: &dyn Session,
    item: Item,
) -> (Item, (Vec<PlaylistRef>, Option<Box<Copies>>)) {
    match session.item_detail(item.id()).await {
        Ok(detail) => (detail.item, (detail.playlists, detail.copies.map(Box::new))),
        Err(_) => (item, (Vec::new(), None)),
    }
}

fn open_with(sender: &ComponentSender<App>) -> views::Open {
    let sender = sender.clone();
    Rc::new(move |item| sender.input(Msg::Open(Box::new(item))))
}

/// Waits for `calls`, a download's last places written here, then sends
/// what was watched offline to the server (PX-38): it hears it now, not at
/// the next reconnect, when the SDK sends it by itself. What it hands back
/// is the calls' end alone, which quitting waits for; the sync may take
/// as long as the server does.
fn sync_watch_after(
    calls: Vec<tokio::task::JoinHandle<()>>,
    session: Arc<dyn Session>,
) -> tokio::task::JoinHandle<()> {
    let (written, done) = tokio::sync::oneshot::channel();
    relm4::spawn(async move {
        if done.await.is_ok()
            && let Err(e) = session.sync_download_watch().await
        {
            tracing::debug!(error = %e, "the offline watch waits for the next sync");
        }
    });
    relm4::spawn(async move {
        for call in calls {
            let _ = call.await;
        }
        let _ = written.send(());
    })
}

/// What a download's buttons do, wherever it shows (PX-38).
fn download_acts(sender: &ComponentSender<App>) -> crate::downloads::Acts {
    let sender = sender.clone();
    Rc::new(move |download, act| sender.input(Msg::DownloadAct(download.key, act)))
}

/// The Downloads page's PIN pad sends what was typed (PX-60).
fn download_unlock(sender: &ComponentSender<App>) -> Rc<dyn Fn(String)> {
    let sender = sender.clone();
    Rc::new(move |pin| sender.input(Msg::UnlockDownloads(Secret(pin))))
}

fn show_connection(widgets: &AppWidgets, server: Option<&Server>, state: &ConnectionState) {
    let name = server.map_or("the server", |s| s.name.as_str());
    let (status, banner) = connection_text(name, state);
    widgets
        .profile_server
        .set_label(&format!("{name} · {status}"));
    match banner {
        Some(text) => {
            widgets.banner.set_title(&text);
            widgets.banner.set_revealed(true);
        }
        None => widgets.banner.set_revealed(false),
    }
}

/// The status beside the server's name, and the banner over the page, if
/// any, for a connection in `state`. A link the SDK stopped dialling says
/// why, since it will not reconnect by itself.
fn connection_text(name: &str, state: &ConnectionState) -> (String, Option<String>) {
    match state {
        ConnectionState::Connected => ("connected".to_owned(), None),
        ConnectionState::Connecting => (
            "connecting…".to_owned(),
            Some(format!("Connecting to {name}…")),
        ),
        ConnectionState::Reconnecting { attempt } => (
            format!("reconnecting ({attempt})…"),
            Some(format!(
                "Lost the connection to {name}; reconnecting (attempt {attempt})…"
            )),
        ),
        // The server said it is going down: a restart (an update, say),
        // not a fault, and nothing for the viewer to do.
        ConnectionState::ServerRestarting { .. } => (
            "restarting…".to_owned(),
            Some(format!("{name} is restarting…")),
        ),
        ConnectionState::Closed => (
            "offline".to_owned(),
            Some(format!("Not connected to {name}.")),
        ),
        ConnectionState::Stopped(BackendError::UpdateRequired { server_protocol }) => (
            "update needed".to_owned(),
            Some(update_text(name, *server_protocol)),
        ),
        ConnectionState::Stopped(why) => (
            "not connected".to_owned(),
            Some(format!("Not connected to {name}: {why}.")),
        ),
    }
}

/// What to do when this app and the server speak different protocol
/// revisions. SDK 0.16 restarted the numbering at 1, so the number says
/// nothing by itself (a 0.15 server says 15 to an app on 1), but who sends
/// one does: a 0.16 or later server refuses any other revision at Hello
/// and names none, so only a server from before the reset, which took our
/// Hello, says its revision. That one is the older side. A server that
/// names none may be either.
fn update_text(name: &str, server_protocol: Option<u32>) -> String {
    match server_protocol {
        Some(_) => format!(
            "{} runs an older Spoolframe. Ask its admin to update the server.",
            capitalized(name)
        ),
        None => format!(
            "This app and {name} speak different versions of Spoolframe. Update the app, or ask the server's admin to update the server."
        ),
    }
}

/// `text` with its first letter in upper case, for a name that starts a
/// sentence ("the server").
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// How many albums Home's "Recently played music" shows, and how many of
/// the latest tracks they are found in.
const RECENT_ALBUMS: usize = 12;
const RECENT_TRACKS: u32 = 100;

/// How many cards Home's Recently played row asks for (the server gives
/// at most 50).
const RECENT_ROW: u32 = 20;

/// Home's row of what was played lately.
#[derive(Debug)]
pub enum Recent {
    /// The server's Recently played row (SDK 0.17.5): films, shows,
    /// episodes, music and playlists, as the user's preferences say.
    /// Empty, it is not shown.
    Row(Vec<RowCard>),
    /// From a server without the row: the albums of the tracks played
    /// (PX-52), as "Recently played music".
    Albums(Vec<Album>),
}

/// What Home shows of what was played lately: the server's row where it
/// has one, else the albums of the tracks played. Nothing, said in the
/// log, when the server could not say: the row is a convenience, and
/// Home opens without it.
async fn recently_played(session: &dyn Session) -> Recent {
    match session.recently_played_row(RECENT_ROW).await {
        Ok(cards) => Recent::Row(spoolframe_linux_core::history::row_cards(cards)),
        Err(BackendError::Unsupported(_)) => Recent::Albums(recent_albums(session).await),
        Err(e) => {
            tracing::warn!(error = %e, "no recently played row");
            Recent::Row(Vec::new())
        }
    }
}

/// What the Recently played row shows, for Settings: none from a server
/// without the row, or, said in the log, one that could not say. Settings
/// then leaves the group out.
async fn row_preferences(session: &dyn Session) -> Option<RecentlyPlayedPreferences> {
    match session.recently_played_preferences().await {
        Ok(preferences) => Some(preferences),
        Err(BackendError::Unsupported(_)) => None,
        Err(e) => {
            tracing::warn!(error = %e, "no recently played preferences");
            None
        }
    }
}

/// The albums of the tracks played lately, for Home (PX-52): none, said
/// in the log, when the server could not say. The row is a convenience; Home opens without it.
async fn recent_albums(session: &dyn Session) -> Vec<Album> {
    let tracks = Kinds {
        tracks: true,
        ..Kinds::default()
    };
    match session
        .recently_played(Some(tracks), 0, RECENT_TRACKS)
        .await
    {
        Ok((played, _)) => spoolframe_linux_core::history::recent_albums(&played, RECENT_ALBUMS),
        Err(e) => {
            tracing::warn!(error = %e, "no recently played music");
            Vec::new()
        }
    }
}

/// What a playlist's card does, wherever it shows (the Playlists section,
/// Home's Recently played row): opens its page, plays it, pins it.
fn playlist_list_actions(sender: &ComponentSender<App>) -> Rc<playlists::ListActions> {
    Rc::new(playlists::ListActions {
        open: {
            let sender = sender.clone();
            Rc::new(move |id| sender.input(Msg::OpenPlaylist(id)))
        },
        play: {
            let sender = sender.clone();
            Rc::new(move |id, shuffle| {
                sender.input(Msg::PlayPlaylist(id, PlaylistPlay::Menu { shuffle }))
            })
        },
        pin: {
            let sender = sender.clone();
            Rc::new(move |id, pin| sender.input(Msg::PinPlaylist(id, pin)))
        },
    })
}

/// What playlist `id`'s page does: its buttons, pin and Show more.
/// How many people the share picker asks for at a time.
const PEOPLE_PAGE: u32 = 50;

fn playlist_actions(
    id: &str,
    sender: &ComponentSender<App>,
    session: Option<&Arc<dyn Session>>,
) -> playlists::PageActions {
    playlists::PageActions {
        start_music: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |from, settings| {
                sender.input(Msg::PlayPlaylist(
                    id.clone(),
                    PlaylistPlay::Music { from, settings },
                ))
            })
        },
        random: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |settings| {
                sender.input(Msg::PlayPlaylist(
                    id.clone(),
                    PlaylistPlay::Random { settings },
                ))
            })
        },
        settings_changed: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |settings| sender.input(Msg::PlaylistSettings(id.clone(), settings)))
        },
        people: session.map(|session| -> crate::share_picker::People {
            let (session, id) = (session.clone(), id.to_owned());
            Rc::new(move |query, offset| {
                let (session, id) = (session.clone(), id.clone());
                relm4::spawn(async move {
                    session
                        .share_candidates(&id, &query, offset, PEOPLE_PAGE)
                        .await
                })
            })
        }),
        play: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |from, settings| {
                sender.input(Msg::PlayPlaylist(
                    id.clone(),
                    PlaylistPlay::Page { from, settings },
                ))
            })
        },
        pin: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |pin| sender.input(Msg::PinPlaylist(id.clone(), pin)))
        },
        more: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |offset| sender.input(Msg::MorePlaylist(id.clone(), offset)))
        },
        edit: {
            let sender = sender.clone();
            Rc::new(move |on| sender.input(Msg::EditPlaylist(on)))
        },
        done: {
            let sender = sender.clone();
            Rc::new(move |name| sender.input(Msg::FinishEdit(name)))
        },
        edit_entries: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |revision, edits| {
                sender.input(Msg::EditEntries(id.clone(), revision, edits))
            })
        },
        update: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move |update| sender.input(Msg::UpdatePlaylist(id.clone(), update)))
        },
        delete: {
            let (sender, id) = (sender.clone(), id.to_owned());
            Rc::new(move || sender.input(Msg::DeletePlaylist(id.clone())))
        },
        cover: session.map(|_| playlists::CoverActions {
            choose: {
                let (sender, id) = (sender.clone(), id.to_owned());
                Rc::new(move || sender.input(Msg::ChooseCover(id.clone())))
            },
            remove: {
                let (sender, id) = (sender.clone(), id.to_owned());
                Rc::new(move || sender.input(Msg::RemoveCover(id.clone())))
            },
        }),
    }
}

fn clear(content: &gtk::Box) {
    while let Some(child) = content.first_child() {
        content.remove(&child);
    }
}

/// Puts the root page's ordinary content back in its scrolled area, in
/// place of a library grid, and takes the library's menus, bar and
/// Filters pane away with it.
fn show_content(widgets: &AppWidgets) {
    // A library change still on its way leaves the scroller as it was.
    crate::library::left(&widgets.scroller);
    widgets.library_controls.set_child(gtk::Widget::NONE);
    widgets.library_bar.set_child(gtk::Widget::NONE);
    widgets.library_pane.set_show_sidebar(false);
    widgets.library_pane.set_sidebar(gtk::Widget::NONE);
    if widgets.scroller.child().as_ref() != Some(widgets.content.upcast_ref()) {
        widgets.scroller.set_child(Some(&widgets.content));
    }
}

fn show(widgets: &AppWidgets, title: &str, sections: impl IntoIterator<Item = gtk::Box>) {
    show_content(widgets);
    widgets.layers.root_page.set_title(title);
    clear(&widgets.content);
    for section in sections {
        widgets.content.append(&section);
    }
}

/// Search's scope when opened from a library of `kind`.
fn scope_of(kind: LibraryKind) -> SearchScope {
    match kind {
        LibraryKind::Movies => SearchScope::Movies,
        LibraryKind::Shows => SearchScope::Shows,
        LibraryKind::Music => SearchScope::Music,
    }
}

/// Home's rows' shape at once, until they load ([`views::loading_rows`]):
/// not an empty page while the server answers.
fn home_loading(widgets: &AppWidgets) {
    show(
        widgets,
        "Home",
        views::loading_rows(&["Continue watching", "Recently added"]),
    );
}

fn show_error(widgets: &AppWidgets, title: &str, error: &BackendError, retry: Rc<dyn Fn()>) {
    show_content(widgets);
    widgets.layers.root_page.set_title(title);
    clear(&widgets.content);
    widgets.content.append(&error_status(error, Some(retry)));
}

/// The root page's header back to its title, when search, which puts its
/// field there, gives way to another root. Done as the choice is made: a
/// header changed while GTK maps or unmaps the page breaks its widget tree.
fn plain_header(widgets: &AppWidgets) {
    widgets
        .root_header
        .set_title_widget(Some(&widgets.root_title));
}

/// Pushes a playlist's `page` where `place` says.
fn push_playlist(layers: &Layers, page: &adw::NavigationPage, place: PlaylistPlace) {
    let stack = &layers.stack;
    match place {
        // Over the sidebar's choice (or All playlists, opened from it),
        // the item pages over it dropped.
        PlaylistPlace::Library => {
            let browser = stack.find_page(PLAYLIST_BROWSER_TAG).filter(|browser| {
                stack.visible_page().is_some_and(|visible| {
                    &visible == browser || stack.previous_page(&visible).as_ref() == Some(browser)
                })
            });
            match browser {
                Some(browser) => {
                    stack.pop_to_page(&browser);
                }
                None => layers.to_root(),
            }
            layers.push(page);
        }
        // Over the item page it was opened from, left as it is.
        PlaylistPlace::OverItem => layers.push(page),
    }
}

/// Whether the page pushed for a loading playlist is still on the stack:
/// gone back from, it is not, and its load is let go.
fn opening_shown(layers: &Layers, opening: &OpeningPlaylist) -> bool {
    layers.stack.find_page(PLAYLIST_TAG).as_ref() == Some(&opening.page)
}

/// Leaves a playlist's page that is deleted or gone. In the library the
/// sidebar's choice shows again; over an item page, that page shows
/// again, and what was opened from the playlist goes with it.
fn leave_playlist(widgets: &AppWidgets, shown: &ShownPlaylist) {
    match shown.place {
        PlaylistPlace::Library => widgets.layers.to_root(),
        PlaylistPlace::OverItem => {
            let stack = &widgets.layers.stack;
            if stack.find_page(PLAYLIST_TAG).as_ref() == Some(&shown.page)
                && let Some(under) = stack.previous_page(&shown.page)
            {
                stack.pop_to_page(&under);
            }
        }
    }
}

/// An item or person page, over the sidebar's choice in the panel: the
/// sidebar stays beside it, and the page's own header has Back and the
/// trail of pages under it.
fn push(widgets: &AppWidgets, title: &str, body: &impl IsA<gtk::Widget>) {
    widgets.layers.push(&pages::page(title, body));
}

/// Where pages go. Beside the sidebar, the panel's stack: the sidebar's
/// choice at its root, and item, person and playlist pages over it, so
/// the sidebar stays in reach however deep they go. Over the whole
/// window, the window's stack: the full player and Now Playing, which
/// want all of it, and Downloads with no server, which has no sidebar.
struct Layers {
    /// The panel beside the sidebar.
    stack: adw::NavigationView,
    /// The panel's root: Home, a library, search and the other choices.
    root_page: adw::NavigationPage,
    /// The sidebar and the panel.
    split: adw::NavigationSplitView,
    /// Over the split view and everything in it.
    window_stack: adw::NavigationView,
    /// The window stack's root: the split view.
    library_page: adw::NavigationPage,
}

impl Layers {
    /// `sidebar` beside a panel whose root is `root_page`, under the
    /// window's stack.
    fn new(sidebar: &adw::NavigationPage, root_page: &adw::NavigationPage) -> Self {
        let stack = adw::NavigationView::new();
        stack.add(root_page);
        let content_page = adw::NavigationPage::builder()
            .title("Spoolframe")
            .child(&stack)
            .build();
        let split = adw::NavigationSplitView::builder()
            .sidebar(sidebar)
            .content(&content_page)
            .build();
        let library_page = adw::NavigationPage::builder()
            .title("Spoolframe")
            .child(&split)
            .build();
        let window_stack = adw::NavigationView::builder().vexpand(true).build();
        window_stack.add(&library_page);
        Self {
            stack,
            root_page: root_page.clone(),
            split,
            window_stack,
            library_page,
        }
    }

    /// An item, person or playlist page, on top of the panel.
    fn push(&self, page: &adw::NavigationPage) {
        self.stack.push(page);
    }

    /// The sidebar's choice again, the pages over it dropped.
    fn to_root(&self) {
        self.stack.pop_to_page(&self.root_page);
    }

    /// A page over the whole window, sidebar and all.
    fn cover(&self, page: &adw::NavigationPage) {
        self.window_stack.push(page);
    }

    /// The sidebar and the panel again, whatever covered them.
    fn uncover(&self) {
        self.window_stack.pop_to_page(&self.library_page);
    }

    /// Whether `page` is what the window shows: on top of the panel, with
    /// nothing over the window.
    fn on_top(&self, page: &adw::NavigationPage) -> bool {
        self.stack.visible_page().as_ref() == Some(page)
            && self.window_stack.visible_page().as_ref() == Some(&self.library_page)
    }

    /// Whether the full player or Now Playing covers the window.
    fn showing_player(&self) -> bool {
        player_on_top(&self.window_stack)
    }

    /// Closes the full player or Now Playing, leaving whatever page was
    /// under it.
    fn close_player(&self) {
        while self.showing_player() {
            self.window_stack.pop();
        }
    }

    /// The mini player's `bar` stays under every page but the full player
    /// and Now Playing, which play what it shows.
    fn hide_under_player(&self, bar: &gtk::Revealer) {
        let bar = bar.clone();
        self.window_stack.connect_visible_page_notify(move |stack| {
            bar.set_visible(!player_on_top(stack));
        });
    }
}

/// The full player and Now Playing are tagged so: the bar hides under
/// them, and minimizing closes only them.
const PLAYER_TAG: &str = "player";

fn is_player(page: &adw::NavigationPage) -> bool {
    page.tag().as_deref() == Some(PLAYER_TAG)
}

/// Whether the full player or Now Playing is `window_stack`'s page on
/// top ([`Layers::showing_player`]).
fn player_on_top(window_stack: &adw::NavigationView) -> bool {
    window_stack.visible_page().is_some_and(|p| is_player(&p))
}

/// An item page that did not load; `reopen` gives it another go in its
/// place.
fn push_error(
    widgets: &AppWidgets,
    title: &str,
    error: &BackendError,
    reopen: Option<(Item, &ComponentSender<App>)>,
) {
    let retry = reopen.map(|(item, sender)| -> Rc<dyn Fn()> {
        let (stack, sender) = (widgets.layers.stack.clone(), sender.clone());
        Rc::new(move || {
            stack.pop();
            sender.input(Msg::Open(Box::new(item.clone())));
        })
    });
    push(widgets, title, &error_status(error, retry));
}

/// Home, loaded again.
fn home_again(sender: &ComponentSender<App>) -> Rc<dyn Fn()> {
    let sender = sender.clone();
    Rc::new(move || sender.input(Msg::Select(Row::Home)))
}

fn toast(widgets: &AppWidgets, error: &BackendError) {
    toast_text(widgets, &error.to_string());
}

fn toast_text(widgets: &AppWidgets, text: &str) {
    widgets.toasts.add_toast(crate::markup::toast(text));
}

fn error_status(error: &BackendError, retry: Option<Rc<dyn Fn()>>) -> adw::StatusPage {
    let (title, description) = match error {
        // Off, asleep or out of reach; the SDK dials again on its own.
        BackendError::TimedOut(_) | BackendError::Unreachable(_) => (
            "The server didn't answer",
            "It may be off, asleep or out of reach. Try again in a moment.".to_owned(),
        ),
        // A library on a Plex server that is down (P3-11), or a mount:
        // listed, but not there now.
        BackendError::Unavailable(why) => (
            "Not available right now",
            format!("{} Try again once it is back.", sentence(why)),
        ),
        BackendError::UpdateRequired { server_protocol } => (
            "Spoolframe needs updating",
            update_text("the server", *server_protocol),
        ),
        other => ("Could not load this page", sentence(&other.to_string())),
    };
    let page = adw::StatusPage::builder()
        .icon_name(crate::icons::ERROR)
        .title(title)
        // The description is markup; the error's text is not.
        .description(crate::markup::plain(&description))
        .vexpand(true)
        .build();
    if let Some(retry) = retry {
        let button = gtk::Button::builder()
            .label("Try again")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        button.connect_clicked(move |_| retry());
        page.set_child(Some(&button));
    }
    page
}

/// A message as a sentence: capitalised, with a full stop.
/// Why a sign-in as the identity was refused, as LinuxPortableStates 5
/// says it: heading and words.
pub fn portable_refusal(error: &BackendError, server: &str) -> (String, String) {
    match error {
        BackendError::WrongCredentials => (
            format!("No access on {server}"),
            format!(
                "Your identity isn’t a guest on {server} and isn’t tied to an account here. New \
                 here? You join with an invite from the person who runs it."
            ),
        ),
        BackendError::NotPaired => (
            "Pair this computer again".to_owned(),
            "Its sign-in with your identity ended or was revoked. Sign in with your identity to \
             pair it again."
                .to_owned(),
        ),
        other => ("Couldn’t sign in".to_owned(), sentence(&other.to_string())),
    }
}

pub(crate) fn sentence(message: &str) -> String {
    let mut chars = message.trim().chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut sentence: String = first.to_uppercase().chain(chars).collect();
    if !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

/// The tracks the server would choose for `id`, and why. The page opens
/// without them if the server cannot say.
async fn server_choice(session: &dyn Session, id: &MediaId) -> Option<ChosenTracks> {
    match session.playback_plan(id, None).await {
        Ok((_, chosen)) => chosen,
        Err(e) => {
            tracing::warn!(error = %e, "no track choice from the server");
            None
        }
    }
}

/// The full player for `playback`. Leaving it, however, keeps it playing
/// in the bar; the bar's stop ends it.
fn player_page(
    playback: &Rc<Playback>,
    sender: &ComponentSender<App>,
    cards: &Cards,
) -> adw::NavigationPage {
    let minimize = {
        let sender = sender.clone();
        Rc::new(move || sender.input(Msg::MinimizePlayer)) as Rc<dyn Fn()>
    };
    let actions = player::Actions { minimize };
    let page = if playback.is_video() {
        player::page(playback, actions)
    } else {
        nowplaying::page(playback, actions, cards)
    };
    page.set_tag(Some(PLAYER_TAG));
    page
}

/// Invite links the desktop opens (P6-01): `spoolframe://invite?…`, from
/// a browser or a file manager, through the desktop entry's scheme
/// handler. GTK hands them to the running app, which may not have its
/// window yet: those wait for it.
pub mod opened {
    use std::cell::RefCell;

    use relm4::ComponentSender;

    use super::{App, Msg};

    thread_local! {
        static OPENED: RefCell<(Option<ComponentSender<App>>, Vec<String>)> =
            const { RefCell::new((None, Vec::new())) };
    }

    /// `link` goes to "Add a server", now or once the window is up.
    pub fn open(link: String) {
        OPENED.with(|opened| {
            let mut opened = opened.borrow_mut();
            match &opened.0 {
                Some(sender) => sender.input(Msg::OpenAddServer(Some(link))),
                None => opened.1.push(link),
            }
        });
    }

    /// From now on links go to `sender`; the ones that waited are
    /// returned, oldest first.
    pub(super) fn listen(sender: ComponentSender<App>) -> Vec<String> {
        OPENED.with(|opened| {
            let mut opened = opened.borrow_mut();
            opened.0 = Some(sender);
            std::mem::take(&mut opened.1)
        })
    }

    #[cfg(test)]
    pub(super) fn waiting() -> Vec<String> {
        OPENED.with(|opened| opened.borrow().1.clone())
    }
}

/// What a profile change does in the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileAction {
    Nothing,
    /// Back to "Who's watching", as when a call found the session gone.
    Leave,
    /// The PIN pad, as when a call found the profile locked.
    Lock,
    /// "Choose a new password".
    ChangePassword,
    /// List "Who's watching" again.
    ListProfiles,
}

/// What `event` (`None`: some were missed) does, with `shown` the profile
/// in use (server key, user id) and `listed` the server whose "Who's
/// watching" is on screen. A PIN cleared asks nothing of the profile in
/// use; any other profile's change shows on "Who's watching".
fn profile_action(
    event: Option<&ProfileEvent>,
    shown: Option<(&str, &str)>,
    listed: Option<&str>,
) -> ProfileAction {
    let Some(event) = event else {
        return match listed {
            Some(_) => ProfileAction::ListProfiles,
            None => ProfileAction::Nothing,
        };
    };
    if shown.is_some_and(|(server, user)| {
        event.server.to_string() == server && event.change.user() == user
    }) {
        match event.change {
            ProfileChange::Removed { .. } | ProfileChange::SessionEnded { .. } => {
                return ProfileAction::Leave;
            }
            ProfileChange::PinChanged { required: true, .. } => return ProfileAction::Lock,
            ProfileChange::PasswordChangeRequired { .. } => return ProfileAction::ChangePassword,
            ProfileChange::PinChanged {
                required: false, ..
            } => {}
        }
    }
    if listed == Some(event.server.to_string().as_str()) {
        ProfileAction::ListProfiles
    } else {
        ProfileAction::Nothing
    }
}

/// What the invite dialog's buttons send.
fn invite_actions(sender: &ComponentSender<App>) -> crate::invite::Actions {
    let send = |make: fn(String) -> Msg| -> Rc<dyn Fn(String)> {
        let sender = sender.clone();
        Rc::new(move |link| sender.input(make(link)))
    };
    let join: Rc<dyn Fn(String, String, Option<String>, String)> = {
        let sender = sender.clone();
        Rc::new(move |link, username, display_name, password| {
            sender.input(Msg::JoinInvite(
                link,
                username,
                display_name,
                Secret(password),
            ))
        })
    };
    let sign_in: Rc<dyn Fn(Server)> = {
        let sender = sender.clone();
        Rc::new(move |server| sender.input(Msg::SignInToInvited(server)))
    };
    let by_key: Rc<dyn Fn()> = {
        let sender = sender.clone();
        Rc::new(move || sender.input(Msg::OpenAddServerByKey))
    };
    let look_up: Rc<dyn Fn(crate::invite::Lookup)> = {
        let sender = sender.clone();
        Rc::new(move |lookup| sender.input(Msg::LookUpInvite(lookup)))
    };
    crate::invite::Actions {
        read: send(Msg::ReadInvite),
        look_up,
        connect: send(Msg::ConnectInvite),
        save: send(Msg::SaveInviteServer),
        join,
        sign_in,
        by_key,
    }
}

/// Shows "Is this your server?" for `server`; the user's answer pins it.
fn check_fingerprint(
    server: &Server,
    verifying: bool,
    sender: &ComponentSender<App>,
    root: &adw::ApplicationWindow,
) {
    let decide: Rc<dyn Fn(start::Check)> = {
        let (sender, server) = (sender.clone(), server.clone());
        Rc::new(move |check| match check {
            start::Check::Matches => sender.input(Msg::PinServer(server.clone(), true, verifying)),
            // Skipping a check of a saved server leaves it as it is.
            start::Check::Skip if verifying => {}
            start::Check::Skip => sender.input(Msg::PinServer(server.clone(), false, false)),
        })
    };
    start::fingerprint_check(server, verifying, decide).present(Some(root));
}

/// A server's error: the identity alert when it answered with another key,
/// the server-id alert when it answered with another id (PX-14),
/// otherwise a toast. `server` is the one asked, when known.
fn server_error(
    widgets: &AppWidgets,
    server: Option<&Server>,
    error: &BackendError,
    sender: &ComponentSender<App>,
    root: &adw::ApplicationWindow,
) {
    let name = server.map_or("This server", |s| s.name.as_str());
    match (error, server) {
        (BackendError::IdentityChanged { saved, now }, _) => {
            let trust: Rc<dyn Fn()> = {
                let (sender, saved, now) = (sender.clone(), saved.clone(), now.clone());
                Rc::new(move || {
                    sender.input(Msg::TrustIdentity(
                        ServerKey(saved.clone()),
                        ServerKey(now.clone()),
                    ))
                })
            };
            let site = server.and_then(Server::passkey_site);
            start::identity_changed(name, saved, now, site.as_deref(), trust).present(Some(root));
        }
        (BackendError::ServerIdChanged { saved, now }, Some(server)) => {
            let remove: Rc<dyn Fn()> = {
                let (sender, key) = (sender.clone(), server.key.clone());
                Rc::new(move || sender.input(Msg::RemoveServer(key.clone())))
            };
            start::server_id_changed(name, saved, now, remove).present(Some(root));
        }
        (BackendError::UpdateRequired { server_protocol }, _) => {
            toast_text(widgets, &update_text(name, *server_protocol))
        }
        (other, _) => toast(widgets, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two servers' keys, as the SDK writes them.
    const S1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const S2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn profile_event(server: &str, change: ProfileChange) -> ProfileEvent {
        ProfileEvent {
            server: server.parse().expect("a key"),
            change,
        }
    }

    #[test]
    fn the_profile_in_use_removed_leaves_it() {
        let removed = profile_event(S1, ProfileChange::Removed { user: "u1".into() });
        assert_eq!(
            profile_action(Some(&removed), Some((S1, "u1")), None),
            ProfileAction::Leave
        );
    }

    #[test]
    fn the_profile_in_use_s_session_ended_leaves_it() {
        let ended = profile_event(
            S1,
            ProfileChange::SessionEnded {
                user: "u1".into(),
                reason: spoolframe_linux_core::backend::SessionEndReason::SignedOut,
            },
        );
        assert_eq!(
            profile_action(Some(&ended), Some((S1, "u1")), None),
            ProfileAction::Leave
        );
    }

    #[test]
    fn a_pin_set_on_the_profile_in_use_locks_it() {
        let set = profile_event(
            S1,
            ProfileChange::PinChanged {
                user: "u1".into(),
                required: true,
            },
        );
        assert_eq!(
            profile_action(Some(&set), Some((S1, "u1")), None),
            ProfileAction::Lock
        );
    }

    #[test]
    fn a_pin_cleared_on_the_profile_in_use_asks_nothing_of_it() {
        let cleared = profile_event(
            S1,
            ProfileChange::PinChanged {
                user: "u1".into(),
                required: false,
            },
        );
        assert_eq!(
            profile_action(Some(&cleared), Some((S1, "u1")), None),
            ProfileAction::Nothing
        );
    }

    #[test]
    fn a_new_password_needed_in_use_asks_for_it() {
        let needed = profile_event(
            S1,
            ProfileChange::PasswordChangeRequired { user: "u1".into() },
        );
        assert_eq!(
            profile_action(Some(&needed), Some((S1, "u1")), None),
            ProfileAction::ChangePassword
        );
    }

    #[test]
    fn another_user_s_change_lists_who_s_watching_again() {
        let removed = profile_event(S1, ProfileChange::Removed { user: "u2".into() });
        assert_eq!(
            profile_action(Some(&removed), Some((S1, "u1")), Some(S1)),
            ProfileAction::ListProfiles
        );
    }

    #[test]
    fn the_same_user_id_on_another_server_is_not_the_profile_in_use() {
        let removed = profile_event(S2, ProfileChange::Removed { user: "u1".into() });
        assert_eq!(
            profile_action(Some(&removed), Some((S1, "u1")), None),
            ProfileAction::Nothing
        );
    }

    #[test]
    fn another_server_s_change_leaves_who_s_watching_as_it_is() {
        let removed = profile_event(S2, ProfileChange::Removed { user: "u2".into() });
        assert_eq!(
            profile_action(Some(&removed), None, Some(S1)),
            ProfileAction::Nothing
        );
    }

    #[test]
    fn missed_changes_list_who_s_watching_again() {
        assert_eq!(
            profile_action(None, None, Some(S1)),
            ProfileAction::ListProfiles
        );
    }

    #[test]
    fn an_identity_with_no_access_is_told_it_has_none() {
        assert_eq!(
            portable_refusal(&BackendError::WrongCredentials, "Home Media").0,
            "No access on Home Media"
        );
    }

    /// Every server is invite only, so there is nobody to ask: the words
    /// say how one joins (LinuxPortableStates, canvas v19).
    #[test]
    fn an_identity_with_no_access_is_told_how_one_joins() {
        assert_eq!(
            portable_refusal(&BackendError::WrongCredentials, "Home Media").1,
            "Your identity isn’t a guest on Home Media and isn’t tied to an account here. New \
             here? You join with an invite from the person who runs it."
        );
    }

    #[test]
    fn a_computer_whose_pairing_ended_is_told_to_pair_again() {
        assert_eq!(
            portable_refusal(&BackendError::NotPaired, "Home Media").0,
            "Pair this computer again"
        );
    }

    /// What the banner says once the SDK stopped dialling Home Media for
    /// `why`.
    fn banner_once_stopped(why: BackendError) -> (String, Option<String>) {
        connection_text("Home Media", &ConnectionState::Stopped(why))
    }

    /// A 0.15 server says revision 15 to this app on 1 (0.16 restarted
    /// the numbering): only a server from before the reset names its
    /// revision, so it is the older one and is told to update, never
    /// called newer. The SDK has stopped dialling, so it is not
    /// "reconnecting" either.
    #[test]
    fn a_server_on_revision_15_is_the_one_to_update() {
        assert_eq!(
            banner_once_stopped(BackendError::UpdateRequired {
                server_protocol: Some(15)
            }),
            (
                "update needed".to_owned(),
                Some(
                    "Home Media runs an older Spoolframe. Ask its admin to update the server."
                        .to_owned()
                )
            )
        );
    }

    /// A server that said it is going down is restarting, not lost.
    #[test]
    fn a_restarting_server_is_said_to_be_restarting() {
        assert_eq!(
            connection_text(
                "Home Media",
                &ConnectionState::ServerRestarting { attempt: 2 }
            ),
            (
                "restarting…".to_owned(),
                Some("Home Media is restarting…".to_owned())
            )
        );
    }

    /// A server that only refused this app's revision may be either side.
    #[test]
    fn a_server_that_refused_our_revision_could_be_either_side() {
        let (_, banner) = banner_once_stopped(BackendError::UpdateRequired {
            server_protocol: None,
        });
        assert_eq!(
            banner.as_deref(),
            Some(
                "This app and Home Media speak different versions of Spoolframe. Update the app, \
                 or ask the server's admin to update the server."
            )
        );
    }

    /// The error page names "the server" mid-sentence, and starts the
    /// older-server sentence with it in capitals.
    #[test]
    fn the_older_server_sentence_starts_with_a_capital() {
        assert_eq!(
            update_text("the server", Some(15)),
            "The server runs an older Spoolframe. Ask its admin to update the server."
        );
    }

    /// Any other reason the SDK stopped dialling is shown as it is, in
    /// place of "reconnecting".
    #[test]
    fn a_link_stopped_for_another_reason_says_why() {
        let (status, banner) = banner_once_stopped(BackendError::ServerFull);
        assert_eq!(status, "not connected");
        assert_eq!(
            banner.as_deref(),
            Some("Not connected to Home Media: the server is busy; try again later.")
        );
    }

    /// A link the desktop opens before the window is up waits for it.
    #[test]
    fn an_invite_link_opened_before_the_window_waits_for_it() {
        opened::open("spoolframe://invite?server=early".into());
        assert_eq!(opened::waiting(), ["spoolframe://invite?server=early"]);
    }

    /// GTK passes an opened link as a GFile; its URI must be the link as
    /// written, escapes and all, or the invite would not read.
    #[test]
    fn an_opened_invite_link_comes_through_gio_unchanged() {
        use spoolframe_protocol::invite::{Invite, InviteLinkKind};
        let link = Invite {
            server: "c4b1".repeat(16).parse().expect("a key"),
            name: Some("Home Media".into()),
            addrs: vec!["203.0.113.24:41641".parse().unwrap()],
            relays: vec!["https://relay.home.example".into()],
            code: Some("QW7K2MFPXR4T".into()),
            expires_at: Some(2_000_000_000),
            role: Some(spoolframe_types::Role::Consumer),
            kind: InviteLinkKind::CreateUser,
            lookup: None,
        }
        .link();
        assert!(link.contains("name=Home%20Media"), "{link}");
        assert_eq!(gtk::gio::File::for_uri(&link).uri(), link);
    }

    #[test]
    fn a_server_message_reads_as_a_sentence() {
        let cases = [
            (
                "a message gets its full stop",
                "Cabin does not answer: connection refused",
                "Cabin does not answer: connection refused.",
            ),
            (
                "a message is capitalised once",
                "the media file could not be read.",
                "The media file could not be read.",
            ),
        ];
        for (label, message, expected) in cases {
            assert_eq!(sentence(message), expected, "{label}");
        }
    }

    #[test]
    fn stale_profile_replies_drop_successes_and_authentication_errors() {
        let scope = spoolframe_client_sdk::ProfileScope::default();
        let old = scope.token();
        scope.invalidate();
        for loaded in [
            Loaded::Enqueued(Enqueue::Next, Ok(Vec::new())),
            Loaded::Libraries(Err(BackendError::SignInRequired)),
            Loaded::Home(Err(BackendError::ProfileLocked)),
        ] {
            assert!(
                Completion {
                    token: old.clone(),
                    loaded
                }
                .accept()
                .is_none()
            );
        }
        assert!(
            Completion {
                token: scope.token(),
                loaded: Loaded::Home(Err(BackendError::ProfileLocked))
            }
            .accept()
            .unwrap()
            .profile_locked()
        );
    }

    #[test]
    fn playable_pages_route_authentication_failures() {
        let item = Item::Movie(spoolframe_types::Movie {
            id: "plex:movie:1".parse().unwrap(),
            title: "Movie".into(),
            year: None,
            summary: None,
            content_rating: None,
            duration: None,
            artwork: Vec::new(),
            playback: Default::default(),
            cast: Vec::new(),
            release_date: None,
            merge: Default::default(),
        });
        for error in [BackendError::SignInRequired, BackendError::ProfileLocked] {
            let loaded = Loaded::Playable(
                item.clone(),
                (None, Default::default()),
                Err(error.clone()),
                None,
                None,
                (Vec::new(), None),
            );
            assert_eq!(loaded.session_error(), Some(&error));
        }
    }

    /// Andor, as an episode's page knows it: its id and title only.
    fn andor() -> Show {
        Show {
            id: spoolframe_linux_core::mock::media(spoolframe_types::MediaKind::Show, "60"),
            title: "Andor".into(),
            year: None,
            summary: None,
            artwork: Vec::new(),
            content_rating: None,
            season_count: None,
            genres: Vec::new(),
            cast: Vec::new(),
            last_aired: None,
            merge: Default::default(),
        }
    }

    /// Andor's season 1, with its first episode.
    fn andor_season() -> (Item, Item) {
        let episode = spoolframe_linux_core::mock::episode("61", "60", 1, 1, "Kassa");
        let Item::Episode(e) = &episode else {
            unreachable!()
        };
        let season = Item::Season(spoolframe_types::Season {
            id: e.season_id.clone(),
            show_id: e.show_id.clone(),
            show_title: Some("Andor".into()),
            season: 1,
            title: "Season 1".into(),
            artwork: Vec::new(),
        });
        (season, episode)
    }

    /// A session where Andor has one season, and the heists playlist
    /// holds one of its episodes.
    fn andor_session() -> spoolframe_linux_core::mock::shell::MockCatalog {
        andor_typed(None)
    }

    /// Andor's page, the show of `show_type`.
    fn andor_typed(
        show_type: Option<spoolframe_linux_core::backend::ShowType>,
    ) -> spoolframe_linux_core::mock::shell::MockCatalog {
        let (season, episode) = andor_season();
        let heists = spoolframe_linux_core::backend::PlaylistRef {
            id: "heists".into(),
            name: "Andor: the heists".into(),
            owner_kind: spoolframe_linux_core::backend::PlaylistOwnerKind::Mine,
            builtin: None,
            owner_name: None,
            artwork: None,
        };
        spoolframe_linux_core::mock::shell::MockCatalog::new()
            .with_detail(ItemDetail {
                item: Item::Show(Show {
                    season_count: Some(1),
                    ..andor()
                }),
                children: vec![season.clone()],
                playlists: vec![heists],
                liked: None,
                liked_children: Vec::new(),
                copies: None,
                show_type,
            })
            .with_item(season, vec![episode])
    }

    /// Music no longer shared at all: an open Music page goes to Home;
    /// Movies, still listed, stays.
    #[test]
    fn an_open_library_no_longer_listed_is_left() {
        let meta = |kind| spoolframe_types::Library {
            id: spoolframe_types::LibraryId::meta(kind),
            title: String::new(),
            kind,
            server: None,
            sources: Vec::new(),
        };
        let (movies, music) = (
            meta(spoolframe_types::LibraryKind::Movies),
            meta(spoolframe_types::LibraryKind::Music),
        );
        let now = [movies.clone()];
        assert_eq!(
            (still_listed(&movies, &now), still_listed(&music, &now)),
            (true, false)
        );
    }

    #[test]
    fn a_shows_page_reads_the_playlists_holding_its_episodes() {
        let session = andor_session();
        let (_, _, refs, _) =
            spoolframe_linux_core::testing::ready(show_with_seasons(&session, andor()));
        let names: Vec<_> = refs.into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Andor: the heists"]);
    }

    /// The page is drawn from the show as the server has it, not as the
    /// episode knew it, with each season's episodes read.
    #[test]
    fn a_shows_page_reads_the_show_and_each_seasons_episodes() {
        let session = andor_session();
        let (show, seasons, _, _) =
            spoolframe_linux_core::testing::ready(show_with_seasons(&session, andor()));
        let episodes: Vec<_> = seasons
            .unwrap()
            .into_iter()
            .map(|(season, episodes)| (season.season, episodes.len()))
            .collect();
        assert_eq!((show.season_count, episodes), (Some(1), vec![(1, 1)]));
    }

    /// An anime's page reads its absolute numbers and the order the user
    /// reads it in.
    #[test]
    fn an_anime_s_page_opens_in_the_order_kept_for_it() {
        use spoolframe_linux_core::backend::{
            AbsoluteNumber, EpisodeOrder, Numbering, ShowEpisodes, ShowType,
        };
        let (_, episode) = andor_season();
        let session = andor_typed(Some(ShowType::Anime)).with_show_episodes(
            &andor().id,
            ShowEpisodes {
                episodes: vec![episode.clone()],
                absolute: vec![AbsoluteNumber {
                    episode: episode.id().clone(),
                    number: 1,
                }],
                numbered_by: Numbering::Counted,
                order: EpisodeOrder::Absolute,
            },
        );
        let (_, _, _, kind) =
            spoolframe_linux_core::testing::ready(show_with_seasons(&session, andor()));
        assert!(matches!(
            kind,
            crate::show_order::ShowKind::Anime {
                order: EpisodeOrder::Absolute,
                ..
            }
        ));
    }

    /// An anime whose numbers cannot be read is listed by season, and a
    /// Periodic show by year.
    #[test]
    fn a_show_s_page_lists_it_as_its_type_says() {
        use crate::show_order::ShowKind;
        use spoolframe_linux_core::backend::ShowType;
        let kind = |show_type| {
            let session = andor_typed(Some(show_type));
            spoolframe_linux_core::testing::ready(show_with_seasons(&session, andor())).3
        };
        assert_eq!(
            (kind(ShowType::Anime), kind(ShowType::Periodic)),
            (ShowKind::Regular, ShowKind::Periodic)
        );
    }

    /// Tracks played lately: two of Low Tide, then one of Arrival's score.
    fn played() -> Vec<Item> {
        let on = |key: &str, album: &str| {
            let Item::Track(track) = spoolframe_linux_core::mock::track(key, key) else {
                unreachable!()
            };
            Item::Track(spoolframe_types::Track {
                album_id: spoolframe_linux_core::mock::media(
                    spoolframe_types::MediaKind::Album,
                    album,
                ),
                album_title: Some(album.into()),
                ..track
            })
        };
        vec![on("1", "Low Tide"), on("2", "Low Tide"), on("3", "Arrival")]
    }

    #[test]
    fn home_lists_the_albums_of_the_tracks_played_lately() {
        let session =
            spoolframe_linux_core::mock::shell::MockCatalog::new().with_recently_played(played());
        let albums: Vec<_> = spoolframe_linux_core::testing::ready(recent_albums(&session))
            .into_iter()
            .map(|a| a.title)
            .collect();
        assert_eq!(albums, ["Low Tide", "Arrival"]);
    }

    #[test]
    fn home_shows_the_server_s_recently_played_row_where_it_has_one() {
        let Item::Movie(movie) = spoolframe_linux_core::mock::movie("m", "Heat") else {
            unreachable!()
        };
        let session = spoolframe_linux_core::mock::shell::MockCatalog::new()
            .with_recently_played(played())
            .with_recently_played_row(vec![RecentCard::Movie {
                movie: movie.clone(),
            }]);
        let recent = spoolframe_linux_core::testing::ready(recently_played(&session));
        assert!(
            matches!(&recent, Recent::Row(cards) if cards[..] == [RowCard::Item(Box::new(Item::Movie(movie)))])
        );
    }

    #[test]
    fn settings_gets_the_row_s_preferences_from_a_server_with_the_row() {
        let session = spoolframe_linux_core::mock::shell::MockCatalog::new()
            .with_recently_played_row(Vec::new());
        assert_eq!(
            spoolframe_linux_core::testing::ready(row_preferences(&session)),
            Some(RecentlyPlayedPreferences::default())
        );
    }

    #[test]
    fn settings_gets_no_row_preferences_from_a_server_without_the_row() {
        let session = spoolframe_linux_core::mock::shell::MockCatalog::new();
        assert_eq!(
            spoolframe_linux_core::testing::ready(row_preferences(&session)),
            None
        );
    }

    #[test]
    fn a_server_without_the_row_gets_the_albums_of_the_tracks_played() {
        let session =
            spoolframe_linux_core::mock::shell::MockCatalog::new().with_recently_played(played());
        let recent = spoolframe_linux_core::testing::ready(recently_played(&session));
        let Recent::Albums(albums) = recent else {
            panic!("the row, from a server without it: {recent:?}")
        };
        assert_eq!(
            albums.into_iter().map(|a| a.title).collect::<Vec<_>>(),
            ["Low Tide", "Arrival"]
        );
    }

    #[test]
    fn home_asks_only_for_the_tracks_played_lately() {
        let session = spoolframe_linux_core::mock::shell::MockCatalog::new();
        spoolframe_linux_core::testing::ready(recent_albums(&session));
        assert_eq!(
            session.recently_played_asked(),
            [Some(Kinds {
                tracks: true,
                ..Kinds::default()
            })]
        );
    }

    fn nothing_shown() -> Shown {
        Shown {
            library: None,
            home: false,
            playlist: None,
            item: None,
        }
    }

    /// A library's values changed: its page is made again while it shows,
    /// and not when another shows.
    #[test]
    fn changed_values_make_the_library_page_again_only_where_it_shows() {
        let movies = LibraryId::meta(spoolframe_types::LibraryKind::Movies);
        let key = CatalogKey::FilterValues {
            library: movies.clone(),
            scope: Some(spoolframe_types::MetaScope::All),
        };
        let shown = Shown {
            library: Some(movies),
            ..nothing_shown()
        };
        assert_eq!(
            (
                refresh_for(&key, &shown),
                refresh_for(&key, &nothing_shown())
            ),
            (Some(Refresh::LibraryValues), None)
        );
    }

    fn movie(key: &str) -> MediaId {
        MediaId::new(
            spoolframe_types::Namespace::Plex,
            spoolframe_types::MediaKind::Movie,
            key,
        )
        .unwrap()
    }

    #[test]
    fn a_change_to_home_reloads_it_when_it_shows() {
        let shown = Shown {
            home: true,
            ..nothing_shown()
        };
        assert_eq!(refresh_for(&CatalogKey::Home, &shown), Some(Refresh::Home));
    }

    #[test]
    fn a_change_to_home_under_another_page_waits() {
        assert_eq!(refresh_for(&CatalogKey::Home, &nothing_shown()), None);
    }

    #[test]
    fn a_change_to_what_the_item_page_read_draws_it_again() {
        let shown = Shown {
            item: Some(vec![movie("1")]),
            ..nothing_shown()
        };
        let read = CatalogKey::Item(movie("1"));
        assert_eq!(refresh_for(&read, &shown), Some(Refresh::Item));
    }

    #[test]
    fn a_change_to_another_item_leaves_the_page() {
        let shown = Shown {
            item: Some(vec![movie("1")]),
            ..nothing_shown()
        };
        let read = CatalogKey::Item(movie("2"));
        assert_eq!(refresh_for(&read, &shown), None);
    }

    #[test]
    fn watch_state_changed_elsewhere_reads_home_and_the_item_page_again() {
        let shown = Shown {
            home: true,
            item: Some(vec![movie("1")]),
            ..nothing_shown()
        };
        assert_eq!(refresh_for_watch(&shown), [Refresh::Home, Refresh::Item]);
    }

    #[test]
    fn watch_state_changed_elsewhere_reads_nothing_under_other_pages() {
        assert_eq!(refresh_for_watch(&nothing_shown()), []);
    }

    #[test]
    fn a_change_to_the_shown_playlist_reads_it_again() {
        let shown = Shown {
            playlist: Some("p1".into()),
            ..nothing_shown()
        };
        let read = CatalogKey::Playlist {
            id: "p1".into(),
            offset: 0,
            limit: 200,
        };
        assert_eq!(
            refresh_for(&read, &shown),
            Some(Refresh::Playlist("p1".into()))
        );
    }

    #[test]
    fn a_change_to_a_playlist_not_shown_reads_nothing() {
        let shown = Shown {
            playlist: Some("p1".into()),
            ..nothing_shown()
        };
        let read = CatalogKey::Playlist {
            id: "p2".into(),
            offset: 0,
            limit: 200,
        };
        assert_eq!(refresh_for(&read, &shown), None);
    }

    fn page_of_movies(order: &str) -> CatalogKey {
        CatalogKey::Items {
            library: LibraryId::new(spoolframe_types::Namespace::Plex, "movies").unwrap(),
            offset: 100,
            limit: 100,
            order: order.into(),
        }
    }

    #[test]
    fn a_change_to_a_plain_library_page_fetches_it_again() {
        assert_eq!(
            refresh_for(&page_of_movies(""), &nothing_shown()),
            Some(Refresh::LibraryPage(
                LibraryId::new(spoolframe_types::Namespace::Plex, "movies").unwrap(),
                100
            ))
        );
    }

    /// The SDK words a page's order its own way, so any order is a page
    /// the grids may hold: it is read again for its own library.
    #[test]
    fn a_change_to_a_sorted_or_filtered_library_page_reads_that_library_s_pages() {
        let sorted = page_of_movies(r#"[{"key":"added","descending":true},null]"#);
        let filtered = page_of_movies(r#"[null,{"genres":["Drama"]}]"#);
        let movies = LibraryId::new(spoolframe_types::Namespace::Plex, "movies").unwrap();
        assert_eq!(
            (
                refresh_for(&sorted, &nothing_shown()),
                refresh_for(&filtered, &nothing_shown())
            ),
            (
                Some(Refresh::LibraryPage(movies.clone(), 100)),
                Some(Refresh::LibraryPage(movies, 100))
            )
        );
    }

    /// Started in a quarter of an ultrawide, where the pane collapses,
    /// then moved to a wider screen: libadwaita shows a split view's
    /// sidebar when it stops being collapsed, and the empty Filters pane
    /// took the right of Home. Only Filters shows it.
    #[test]
    #[ignore = "needs a display"]
    fn widening_the_window_does_not_open_the_filters_pane() {
        gtk::init().unwrap();
        let pane = filters_pane(&gtk::Box::new(gtk::Orientation::Vertical, 0));
        pane.set_collapsed(true);
        pane.set_collapsed(false);
        assert!(!pane.shows_sidebar());
    }

    /// The window's layers, with a library ("Movies") as the panel's root.
    fn movies_layers() -> Layers {
        gtk::init().unwrap();
        adw::init().unwrap();
        let blank = |title: &str| {
            adw::NavigationPage::builder()
                .title(title)
                .child(&gtk::Label::new(None))
                .build()
        };
        Layers::new(&blank("Spoolframe"), &blank("Movies"))
    }

    /// Playlist `id`'s page as the click pushes it, before its entries.
    fn opening(layers: &Layers, id: &str, place: PlaylistPlace) -> OpeningPlaylist {
        let body = adw::Bin::builder().child(&playlists::loading(id)).build();
        let page = pages::page(id, &body);
        page.set_tag(Some(PLAYLIST_TAG));
        push_playlist(layers, &page, place);
        OpeningPlaylist {
            id: id.into(),
            body,
            page,
            place,
        }
    }

    #[test]
    #[ignore = "needs a display"]
    fn a_pinned_playlist_s_page_shows_before_it_loads() {
        let layers = movies_layers();
        let heists = opening(&layers, "Heists", PlaylistPlace::Library);
        assert!(layers.on_top(&heists.page) && opening_shown(&layers, &heists));
    }

    #[test]
    #[ignore = "needs a display"]
    fn a_playlist_gone_back_from_while_it_loads_is_not_filled() {
        let layers = movies_layers();
        let heists = opening(&layers, "Heists", PlaylistPlace::Library);
        layers.to_root();
        assert!(!opening_shown(&layers, &heists));
    }

    #[test]
    #[ignore = "needs a display"]
    fn the_next_pinned_playlist_takes_the_loading_one_s_place() {
        let layers = movies_layers();
        let heists = opening(&layers, "Heists", PlaylistPlace::Library);
        heists.page.set_tag(None);
        let road_trip = opening(&layers, "Road trip", PlaylistPlace::Library);
        // One playlist page over the library, not one over the other.
        assert_eq!(
            layers.stack.previous_page(&road_trip.page),
            Some(layers.root_page.clone())
        );
    }

    #[test]
    #[ignore = "needs a display"]
    fn an_item_opened_from_a_library_keeps_the_sidebar_beside_it() {
        let layers = movies_layers();
        let item = pages::page("Alien", &gtk::Label::new(None));
        layers.push(&item);
        // On top of the panel, and the window's stack still on the split
        // view, sidebar and all.
        assert!(layers.on_top(&item));
    }

    #[test]
    #[ignore = "needs a display"]
    fn the_player_covers_the_sidebar_too() {
        let layers = movies_layers();
        layers.push(&pages::page("Alien", &gtk::Label::new(None)));
        let player = adw::NavigationPage::builder()
            .title("Alien")
            .tag(PLAYER_TAG)
            .child(&gtk::Label::new(None))
            .build();
        layers.cover(&player);
        assert_eq!(layers.window_stack.visible_page(), Some(player));
    }

    #[test]
    #[ignore = "needs a display"]
    fn the_mini_bar_hides_under_the_player() {
        let layers = movies_layers();
        let bar = gtk::Revealer::new();
        layers.hide_under_player(&bar);
        let player = adw::NavigationPage::builder()
            .title("Alien")
            .tag(PLAYER_TAG)
            .child(&gtk::Label::new(None))
            .build();
        layers.cover(&player);
        assert!(!bar.is_visible());
    }

    #[test]
    #[ignore = "needs a display"]
    fn the_mini_bar_stays_under_an_item_page() {
        let layers = movies_layers();
        let bar = gtk::Revealer::new();
        layers.hide_under_player(&bar);
        layers.cover(
            &adw::NavigationPage::builder()
                .title("Alien")
                .tag(PLAYER_TAG)
                .child(&gtk::Label::new(None))
                .build(),
        );
        layers.close_player();
        layers.push(&pages::page("Alien", &gtk::Label::new(None)));
        assert!(bar.is_visible());
    }

    #[test]
    #[ignore = "needs a display"]
    fn a_sidebar_choice_over_an_item_page_shows_its_root() {
        let layers = movies_layers();
        layers.push(&pages::page("Alien", &gtk::Label::new(None)));
        layers.push(&pages::page("Sigourney Weaver", &gtk::Label::new(None)));
        layers.to_root();
        assert!(layers.on_top(&layers.root_page));
    }

    #[test]
    #[ignore = "needs a display"]
    fn an_item_page_in_the_panel_trails_from_the_libraries_title() {
        let layers = movies_layers();
        layers.push(&pages::page("Alien", &gtk::Label::new(None)));
        let person = pages::page("Sigourney Weaver", &gtk::Label::new(None));
        layers.push(&person);
        assert_eq!(
            crate::breadcrumbs::probe::shown(&person),
            ["Movies", "Alien", "Sigourney Weaver"]
        );
    }

    #[test]
    fn a_secret_never_prints() {
        let shown = format!("{:?}", Msg::Unlock(Secret("1234".into())));
        assert!(!shown.contains("1234"), "{shown}");
    }
}
