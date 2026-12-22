//! What is playing, apart from any window onto it (P1-16). A backend
//! ([`crate::playback_backend`]) reads the server's file through a reader,
//! or a download's file on this computer (PX-38), and draws the picture.
//! The playlist, the track choices and the progress reports live here:
//! this is the controller, and it names no engine's own types.
//!
//! The app owns one [`Playback`] at a time, and views attach to it: the
//! full player page, and the bar along the bottom of the window when the
//! player is minimized. Closing the page by minimizing keeps playing;
//! dropping the playback stops it. A view subscribes to [`Change`]s and is
//! told the current state at once, so a view made mid-play shows what is
//! playing straight away.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::glib;
use spoolframe_client_sdk::queue::Previous;
use spoolframe_client_sdk::tracks::{self, StreamPicks, SubtitleHandling};
use spoolframe_client_sdk::{
    LocalController, LocalSpawn, PlaybackController, PlaybackDriver, PlayerSession, SdkError,
};
use spoolframe_client_sdk::{MarkerAction, MarkerOffer, MarkerTracker, Markers};
use spoolframe_client_sdk::{PlaybackOptions, PlayerState};
use spoolframe_client_sdk::{PlaylistCursor, UpNext as PlaylistUpNext, UpNextNote};
use spoolframe_linux_core::backend::{
    BackendError, Client, ConnectionState, DownloadPhase, EntryId, LocalDownload, Marker,
    PlaySettings, PlaybackPlan, PlaylistEntry, PlaylistNext, Selection, Session, SubtitleTiming,
};
use spoolframe_linux_core::playback::{self as managed, ManagedPlayback};
use spoolframe_linux_core::playlists::{Advance, Playing};
use spoolframe_linux_core::progressive::ProgressiveReader;
use spoolframe_linux_core::reader::{self, ByteSource, MediaReader, Spawn};
use spoolframe_linux_core::sdk::backend_error;
use spoolframe_protocol::ConvertedVideo;
use spoolframe_types::Delivery;
use spoolframe_types::{Album, Item, MediaId, MediaTracks, SubtitleFormat};

use crate::playback_backend::{
    self as engine, BackendEvent, BackendState, ErrorCategory, LoadRequest, MediaInfo, MediaKind,
    MediaSource, PlaybackBackend, SourceNotice, SubtitleReadiness, TrackId,
};
use crate::queue::{Queue, Queued};
use crate::subtitle_file as external_subtitle;
pub use spoolframe_linux_core::backend::Repeat;

/// Readies the chosen engine ([`crate::playback_backend::chosen`]): call
/// once, after GTK is up, before any playback is built or the
/// capabilities are read. A GStreamer engine's takes the demuxers and
/// decoders the app never needs out of the registry and registers its
/// sink and the spoolframe:// source.
pub fn init() -> anyhow::Result<()> {
    engine::chosen().init()
}

/// What to play: items of one session, from one of them. A movie or an
/// episode is a list of one; an album is its tracks. That is the context;
/// `queued` is the play queue (P1-23), carried from the playback before.
pub struct Playlist {
    pub session: Arc<dyn Session>,
    pub items: Vec<Item>,
    pub index: usize,
    pub queued: Vec<Queued>,
    /// Where to start the first item; later items start at the beginning.
    pub from: Option<Duration>,
    /// The tracks picked for the first item; `None` lets the server choose
    /// from the user's preferences (later items always do).
    pub selection: Option<Selection>,
    /// The first item's track list, to map the tracks onto the file's
    /// streams; fetched when not given.
    pub tracks: Option<MediaTracks>,
    /// The album the tracks are from, for its cover and name.
    pub album: Option<Album>,
    /// The quality the viewer chose (P6-06), for every item it plays
    /// until they choose again.
    pub quality: spoolframe_client_sdk::PlaybackQuality,
    /// What the screen shows (PGPU-06), told with every start.
    pub display: Option<spoolframe_types::DisplayCapabilities>,
    /// The server's playlist (PX-40) the item is from: what follows it is
    /// the server's next entry. Its settings are those it was started
    /// with: shuffle and repeat are the playlist's from the first song.
    pub from_playlist: Option<crate::saved_queue::PlaylistResume>,
}

/// A film or an episode downloaded to this computer (PX-38), played from
/// its file with no server: what it is, where the file is, and the client
/// that keeps where the user got to in it until the server hears it.
pub struct LocalItem {
    /// The download's key, for the client's calls.
    pub key: String,
    pub item: Item,
    /// The file, as a `file://` URL.
    pub file_url: String,
    pub markers: Vec<Marker>,
    /// The tracks the file holds, in its order (see
    /// `LocalDownload::file_tracks`).
    pub tracks: MediaTracks,
    pub client: Arc<dyn Client>,
}

impl LocalItem {
    /// `download`'s file to play, once it is all here.
    pub fn of(download: &LocalDownload, client: Arc<dyn Client>) -> Option<Self> {
        if download.phase != DownloadPhase::Done {
            return None;
        }
        Some(Self {
            key: download.key.clone(),
            item: download.item.clone(),
            file_url: download.file_url.clone()?,
            markers: download.markers.clone(),
            tracks: download.file_tracks(),
            client,
        })
    }
}

/// How the first item starts: see [`Playlist`].
struct Start {
    from: Option<Duration>,
    selection: Option<Selection>,
    tracks: Option<MediaTracks>,
    quality: spoolframe_client_sdk::PlaybackQuality,
    display: Option<spoolframe_types::DisplayCapabilities>,
}

/// What a view hears from the playback.
pub enum Change<'a> {
    /// A new item started (or the view just attached).
    Item(&'a Item),
    /// The server is being asked to start the item, or its file opened.
    Starting,
    /// The item waits for its subtitle, which the server is still reading
    /// from the file (OCR can take a minute); it opens once it has it.
    WaitingForSubtitles,
    Playing(bool),
    Position {
        at: Duration,
        length: Duration,
    },
    /// The file's streams, as the backend knows them so far.
    MediaInfo(&'a MediaInfo),
    /// The current load's first picture is on screen: what ends a start's
    /// wait. Once a load, and never a retired load's, so an old frame,
    /// a cover or an empty surface does not end a new start.
    FirstFrame,
    /// Under 100 while the read-ahead catches up after running dry.
    Buffering(i32),
    Failed(&'a str),
    Volume(f64),
    Muted(bool),
    /// Shuffle and repeat, as set now.
    Modes {
        shuffle: bool,
        repeat: Repeat,
    },
    /// What plays next changed: the queue, or the context's order.
    Queue,
    /// A queued item could not play and was passed over; what to tell
    /// the user.
    Skipped(&'a str),
    /// An audio or subtitle track could not be picked, at the start or
    /// from the menu; what to tell the user.
    TrackFailed(&'a str),
    /// An audio track was picked from the menu, and plays now: the
    /// streams are the same, so no media info says so.
    AudioPicked,
    /// The button over the video from the item's markers (P2-10), or
    /// none.
    Offer(Option<MarkerOffer>),
    /// The intro was skipped by itself; [`Playback::undo_intro_skip`]
    /// goes back.
    IntroSkipped,
    /// The server's admin stopped this playback (P3-15): nothing plays it
    /// again; the player closes.
    Stopped,
    /// The session ended under it (signed out elsewhere, or the password
    /// changed): back to "Who's watching".
    SignedOut,
    /// The server's playlist played to its end (PX-40); it plays no more.
    PlaylistFinished(&'a Playing),
    /// The visualizer failed and is off: the cover shows again.
    VisualizerStopped,
}

/// Where what plays after the current item comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextFrom {
    /// The queue or the context has it.
    Here,
    /// The server's playlist: asked for when it is needed, since asking
    /// moves the user's place there on.
    Playlist,
    Nothing,
}

/// Whatever is queued or ahead in the context plays first; then the
/// playlist, if one is being played.
fn next_from(here: bool, playlist: bool) -> NextFrom {
    match (here, playlist) {
        (true, _) => NextFrom::Here,
        (false, true) => NextFrom::Playlist,
        (false, false) => NextFrom::Nothing,
    }
}

/// What plays after the current item, for "Up next".
pub struct UpNext {
    /// The hand-added items, in the order they play.
    pub queued: Vec<Queued>,
    /// What follows the queue, each part under its heading: the rest of
    /// the context, then the server's playlist's next entries.
    pub ahead: Vec<Ahead>,
}

/// A part of [`UpNext`] after the queue.
pub struct Ahead {
    /// "Next from <album>", "In <playlist> · Shuffle on".
    pub heading: String,
    /// The album its items are from, for their covers and artists.
    pub album: Option<Album>,
    pub entries: Vec<(Place, Item)>,
    /// A dim line under them, or none: why no songs are named, or that
    /// the one named plays again.
    pub note: Option<&'static str>,
}

/// Where an item of [`Ahead`] is, for [`Playback::play_ahead`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The context's item at this position in its play order.
    Context(usize),
    /// The server's playlist's entry.
    Playlist(EntryId),
}

/// The server's playlist being played (PX-40): what is its alone, gone
/// together once the playlist no longer says what follows.
struct PlaylistContext {
    /// Which playlist, and the entry playing.
    playing: Playing,
    /// Its shuffle, repeat and skip watched; `None` until known (the
    /// cursor's start reads them).
    modes: Option<PlaySettings>,
    /// The SDK's cursor on it, from the entry playing; `None` until the
    /// first call in [`Playback::playlist_calls`] starts it.
    cursor: Option<Arc<PlaylistCursor>>,
    /// What the cursor last said plays after the entry playing; `None`
    /// until read.
    up_next: Option<PlaylistUpNext>,
}

type Listener = Box<dyn Fn(&Change) -> bool>;

thread_local! {
    /// Every playback started, for `shutdown`.
    static LIVE: RefCell<Vec<Weak<Playback>>> = const { RefCell::new(Vec::new()) };
}

/// Stops every playback still alive. Call once the app's main loop has
/// returned, before the process exits. Relm4 does not drop the app's
/// state at quit, so a playback it holds would otherwise keep its GL
/// context and GStreamer threads into the exit handlers, where libEGL's
/// teardown then crashed on them (a segfault on quitting mid-play).
///
/// It waits, up to [`SHUTDOWN_WAIT`], for the last progress report and a
/// converted playback's stop to reach the server: spawned and left, they
/// were cancelled when the process exited, so the position was lost and
/// the server's ffmpeg ran until its handle idled out.
pub fn shutdown() {
    let live = LIVE.with(|live| std::mem::take(&mut *live.borrow_mut()));
    let finals: Vec<_> = live
        .iter()
        .filter_map(Weak::upgrade)
        .flat_map(|playback| playback.stop_waitable())
        .collect();
    if finals.is_empty() {
        return;
    }
    let waited = glib::MainContext::default().block_on(glib::future_with_timeout(
        SHUTDOWN_WAIT,
        async move {
            for call in finals {
                let _ = call.await;
            }
        },
    ));
    if waited.is_err() {
        tracing::warn!("the server did not hear the last progress before quitting");
    }
}

/// How long quitting waits for the last calls to the server.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// How long a resume waits for the overlay to draw its external subtitle
/// before it seeks anyway (see `Playback::resume_waits_for_subtitle`).
const SUBTITLE_DRAWN_WAIT: Duration = Duration::from_secs(3);

/// How near its target a position says a seek has landed: the SDK's
/// `SEEK_LANDED` (spoolframe-client-sdk `managed/seek_gate.rs`), which it
/// does not export. A resume said to land short is read again once a
/// position comes past its target, but no farther past than this (see
/// `ShortLanding::landed_at`).
const SEEK_LANDED: Duration = Duration::from_secs(2);

/// How far past a seek's target a position must have played on to show
/// the seek landed. Mid-seek, an engine reports the new segment's start,
/// the target itself, before any data flows; a quarter second on, video
/// has played, so no seek is still in flight (see `ShortLanding::landed_at`).
const PLAYED_ON_PAST: Duration = Duration::from_millis(250);

/// How long a video item may take to show its first picture, or a song
/// to play on from where it started, before its start is taken as
/// stalled and made again, once.
const START_STALL_WAIT: Duration = Duration::from_secs(10);

/// How many [`START_STALL_WAIT`]s more a start may wait on a fetch still
/// out with no byte of it in: a reader's block is 8 MiB, which a slow
/// link takes longer than one wait to bring, but a fetch that never comes
/// back is a stall too.
const START_STALL_FETCH_WAITS: u32 = 3;

/// How many times a [`START_STALL_WAIT`] the stall's watch looks whether
/// the start moved on: the wait runs from the last time it did.
const START_STALL_LOOKS: u32 = 5;

/// What shows a start still on its way, compared from one wait of the
/// stall's watch to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
struct StartProgress {
    /// Readers the engine was given for the item: a re-plan's new one
    /// starts over.
    loads: u64,
    /// The engine's buffering, as it last said.
    buffering: Option<i32>,
    /// The bytes the reader has ready.
    ready_bytes: Option<u64>,
}

impl StartProgress {
    /// Whether the start moved on since `before`. Its first reader, given
    /// after the watch began, is no progress of its own.
    fn moved_since(&self, before: &Self) -> bool {
        (before.loads > 0 && self.loads != before.loads)
            || self.buffering != before.buffering
            || self.ready_bytes != before.ready_bytes
    }
}

/// How long a start waits for a subtitle the server is still reading
/// before it plays without it, and says so. Reading a bitmap track as
/// text (OCR) can take the server a minute, so a minute is no sign of
/// trouble; a film sat on "Waiting for subtitles" for two with no end in
/// sight. The viewer can choose not to wait sooner: the player offers it
/// (`player::OFFER_TO_SKIP_SUBTITLES_AFTER`).
const SUBTITLE_GIVE_UP: Duration = Duration::from_secs(120);

/// What a start that gave up waiting for its subtitle tells the user.
pub const SUBTITLES_TOOK_TOO_LONG: &str = "Subtitles took too long; playing without them";

/// How long the playback waits for what may never come; the constants,
/// but for the tests, which cannot wait minutes.
#[derive(Clone, Copy, Debug)]
struct Waits {
    /// [`SUBTITLE_GIVE_UP`].
    subtitles: Duration,
    /// [`START_STALL_WAIT`].
    start_stall: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            subtitles: SUBTITLE_GIVE_UP,
            start_stall: START_STALL_WAIT,
        }
    }
}

/// How a start's wait for its subtitle ended.
enum SubtitleWait {
    Arrived(Result<(SubtitleFormat, Vec<u8>), String>),
    /// The viewer chose to play without it.
    NotWanted,
    /// [`Waits::subtitles`] passed.
    TookTooLong,
}

/// What a failed pick tells the user.
pub const SUBTITLES_FAILED: &str = "Couldn't turn on subtitles";
pub const AUDIO_FAILED: &str = "Couldn't switch the audio track";
pub const QUALITY_FAILED: &str = "Couldn't change the quality";

/// How often a download's place is kept while it plays, as the SDK
/// reports a server playback's ([`ManagedPlayback::PROGRESS_EVERY`]).
const PROGRESS_EVERY: u32 = 10;

/// Told each volume the user chooses ([`Playback::keep_volume`]).
type VolumeChosen = Box<dyn Fn(f64)>;

pub struct Playback {
    /// The engine and what it plays through; nothing else touches them.
    backend: Box<dyn PlaybackBackend>,
    /// The server's session it plays from; `None` for a download, which
    /// plays with no server, and has none of what needs one (subtitle
    /// search and timing, quality, the show's next episode, playlists).
    session: Option<Arc<dyn Session>>,
    /// The server playbacks of [`Self::session`], started, replaced and
    /// ended in the order asked: a start the next one overtook never
    /// plays. `None` for a download.
    player: Option<PlayerSession>,
    /// The download playing (PX-38), in place of the server's file: its
    /// place goes to the client, which sends it to the server later.
    local: Option<LocalItem>,
    /// What plays, and what plays next.
    queue: RefCell<Queue>,
    /// The item playing, and everything that is its alone; `None` once
    /// stopped.
    current: RefCell<Option<Rc<Current>>>,
    /// The user paused (and has not played since): a reader read anew
    /// stays paused too. A converted restart's is the controller's.
    held: Cell<bool>,
    /// Whether the current item plays once ready. False for a queue
    /// restored at start-up, which waits, paused, for Play.
    autoplay: Cell<bool>,
    /// Skip intros without asking (Preferences → Playback).
    skip_intros: Cell<bool>,
    /// Whether subtitles show; see [`crate::tracks::menu`].
    subtitles_on: Rc<Cell<bool>>,
    /// The item last started again after its start stalled: a second
    /// stall of it fails it rather than looping.
    restarted_for: RefCell<Option<MediaId>>,
    waits: Cell<Waits>,
    /// The quality the viewer chose (P6-06): each item starts with it.
    quality: Cell<spoolframe_client_sdk::PlaybackQuality>,
    /// What the screen shows (PGPU-06): each item starts with it.
    display: RefCell<Option<spoolframe_types::DisplayCapabilities>>,
    playing: Cell<bool>,
    position: Cell<Duration>,
    length: Cell<Duration>,
    stopped: Cell<bool>,
    /// The SDK controllers' futures on the main loop, dropped when it stops
    /// ([`LocalTasks`]).
    local_tasks: LocalTasks,
    /// The mute a resume waiting for its subtitle put on (see
    /// [`Self::resume_waits_for_subtitle`]): the mute to give back, and the
    /// load whose wait gives it. Kept here, not on the item, so leaving the
    /// item before the wait ends still gives it back; the user's own mute
    /// clears it.
    muted_for_subtitle: Cell<Option<(bool, engine::LoadId)>>,
    /// Told each volume the user chooses, to keep it for the next
    /// playback ([`Self::keep_volume`]).
    volume_chosen: RefCell<Option<VolumeChosen>>,
    listeners: RefCell<Vec<Listener>>,
    /// The server's playlist being played; `None` while what plays
    /// follows the queue and the context alone.
    playlist: RefCell<Option<PlaylistContext>>,
    /// The reads of what comes up, in [`Self::playlist_calls`]: only the
    /// last one asked for is sent.
    upcoming_reads: Latest,
    /// The playlist cursor's calls, in the order asked: the cursor runs
    /// them in turn too, but each here reads the entry and the modes as
    /// it is sent, after the calls before it have moved them.
    playlist_calls: Serial,
    /// A save of the modes is queued in [`Self::playlist_calls`] and not
    /// yet sent: a change meanwhile is sent with it.
    saving_modes: Cell<bool>,
    /// Its next entry is being asked for: once at a time.
    asking_playlist: Cell<bool>,
    /// Itself, for callbacks that outlive a borrow (the track menu's).
    me: Weak<Self>,
    /// A download's places and its watched mark, in order. Apart from
    /// [`Self::playlist_calls`]: neither waits on the other.
    progress_calls: Serial,
    /// The server's name, as Search for subtitles says it (PX-02).
    server_name: RefCell<String>,
    /// The servers a paired item plays from (P8-04), by name.
    servers: RefCell<Option<Rc<crate::federation::Servers>>>,
    /// The item failed because the server could not be reached: it starts
    /// again by itself once the connection is back.
    waiting_for_server: Cell<bool>,
    /// The connection to the server it plays from, as last heard, and the
    /// task that follows it ([`Self::follow_connection`]).
    connection: RefCell<Option<ConnectionFollow>>,
}

/// [`Playback::follow_connection`]'s state.
struct ConnectionFollow {
    state: Rc<RefCell<ConnectionState>>,
    task: glib::JoinHandle<()>,
}

impl Drop for ConnectionFollow {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What belongs to the item playing now, and lives exactly as long as it
/// plays: moving on builds a new one. Work in flight holds it weakly, so
/// an answer for an item already left finds nothing and is dropped; where
/// it is within the item (restarting, seeking) is its [`Control`]'s.
struct Current {
    item: Item,
    /// The catalog's length: a converted output's own is unknown while it
    /// is encoded.
    catalog_length: Option<Duration>,
    /// The tracks to ask the server for; `None` lets it choose.
    requested: Option<Selection>,
    /// When the item was asked for, for the timings in the log.
    asked: Instant,
    /// Whether the first picture has been logged.
    pictured: Cell<bool>,
    /// The first position the engine told of the item, and whether one
    /// since has moved from it: a song's start did not stall.
    first_position: Cell<Option<Duration>>,
    played_on: Cell<bool>,
    /// The engine's buffering, as it last said, for the stall's watch.
    buffering: Cell<Option<i32>>,
    /// Where it was asked to start: where a retry starts it when it failed
    /// before it told a position.
    started_from: Cell<Option<Duration>>,
    /// The SDK's controller of the item, once it plays; `None` while the
    /// server is asked.
    control: RefCell<Option<Control>>,
    /// Readers the backend was given for the item: the first, then one per
    /// converted restart, re-plan or read anew.
    loads: Cell<u64>,
    /// A seek the app makes once the length is known: a download's
    /// resume, or a reader read anew. A server playback's own resume is
    /// its controller's.
    resume: Cell<Option<Duration>>,
    /// A direct play's resume seek, the controller's, is still to go out
    /// once the length is known.
    resuming: Cell<bool>,
    /// The load whose resume waits for the overlay to draw the external
    /// subtitle (see [`Playback::resume_waits_for_subtitle`]). A new
    /// reader of the item waits for its own.
    waiting_for_subtitle: Cell<Option<engine::LoadId>>,
    /// Whether the resume's subtitle is to be read again, and when.
    reread: Cell<Reread>,
    /// The playback the server opened, for its subtitle.
    managed: RefCell<Option<ManagedPlayback>>,
    /// How the server plays the item, for the diagnostics.
    plan: RefCell<Option<PlaybackPlan>>,
    track_list: RefCell<Option<MediaTracks>>,
    /// The tracks that play, to pick once the file's streams are known.
    pending: Cell<Option<Selection>>,
    /// The tracks that play, as asked or as the server chose: what a
    /// change of subtitle track keeps the audio of.
    selected: Cell<Option<Selection>>,
    media_info: RefCell<Option<MediaInfo>>,
    /// The markers' button, as the controller's tracker last said.
    marked: Cell<Option<MarkerOffer>>,
    /// Up next is due, as the tracker last said: the app has no card for
    /// it, so Next shows in its place.
    up_next: Cell<bool>,
    /// The button over the video now: emitted only when it changes.
    offered: Cell<Option<MarkerOffer>>,
    /// A download played to its end and marked watched: where it stops
    /// now is not a place to resume from, until a seek back into it.
    ended: Cell<bool>,
    /// The player has played or sought in it: its pauses are the
    /// viewer's, for the server's playback ([`Playback::tell_player`]).
    told: Cell<bool>,
    /// An external subtitle, written where the engine can open it.
    subtitle_file: RefCell<Option<PathBuf>>,
    /// External subtitles handed to the engine as it played, not with its
    /// file: on the GStreamer engines each restarts it, and seeks back to
    /// where it was.
    subtitles_mid_play: Cell<u32>,
    /// The engine's errors blamed on the external subtitle.
    subtitle_failures: Cell<u32>,
    /// "Subtitles not shown" was said: it is said once for an item.
    subtitle_told: Cell<bool>,
    /// While the start waits for its subtitle: sent to, it plays without
    /// it ([`Playback::play_without_subtitles`]).
    subtitle_wait: RefCell<Option<tokio::sync::oneshot::Sender<()>>>,
    /// The engine's loads of this item, each reader's: a track pick is
    /// made from one of their lists, or from another item's.
    load_ids: RefCell<Vec<engine::LoadId>>,
    failure: RefCell<Option<String>>,
}

/// Whether the resume's subtitle is read again from where its seek went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reread {
    No,
    /// The resume's seek went out after the subtitle was picked from the
    /// start: once it lands, the subtitle is read again from there. Picked
    /// during the warm-up, playbin3 (the GStreamer engines') had read it
    /// from its start, and the seek does not always reach its source: cues
    /// came from 0:00.
    AfterLanding,
    /// The resume's seek, when the engine said it was done before it landed:
    /// the read again waits for the player to play, or for a position
    /// played on just past where it went.
    OncePlayedOn(ShortLanding),
}

/// A resume's seek the engine said was done before it landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShortLanding {
    /// Where the seek went.
    to: Duration,
    /// Where the engine said it landed: where playback still was.
    said: Duration,
}

impl ShortLanding {
    /// Whether a position at `at` shows the seek landed: played on past
    /// where it went ([`PLAYED_ON_PAST`]), but no farther than a seek's
    /// landing may be off ([`SEEK_LANDED`]). A position at the target
    /// does not: mid-seek, an engine reports the new segment's start
    /// without moving. Nor does the position the engine said, where
    /// playback still was.
    fn landed_at(&self, at: Duration) -> bool {
        at != self.said && at >= self.to + PLAYED_ON_PAST && at <= self.to + SEEK_LANDED
    }
}

/// The SDK's controller of the item playing: of the server's playback,
/// which restarts a converted encode on a seek (P2-06) and follows a
/// re-plan, or of a download's file (PX-38). Each follows the item's
/// markers (P2-10) and holds a seek's target until it lands.
///
/// A converted restart plays the new encode from its start with a new
/// reader: on GStreamer, matroskademux does not pass a time seek up to
/// a source it cannot seek in bytes (checked with a spike), and each
/// encode is a fresh live stream without an index. The output keeps the
/// film's own
/// time (the server's -copyts), but the engine's positions in it start at
/// 0: the backend adds where it starts back (see "Time" in
/// [`crate::playback_backend`]).
enum Control {
    Server(PlaybackController),
    /// Boxed: it holds its markers itself, the server's behind an `Rc`.
    Local(Box<LocalController>),
}

impl Control {
    /// Whether a converted restart is under way: the engine's positions
    /// are the old encode's.
    fn restarting(&self) -> bool {
        matches!(self, Self::Server(c) if c.restarting())
    }

    fn seek(&self, to: Duration) {
        match self {
            Self::Server(c) => c.seek_coalesced(to),
            Self::Local(c) => c.seek_to(to),
        }
    }

    fn length_known(&self, length: Duration) {
        match self {
            Self::Server(c) => c.length_known(length),
            Self::Local(c) => c.length_known(length),
        }
    }

    fn seek_done(&self) {
        match self {
            Self::Server(c) => c.seek_done(),
            Self::Local(c) => c.seek_done(),
        }
    }

    /// What the markers say at `at`; an intro skipped by itself is sought
    /// by the controller.
    fn on_position(&self, at: Duration, has_next: bool, auto_skip: bool) -> Vec<MarkerAction> {
        match self {
            Self::Server(c) => {
                c.set_has_next(has_next);
                c.set_auto_skip(auto_skip);
                c.on_position(at)
            }
            Self::Local(c) => {
                c.set_has_next(has_next);
                c.set_auto_skip(auto_skip);
                c.on_position(at)
            }
        }
    }

    /// Where views show the player at `at`: a seek's target while it is
    /// in flight.
    fn position(&self, at: Duration) -> Duration {
        match self {
            Self::Server(c) => c.position(at),
            Self::Local(c) => c.position(at),
        }
    }

    fn undoable(&self) -> bool {
        match self {
            Self::Server(c) => c.undoable(),
            Self::Local(c) => c.undoable(),
        }
    }

    /// Back into the intro skipped by itself: where, or `None` with none
    /// to undo.
    fn undo_skip(&self) -> Option<Duration> {
        match self {
            Self::Server(c) => c.undo_skip(),
            Self::Local(c) => c.undo_skip(),
        }
    }

    fn set_auto_skip(&self, on: bool) {
        match self {
            Self::Server(c) => c.set_auto_skip(on),
            Self::Local(c) => c.set_auto_skip(on),
        }
    }
}

/// The backend, as the controller of one server playback drives it: only
/// while that item is the one playing.
struct Driver {
    playback: Weak<Playback>,
    current: Weak<Current>,
}

impl Driver {
    fn playing(&self) -> Option<(Rc<Playback>, Rc<Current>)> {
        let (playback, current) = (self.playback.upgrade()?, self.current.upgrade()?);
        playback.is_current(&current).then_some((playback, current))
    }

    /// The same, once the backend has a reader of it.
    fn loaded(&self) -> Option<(Rc<Playback>, Rc<Current>)> {
        self.playing()
            .filter(|(_, current)| current.loads.get() > 0)
    }
}

impl PlaybackDriver for Driver {
    fn load(&self, next: spoolframe_client_sdk::Playback, resume: Option<Duration>) {
        if let Some((playback, current)) = self.playing() {
            playback.load(&current, next, resume);
        }
    }

    fn play(&self) {
        if let Some((playback, _)) = self.loaded() {
            playback.backend.play();
        }
    }

    fn pause(&self) {
        if let Some((playback, _)) = self.loaded() {
            playback.backend.pause();
        }
    }

    fn seek(&self, to: Duration) {
        if let Some((playback, _)) = self.loaded() {
            playback.seek_file(to);
        }
    }

    fn stop_and_wait(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        let Some((playback, _)) = self.playing() else {
            return Box::pin(std::future::ready(()));
        };
        let stopped = playback.backend.stop_and_wait();
        // The SDK goes on either way; a stop the engine never carried out
        // is said, not taken for done.
        Box::pin(async move {
            if let Err(error) = stopped.await {
                tracing::warn!(%error, "the engine did not say it had stopped");
            }
        })
    }

    fn failed(&self, error: SdkError) {
        if let Some((playback, _)) = self.playing() {
            match unreachable(&error) {
                true => playback.lost_server(),
                false => playback.failed(&backend_error(error).to_string()),
            }
        }
    }
}

/// The SDK controllers' own work, run on the main loop beside the
/// backend's events (their timers run on the playback's runtime), and
/// held here so that a stop drops it, on the main thread.
///
/// Left to end on its own, it ends on the runtime: one of these futures
/// waits on the server playback's changes, a tokio watch, until the
/// playback is gone, and the session's end drops the playback there
/// (`PlayerSession::end`). That wake, racing a main loop being freed (a
/// test's own), can drop the last hold on the future's glib task off its
/// thread, and glib aborts on a local future dropped off its thread.
#[derive(Default)]
struct LocalTasks(Rc<RefCell<Vec<Weak<LocalTask>>>>);

/// One of [`LocalTasks`]: its future, `None` once done or dropped, and
/// its glib task's waker, to end that task once the future is dropped.
#[derive(Default)]
struct LocalTask {
    future: RefCell<Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>>,
    waker: RefCell<Option<std::task::Waker>>,
    /// Dropped while it was being polled: it goes after the poll.
    dropped: Cell<bool>,
}

impl LocalTasks {
    /// Runs each future on the thread's main loop, held here.
    fn spawn(&self) -> LocalSpawn {
        let tasks = Rc::downgrade(&self.0);
        Rc::new(move |future| {
            let task = Rc::new(LocalTask {
                future: RefCell::new(Some(future)),
                ..LocalTask::default()
            });
            if let Some(tasks) = tasks.upgrade() {
                let mut tasks = tasks.borrow_mut();
                tasks.retain(|t| t.strong_count() > 0);
                tasks.push(Rc::downgrade(&task));
            }
            glib::spawn_future_local(std::future::poll_fn(move |cx| {
                let mut slot = task.future.borrow_mut();
                let Some(future) = slot.as_mut() else {
                    return std::task::Poll::Ready(());
                };
                let poll = future.as_mut().poll(cx);
                if poll.is_ready() || task.dropped.get() {
                    slot.take();
                    return std::task::Poll::Ready(());
                }
                task.waker.replace(Some(cx.waker().clone()));
                poll
            }));
        })
    }

    /// Drops every future still running, here, with whatever it waits on,
    /// and ends its glib task. One being polled now (a stop from inside
    /// it) goes once its poll returns, on this thread too.
    fn drop_all(&self) {
        let tasks = self.0.take();
        for task in tasks.iter().filter_map(Weak::upgrade) {
            task.dropped.set(true);
            let future = task.future.try_borrow_mut().ok().and_then(|mut f| f.take());
            drop(future);
            if let Some(waker) = task.waker.take() {
                waker.wake();
            }
        }
    }
}

impl Current {
    fn new(item: Item, requested: Option<Selection>, tracks: Option<MediaTracks>) -> Self {
        Self {
            catalog_length: crate::views::Facts::of(&item).length,
            item,
            requested,
            asked: Instant::now(),
            pictured: Cell::new(false),
            first_position: Cell::new(None),
            played_on: Cell::new(false),
            buffering: Cell::new(None),
            started_from: Cell::new(None),
            control: RefCell::new(None),
            loads: Cell::new(0),
            resume: Cell::new(None),
            resuming: Cell::new(false),
            waiting_for_subtitle: Cell::new(None),
            reread: Cell::new(Reread::No),
            managed: RefCell::new(None),
            plan: RefCell::new(None),
            track_list: RefCell::new(tracks),
            pending: Cell::new(None),
            selected: Cell::new(None),
            media_info: RefCell::new(None),
            marked: Cell::new(None),
            up_next: Cell::new(false),
            offered: Cell::new(None),
            ended: Cell::new(false),
            told: Cell::new(false),
            subtitle_file: RefCell::new(None),
            subtitles_mid_play: Cell::new(0),
            subtitle_failures: Cell::new(0),
            subtitle_told: Cell::new(false),
            subtitle_wait: RefCell::new(None),
            load_ids: RefCell::new(Vec::new()),
            failure: RefCell::new(None),
        }
    }

    fn is_converted(&self) -> bool {
        self.managed
            .borrow()
            .as_ref()
            .is_some_and(ManagedPlayback::is_converted)
    }

    /// Whether a converted restart is under way.
    fn restarting(&self) -> bool {
        self.control
            .borrow()
            .as_ref()
            .is_some_and(Control::restarting)
    }

    /// Whether the intro skipped by itself can still be undone, as its
    /// controller says.
    fn undoable(&self) -> bool {
        self.control
            .borrow()
            .as_ref()
            .is_some_and(Control::undoable)
    }

    /// Milliseconds since the item was asked for.
    fn since_asked(&self) -> u64 {
        self.asked.elapsed().as_millis() as u64
    }

    /// Another seek goes out (the viewer's, an intro skipped by itself):
    /// a resume's read again that waited for the player to play waits for
    /// this seek's own landing instead (see [`Playback::seek_done`]).
    /// Read again on Play, it went back to the resume, and out while this
    /// seek was still in flight.
    fn seek_goes_out(&self) {
        if let Reread::OncePlayedOn(_) = self.reread.get() {
            self.reread.set(Reread::AfterLanding);
        }
    }
}

/// The button over the video: the markers', else Next once Up next is
/// due, as the app has no Up next card. Without it an episode with no
/// credits marker running to its end (most of Plex's) offered nothing
/// and went on to the next by itself.
fn shown_offer(marked: Option<MarkerOffer>, up_next: bool) -> Option<MarkerOffer> {
    marked.or(up_next.then_some(MarkerOffer::Next))
}

impl Drop for Current {
    fn drop(&mut self) {
        if let Some(path) = self.subtitle_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// How many of the playlist's entries after the one playing Up next shows
/// at most: All is the whole library, and each shown is a row built anew
/// on every change.
pub const PREVIEW_AHEAD: usize = 50;

/// Calls of which only the last one asked for is needed: each asked for
/// gets a number, and one that is no longer the last is not sent.
#[derive(Default)]
struct Latest(Cell<u64>);

impl Latest {
    /// A new call's number: it is the last now.
    fn ask(&self) -> u64 {
        let n = self.0.get().wrapping_add(1);
        self.0.set(n);
        n
    }

    /// Whether `n` is still the last asked for.
    fn is(&self, n: u64) -> bool {
        self.0.get() == n
    }
}

/// The server's playlist in Up next.
#[derive(Debug, PartialEq)]
struct PlaylistAhead {
    heading: String,
    entries: Vec<PlaylistEntry>,
    note: Option<&'static str>,
}

/// What Up next shows of playlist `name` under `settings`, from what the
/// SDK's cursor says plays after the entry playing (`up`): the server's
/// order, shuffled or not, so what is listed is what plays, each once and
/// [`PREVIEW_AHEAD`] at most. With Repeat One it is the entry playing,
/// which plays again. From a server that cannot say what comes up, a
/// shuffled playlist names no songs: the playlist's own order would be a
/// list of songs that do not play next.
fn playlist_ahead(name: &str, settings: PlaySettings, up: PlaylistUpNext) -> PlaylistAhead {
    let heading = match settings.shuffle {
        true => format!("In {name} · Shuffle on"),
        false => format!("Next from {name}"),
    };
    let note = match up.note {
        UpNextNote::PlaysAgain => Some("This song plays again"),
        UpNextNote::Shuffled => Some("Songs play in a shuffled order"),
        UpNextNote::None | UpNextNote::Ends => None,
    };
    PlaylistAhead {
        heading,
        entries: up.entries,
        note,
    }
}

/// Up next's playlist part, from the entry `cursor` plays.
async fn read_up_next(cursor: &PlaylistCursor) -> Result<PlaylistUpNext, SdkError> {
    cursor.up_next(PREVIEW_AHEAD).await
}

/// Calls to the server run one after another, each once the one before
/// has finished. A job reads what it needs as it starts, not when it was
/// queued.
#[derive(Default)]
struct Serial {
    tail: RefCell<Option<tokio::sync::oneshot::Receiver<()>>>,
}

/// A call to the playlist's cursor, in [`Playback::playlist_calls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    /// What follows the entry playing.
    Next,
    /// Play from this entry.
    Pick(EntryId),
    /// Save the modes, from the entry playing.
    Save,
    /// Up next's playlist part, the `n`th read asked for.
    Read(u64),
    /// Follow the playlist anew from the entry playing (it changed on
    /// the server), and read Up next.
    Follow,
}

/// What a [`Call`] got from the cursor.
enum Answer {
    /// The entry it moved to, and Up next from it, read at once.
    Moved(
        Result<Option<Box<PlaylistEntry>>, SdkError>,
        Option<Result<PlaylistUpNext, SdkError>>,
    ),
    Saved(Result<(), SdkError>),
    Read(Result<PlaylistUpNext, SdkError>),
}

/// Waits for the end of the job before, if there is one. A job dropped
/// unfinished lets the next run all the same.
async fn after(previous: Option<tokio::sync::oneshot::Receiver<()>>) {
    if let Some(previous) = previous {
        let _ = previous.await;
    }
}

impl Serial {
    /// Joins the line: the end of the job before, and what tells the
    /// next once this one is done.
    fn join(
        &self,
    ) -> (
        Option<tokio::sync::oneshot::Receiver<()>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (done, tail) = tokio::sync::oneshot::channel();
        (self.tail.replace(Some(tail)), done)
    }

    /// Runs `job` on the main loop after the jobs before it, each one's
    /// answer taken in before the next starts.
    fn queue<F>(&self, job: impl FnOnce() -> F + 'static)
    where
        F: std::future::Future<Output = ()> + 'static,
    {
        let (previous, done) = self.join();
        glib::spawn_future_local(async move {
            after(previous).await;
            job().await;
            let _ = done.send(());
        });
    }

    /// Runs `call` on the runtime after the calls before it.
    fn send(
        &self,
        call: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let (previous, done) = self.join();
        relm4::spawn(async move {
            after(previous).await;
            call.await;
            let _ = done.send(());
        })
    }

    /// Done once every job queued so far is.
    #[cfg(test)]
    fn idle(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (done, idle) = tokio::sync::oneshot::channel();
        self.queue(move || async move {
            let _ = done.send(());
        });
        idle
    }
}

impl Playback {
    /// Starts the playlist.
    pub fn start(playlist: Playlist) -> anyhow::Result<Rc<Self>> {
        let queue = Queue::new(
            playlist.items,
            playlist.index,
            playlist.album,
            playlist.queued,
        );
        let start = Start {
            from: playlist.from,
            selection: playlist.selection,
            tracks: playlist.tracks,
            quality: playlist.quality,
            display: playlist.display,
        };
        tracing::info!(playlist = ?playlist.from_playlist, "starting playback context");
        Self::build(
            Some(playlist.session),
            None,
            queue,
            start,
            true,
            playlist.from_playlist,
        )
    }

    /// Plays download `item` from its file (PX-38), from `from`, with the
    /// file's tracks `selection` (see
    /// `LocalDownload::file_selection`); `None` plays
    /// the file's default audio, without subtitles. No server is asked for
    /// anything: it plays offline.
    pub fn play_local(
        item: LocalItem,
        from: Option<Duration>,
        selection: Option<Selection>,
        display: Option<spoolframe_types::DisplayCapabilities>,
    ) -> anyhow::Result<Rc<Self>> {
        let queue = Queue::new(vec![item.item.clone()], 0, None, Vec::new());
        let start = Start {
            from,
            selection,
            tracks: Some(item.tracks.clone()),
            quality: Default::default(),
            display,
        };
        tracing::info!(download = %item.key, "playing a download");
        Self::build(None, Some(item), queue, start, true, None)
    }

    /// Whether a download plays, from this computer.
    pub fn is_local(&self) -> bool {
        self.local.is_some()
    }

    /// The server's playlist being played, if one is.
    pub fn playing_from(&self) -> Option<Playing> {
        self.playlist.borrow().as_ref().map(|p| p.playing.clone())
    }

    fn in_playlist(&self) -> bool {
        self.playlist.borrow().is_some()
    }

    /// Whether playlist `id` is the one being played.
    pub fn plays_playlist(&self, id: &str) -> bool {
        self.playlist
            .borrow()
            .as_ref()
            .is_some_and(|p| p.playing.id == id)
    }

    /// "Playing from <playlist>", under what plays, while one is.
    pub fn source_label(&self) -> Option<String> {
        self.playlist.borrow().as_ref().map(|p| p.playing.line())
    }

    /// The playlist no longer says what follows: the queue and the
    /// context do, as before it. What it was, if anything.
    fn leave_playlist(&self) -> Option<Playing> {
        self.playlist.take().map(|p| p.playing)
    }

    /// The item of the playlist's entry playing: the context's, under a
    /// queued item playing before the playlist goes on.
    fn playlist_item(&self) -> Option<Item> {
        let queue = self.queue.borrow();
        match queue.current_is_queued() {
            true => queue
                .context_behind()
                .last()
                .map(|(_, item)| (*item).clone()),
            false => queue.current().cloned(),
        }
    }

    /// Reads Up next's playlist part again once the entry playing or the
    /// modes have changed, in line after the calls before it. A read
    /// asked for while another waits replaces it.
    fn follow_ahead(&self) {
        if self.in_playlist() {
            self.playlist_call(Call::Read(self.upcoming_reads.ask()));
        }
    }

    /// Playlist `id` changed on the server (an edit, here or elsewhere):
    /// if it is the one playing, it is followed anew from the entry
    /// playing, and what comes up in it read again.
    pub fn playlist_changed(&self, id: &str) {
        if self.plays_playlist(id) {
            self.playlist_call(Call::Follow);
        }
    }

    /// What Up next shows of the playlist (see [`playlist_ahead`]),
    /// without changing the server's play position.
    fn playlist_up_next(&self) -> Option<PlaylistAhead> {
        let context = self.playlist.borrow();
        let context = context.as_ref()?;
        Some(playlist_ahead(
            &context.playing.name,
            context.modes?,
            context.up_next.clone()?,
        ))
    }

    pub fn play_playlist_entry(self: &Rc<Self>, entry: EntryId) {
        if self.playlist_settings().is_none() || self.asking_playlist.get() {
            return;
        }
        // The entry it plays closes this one, with its last report.
        self.playlist_call(Call::Pick(entry));
    }

    /// Queues `call` in [`Self::playlist_calls`]: one Next or pick out at
    /// a time, and one save waiting at a time, which takes in the
    /// changes made meanwhile. Each reads the entry playing and the
    /// modes as it is sent, after the calls before it have moved them,
    /// and starts the playlist's cursor from the entry playing when none
    /// follows it.
    fn playlist_call(&self, call: Call) {
        let waiting = match call {
            Call::Next | Call::Pick(_) => Some(&self.asking_playlist),
            Call::Save => Some(&self.saving_modes),
            Call::Read(_) | Call::Follow => None,
        };
        if waiting.is_some_and(|waiting| waiting.replace(true)) {
            return;
        }
        let weak = self.me.clone();
        self.playlist_calls.queue(move || async move {
            let Some(playback) = weak.upgrade() else {
                return;
            };
            match call {
                Call::Save => playback.saving_modes.set(false),
                Call::Read(n) if !playback.upcoming_reads.is(n) => return,
                _ => {}
            }
            let read = playback.playlist.borrow().as_ref().map(|c| {
                let cursor = c.cursor.clone().filter(|_| call != Call::Follow);
                (c.playing.clone(), c.modes, cursor)
            });
            // Next and a read go by the server's modes while they are not
            // known; a pick and a save send them, so wait for them.
            let sent = match (call, read) {
                (Call::Pick(_) | Call::Save, Some((_, None, _))) => None,
                (_, read) => read.zip(playback.playlist_item()).zip(playback.session.clone()),
            };
            let Some((((playing, modes, cursor), item), session)) = sent else {
                playback.asked(call);
                return;
            };
            if call == Call::Next {
                tracing::info!(playlist = %playing.id, entry = ?playing.entry, "requesting next playlist entry");
            }
            drop(playback);
            let asked = playing.clone();
            let answer = relm4::spawn(async move {
                let cursor = match cursor {
                    Some(cursor) => cursor,
                    None => {
                        let entry = PlaylistNext {
                            entry: asked.entry,
                            item,
                            markers: Default::default(),
                            liked: false,
                        };
                        let follow = managed::follow_playlist(session, &asked.id, entry, modes);
                        Arc::new(follow.await?)
                    }
                };
                let answer = match (call, modes) {
                    (Call::Next | Call::Pick(_), _) => {
                        let moved = match call {
                            Call::Pick(entry) => cursor.pick(entry).await,
                            _ => cursor.advance().await,
                        }
                        .map(|entry| entry.map(Box::new));
                        let up = match moved {
                            Ok(Some(_)) => Some(read_up_next(&cursor).await),
                            _ => None,
                        };
                        Answer::Moved(moved, up)
                    }
                    (Call::Save, Some(modes)) => Answer::Saved(cursor.set_settings(modes).await),
                    (Call::Save, None) => Answer::Saved(Ok(())),
                    (Call::Read(_) | Call::Follow, _) => Answer::Read(read_up_next(&cursor).await),
                };
                Ok::<_, SdkError>((cursor, answer))
            })
            .await;
            // Taken in before the next call runs: it reads the entry.
            let Some(playback) = weak.upgrade() else {
                return;
            };
            match answer {
                Ok(Ok((cursor, answer))) => playback.answered(call, &playing, cursor, answer),
                Ok(Err(error)) => playback.playlist_failed(call, &playing, &error),
                Err(error) => {
                    playback.asked(call);
                    tracing::warn!(%error, ?call, "the playlist's call did not finish");
                }
            }
        });
    }

    /// `call` is no longer out.
    fn asked(&self, call: Call) {
        if matches!(call, Call::Next | Call::Pick(_)) {
            self.asking_playlist.set(false);
        }
    }

    /// `call` failed, the cursor's start or the call itself.
    fn playlist_failed(&self, call: Call, playing: &Playing, error: &SdkError) {
        self.asked(call);
        tracing::warn!(%error, ?call, "the playlist's call failed");
        if self.stopped.get() {
            return;
        }
        match call {
            // Next asks again.
            Call::Next | Call::Pick(_) => self.emit(&Change::Skipped(&format!(
                "Couldn’t go on with {}: {error}",
                playing.name
            ))),
            Call::Save => self.emit(&Change::Skipped("Couldn’t save playlist playback settings")),
            Call::Read(_) | Call::Follow => {}
        }
    }

    /// The cursor answered `call`, asked while `playing` played. The
    /// cursor it started, if none was kept, is kept; one followed anew
    /// replaces the one kept.
    fn answered(
        self: &Rc<Self>,
        call: Call,
        playing: &Playing,
        cursor: Arc<PlaylistCursor>,
        answer: Answer,
    ) {
        self.asked(call);
        if self.stopped.get() {
            return;
        }
        let shown = self.playlist_up_next();
        let found_modes = {
            let mut context = self.playlist.borrow_mut();
            let Some(context) = context.as_mut().filter(|c| c.playing.id == playing.id) else {
                return;
            };
            if context.cursor.is_none() || call == Call::Follow {
                context.cursor = Some(cursor.clone());
            }
            if let Answer::Read(Ok(up)) | Answer::Moved(_, Some(Ok(up))) = &answer {
                context.up_next = Some(up.clone());
            }
            context
                .modes
                .replace(context.modes.unwrap_or(cursor.settings()))
                .is_none()
        };
        if found_modes {
            self.emit_modes();
        }
        match answer {
            // A save never changes what plays; what is to come is read
            // again after it.
            Answer::Saved(Ok(())) => {}
            Answer::Moved(Ok(entry), _) => {
                self.playlist_next(playing.entry, entry);
                if self.playlist_up_next() != shown {
                    self.emit(&Change::Queue);
                }
            }
            Answer::Saved(Err(error)) | Answer::Moved(Err(error), _) => {
                self.playlist_failed(call, playing, &error)
            }
            Answer::Read(Ok(_)) => {
                // Told only when what shows changed: a read again for the
                // same entries rebuilds nothing.
                if self.playlist_up_next() != shown {
                    self.emit(&Change::Queue);
                }
            }
            Answer::Read(Err(error)) => {
                tracing::warn!(%error, "cannot read what comes up in the playlist")
            }
        }
    }

    pub fn playlist_resume(&self) -> Option<crate::saved_queue::PlaylistResume> {
        Some(crate::saved_queue::PlaylistResume {
            playing: self.playing_from()?,
            settings: self.playlist_settings(),
        })
    }

    /// Brings back a queue saved at the last run (P1-23): the current item
    /// prerolled at `at`, paused, waiting for Play, at `quality`.
    pub fn restore(
        session: Arc<dyn Session>,
        queue: Queue,
        at: Duration,
        playlist: Option<crate::saved_queue::PlaylistResume>,
        display: Option<spoolframe_types::DisplayCapabilities>,
        quality: spoolframe_client_sdk::PlaybackQuality,
    ) -> anyhow::Result<Rc<Self>> {
        let start = Start {
            from: (!at.is_zero()).then_some(at),
            selection: None,
            tracks: None,
            quality,
            display,
        };
        Self::build(Some(session), None, queue, start, false, playlist)
    }

    /// The queue as it stands, to save.
    pub fn snapshot(&self) -> Queue {
        self.queue.borrow().clone()
    }

    fn build(
        session: Option<Arc<dyn Session>>,
        local: Option<LocalItem>,
        queue: Queue,
        start: Start,
        autoplay: bool,
        playlist: Option<crate::saved_queue::PlaylistResume>,
    ) -> anyhow::Result<Rc<Self>> {
        let backend = engine::chosen().create()?;
        Ok(Self::build_on(
            backend, session, local, queue, start, autoplay, playlist,
        ))
    }

    /// [`Self::play_local`] on `backend`, for a test.
    #[cfg(test)]
    fn play_local_on(
        backend: Box<dyn PlaybackBackend>,
        item: LocalItem,
        from: Option<Duration>,
        selection: Option<Selection>,
    ) -> Rc<Self> {
        let queue = Queue::new(vec![item.item.clone()], 0, None, Vec::new());
        let start = Start {
            from,
            selection,
            tracks: Some(item.tracks.clone()),
            quality: Default::default(),
            display: None,
        };
        Self::build_on(backend, None, Some(item), queue, start, true, None)
    }

    /// The playback, playing through `backend`, which it owns: the views
    /// come and go, the engine is the playback's.
    fn build_on(
        backend: Box<dyn PlaybackBackend>,
        session: Option<Arc<dyn Session>>,
        local: Option<LocalItem>,
        queue: Queue,
        start: Start,
        autoplay: bool,
        playlist: Option<crate::saved_queue::PlaylistResume>,
    ) -> Rc<Self> {
        // Playing on from the server's playlist, with the settings it was
        // started (or last saved) with. They are taken as they are, not
        // written: saving them would ask the server to play from the entry
        // given, moving the user's place (see [`Self::set_playlist_settings`]).
        // Set before the first start is asked, which names the playlist as
        // where the play was started.
        let playlist = playlist.map(|from| PlaylistContext {
            playing: from.playing,
            modes: from.settings,
            cursor: None,
            up_next: None,
        });
        let playback = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            backend,
            player: session.clone().map(|session| {
                session
                    .player_session()
                    .unwrap_or_else(|| PlayerSession::new(managed::backend(session)))
            }),
            session,
            local,
            queue: RefCell::new(queue),
            current: RefCell::new(None),
            held: Cell::new(false),
            autoplay: Cell::new(autoplay),
            skip_intros: Cell::new(false),
            subtitles_on: Rc::new(Cell::new(false)),
            restarted_for: RefCell::new(None),
            waits: Cell::new(Waits::default()),
            quality: Cell::new(start.quality),
            display: RefCell::new(start.display.clone()),
            playing: Cell::new(false),
            position: Cell::new(Duration::ZERO),
            length: Cell::new(Duration::ZERO),
            stopped: Cell::new(false),
            local_tasks: LocalTasks::default(),
            muted_for_subtitle: Cell::new(None),
            volume_chosen: RefCell::new(None),
            listeners: RefCell::new(Vec::new()),
            playlist: RefCell::new(playlist),
            asking_playlist: Cell::new(false),
            upcoming_reads: Latest::default(),
            playlist_calls: Serial::default(),
            saving_modes: Cell::new(false),
            progress_calls: Serial::default(),
            server_name: RefCell::new("the server".to_owned()),
            servers: RefCell::new(None),
            waiting_for_server: Cell::new(false),
            connection: RefCell::new(None),
        });
        {
            let weak = Rc::downgrade(&playback);
            playback.backend.subscribe(Box::new(move |event| {
                let Some(playback) = weak.upgrade() else {
                    return false;
                };
                playback.heard(event);
                true
            }));
        }
        LIVE.with(|live| {
            let mut live = live.borrow_mut();
            live.retain(|p| p.strong_count() > 0);
            live.push(Rc::downgrade(&playback));
        });

        // A server playback reports itself, from what the player does
        // (see `Playback::tell_player`).
        // On the thread's own main loop, as the rest of its work is: the
        // app's is the default one, and a test's is its own.
        if playback.is_local() {
            let weak = Rc::downgrade(&playback);
            glib::spawn_future_local(async move {
                loop {
                    glib::timeout_future_seconds(PROGRESS_EVERY).await;
                    let Some(playback) = weak.upgrade() else {
                        break;
                    };
                    if playback.playing.get() {
                        playback.keep_place();
                    }
                }
            });
        }
        playback.begin(Some(start));
        if playback.in_playlist() {
            playback.follow_ahead();
        }
        playback
    }

    /// The current item's own state.
    fn now(&self) -> Option<Rc<Current>> {
        self.current.borrow().clone()
    }

    /// Whether `current` is still the item playing.
    fn is_current(&self, current: &Rc<Current>) -> bool {
        self.current
            .borrow()
            .as_ref()
            .is_some_and(|c| Rc::ptr_eq(c, current))
    }

    /// Calls `listener` with the current state now and with every change
    /// after, until it returns false or the playback is dropped.
    pub fn subscribe(&self, listener: impl Fn(&Change) -> bool + 'static) {
        let current = self.now();
        let replay = || -> bool {
            if let Some(item) = self.current()
                && !listener(&Change::Item(&item))
            {
                return false;
            }
            if let Some(current) = &current {
                if let Some(info) = current.media_info.borrow().as_ref()
                    && !listener(&Change::MediaInfo(info))
                {
                    return false;
                }
                if let Some(error) = current.failure.borrow().as_deref() {
                    return listener(&Change::Failed(error));
                }
            }
            listener(&Change::Playing(self.playing.get()))
                && listener(&Change::Volume(self.backend.volume()))
                && listener(&Change::Muted(self.backend.is_muted()))
                && listener(&Change::Modes {
                    shuffle: self.is_shuffled(),
                    repeat: self.repeat(),
                })
                && listener(&Change::Position {
                    at: self.position.get(),
                    length: self.length.get(),
                })
                && listener(&Change::Offer(
                    current.as_ref().and_then(|c| c.offered.get()),
                ))
                && (!current.as_ref().is_some_and(|c| c.undoable())
                    || listener(&Change::IntroSkipped))
        };
        if replay() {
            self.listeners.borrow_mut().push(Box::new(listener));
        }
    }

    fn emit(&self, change: &Change) {
        // Listeners may subscribe while they run: they go to the emptied
        // list and are kept after.
        let mut listeners = std::mem::take(&mut *self.listeners.borrow_mut());
        listeners.retain(|listener| listener(change));
        let mut current = self.listeners.borrow_mut();
        listeners.append(&mut current);
        *current = listeners;
    }

    pub fn current(&self) -> Option<Item> {
        self.queue.borrow().current().cloned()
    }

    /// The album of what plays, for its cover and name: the context's, or
    /// a queued track's own.
    pub fn album(&self) -> Option<Album> {
        self.queue.borrow().current_album().cloned()
    }

    /// What plays after the current item: the queue, then the context,
    /// then the server's playlist.
    pub fn up_next(&self) -> UpNext {
        let queue = self.queue.borrow();
        let mut ahead = Vec::new();
        let context = queue.context_ahead();
        if !context.is_empty() {
            let album = queue.album().cloned();
            ahead.push(Ahead {
                heading: match &album {
                    Some(album) => format!("Next from {}", album.title),
                    None => "Next".to_owned(),
                },
                album,
                entries: context
                    .into_iter()
                    .map(|(pos, item)| (Place::Context(pos), item.clone()))
                    .collect(),
                note: None,
            });
        }
        if let Some(playlist) = self.playlist_up_next()
            && (!playlist.entries.is_empty() || playlist.note.is_some())
        {
            ahead.push(Ahead {
                heading: playlist.heading,
                album: None,
                entries: playlist
                    .entries
                    .into_iter()
                    .map(|entry| (Place::Playlist(entry.entry), entry.item))
                    .collect(),
                note: playlist.note,
            });
        }
        UpNext {
            queued: queue.queued().cloned().collect(),
            ahead,
        }
    }

    /// Plays what is at `place` (from [`UpNext::ahead`]), keeping the
    /// queue.
    pub fn play_ahead(self: &Rc<Self>, place: Place) {
        match place {
            Place::Context(pos) => self.play_context_at(pos),
            Place::Playlist(entry) => self.play_playlist_entry(entry),
        }
    }

    /// The queue, to carry into the playback that replaces this one.
    pub fn carry(&self) -> Vec<Queued> {
        self.queue.borrow().carry()
    }

    /// Plays the queued item `id`; it leaves the queue.
    pub fn play_queued(self: &Rc<Self>, id: u64) {
        self.keep_place();
        self.step(|q| q.play_queued(id));
    }

    /// Jumps the context to `pos` (from [`UpNext::ahead`]), keeping the
    /// queue.
    pub fn play_context_at(self: &Rc<Self>, pos: usize) {
        self.keep_place();
        // Picked by hand: the server's playlist no longer says what follows.
        self.leave_playlist();
        self.step(|q| q.play_context_at(pos));
    }

    /// "Play next": `items` (of `album`) after the current item.
    pub fn play_next(&self, items: Vec<Item>, album: Option<Album>) {
        self.queue.borrow_mut().play_next(items, album);
        self.emit(&Change::Queue);
    }

    /// "Add to queue": `items` (of `album`) after what is queued already.
    pub fn add_to_queue(&self, items: Vec<Item>, album: Option<Album>) {
        self.queue.borrow_mut().add(items, album);
        self.emit(&Change::Queue);
    }

    pub fn remove_queued(&self, id: u64) {
        if self.queue.borrow_mut().remove(id) {
            self.emit(&Change::Queue);
        }
    }

    pub fn move_queued(&self, id: u64, index: usize) {
        self.queue.borrow_mut().move_to(id, index);
        self.emit(&Change::Queue);
    }

    pub fn clear_queue(&self) {
        self.queue.borrow_mut().clear();
        self.emit(&Change::Queue);
    }

    /// The modes of the server's playlist being played, once known.
    pub fn playlist_settings(&self) -> Option<PlaySettings> {
        self.playlist.borrow().as_ref()?.modes
    }

    /// Saves the playlist's modes without restarting the current stream.
    ///
    /// The cursor saves them alone, keeping the server's place and round,
    /// and reads what is to come anew. The save goes in line with Next and
    /// picked entries ([`Self::playlist_calls`]) and reads the entry and
    /// the modes as it is sent, never before: sent beside a Next it could
    /// land after it and put the place back one entry. Changes made while
    /// one waits are sent with it, as one call.
    pub fn set_playlist_settings(&self, settings: PlaySettings) {
        {
            let mut context = self.playlist.borrow_mut();
            let Some(context) = context.as_mut() else {
                return;
            };
            if context.modes.replace(settings) == Some(settings) {
                return;
            }
        }
        self.emit_modes();
        self.emit(&Change::Queue);
        self.playlist_call(Call::Save);
        // Read after the save: shuffle turned on deals a new round, and
        // off, the playlist's order is what plays.
        self.follow_ahead();
    }

    /// Shuffles what is still to come in the context, or puts it back in
    /// order, keeping the current item playing. The queue is never
    /// shuffled.
    pub fn toggle_shuffle(&self) {
        if let Some(settings) = self.playlist_settings() {
            self.set_playlist_settings(PlaySettings {
                shuffle: !settings.shuffle,
                ..settings
            });
            return;
        }
        let on = !self.is_shuffled();
        self.queue
            .borrow_mut()
            .set_shuffle(on, |n| glib::random_int_range(0, n as i32) as usize);
        self.emit_modes();
        self.emit(&Change::Queue);
    }

    pub fn is_shuffled(&self) -> bool {
        self.playlist_settings()
            .map(|s| s.shuffle)
            .unwrap_or_else(|| self.queue.borrow().shuffle())
    }

    /// A playlist's repeat this build does not know plays as off, so it
    /// shows as off.
    pub fn repeat(&self) -> Repeat {
        match self.playlist_settings() {
            Some(settings) if settings.repeat == Repeat::Unknown => Repeat::Off,
            Some(settings) => settings.repeat,
            None => self.queue.borrow().repeat(),
        }
    }

    /// Off, then the whole context, then the one item, then off again.
    pub fn cycle_repeat(&self) {
        if let Some(settings) = self.playlist_settings() {
            self.set_playlist_settings(PlaySettings {
                repeat: crate::queue::next_repeat(settings.repeat),
                ..settings
            });
            return;
        }
        self.queue.borrow_mut().cycle_repeat();
        self.emit_modes();
        self.emit(&Change::Queue);
    }

    fn emit_modes(&self) {
        self.emit(&Change::Modes {
            shuffle: self.is_shuffled(),
            repeat: self.repeat(),
        });
    }

    /// Whether this is video rather than music: by the item, before the
    /// file's streams are known.
    pub fn is_video(&self) -> bool {
        !matches!(self.queue.borrow().current(), Some(Item::Track(_)))
    }

    /// The session the playback plays from, for what views fetch beside
    /// it (preview frames); none for a download.
    pub fn session(&self) -> Option<Arc<dyn Session>> {
        self.session.clone()
    }

    /// Whether the server counts this play off its LAN, as of its start
    /// or last re-plan; `None` for a download or an older server.
    pub fn wan(&self) -> Option<bool> {
        self.now()?
            .managed
            .borrow()
            .as_ref()
            .and_then(|m| m.snapshot().wan)
    }

    /// Where the picture goes: the same for every view, so the player and
    /// the bar show one playback without loading it twice. Views come and
    /// go; the backend stays the playback's.
    pub fn paintable(&self) -> gtk::gdk::Paintable {
        self.backend.paintable()
    }

    /// What kind of item plays, for the backend.
    fn media_kind(&self) -> MediaKind {
        match self.is_video() {
            true => MediaKind::Video,
            false => MediaKind::Music,
        }
    }

    /// Shows `choice` over the music: the audio analysed for one of the
    /// canvas's modes, the backend's effect for one; neither for the
    /// cover, or `None` while no visualizer can be seen. False, with
    /// nothing shown and the user told, when the effect cannot start.
    pub fn set_visualizer(&self, choice: Option<&crate::visualizer::Choice>) -> bool {
        use crate::visualizer::Choice;
        let (analysis, effect) = match choice {
            Some(Choice::Canvas(_)) => (true, None),
            Some(Choice::Effect(name)) => (false, Some(name.as_str())),
            Some(Choice::Cover) | None => (false, None),
        };
        self.backend.set_analysis(analysis);
        self.set_visualization(effect)
    }

    fn set_visualization(&self, name: Option<&str>) -> bool {
        match self.backend.set_visualization(name) {
            Ok(()) => true,
            Err(error) => {
                self.emit(&Change::TrackFailed(&format!(
                    "Could not start visualizer: {error}"
                )));
                false
            }
        }
    }

    /// What the backend can show over music besides the cover.
    pub fn visualization(&self) -> engine::VisualizationCapabilities {
        self.backend.capabilities().visualization
    }

    /// What the canvas draws from, where the audio can be analysed.
    pub fn measurements(&self) -> Option<crate::visualizer::Measurements> {
        self.backend.measurements()
    }

    /// Whether a scope leaves fading trails, now and for each one shown.
    pub fn set_visualizer_trails(&self, enabled: bool) {
        self.backend.set_visualization_trails(enabled);
    }

    /// The audio and subtitle menu for `info`. A pick that fails says so
    /// as [`Change::TrackFailed`], as one at the start does.
    pub fn track_menu(&self, info: &MediaInfo) -> gtk::Popover {
        let weak = self.me.clone();
        let failed: Rc<dyn Fn(&str)> = Rc::new(move |message| {
            if let Some(this) = weak.upgrade() {
                this.emit(&Change::TrackFailed(message));
            }
        });
        // Quality is a film's or an episode's; music plays as it is, and
        // a download as it was downloaded.
        let quality = (self.is_video() && !self.is_local()).then(|| {
            let (current, choose) = (self.me.clone(), self.me.clone());
            crate::tracks::QualityMenu {
                current: Rc::new(move || {
                    current
                        .upgrade()
                        .map_or((Default::default(), None), |this| {
                            let height = this.plan().and_then(|plan| plan.encoded_height());
                            (this.quality.get(), height)
                        })
                }),
                choose: Rc::new(move |quality| {
                    if let Some(this) = choose.upgrade() {
                        this.set_quality(quality);
                    }
                }),
            }
        });
        let picker: Weak<dyn crate::tracks::Picker> = self.me.clone();
        crate::tracks::menu(
            picker,
            info,
            &self.subtitles_on,
            failed,
            quality,
            self.server_audio(info),
            crate::tracks::SubtitleExtras {
                find: self.subtitle_search(),
                timing: self.timing_menu(),
                elsewhere: self.subtitles_elsewhere(),
                streams: self.subtitle_streams(info),
                picked: Some(self.subtitle_picked()),
            },
        )
    }

    /// The item's track each of `info`'s subtitle streams is, with the
    /// server's name for it (see [`crate::tracks::stream_tracks`]). A
    /// download has no plan: its streams keep their own names.
    fn subtitle_streams(&self, info: &MediaInfo) -> Vec<Option<(u32, String)>> {
        let Some(current) = self.now() else {
            return Vec::new();
        };
        let (plan, tracks) = (current.plan.borrow(), current.track_list.borrow());
        let (Some(plan), Some(tracks)) = (plan.as_ref(), tracks.as_ref()) else {
            return Vec::new();
        };
        let ids: Vec<String> = info.subtitles.iter().map(|s| s.id.0.clone()).collect();
        let external = self.backend.external_subtitle_track().map(|t| t.0);
        crate::tracks::stream_tracks(tracks, plan, &ids, external.as_deref())
            .into_iter()
            .map(|track| {
                let named = tracks.subtitles.get(track? as usize)?;
                Some((track?, spoolframe_linux_core::format::subtitle_track(named)))
            })
            .collect()
    }

    /// A pick from the menu is what shows now: Timing, a timing change and
    /// the next track asked for go by it, as by one chosen at the start.
    fn subtitle_picked(&self) -> Rc<dyn Fn(Option<u32>)> {
        let me = self.me.clone();
        Rc::new(move |track| {
            let Some(current) = me.upgrade().and_then(|this| this.now()) else {
                return;
            };
            let selection = current.selected.get().unwrap_or_default();
            current.selected.set(Some(Selection {
                subtitle: track,
                ..selection
            }));
        })
    }

    /// The item's subtitle tracks this playback has no stream of (see
    /// [`subtitles_not_in_stream`]), with a server to start it again
    /// with one: a download plays its own file's tracks.
    fn subtitles_elsewhere(&self) -> Option<crate::tracks::ServerSubtitles> {
        if self.is_local() {
            return None;
        }
        let current = self.now()?;
        let plan = current.plan.borrow().clone()?;
        let tracks = current.track_list.borrow();
        let tracks = tracks.as_ref()?;
        let named: Vec<(u32, String)> = tracks::offered_but_not_in_stream(tracks, &plan)
            .into_iter()
            .map(|n| {
                let track = &tracks.subtitles[n as usize];
                (n, spoolframe_linux_core::format::subtitle_track(track))
            })
            .collect();
        if named.is_empty() {
            return None;
        }
        let me = self.me.clone();
        Some(crate::tracks::ServerSubtitles {
            tracks: named,
            pick: Rc::new(move |track| {
                if let Some(this) = me.upgrade() {
                    this.use_subtitle(track);
                }
            }),
        })
    }

    /// The server's name, for what the player says of it.
    pub fn set_server_name(&self, name: &str) {
        self.server_name.replace(name.to_owned());
    }

    /// The servers by name, for what the player says of a paired item.
    pub fn set_servers(&self, servers: Rc<crate::federation::Servers>) {
        self.servers.replace(Some(servers));
    }

    /// How a paired server's item plays now (P8-04): from that server, or
    /// through this one, with that server's name and this one's. `None`
    /// for this server's own item, or nothing playing.
    pub fn remote_path(
        &self,
    ) -> Option<(spoolframe_linux_core::backend::RemoteMode, String, String)> {
        let mode = self.now()?.managed.borrow().as_ref()?.route()?;
        let servers = self.servers.borrow().clone()?;
        let server = self
            .current()
            .and_then(|item| servers.of(item.id()))
            .map_or_else(|| "its server".to_owned(), |s| s.name);
        Some((mode, server, servers.home()))
    }

    /// The subtitle menu's Search for subtitles… (PX-02), with a server
    /// and while a film or an episode plays: the panel over `anchor`, and
    /// a track it downloads plays from here.
    fn subtitle_search(&self) -> Option<crate::tracks::FindSubtitles> {
        let session = self.session.clone()?;
        if !self.is_video() {
            return None;
        }
        let me = self.me.clone();
        Some(Rc::new(move |anchor: &gtk::Widget| {
            let Some(this) = me.upgrade() else { return };
            let Some(item) = this.current() else { return };
            let picked: Rc<dyn Fn(u32)> = {
                let me = me.clone();
                Rc::new(move |track| {
                    if let Some(this) = me.upgrade() {
                        this.use_subtitle(track);
                    }
                })
            };
            crate::subtitle_search::present(
                anchor,
                crate::subtitle_search::Search {
                    session: session.clone(),
                    item: item.id().clone(),
                    title: crate::views::Facts::of(&item).title,
                    server: this.server_name.borrow().clone(),
                    picked,
                },
            );
        }))
    }

    /// The subtitle menu's Timing (PX-03), with a server: for the chosen
    /// track while it is an external text one.
    fn timing_menu(&self) -> Option<crate::subtitle_timing::TimingMenu> {
        self.session.as_ref()?;
        let me = self.me.clone();
        let current: Rc<dyn Fn() -> Option<(u32, SubtitleTiming)>> = {
            let me = me.clone();
            Rc::new(move || {
                let this = me.upgrade()?;
                let current = this.now()?;
                if !this.subtitles_on.get() {
                    return None;
                }
                let track = current.selected.get()?.subtitle?;
                let tracks = current.track_list.borrow();
                let timing = tracks
                    .as_ref()?
                    .subtitles
                    .get(track as usize)?
                    .timing
                    .clone()?;
                Some((track, timing))
            })
        };
        let call = |me: Weak<Self>, ask: TimingCall| -> Rc<dyn Fn(u32, i64)> {
            Rc::new(move |track, ms| {
                if let Some(this) = me.upgrade() {
                    this.retime(track, ask, ms);
                }
            })
        };
        let (sync, original, offset) = (
            call(me.clone(), TimingCall::Sync),
            call(me.clone(), TimingCall::Original),
            call(me, TimingCall::Offset),
        );
        Some(crate::subtitle_timing::TimingMenu {
            current,
            sync: Rc::new(move |track| sync(track, 0)),
            original: Rc::new(move |track| original(track, 0)),
            offset,
        })
    }

    /// Asks the server to sync, set back or offset the playing item's
    /// subtitle `track`; its answer is the track's timing now, as an
    /// event would tell it.
    fn retime(self: &Rc<Self>, track: u32, ask: TimingCall, offset_ms: i64) {
        let (Some(item), Some(session)) = (self.current(), self.session.clone()) else {
            return;
        };
        let id = item.id().clone();
        let answer = relm4::spawn(async move {
            match ask {
                TimingCall::Sync => session.sync_subtitle(&id, track).await,
                TimingCall::Original => session.use_original_subtitle_timing(&id, track).await,
                TimingCall::Offset => session.set_subtitle_offset(&id, track, offset_ms).await,
            }
        });
        let (weak, id) = (Rc::downgrade(self), item.id().clone());
        glib::spawn_future_local(async move {
            let answer = answer.await;
            let Some(playback) = weak.upgrade() else {
                return;
            };
            match answer {
                Ok(Ok(timing)) => playback.timing_changed(&id, track, timing),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "the subtitle's timing did not change");
                    playback.emit(&Change::TrackFailed(TIMING_FAILED));
                }
                Err(e) => tracing::warn!(error = %e, "the timing change stopped"),
            }
        });
    }

    /// Item `id`'s subtitle `track` is timed as `timing` now (PX-03): an
    /// event from the server, or the answer to a change made here. When
    /// it is the track showing and what the server serves changed, the
    /// subtitle is read again from its start and swapped in, as one
    /// arriving is (PR #6's path: a fresh file, held until shown).
    pub fn timing_changed(self: &Rc<Self>, id: &MediaId, track: u32, timing: SubtitleTiming) {
        let Some(current) = self.now().filter(|c| c.item.id() == id) else {
            return;
        };
        let reread = {
            let mut tracks = current.track_list.borrow_mut();
            let Some(kept) = tracks
                .as_mut()
                .and_then(|t| t.subtitles.get_mut(track as usize))
            else {
                return;
            };
            let reread = crate::subtitle_timing::rereads(kept.timing.as_ref(), &timing);
            kept.timing = Some(timing);
            reread
        };
        let showing = current.selected.get().and_then(|s| s.subtitle) == Some(track)
            && current.subtitle_file.borrow().is_some();
        if !(reread && showing) {
            return;
        }
        tracing::debug!(track, "the subtitle's timing changed; reading it again");
        self.load_external_subtitle(&current);
    }

    /// Plays the item's subtitle track `track` (a server track, by its
    /// place in the item's subtitles), keeping the audio, from where it
    /// is: the server serves a track only with a playback that asked for
    /// it, so the item starts again there, paused if it was, and the
    /// external subtitle comes as at any start (PR #6's path).
    pub fn use_subtitle(self: &Rc<Self>, track: u32) {
        let Some(current) = self.now() else { return };
        let selection = tracks::subtitle_change(current.selected.get(), track);
        let (at, playing) = (self.position.get(), self.playing.get());
        let start = Start {
            from: Some(at),
            selection: Some(selection),
            // Asked again: the new track is not in the list read before.
            tracks: None,
            quality: self.quality.get(),
            display: self.display.borrow().clone(),
        };
        // The queue stays where it is.
        self.step_starting(|_| true, Some(start));
        if !playing {
            self.autoplay.set(false);
        }
    }

    /// What the screen shows, for the items started from now on: the user
    /// changed Show HDR.
    pub fn set_display(&self, display: Option<spoolframe_types::DisplayCapabilities>) {
        self.display.replace(display);
    }

    /// Plans the playing item again for `quality` (P6-06), from where it
    /// is, and keeps the choice for the items after it. A new plan gets a
    /// new reader from the controller, as a resumed or re-planned playback
    /// does; the same plan plays on.
    pub fn set_quality(self: &Rc<Self>, quality: spoolframe_client_sdk::PlaybackQuality) {
        self.quality.set(quality);
        let Some(current) = self.now() else { return };
        let Some(managed) = current.managed.borrow().clone() else {
            return;
        };
        let before = managed.snapshot();
        let at = self.position.get();
        let changing = relm4::spawn(async move { managed.change_quality(quality, at).await });
        let (weak, current) = (Rc::downgrade(self), Rc::downgrade(&current));
        glib::spawn_future_local(async move {
            let answer = changing.await;
            let Some(playback) = weak.upgrade() else {
                return;
            };
            if !current.upgrade().is_some_and(|c| playback.is_current(&c)) {
                return;
            }
            match answer {
                Ok(Ok(next)) => {
                    if spoolframe_client_sdk::moves_player(&before, &next) {
                        tracing::info!(?quality, "the playback was planned again for its quality");
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, ?quality, "cannot change the quality");
                    playback.emit(&Change::TrackFailed(QUALITY_FAILED));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the quality change did not finish");
                    playback.emit(&Change::TrackFailed(QUALITY_FAILED));
                }
            }
        });
    }

    /// The item's audio tracks for the menu, with a server: every one the
    /// server lists, not only the streams that play (a conversion carries
    /// one). A download offers its file's streams.
    fn server_audio(&self, info: &MediaInfo) -> Option<crate::tracks::ServerAudio> {
        if self.is_local() {
            return None;
        }
        let current = self.now()?;
        let tracks = current.track_list.borrow();
        let named: Vec<(u32, String)> = tracks
            .as_ref()?
            .audio
            .iter()
            .enumerate()
            .map(|(n, t)| (n as u32, spoolframe_linux_core::format::audio_track(t)))
            .collect();
        if named.is_empty() {
            return None;
        }
        let (playing, pick, info) = (self.me.clone(), self.me.clone(), info.clone());
        Some(crate::tracks::ServerAudio {
            tracks: named,
            playing: {
                let info = info.clone();
                Rc::new(move || playing.upgrade().and_then(|this| this.audio_playing(&info)))
            },
            pick: Rc::new(move |track| {
                if let Some(this) = pick.upgrade() {
                    this.pick_audio(&info, track);
                }
            }),
        })
    }

    /// What each of `info`'s audio streams is among the item's tracks,
    /// and whether the plan is a direct play.
    fn audio_streams(&self, info: &MediaInfo) -> Option<(Vec<Option<u32>>, bool)> {
        let current = self.now()?;
        let (plan, tracks) = (current.plan.borrow(), current.track_list.borrow());
        let (plan, tracks) = (plan.as_ref()?, tracks.as_ref()?);
        let direct = matches!(plan, PlaybackPlan::Direct { .. });
        Some((
            crate::tracks::audio_stream_tracks(tracks, plan, info.audio.len()),
            direct,
        ))
    }

    /// The item's audio track that plays now, where known.
    fn audio_playing(&self, info: &MediaInfo) -> Option<u32> {
        let (streams, _) = self.audio_streams(info)?;
        let playing = self
            .backend
            .current_audio()
            .and_then(|id| info.audio_position(&id))?;
        streams.get(playing).copied().flatten()
    }

    /// The viewer picked the item's audio track `track` from `info`'s
    /// menu. A direct play switches to the file's stream and keeps the
    /// pick on the server (`set_track_override`); a conversion asks the
    /// server for it (`change_audio`), which plans it again where the
    /// viewer is and keeps it itself; a server without that starts the
    /// playback again with it, then keeps it. The track playing already
    /// changes nothing.
    pub fn pick_audio(self: &Rc<Self>, info: &MediaInfo, track: u32) {
        let Some((streams, direct)) = self.audio_streams(info) else {
            return;
        };
        let playing = self
            .backend
            .current_audio()
            .and_then(|id| info.audio_position(&id));
        match crate::tracks::audio_pick(&streams, playing, direct, track) {
            crate::tracks::AudioPick::Playing => {}
            crate::tracks::AudioPick::Stream(stream) => {
                let picker: &dyn crate::tracks::Picker = &**self;
                match picker.select_audio(info, stream) {
                    Ok(()) => self.keep_audio(track),
                    Err(e) => {
                        tracing::warn!(error = %e, track, "cannot switch audio");
                        self.emit(&Change::TrackFailed(AUDIO_FAILED));
                    }
                }
            }
            crate::tracks::AudioPick::Replan => self.change_audio(track),
            crate::tracks::AudioPick::Restart => self.restart_with_audio(track),
        }
    }

    /// The tracks playing with audio `track`: the subtitle showing, or
    /// none while subtitles are off.
    fn with_audio(&self, track: u32) -> Option<Selection> {
        let current = self.now()?;
        let selected = current.selected.get().unwrap_or_default();
        let selection = Selection {
            audio: Some(track),
            subtitle: selected.subtitle.filter(|_| self.subtitles_on.get()),
        };
        current.selected.set(Some(selection));
        Some(selection)
    }

    /// Keeps audio `track` as the person's pick for the series or movie,
    /// with the subtitle showing. A paired server's item keeps nothing.
    fn keep_audio(&self, track: u32) {
        let (Some(selection), Some(session), Some(item)) =
            (self.with_audio(track), self.session.clone(), self.current())
        else {
            return;
        };
        relm4::spawn(async move {
            if let Err(e) = session.set_track_override(item.id(), selection).await {
                tracing::warn!(error = %e, "the audio pick was not kept");
            }
        });
    }

    /// Asks the server to plan the conversion again with audio `track`
    /// from where the viewer is. The controller follows the new plan with
    /// a new reader, as after a quality change; the server keeps the pick.
    fn change_audio(self: &Rc<Self>, track: u32) {
        let Some(current) = self.now() else { return };
        let Some(managed) = current.managed.borrow().clone() else {
            return;
        };
        let at = self.position.get();
        let changing = relm4::spawn(async move {
            managed
                .change_audio(track, spoolframe_protocol::BitmapSubtitles::default(), at)
                .await
        });
        let (weak, current) = (Rc::downgrade(self), Rc::downgrade(&current));
        glib::spawn_future_local(async move {
            let answer = changing.await;
            let Some(playback) = weak.upgrade() else {
                return;
            };
            if !current.upgrade().is_some_and(|c| playback.is_current(&c)) {
                return;
            }
            match answer {
                Ok(Ok(_)) => {
                    playback.with_audio(track);
                    tracing::info!(track, "the playback was planned again for its audio");
                }
                // Nothing was sent: a server before 0.20.
                Ok(Err(SdkError::FeatureOff { .. })) => playback.restart_with_audio(track),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, track, "cannot change the audio");
                    playback.emit(&Change::TrackFailed(AUDIO_FAILED));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the audio change did not finish");
                    playback.emit(&Change::TrackFailed(AUDIO_FAILED));
                }
            }
        });
    }

    /// Starts the item again with audio `track` where the viewer is, as
    /// a subtitle only the server has is started ([`Self::use_subtitle`]),
    /// then keeps the pick.
    fn restart_with_audio(self: &Rc<Self>, track: u32) {
        let Some(selection) = self.with_audio(track) else {
            return;
        };
        let (at, playing) = (self.position.get(), self.playing.get());
        let start = Start {
            from: Some(at),
            selection: Some(selection),
            tracks: None,
            quality: self.quality.get(),
            display: self.display.borrow().clone(),
        };
        self.step_starting(|_| true, Some(start));
        if !playing {
            self.autoplay.set(false);
        }
        self.keep_audio(track);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.get()
    }

    /// Where playback is in the current item, as last reported.
    pub fn position(&self) -> Duration {
        self.position.get()
    }

    pub fn toggle(&self) {
        self.autoplay.set(true);
        self.held.set(self.playing.get());
        if self.playing.get() {
            self.pause_player();
        } else {
            self.play_player();
        }
    }

    /// Plays: through the server playback's controller, which keeps a
    /// converted restart's new encode playing too.
    fn play_player(&self) {
        let current = self.now();
        let control = current.as_ref().map(|c| c.control.borrow());
        match control.as_deref() {
            Some(Some(Control::Server(c))) => c.play(),
            _ => self.backend.play(),
        }
    }

    /// Pauses, as [`Self::play_player`] plays.
    fn pause_player(&self) {
        let current = self.now();
        let control = current.as_ref().map(|c| c.control.borrow());
        match control.as_deref() {
            Some(Some(Control::Server(c))) => c.pause(),
            _ => self.backend.pause(),
        }
    }

    /// Seeks within the item: in the file itself for direct play; a
    /// converted output cannot seek, and the controller restarts the
    /// encode there instead, seeks while scrubbing gathered into one.
    /// Views show the target at once.
    pub fn seek(self: &Rc<Self>, to: Duration) {
        let Some(current) = self.now() else { return };
        if current.failure.borrow().is_some() {
            return;
        }
        if let Some(control) = current.control.borrow().as_ref() {
            control.seek(to);
        }
        // A direct seek shows itself (`seek_file`).
        if current.restarting() {
            self.show_at(to);
        }
    }

    /// The controller's seek in the file: views show the target, and the
    /// controller's position holds it until it lands.
    fn seek_file(&self, to: Duration) {
        if let Some(current) = self.now() {
            current.seek_goes_out();
        }
        self.backend.seek(to);
        self.show_at(to);
    }

    /// A download's seek, as its controller makes it.
    fn seek_download(&self, to: Duration) {
        if let Some(current) = self.now() {
            current.seek_goes_out();
            // Back into a download played to its end: its place counts
            // again.
            current.ended.set(false);
        }
        self.backend.seek(to);
        self.show_at(to);
    }

    /// Whether a subtitle shows, and whether it came as a file from the
    /// server (an external one, or one read as text) rather than a stream.
    pub fn subtitle_shown(&self) -> (bool, bool) {
        let from_file = self
            .now()
            .is_some_and(|c| c.subtitle_file.borrow().is_some());
        (self.subtitles_on.get(), from_file)
    }

    /// The current item's streams, as the backend last told them.
    pub fn media_info(&self) -> Option<MediaInfo> {
        self.now()?.media_info.borrow().clone()
    }

    /// The audio stream the backend plays now.
    pub fn current_audio(&self) -> Option<TrackId> {
        self.backend.current_audio()
    }

    /// How the server plays the current item, once it has said.
    pub fn plan(&self) -> Option<PlaybackPlan> {
        self.now()?.plan.borrow().clone()
    }

    /// The controller's load: the backend gets a new reader of `next`, from
    /// its start, with the external subtitle beside it. `resume`: where a
    /// direct play will seek, for the reader to read ahead there. A new
    /// reader after the first (a converted restart, a re-plan) has the
    /// same streams, picked again once listed.
    fn load(
        &self,
        current: &Current,
        next: spoolframe_client_sdk::Playback,
        resume: Option<Duration>,
    ) {
        current.plan.replace(Some(next.plan.clone()));
        let managed = current.managed.borrow().clone().expect("started playback");
        let reader = match playback_reader(managed, resume, current.catalog_length) {
            Ok(reader) => reader,
            Err(error) => return self.failed(&error),
        };
        let subtitle = current.subtitle_file.borrow().clone();
        let load = self.backend.load(LoadRequest {
            source: MediaSource::Reader(reader),
            kind: self.media_kind(),
            external_subtitle: subtitle,
            start: resume,
        });
        current.load_ids.borrow_mut().push(load);
        let first = current.loads.replace(current.loads.get() + 1) == 0;
        if first {
            return;
        }
        // The last reader's resume is not this one's to read again: on
        // this reader's Play it sought there before its own resume.
        current.reread.set(Reread::No);
        // A restart was a seek: its positions are the viewer's place. A
        // file to resume prerolls at 0 first, which is not.
        current.told.set(resume.is_none());
        current.media_info.replace(None);
        let selected = match next.plan {
            PlaybackPlan::Direct { .. } => asked_or_chosen(current, &next),
            _ => Selection::default(),
        };
        current.pending.set(Some(selected));
    }

    /// The engine stopped on an error of its own (the external subtitle's,
    /// the visualizer's): a new reader of the same playback plays on from
    /// `at`, paused or playing as the user left it. A converted encode is
    /// read again from its start; a file seeks back to `at` once its
    /// length is known. The playback is unchanged, so its controller
    /// gives no new reader by itself.
    ///
    /// False when there is nothing to read anew: no item, or none the
    /// server started. A restart under way replaces the reader itself,
    /// so it counts as read anew.
    fn read_anew(self: &Rc<Self>, at: Duration) -> bool {
        let Some(current) = self.now() else {
            return false;
        };
        let Some(managed) = current.managed.borrow().clone() else {
            return false;
        };
        if current.restarting() {
            return true;
        }
        let resume = (!managed.is_converted()).then_some(at);
        self.load(&current, managed.snapshot(), resume);
        current.resume.set(resume);
        if resume.is_none() && self.autoplay.get() && !self.held.get() {
            self.play_player();
        } else {
            self.backend.pause();
        }
        self.show_at(at);
        true
    }

    /// Tells the server's playback what the player does and where, the
    /// engine at `at`: the controller reports it, at a seek's target while the
    /// seek is in flight. The SDK reports from it: every 10 s playing, at
    /// once on a pause or a move back; it keeps a paused one alive, and
    /// reads a converted one whose full buffer reads nothing. Nothing
    /// mid-restart: the engine's positions are the old encode's.
    ///
    /// The pause it prerolls in is not one: the item's place goes only
    /// once it has played or a seek has landed in it.
    fn tell_player(&self, current: &Current, at: Duration) {
        if self.stopped.get() {
            return;
        }
        let control = current.control.borrow();
        let Some(Control::Server(controller)) = control.as_ref() else {
            return;
        };
        if controller.restarting() {
            return;
        }
        let state = match self.playing.get() {
            true => PlayerState::Playing { pos: at },
            false if current.told.get() => PlayerState::Paused { pos: at },
            false => return,
        };
        current.told.set(true);
        if let Err(e) = controller.set_state(state) {
            tracing::debug!(error = %e, "the playback did not take the player's state");
        }
    }

    /// Ends the server playback, its last report sent first; a start
    /// still being asked is ended as its answer comes. The session numbers
    /// the end here, as it is called, so it keeps its place before any
    /// start asked after it.
    fn end(&self) -> Option<tokio::task::JoinHandle<()>> {
        let end = self.player.as_ref()?.end();
        Some(relm4::spawn(end))
    }

    /// Seeks `seconds` from where playback is, within the item. Before
    /// GStreamer knows the length, the catalog's stands in; with neither,
    /// only the start bounds it (clamping to a length of 0 sent every
    /// jump back to the start).
    pub fn jump(self: &Rc<Self>, seconds: f64) {
        let at = (self.position.get().as_secs_f64() + seconds).max(0.0);
        let length = Some(self.length.get())
            .filter(|l| !l.is_zero())
            .or(self.now().and_then(|c| c.catalog_length))
            .map(|l| l.as_secs_f64());
        let at = length.map_or(at, |length| at.min(length));
        self.seek(Duration::from_secs_f64(at));
    }

    pub fn volume(&self) -> f64 {
        self.backend.volume()
    }

    /// The user's volume (the slider, MPRIS), told to whoever keeps it
    /// ([`Self::keep_volume`]). What the engine says of its own volume is
    /// not kept: only a choice is.
    pub fn set_volume(&self, volume: f64) {
        let volume = volume.clamp(0.0, 1.0);
        self.backend.set_volume(volume);
        if let Some(chosen) = self.volume_chosen.borrow().as_ref() {
            chosen(volume);
        }
    }

    /// Plays at `volume`, the one last chosen, and tells `chosen` each
    /// volume chosen from now on. Each playback has an engine of its own,
    /// which starts at full volume; the engines keep it from one load to
    /// the next, so it is set once, here.
    pub fn keep_volume(&self, volume: f64, chosen: impl Fn(f64) + 'static) {
        self.backend.set_volume(volume.clamp(0.0, 1.0));
        self.volume_chosen.replace(Some(Box::new(chosen)));
    }

    pub fn is_muted(&self) -> bool {
        self.backend.is_muted()
    }

    pub fn set_muted(&self, muted: bool) {
        // The user's mute stands: a resume's wait does not undo it.
        self.muted_for_subtitle.take();
        self.backend.set_muted(muted);
    }

    /// Skips intros without asking from now on (P2-10).
    pub fn set_skip_intros(&self, on: bool) {
        self.skip_intros.set(on);
        let Some(current) = self.now() else { return };
        if let Some(control) = current.control.borrow().as_ref() {
            control.set_auto_skip(on);
        }
    }

    /// Does what the button over the video offers: past the intro or the
    /// credits, or on to what follows.
    pub fn take_offer(self: &Rc<Self>) {
        match self.now().and_then(|c| c.offered.get()) {
            Some(MarkerOffer::SkipIntro { to } | MarkerOffer::SkipCredits { to }) => self.seek(to),
            Some(MarkerOffer::Next) => self.next(),
            None => {}
        }
    }

    /// Back to where the intro was skipped from, within the undo window.
    /// It is not skipped again. The controller seeks there, and views show
    /// it at once: a converted restart's new encode is not yet there.
    pub fn undo_intro_skip(self: &Rc<Self>) {
        let Some(current) = self.now() else { return };
        let back = current
            .control
            .borrow()
            .as_ref()
            .and_then(Control::undo_skip);
        if let Some(at) = back {
            self.show_at(at);
        }
    }

    /// Whether Next plays something. Video goes on through its context
    /// (a show's episodes) only; the queue is music's.
    pub fn has_next(&self) -> bool {
        self.next_from() != NextFrom::Nothing
    }

    fn next_from(&self) -> NextFrom {
        let queue = self.queue.borrow();
        let playlist = self.in_playlist();
        let here = match (playlist, self.is_video()) {
            // The context is the entries played so far, which the server
            // moves on from (its repeat, not the queue's wrap): only
            // hand-queued music goes first.
            (true, true) => false,
            (true, false) => queue.queued().next().is_some(),
            (false, true) => queue.context_has_next(),
            (false, false) => queue.has_next(),
        };
        next_from(here, playlist)
    }

    /// The first queued item, else the context's next, if there is one.
    pub fn next(self: &Rc<Self>) {
        self.keep_place();
        self.advance();
    }

    /// Moves on from the current item; false at the end.
    fn advance(self: &Rc<Self>) -> bool {
        match self.next_from() {
            NextFrom::Here if self.is_video() => self.step(Queue::next_in_context),
            // Not as an item ending by itself: Repeat One is the app's, as a
            // playlist's settings may hold it (see `Playback::ended`).
            NextFrom::Here => self.step(|queue| queue.next(false)),
            NextFrom::Playlist => {
                self.ask_playlist();
                true
            }
            NextFrom::Nothing => false,
        }
    }

    /// Asks the server what follows the playlist's entry playing, once
    /// the calls before it (a save of the modes) are done.
    fn ask_playlist(&self) {
        if self.in_playlist() {
            self.playlist_call(Call::Next);
        }
    }

    /// The cursor's next entry after `was`: it plays, from where the user
    /// stopped in it (from its start when Repeat One plays it again); or
    /// the playlist ended.
    fn playlist_next(self: &Rc<Self>, was: EntryId, next: Option<Box<PlaylistEntry>>) {
        // Out of the borrow before anything is told: listeners read it.
        let advance = {
            let mut context = self.playlist.borrow_mut();
            let Some(context) = context.as_mut() else {
                return;
            };
            let next = next.map(|entry| *entry).map(|entry| PlaylistNext {
                entry: entry.entry,
                item: entry.item,
                markers: Default::default(),
                liked: entry.liked,
            });
            match context.playing.advance(next) {
                Advance::Play { item, .. } if context.playing.entry == was => {
                    Advance::Play { item, from: None }
                }
                advance => advance,
            }
        };
        match advance {
            Advance::Play { item, from } => {
                self.queue.borrow_mut().extend_context(vec![*item]);
                let start = Start {
                    from,
                    selection: None,
                    tracks: None,
                    quality: self.quality.get(),
                    display: self.display.borrow().clone(),
                };
                self.step_starting(Queue::next_in_context, Some(start));
            }
            Advance::Finished => {
                if let Some(playing) = self.leave_playlist() {
                    self.emit(&Change::PlaylistFinished(&playing));
                    self.emit(&Change::Queue);
                }
            }
        }
    }

    /// What played before, or the start of this one when it has played a
    /// few seconds, as music players do.
    pub fn previous(self: &Rc<Self>) {
        let position = self.position.get();
        let back = self.step(|queue| queue.previous(position) == Previous::Back);
        if !back {
            self.seek(Duration::ZERO);
        }
    }

    /// Reports where playback got to and stops for good.
    pub fn stop(&self) {
        let _ = self.stop_waitable();
    }

    /// [`Playback::stop`], giving back the last calls to the server, to
    /// wait for when the app quits.
    pub(crate) fn stop_waitable(&self) -> Vec<tokio::task::JoinHandle<()>> {
        if self.stopped.replace(true) {
            return Vec::new();
        }
        let report = self.keep_place();
        // The item goes: answers still on their way find nothing.
        self.current.take();
        // Before the end, which drops the server playback on the runtime.
        self.local_tasks.drop_all();
        // The engine lets go of its renderer and threads now, not whenever
        // the last reference goes (see `shutdown`), off the main thread.
        [report, self.end(), self.backend.dismantle()]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The decoders the engine runs, for the diagnostics panel: may walk
    /// the engine, so only for an open panel.
    pub fn decoders(&self) -> Vec<engine::Decoder> {
        self.backend.decoders()
    }

    /// The engine's side of the diagnostics panel.
    pub fn diagnostics(&self) -> engine::PlaybackDiagnostics {
        self.backend.diagnostics()
    }

    pub fn reader_status(&self) -> Option<reader::Status> {
        self.backend.reader_status()
    }

    /// Moves the queue with `step` and starts what it then points at; false,
    /// with nothing changed, when `step` does not move.
    fn step(self: &Rc<Self>, step: impl FnOnce(&mut Queue) -> bool) -> bool {
        self.step_starting(step, None)
    }

    /// [`Playback::step`], starting the item as `start` says.
    fn step_starting(
        self: &Rc<Self>,
        step: impl FnOnce(&mut Queue) -> bool,
        start: Option<Start>,
    ) -> bool {
        if !step(&mut self.queue.borrow_mut()) {
            return false;
        }
        self.autoplay.set(true);
        self.held.set(false);
        // The next item's start ends the last one's playback first.
        self.current.take();
        // The next load takes the last item's subtitle away, while
        // stopped (see `PlaybackBackend::load`).
        self.backend.stop();
        self.begin(start);
        self.emit(&Change::Queue);
        true
    }

    /// Starts the item the queue points at: the server plans it and opens
    /// a playback, then the backend plays it through a reader of it.
    /// `first` is the playlist's start, for the first item only.
    fn begin(self: &Rc<Self>, first: Option<Start>) {
        let Some(item) = self.current() else {
            return;
        };
        let (from, selection, tracks) = match first {
            Some(s) => (s.from, s.selection, s.tracks),
            None => (None, None, None),
        };
        tracing::debug!(item = %item.id(), resume = ?from, "starting");
        // Whatever starts now, the last item's wait for the server is over.
        self.waiting_for_server.set(false);
        let current = Rc::new(Current::new(item.clone(), selection, tracks));
        current.started_from.set(from);
        self.current.replace(Some(current.clone()));
        self.subtitles_on.set(false);
        self.position.set(Duration::ZERO);
        self.length.set(Duration::ZERO);
        self.emit(&Change::Item(&item));
        // The new item starts at nothing: views showed the last one's
        // position, length and offer until told otherwise.
        self.emit(&Change::Position {
            at: Duration::ZERO,
            length: Duration::ZERO,
        });
        self.emit(&Change::Offer(None));
        self.emit(&Change::Starting);
        self.ask(&current, from);
    }

    /// Asks the server to start `current` from `from`, in place of what
    /// plays. A converted playback's encode begins there; direct play
    /// seeks itself.
    fn ask(self: &Rc<Self>, current: &Rc<Current>, from: Option<Duration>) {
        if self.is_local() {
            return self.open_local(current, from);
        }
        let (Some(session), Some(player)) = (self.session.clone(), self.player.clone()) else {
            return self.failed("there is no server to play it from");
        };
        let need_tracks = current.track_list.borrow().is_none();
        let (id, requested) = (current.item.id().clone(), current.requested);
        let quality = self.quality.get();
        let display = self.display.borrow().clone();
        let playlist = self
            .playlist
            .borrow()
            .as_ref()
            .map(|p| p.playing.id.clone());
        let source = crate::queue::play_source(&mut self.queue.borrow_mut(), playlist);
        // The session numbers the start here, as it is called: it keeps its
        // place among the starts and ends asked, however the tasks run.
        let opening = player.start(
            id.clone(),
            requested,
            PlaybackOptions {
                start: from,
                quality,
                display,
                source,
                ..Default::default()
            },
        );
        let started = relm4::spawn(async move {
            // The track list maps the chosen tracks onto the file's
            // streams; it does not wait on the start.
            let tracks = async {
                match need_tracks {
                    true => session.tracks(&id).await.ok(),
                    false => None,
                }
            };
            tokio::join!(opening, tracks)
        });
        let (weak, current) = (Rc::downgrade(self), Rc::downgrade(current));
        glib::spawn_future_local(async move {
            let answer = started.await;
            if let Some(playback) = weak.upgrade() {
                playback.on(Event::Started {
                    current,
                    from,
                    answer,
                });
            }
        });
    }

    /// The backend opens the download's file (PX-38), with nothing to ask
    /// first: its markers came with it, and its tracks are the file's.
    /// From `from` as a direct play resumes, once the length is known.
    fn open_local(self: &Rc<Self>, current: &Rc<Current>, from: Option<Duration>) {
        let Some(local) = &self.local else { return };
        tracing::debug!(download = %local.key, resume = ?from, "opening the download's file");
        let weak = Rc::downgrade(self);
        let controller = LocalController::new(move |to| {
            if let Some(playback) = weak.upgrade() {
                playback.seek_download(to);
            }
        })
        .with_markers(self.marker_tracker(local.markers.clone()));
        current
            .control
            .replace(Some(Control::Local(Box::new(controller))));
        let selection = current.requested.unwrap_or_default();
        current.pending.set(Some(selection));
        current.selected.set(Some(selection));
        let load = self.backend.load(LoadRequest {
            source: MediaSource::File(local.file_url.clone()),
            kind: self.media_kind(),
            external_subtitle: None,
            start: from,
        });
        current.load_ids.borrow_mut().push(load);
        current.resume.set(from);
        if from.is_some() || !self.autoplay.get() {
            self.backend.pause();
        } else {
            self.backend.play();
        }
    }

    /// The server's answer to starting an item: its controller gives
    /// the backend the file. Resuming, a direct play prerolls paused, seeks
    /// there once the length is known, then plays: playing at once read
    /// and decoded the start of the file first, only to jump away from
    /// it. A restored queue prerolls and waits.
    fn started(self: &Rc<Self>, current: Weak<Current>, from: Option<Duration>, answer: Started) {
        let asking = |c: &Rc<Current>| c.control.borrow().is_none() && c.failure.borrow().is_none();
        let current = current
            .upgrade()
            .filter(|c| self.is_current(c) && asking(c));
        let Some(current) = current else {
            return;
        };
        tracing::debug!(ms = current.since_asked(), "the server answered");
        let item = &current.item;
        let (managed, tracks) = match answer {
            Ok((Ok(start), tracks)) => (start, tracks),
            // Overtaken by a later start or end: that one is what plays.
            Ok((Err(SdkError::PlaybackClosed), _)) => return,
            // Not passed over for the next: that would fail the same way.
            Ok((Err(e), _)) if unreachable(&e) => return self.lost_server(),
            Ok((Err(e), _)) => return self.could_not_start(item, &backend_error(e).to_string()),
            Err(e) => {
                return self.could_not_start(item, &format!("starting playback failed: {e}"));
            }
        };
        let mut start = managed.snapshot();
        tracing::debug!(
            converted = matches!(start.plan, PlaybackPlan::Converted { .. }),
            source_codec = ?source_codec(&start.plan),
            "the plan"
        );
        if tracks.is_some() {
            current.track_list.replace(tracks);
        }
        let selection = asked_or_chosen(&current, &start);
        current.pending.set(Some(selection));
        current.selected.set(Some(selection));
        current.plan.replace(Some(start.plan.clone()));
        let markers = self.marker_tracker(std::mem::take(&mut start.markers));
        // After the answer, not alongside the start: it is needed only at
        // the credits.
        self.follow_episode(&current);
        let external = tracks::subtitle_comes_as_file(&start.plan);
        current.managed.replace(Some(managed.clone()));
        // A subtitle that comes as a file is waited for (OCR can take a
        // minute), and the file is opened with it. Handed to SpoolframeGst
        // as it started, it restarted GstPlay mid-start: a VA-API decoder
        // into a GL sink failed to negotiate, and the restart sought back
        // to the last item's place. The wait ends with the subtitle, when the
        // viewer chooses to play without it, or after
        // [`SUBTITLE_GIVE_UP`]: unbounded, a film sat on it for two
        // minutes. One already here (the same item started again after
        // its handle idled out) goes with the file.
        if external && current.subtitle_file.borrow().is_none() {
            return self.wait_for_subtitle(&current, managed, from, markers);
        }
        self.open(&current, managed, from, markers);
    }

    /// Opens `current`'s file once its subtitle is here, the viewer chose
    /// to play without it, or [`Waits::subtitles`] passed. A subtitle
    /// that comes after either is not asked for any more: dropping the
    /// SDK's wait stops its asking, so it is never shown.
    fn wait_for_subtitle(
        self: &Rc<Self>,
        current: &Rc<Current>,
        managed: ManagedPlayback,
        from: Option<Duration>,
        markers: MarkerTracker,
    ) {
        self.emit(&Change::WaitingForSubtitles);
        tracing::debug!(ms = current.since_asked(), "waiting for the subtitle");
        let mut fetched = fetch_subtitle(managed.clone());
        let (go_on, not_wanted) = tokio::sync::oneshot::channel();
        current.subtitle_wait.replace(Some(go_on));
        let give_up = glib::timeout_future(self.waits.get().subtitles);
        let waited = Instant::now();
        let (weak, waiting) = (Rc::downgrade(self), Rc::downgrade(current));
        glib::spawn_future_local(async move {
            // In order: the viewer's choice stands over a subtitle that
            // arrived by the same turn of the loop.
            let end = tokio::select! {
                biased;
                // Sent, or the item left (then nothing below goes on).
                _ = not_wanted => SubtitleWait::NotWanted,
                answer = &mut fetched => SubtitleWait::Arrived(match answer {
                    Ok(answer) => answer.map_err(|e| e.to_string()),
                    Err(e) => Err(format!("the subtitle task ended: {e}")),
                }),
                () = give_up => SubtitleWait::TookTooLong,
            };
            // Asked for no more: one that comes now is not shown.
            fetched.abort();
            let (Some(playback), Some(current)) = (weak.upgrade(), waiting.upgrade()) else {
                return;
            };
            current.subtitle_wait.take();
            if !playback.is_current(&current) {
                return;
            }
            let ms = waited.elapsed().as_millis();
            match end {
                SubtitleWait::Arrived(Ok((format, bytes))) => {
                    tracing::debug!(ms, "the wait for the subtitle ended: it arrived");
                    if let Some(path) = playback.write_subtitle(format, &bytes) {
                        current.subtitle_file.replace(Some(path));
                        playback.subtitles_on.set(true);
                    }
                }
                SubtitleWait::Arrived(Err(e)) => {
                    tracing::warn!(ms, error = %e, "no external subtitle; playing without it");
                    playback.subtitle_not_shown(&current);
                }
                SubtitleWait::NotWanted => {
                    tracing::debug!(
                        ms,
                        "the wait for the subtitle ended: playing without it, as chosen"
                    );
                    playback.subtitle_off(&current);
                }
                SubtitleWait::TookTooLong => {
                    tracing::warn!(
                        ms,
                        "the wait for the subtitle ended: too long; playing without it"
                    );
                    playback.subtitle_off(&current);
                    playback.emit(&Change::TrackFailed(SUBTITLES_TOOK_TOO_LONG));
                }
            }
            playback.emit(&Change::Starting);
            playback.open(&current, managed, from, markers);
        });
    }

    /// The viewer chose not to wait for the subtitle the start waits for:
    /// the file opens without it. Nothing while no start waits.
    pub fn play_without_subtitles(&self) {
        if let Some(current) = self.now()
            && let Some(go_on) = current.subtitle_wait.take()
        {
            let _ = go_on.send(());
        }
    }

    /// The item plays without its subtitle, which is off: the menu says
    /// so, and nothing more is said of it.
    fn subtitle_off(&self, current: &Current) {
        self.subtitles_on.set(false);
        current.subtitle_told.set(true);
    }

    /// Gives the backend `current`'s file through the server's controller,
    /// from `from`, with its external subtitle if it has one.
    fn open(
        self: &Rc<Self>,
        current: &Rc<Current>,
        managed: ManagedPlayback,
        from: Option<Duration>,
        markers: MarkerTracker,
    ) {
        let converted = managed.is_converted();
        // A direct play seeks to `from` once the length is known; a
        // converted encode starts there.
        current.resuming.set(!converted && from.is_some());
        // A converted encode begins at `from`: that is where playback is
        // until its positions arrive (a restart for a late subtitle goes
        // from here, not from 0).
        if converted && let Some(at) = from {
            self.position.set(at);
        }
        let driver = Rc::new(Driver {
            playback: Rc::downgrade(self),
            current: Rc::downgrade(current),
        });
        let controller = PlaybackController::new(
            managed,
            driver,
            self.local_tasks.spawn(),
            from,
            self.autoplay.get(),
        )
        .with_markers(markers);
        // A converted output being encoded has no length of its own yet,
        // and the engine may say none at all: the catalog's stands in for the
        // markers and for the views.
        if converted && let Some(length) = current.catalog_length {
            controller.length_known(length);
            self.length.set(length);
            self.emit(&Change::Position {
                at: self.position.get(),
                length,
            });
        }
        current.control.replace(Some(Control::Server(controller)));
        // A converted encode can take longer than that to begin.
        if !converted {
            self.watch_for_a_stalled_start(current, from);
        }
    }

    /// Now and then a start never shows its first picture: GStreamer stops
    /// before its preroll, with no error (seen resuming an episode with an
    /// external subtitle, a second time in a row). The item is started
    /// again from `from`, once, and said in the log; a second stall fails
    /// it.
    ///
    /// A song has no picture: its start stalled if its position has not
    /// moved by then. GStreamer 1.28.8's uridecodebin3 now and then lets
    /// its source push into its decodebin3 before that leaves READY, and
    /// the demuxer stops for good with no error, about one start in 300
    /// (see the denylist tests). Only a song that should be playing: one
    /// held, or restored to wait for Play, is not moving by choice. A film
    /// playing on without a picture yet has started too.
    ///
    /// Only a start standing still for the whole wait is a stall: the
    /// wait runs from the last time it moved on (the engine buffering on,
    /// the reader bringing bytes in, a new reader for a re-plan), looked
    /// at [`START_STALL_LOOKS`] times a wait. A direct play over a slow
    /// link took longer than the wait, and was thrown away and asked of
    /// the server again, as slowly. A fetch out with none of it in yet
    /// gives it [`START_STALL_FETCH_WAITS`] waits more at most. Nor is a
    /// converted encode watched, though re-planned to one since: it can
    /// take longer to begin.
    fn watch_for_a_stalled_start(self: &Rc<Self>, current: &Rc<Current>, from: Option<Duration>) {
        let video = self.is_video();
        let (weak, watched) = (Rc::downgrade(self), Rc::downgrade(current));
        let wait = self.waits.get().start_stall;
        let mut seen = self.start_progress(current);
        glib::spawn_future_local(async move {
            let (mut moved, mut said) = (Instant::now(), false);
            let (playback, current) = loop {
                glib::timeout_future(wait / START_STALL_LOOKS).await;
                let (Some(playback), Some(current)) = (weak.upgrade(), watched.upgrade()) else {
                    return;
                };
                let started = current.played_on.get()
                    || match video {
                        true => current.pictured.get(),
                        false => playback.held.get() || !playback.autoplay.get(),
                    };
                if !playback.is_current(&current)
                    || started
                    || current.failure.borrow().is_some()
                    || playback.stopped.get()
                    || current.is_converted()
                {
                    return;
                }
                let now = playback.start_progress(&current);
                if now.moved_since(&seen) {
                    if !said && u128::from(current.since_asked()) >= wait.as_millis() {
                        said = true;
                        tracing::debug!(
                            ?now,
                            ms = current.since_asked(),
                            "the start is slow, but on its way"
                        );
                    }
                    (moved, seen) = (Instant::now(), now);
                    continue;
                }
                let fetching = playback
                    .backend
                    .reader_status()
                    .is_some_and(|status| status.in_flight > 0);
                let patience = match fetching {
                    true => wait * (START_STALL_FETCH_WAITS + 1),
                    false => wait,
                };
                if moved.elapsed() >= patience {
                    break (playback, current);
                }
            };
            let item = current.item.id().clone();
            let again = playback.restarted_for.borrow().as_ref() != Some(&item);
            let ms = current.since_asked();
            if video {
                tracing::warn!(%item, ?from, ms, again, "the start stalled before its first picture");
            } else {
                tracing::warn!(%item, ?from, ms, again, "the song's start stalled: it never played on");
            }
            if !again {
                return playback.failed("playback did not start");
            }
            playback.restarted_for.replace(Some(item));
            // Stopped first, as a step to another item is: what the stalled
            // load says while the server is asked again is not the new
            // start's (a late error failed it, and its answer was dropped).
            playback.backend.stop();
            playback.begin(Some(Start {
                from,
                selection: current.requested,
                tracks: current.track_list.borrow().clone(),
                quality: playback.quality.get(),
                display: playback.display.borrow().clone(),
            }));
        });
    }

    /// The item's start went on (its first picture, or its position
    /// moved): a restart after a stall worked, and a later start of the
    /// same item that stalls gets its one restart again.
    fn start_went_on(&self) {
        self.restarted_for.take();
    }

    /// Where `current`'s start is now, for the stall's watch.
    fn start_progress(&self, current: &Current) -> StartProgress {
        StartProgress {
            loads: current.loads.get(),
            buffering: current.buffering.get(),
            ready_bytes: self
                .backend
                .reader_status()
                .map(|status| status.ready_bytes),
        }
    }

    /// Adds the show's next episode to the context when `current` is an
    /// episode with nothing after it there: Next, Next Episode, the end
    /// of the item and Up next then all go on into it.
    fn follow_episode(self: &Rc<Self>, current: &Rc<Current>) {
        let Item::Episode(episode) = &current.item else {
            return;
        };
        // The server's playlist says what follows, not the show.
        if self.in_playlist() {
            return;
        }
        // What is ahead in the context, not counting Repeat All's wrap:
        // the show's next episode still follows a one-item context.
        if !self.queue.borrow().context_ahead().is_empty() {
            return;
        }
        // A download plays alone: the show is the server's.
        let Some(session) = self.session.clone() else {
            return;
        };
        let episode = episode.clone();
        let found = relm4::spawn(async move { session.next_episode(&episode).await });
        let (weak, current) = (Rc::downgrade(self), Rc::downgrade(current));
        glib::spawn_future_local(async move {
            let Ok(answer) = found.await else { return };
            if let Some(playback) = weak.upgrade() {
                playback.on(Event::NextEpisode {
                    current,
                    answer: Box::new(answer),
                });
            }
        });
    }

    fn next_episode_found(
        &self,
        current: Weak<Current>,
        answer: Result<Option<Item>, BackendError>,
    ) {
        if !current.upgrade().is_some_and(|c| self.is_current(&c)) {
            return;
        }
        match answer {
            Ok(Some(next)) => {
                self.queue.borrow_mut().extend_context(vec![next]);
                self.emit(&Change::Queue);
            }
            Ok(None) => {}
            Err(e) => tracing::debug!(error = %e, "no next episode"),
        }
    }

    /// The player knows the item's length: the controller's resume seeks
    /// there and plays (a seek before that does not land), and so does
    /// the app's own ([`Current::resume`]). Told again on each preroll: a
    /// new reader of a file whose length the engine does not say again still
    /// resumes.
    fn length_known(self: &Rc<Self>, current: &Rc<Current>) {
        let length = self.length.get();
        if length.is_zero() || self.resume_waits_for_subtitle(current) {
            return;
        }
        current.resuming.set(false);
        if let Some(control) = current.control.borrow().as_ref() {
            control.length_known(length);
        }
        let Some(at) = current.resume.take() else {
            return;
        };
        tracing::debug!(?at, ms = current.since_asked(), "resume seek");
        // The seek shows the position: paused, an engine may report none, and
        // views would show the start until Play.
        if let Some(control) = current.control.borrow().as_ref() {
            control.seek(at);
        }
        if self.autoplay.get() && !self.held.get() {
            self.play_player();
        }
    }

    /// Whether this is a direct play's resume with an external subtitle
    /// that plays by itself, on an engine that takes a subtitle only while
    /// video flows: it plays before its subtitle is picked, and seeks after
    /// the overlay draws it. An engine that draws it wherever it starts
    /// (mpv) is picked and sought paused, as a resume without a subtitle.
    fn resume_plays_first(&self, current: &Current) -> bool {
        current.resuming.get()
            && current.subtitle_file.borrow().is_some()
            && self.autoplay.get()
            && !self.held.get()
            && self.backend.capabilities().subtitle_needs_flow
    }

    /// Picks the external subtitle once the engine lists it. Not while a
    /// resume that plays first (a GStreamer engine's) is still paused:
    /// picked then, the overlay goes async for the subtitle (the pipeline
    /// is PAUSED, pending PAUSED) and ends that only when video reaches
    /// it, which the prerolled sink does not let through; GstPlay's play
    /// is then put off until the pending change ends, which it never
    /// does.
    fn show_external_subtitle(&self, current: &Current, info: &MediaInfo) {
        if self.resume_plays_first(current) && !self.playing.get() {
            return;
        }
        if current.subtitle_file.borrow().is_some() && self.backend.show_external_subtitle(info) {
            self.subtitles_on.set(true);
        }
    }

    /// Whether a direct play's resume seek waits for the overlay to draw
    /// the external subtitle; it goes out once it does, or after
    /// [`SUBTITLE_DRAWN_WAIT`]. The overlay takes the subtitle, and
    /// rebuilds itself for it, only while video flows (see
    /// [`SubtitleReadiness`]): the resume plays muted from the start
    /// until it draws it, as playing first and seeking after did on
    /// nimble. Only when the resume plays by itself: a held one is left as
    /// it was.
    fn resume_waits_for_subtitle(self: &Rc<Self>, current: &Rc<Current>) -> bool {
        if !self.resume_plays_first(current) {
            return false;
        }
        let mut overlay = self.backend.subtitle_readiness();
        if *overlay.borrow() == SubtitleReadiness::Rendering {
            return false;
        }
        let load = self.backend.current_load();
        if current.waiting_for_subtitle.replace(Some(load)) == Some(load) {
            return true;
        }
        tracing::debug!(
            ms = current.since_asked(),
            "the resume waits for the subtitle"
        );
        let (weak, waiting) = (Rc::downgrade(self), Rc::downgrade(current));
        // Video has to flow for the overlay to take the subtitle: muted
        // from the start until it draws it, then the seek.
        // A wait still pending for an item or a reader left keeps the mute
        // from before it, not its own.
        let muted = match self.muted_for_subtitle.take() {
            Some((muted, _)) => muted,
            None => self.backend.is_muted(),
        };
        self.muted_for_subtitle.set(Some((muted, load)));
        self.backend.set_muted(true);
        self.backend.play();
        glib::spawn_future_local(async move {
            let drawn = glib::future_with_timeout(SUBTITLE_DRAWN_WAIT, async {
                let _ = overlay
                    .wait_for(|o| *o == SubtitleReadiness::Rendering)
                    .await;
            })
            .await
            .is_ok();
            let Some(playback) = weak.upgrade() else {
                return;
            };
            // Given back before the item is looked at: left meanwhile, the
            // next one would play muted.
            playback.give_back_mute(load);
            let Some(current) = waiting.upgrade() else {
                return;
            };
            // A new reader of the item waits for its own subtitle: this
            // wait has nothing more to do.
            if current.waiting_for_subtitle.get() != Some(load) {
                return;
            }
            current.waiting_for_subtitle.set(None);
            if !playback.is_current(&current) {
                return;
            }
            tracing::debug!(drawn, ms = current.since_asked(), "the resume goes on");
            // Seeks now, drawn or not.
            current.resuming.set(false);
            if current.reread.get() == Reread::No {
                current.reread.set(Reread::AfterLanding);
            }
            playback.length_known(&current);
        });
        true
    }

    /// Gives back the mute [`Self::resume_waits_for_subtitle`] put on for
    /// `waited`'s wait, unless a later wait or the user has taken it over.
    fn give_back_mute(&self, waited: engine::LoadId) {
        match self.muted_for_subtitle.take() {
            Some((muted, by)) if by == waited => self.backend.set_muted(muted),
            other => self.muted_for_subtitle.set(other),
        }
    }

    /// Fetches the playback's external subtitle; the engines take
    /// subtitles by path or URI, so it is handed over as a file. The SDK
    /// asks again while the server is still reading it as text (P2-07);
    /// it plays on meanwhile.
    fn load_external_subtitle(self: &Rc<Self>, current: &Rc<Current>) {
        let Some(managed) = current.managed.borrow().clone() else {
            return;
        };
        let fetched = fetch_subtitle(managed);
        let (weak, current) = (Rc::downgrade(self), Rc::downgrade(current));
        glib::spawn_future_local(async move {
            let Ok(answer) = fetched.await else { return };
            if let Some(playback) = weak.upgrade() {
                playback.on(Event::Subtitle { current, answer });
            }
        });
    }

    /// The external subtitle, `bytes` in `format`, written where the engine
    /// can open it; none if it is no subtitle or cannot be written.
    fn write_subtitle(&self, format: SubtitleFormat, bytes: &[u8]) -> Option<PathBuf> {
        tracing::debug!(%format, bytes = bytes.len(), "the external subtitle arrived");
        if let Err(why) = external_subtitle::check(bytes) {
            tracing::warn!(%format, bytes = bytes.len(), why, "not showing the external subtitle");
            return None;
        }
        let Some(dir) = spoolframe_linux_core::paths::runtime_dir() else {
            tracing::warn!("no private directory for the subtitle");
            return None;
        };
        // The app's runtime directory exists only once something makes it.
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(error = %e, dir = %dir.display(), "cannot make the runtime directory");
            return None;
        }
        match external_subtitle::write(&dir, format, bytes) {
            Ok(path) => {
                tracing::debug!(%format, bytes = bytes.len(), path = %path.display(), "the external subtitle is written");
                Some(path)
            }
            Err(e) => {
                tracing::warn!(error = %e, dir = %dir.display(), "cannot write the subtitle");
                None
            }
        }
    }

    /// Says the subtitle is not shown: once for an item, however many
    /// ways it failed.
    fn subtitle_not_shown(&self, current: &Current) {
        if !current.subtitle_told.replace(true) {
            self.emit(&Change::TrackFailed(external_subtitle::NOT_SHOWN));
        }
    }

    /// The external subtitle arrived. Direct play takes it as it plays. A
    /// converted stream cannot: an engine may restart and seek back on a
    /// subtitle change (the GStreamer engines do), and the stream cannot
    /// seek. So, as the server does
    /// for a converted subtitle change, the encode restarts where it is
    /// and the subtitle goes with the new one.
    fn subtitle_arrived(
        self: &Rc<Self>,
        current: Weak<Current>,
        answer: Result<(SubtitleFormat, Vec<u8>), BackendError>,
    ) {
        let Some(current) = current.upgrade().filter(|c| self.is_current(c)) else {
            return;
        };
        let (format, bytes) = match answer {
            Ok(subtitle) => subtitle,
            Err(e) => return tracing::warn!(error = %e, "no external subtitle"),
        };
        let Some(path) = self.write_subtitle(format, &bytes) else {
            return self.subtitle_not_shown(&current);
        };
        // A file of its own each time: the one it replaces goes once
        // the engine has the new one.
        let replaced = current.subtitle_file.replace(Some(path.clone()));
        self.subtitles_on.set(true);
        if current.is_converted() {
            self.seek(self.position.get());
        } else {
            current
                .subtitles_mid_play
                .set(current.subtitles_mid_play.get() + 1);
            self.backend.set_external_subtitle(Some(&path));
        }
        if let Some(old) = replaced {
            let _ = std::fs::remove_file(old);
        }
    }

    /// The external subtitle failed in the engine, which stopped: the item
    /// plays on from where it was. The first time with the subtitle still,
    /// and nothing said: a start that failed with it (a VA-API decoder
    /// renegotiating as it was handed over) played with it when read
    /// anew. Again: without it, taken from the engine too, and said once.
    fn subtitle_failed(self: &Rc<Self>, error: &str) {
        let Some(current) = self.now() else { return };
        let failures = current.subtitle_failures.get() + 1;
        current.subtitle_failures.set(failures);
        if failures == 1 && current.subtitle_file.borrow().is_some() {
            tracing::warn!(error, "the external subtitle failed; playing on with it");
        } else {
            tracing::warn!(
                error,
                "the external subtitle failed again; playing on without it"
            );
            // The file read anew below is opened without it.
            if let Some(path) = current.subtitle_file.take() {
                let _ = std::fs::remove_file(path);
            }
            self.subtitles_on.set(false);
            self.subtitle_not_shown(&current);
        }
        self.read_anew(self.position.get());
    }

    /// The visualizer failed in the engine, which stopped: an otherwise
    /// playable song must not be stranded, so the same reader plays on
    /// from where it was, once, without it.
    fn visualizer_failed(self: &Rc<Self>, error: &str) {
        tracing::warn!(error, "visualizer failed; resuming audio without it");
        let _ = self.backend.set_visualization(None);
        self.emit(&Change::VisualizerStopped);
        if self.read_anew(self.position()) {
            self.emit(&Change::TrackFailed(
                "Visualizer stopped; continuing without it",
            ));
        } else {
            self.failed(error);
        }
    }

    /// The server's playback played to `length`: sent now, not with the
    /// SDK's next report, which Repeat One's seek back would replace. A
    /// track's counts toward its plays (PX-52), though it has no resume
    /// point.
    fn report_end(&self, length: Duration) {
        let Some(current) = self.now() else { return };
        let Some(managed) = current.managed.borrow().clone() else {
            return;
        };
        if let Err(e) = managed.report_position(length) {
            tracing::warn!(error = %e, "progress not queued");
            return;
        }
        relm4::spawn(async move {
            if let Err(e) = managed.flush().await {
                tracing::warn!(error = %e, "progress not saved");
            }
        });
    }

    /// Where a download is goes to the client, for the server later
    /// (PX-38). A server playback's goes with the player's state
    /// ([`Self::tell_player`]), and its end with it.
    fn keep_place(&self) -> Option<tokio::task::JoinHandle<()>> {
        let local = self.local.as_ref()?;
        let position = self.backend.position()?;
        let current = self.now()?;
        // Watched at its end: stopping there must not undo that.
        if current.ended.get() {
            return None;
        }
        let (client, key) = (local.client.clone(), local.key.clone());
        Some(self.progress_calls.send(async move {
            if let Err(e) = client.record_download_position(&key, position).await {
                tracing::warn!(error = %e, "the download's place was not kept");
            }
        }))
    }

    fn buffering(&self, percent: i32) {
        if let Some(current) = self.now() {
            current.buffering.set(Some(percent));
        }
        if !self.stopped.get() {
            self.emit(&Change::Buffering(percent));
        }
    }

    fn duration_changed(self: &Rc<Self>, duration: Option<Duration>) {
        let Some(current) = self.now() else { return };
        tracing::debug!(?duration, ms = current.since_asked(), "length known");
        // A converted output being encoded has no duration of its own yet:
        // the catalog's length stands in.
        let length = duration
            .filter(|d| !d.is_zero())
            .or(current.catalog_length.filter(|_| current.is_converted()))
            .unwrap_or_default();
        self.length.set(length);
        self.length_known(&current);
        self.emit(&Change::Position {
            at: self.position.get(),
            length,
        });
    }

    /// A position from the engine. Views show where the controller says the
    /// player is (a seek's target until it lands), the server's playback
    /// hears it, and the markers there are followed. Nothing mid-restart:
    /// the positions are the old encode's.
    fn position_updated(self: &Rc<Self>, at: Duration) {
        let Some(current) = self.now() else { return };
        // Read anew, the reader is not where the viewer is until its
        // resume seek goes out: its first positions are the file's start
        // (Clapper tells one as each load starts). Shown, a second read
        // anew went from there, and the episode went back to its start.
        if current.resume.get().is_some() {
            return;
        }
        let actions = {
            let control = current.control.borrow();
            let shown = match control.as_ref() {
                None => return,
                Some(control) if control.restarting() => return,
                Some(control) => control.position(at),
            };
            self.show_at(shown);
            // A view that heard it may have moved on to the next item.
            if !self.is_current(&current) {
                return;
            }
            self.tell_player(&current, at);
            control.as_ref().map_or_else(Vec::new, |control| {
                control.on_position(at, self.has_next(), self.skip_intros.get())
            })
        };
        self.markers_said(&current, actions);
    }

    /// The engine's seek landed, at `at`: its positions count again, and
    /// once one has (each is the controller's), its pauses are the
    /// viewer's.
    fn seek_done(self: &Rc<Self>, at: Duration) {
        let Some(current) = self.now() else { return };
        // Where the seek went, while the controller still holds it: `at`
        // once the controller takes `at` as landed (near its target).
        let mut to = at;
        if let Some(control) = current.control.borrow().as_ref() {
            to = control.position(at);
            current.told.set(true);
            control.seek_done();
        }
        // Once, so its own landing does not seek again. GstPlay (on
        // SpoolframeGst) now and then says the seek is done as it goes
        // out, at where playback still was (the overlay's rebuild for the
        // subtitle ends a state change just then). Read again from `at`,
        // the episode played from its start; read again at once, the
        // second seek met the first in flight and GstPlay stayed buffering
        // for good. A seek the
        // controller does not take as landed is read again to where it
        // went, once the player plays or a position just past there comes.
        if current.reread.get() != Reread::No && self.subtitles_on.get() {
            if to != at {
                tracing::debug!(
                    ?to,
                    ?at,
                    "the resume is said to land short; the read again waits"
                );
                current
                    .reread
                    .set(Reread::OncePlayedOn(ShortLanding { to, said: at }));
            } else {
                self.reread_subtitle(&current, to);
            }
        }
        self.position_updated(at);
    }

    /// The resume's subtitle is read again from `to`, once.
    fn reread_subtitle(&self, current: &Current, to: Duration) {
        current.reread.set(Reread::No);
        tracing::debug!(?to, "the subtitle is read again from the resume");
        self.backend.seek(to);
    }

    /// A resume said to land short has landed: its subtitle is read again
    /// from where it went, or, with the subtitle off by now, not at all.
    fn short_landing_landed(&self, current: &Current, landing: ShortLanding) {
        if self.subtitles_on.get() {
            self.reread_subtitle(current, landing.to);
        } else {
            current.reread.set(Reread::No);
        }
    }

    /// The engine reports a position. One played on just past where a resume
    /// said to land short went shows it landed, though no Playing may
    /// come (see [`ShortLanding::landed_at`]): a file
    /// that never buffers plays on through the seek, and its subtitle
    /// was read from 0:00 for the whole resume.
    fn position_reported(self: &Rc<Self>, at: Duration) {
        // A failed item's engine says 0 as it lets go (Clapper did, after
        // the server was gone two minutes): taken, Try again and the
        // restart once the server is back started it from the top, and
        // the SDK was told 0 too.
        if self.has_failed() {
            return;
        }
        if let Some(current) = self.now() {
            match current.first_position.get() {
                None => current.first_position.set(Some(at)),
                Some(first) if first != at && !current.played_on.replace(true) => {
                    self.start_went_on();
                }
                Some(_) => {}
            }
            if let Reread::OncePlayedOn(landing) = current.reread.get()
                && landing.landed_at(at)
            {
                tracing::debug!(
                    ?at,
                    "the resume said to land short played on past where it went"
                );
                self.short_landing_landed(&current, landing);
            }
        }
        self.position_updated(at);
    }

    /// Views hear that playback is at `at`.
    fn show_at(&self, at: Duration) {
        self.position.set(at);
        self.emit(&Change::Position {
            at,
            length: self.length.get(),
        });
    }

    /// The tracker for `markers`, for the item's controller to follow.
    fn marker_tracker(&self, markers: Vec<Marker>) -> MarkerTracker {
        let markers = Markers::new(markers, self.has_next());
        MarkerTracker::new(markers, self.skip_intros.get())
    }

    /// What the markers said: the button over the video, or the intro
    /// skipped by itself, which the controller sought past. Up next is a
    /// film's or an episode's; a song goes on to the next as it always
    /// has.
    fn markers_said(&self, current: &Current, actions: Vec<MarkerAction>) {
        let mut skip = None;
        for action in actions {
            match action {
                MarkerAction::Offer(offer) => current.marked.set(offer),
                MarkerAction::UpNext(due) => current.up_next.set(due),
                MarkerAction::AutoSkip { to } => skip = Some(to),
            }
        }
        if let Some(to) = skip {
            self.set_offer(current, None);
            // A converted restart shows nothing until it plays.
            self.show_at(to);
            self.emit(&Change::IntroSkipped);
            return;
        }
        let up_next = current.up_next.get() && self.is_video();
        self.set_offer(current, shown_offer(current.marked.get(), up_next));
    }

    /// Emits the button over the video when it changes.
    fn set_offer(&self, current: &Current, offer: Option<MarkerOffer>) {
        if current.offered.replace(offer) != offer {
            self.emit(&Change::Offer(offer));
        }
    }

    fn state_changed(self: &Rc<Self>, state: BackendState) {
        let current = self.now();
        tracing::debug!(?state, ms = ?current.as_ref().map(|c| c.since_asked()), "player state");
        // Prerolled for a resume: seek and play, or, with no length to
        // seek in, play from the start rather than stay paused.
        if state == BackendState::Paused
            && let Some(current) = &current
        {
            // A file's length is the engine's once it has prerolled, though
            // it may not have said so yet: Clapper tells a download's Paused
            // before its duration, and the resume was dropped for a start
            // from 0. A converted output's is not yet the film's.
            if self.length.get().is_zero()
                && !current.is_converted()
                && let Some(length) = self.backend.duration().filter(|d| !d.is_zero())
            {
                self.length.set(length);
            }
            self.length_known(current);
            if current.resume.take().is_some() && self.autoplay.get() {
                self.play_player();
            }
        }
        let playing = state == BackendState::Playing;
        let paused = self.playing.replace(playing) && !playing;
        // A resume that plays first: its subtitle is picked now that
        // video flows.
        if playing
            && let Some(current) = &current
            && current.waiting_for_subtitle.get() == Some(self.backend.current_load())
        {
            let info = current.media_info.borrow().clone();
            if let Some(info) = info {
                self.show_external_subtitle(current, &info);
            }
        }
        // A resume said to land before it did has landed now: on
        // SpoolframeGst, GstPlay plays only with no seek pending.
        if playing
            && let Some(current) = &current
            && let Reread::OncePlayedOn(landing) = current.reread.get()
        {
            self.short_landing_landed(current, landing);
        }
        if paused && !self.stopped.get() {
            self.keep_place();
        }
        if let Some(current) = &current {
            let at = self.backend.position().unwrap_or(self.position.get());
            self.tell_player(current, at);
        }
        self.emit(&Change::Playing(playing));
    }

    fn media_info_updated(&self, info: &MediaInfo) {
        let Some(current) = self.now() else { return };
        current.media_info.replace(Some(info.clone()));
        if info.has_streams()
            && let Some(selection) = current.pending.take()
        {
            self.apply(&current, selection, info);
        }
        // An engine need not pick an external subtitle by itself (GstPlay
        // does not), and may list it only once it reads it.
        self.show_external_subtitle(&current, info);
        self.emit(&Change::MediaInfo(info));
    }

    /// Picks the streams that carry `selection`: the SDK's mapping for
    /// what the plan plays (`tracks::map_selection`). A converted output
    /// holds only what was picked; one burned in is in the picture.
    fn apply(&self, current: &Current, selection: Selection, info: &MediaInfo) {
        let picks = {
            let (plan, track_list) = (current.plan.borrow(), current.track_list.borrow());
            match (plan.as_ref(), track_list.as_ref()) {
                (Some(plan), Some(tracks)) => tracks::map_selection(tracks, plan, selection),
                (Some(plan), None) => {
                    tracks::map_selection(&MediaTracks::default(), plan, selection)
                }
                // A download has no plan: its file is played as it is.
                (None, tracks) => file_picks(tracks, selection),
            }
        };
        let stream = match picks.subtitle {
            SubtitleHandling::Embedded(n) => Some(n),
            SubtitleHandling::InOutput => Some(0),
            SubtitleHandling::Burned | SubtitleHandling::AsFile | SubtitleHandling::None => None,
        };
        // A converted output holds the one audio picked, which the engine
        // plays by itself. Picked by place, it could come after the first
        // media info (the GStreamer engines list streams as they turn up)
        // and "fail": "Couldn't switch the audio track" on every subtitle
        // change.
        let audio = picks.audio_stream.filter(|_| !current.is_converted());
        // Each waits until it is listed: an engine may list streams as they
        // turn up, an external subtitle's (opened with the file) before the
        // file's audio.
        if stream.is_some_and(|s| s >= info.subtitles.len())
            || audio.is_some_and(|a| a >= info.audio.len())
        {
            current.pending.set(Some(selection));
            return;
        }
        if let Some(audio) = audio
            && let Err(e) = self.backend.select_audio(info, audio)
        {
            tracing::warn!(error = %e, audio, "cannot pick the audio track");
            self.emit(&Change::TrackFailed(AUDIO_FAILED));
        }
        // A subtitle file is turned on when it arrives.
        if stream.is_none() && current.subtitle_file.borrow().is_some() {
            return;
        }
        match self.backend.select_subtitle(info, stream) {
            Ok(()) => self.subtitles_on.set(stream.is_some()),
            Err(e) => {
                tracing::warn!(error = %e, ?stream, "cannot pick the subtitle");
                // An external subtitle's failures are told of where the
                // engine reports them (`subtitle_failed`), once.
                if stream.is_some() && current.subtitle_file.borrow().is_none() {
                    self.emit(&Change::TrackFailed(SUBTITLES_FAILED));
                }
            }
        }
    }

    /// The engine refused a pick after it had taken it: it is told as a
    /// pick refused at once is, and the menu shows whether a subtitle
    /// shows, as the engine says.
    fn pick_refused(&self, refused: engine::Refused) {
        tracing::warn!(?refused, "the engine refused the track picked");
        match refused {
            engine::Refused::Audio => self.emit(&Change::TrackFailed(AUDIO_FAILED)),
            engine::Refused::Subtitle { shown } => {
                self.subtitles_on.set(shown);
                self.emit(&Change::TrackFailed(SUBTITLES_FAILED));
            }
        }
    }

    /// The item played to its end: report it, then play the next one.
    fn ended(self: &Rc<Self>) {
        tracing::info!(item = ?self.current().map(|item| item.id().clone()), playlist = ?self.playing_from(), "playback reached end of stream");
        if let Some(local) = &self.local {
            // Watched, here: the server hears it at the next sync.
            if let Some(current) = self.now() {
                current.ended.set(true);
            }
            let (client, key) = (local.client.clone(), local.key.clone());
            self.progress_calls.send(async move {
                if let Err(e) = client.set_download_watched(&key, true).await {
                    tracing::warn!(error = %e, "the download was not marked watched");
                }
            });
        } else if let Some(length) = self.backend.duration() {
            self.report_end(length);
        }
        if self.repeat() == Repeat::One {
            self.seek(Duration::ZERO);
            self.play_player();
        } else {
            self.advance();
        }
    }

    /// The server would not start `item`. A queued item, or a track with
    /// something after it, is passed over with a word (P1-23); anything
    /// else fails the playback.
    fn could_not_start(self: &Rc<Self>, item: &Item, error: &str) {
        // A track of an album is passed over as a queued item is: one bad
        // file should not end the album. Video fails where it is.
        let skip = self.queue.borrow().current_is_queued()
            || (matches!(item, Item::Track(_)) && self.has_next());
        if !skip {
            return self.failed(error);
        }
        tracing::warn!(error, "skipping an item that cannot play");
        let title = crate::views::Facts::of(item).title;
        self.emit(&Change::Skipped(&format!("Skipped {title}: {error}")));
        if !self.advance() {
            self.failed(error);
        }
    }

    fn failed(&self, error: &str) {
        tracing::warn!(error, "playback failed");
        if let Some(current) = self.now() {
            current.failure.replace(Some(error.to_owned()));
        }
        self.emit(&Change::Failed(error));
    }

    /// Starts the item that failed again, from where it was, with the
    /// tracks it played: the player's Try again. Nothing if it has not
    /// failed.
    pub fn retry(self: &Rc<Self>) {
        let Some(current) = self.now() else { return };
        if current.failure.borrow().is_none() {
            return;
        }
        let at = Some(self.position.get())
            .filter(|at| !at.is_zero())
            .or(current.started_from.get());
        tracing::info!(?at, "trying the failed item again");
        let start = Start {
            from: at,
            selection: current.selected.get().or(current.requested),
            tracks: current.track_list.borrow().clone(),
            quality: self.quality.get(),
            display: self.display.borrow().clone(),
        };
        self.step_starting(|_| true, Some(start));
    }

    /// The server could not be reached under the item (it restarts for an
    /// update, say): it fails, said plainly, and starts again from where
    /// it was once the connection is back. The SDK dials again by itself;
    /// what was missing was anything to start the item again after.
    fn lost_server(self: &Rc<Self>) {
        tracing::info!("the server went away under the playback; waiting for it");
        // Its server playback ends now, not as the item starts again. Left
        // open, the SDK's relink also resumed it on the new connection,
        // beside the restart below (Nimble, 2026-12-15). Ended,
        // it is finishing, which relink leaves alone. Its last position,
        // unsent while the server was away, still makes the SDK resume it
        // once to save it and then stop it: a brief second start no close
        // avoids yet. The controller goes first, on this thread, as
        // PlayerSession::end asks.
        if let Some(current) = self.now() {
            current.control.take();
        }
        self.local_tasks.drop_all();
        let _ = self.end();
        let restarting =
            self.connection.borrow().as_ref().is_some_and(|c| {
                matches!(*c.state.borrow(), ConnectionState::ServerRestarting { .. })
            });
        self.failed(if restarting {
            SERVER_RESTARTING
        } else {
            SERVER_LOST
        });
        self.waiting_for_server.set(true);
        // Back already: the SDK waited for it before it gave up, and it
        // may have come back since. A moment's wait, not at once: a
        // connection just closed may still read as connected.
        let back = self
            .connection
            .borrow()
            .as_ref()
            .is_some_and(|c| *c.state.borrow() == ConnectionState::Connected);
        if back {
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(TRY_AGAIN_WHEN_BACK, move || {
                if let Some(playback) = weak.upgrade() {
                    playback.server_back();
                }
            });
        }
    }

    /// The connection to the server is back: an item that failed because
    /// it went away starts again.
    fn server_back(self: &Rc<Self>) {
        if self.waiting_for_server.replace(false) {
            self.retry();
        }
    }

    /// Follows `states`, the connection to the server it plays from, so an
    /// item that failed because the server went away starts again once it
    /// is back. Replaces what it followed before.
    pub fn follow_connection(
        self: &Rc<Self>,
        mut states: tokio::sync::watch::Receiver<ConnectionState>,
    ) {
        let state = Rc::new(RefCell::new(states.borrow_and_update().clone()));
        let (weak, seen) = (Rc::downgrade(self), state.clone());
        let task = glib::spawn_future_local(async move {
            while states.changed().await.is_ok() {
                let now = states.borrow_and_update().clone();
                let up = now == ConnectionState::Connected;
                seen.replace(now);
                let Some(playback) = weak.upgrade() else {
                    break;
                };
                if up {
                    playback.server_back();
                }
            }
        });
        self.connection
            .replace(Some(ConnectionFollow { state, task }));
    }

    /// New readers the backend was given after the item's first: a converted
    /// restart, a re-plan, or a reader read anew.
    #[cfg(test)]
    fn restarts(&self) -> u64 {
        self.now().map_or(0, |c| c.loads.get().saturating_sub(1))
    }

    /// Whether the item failed.
    fn has_failed(&self) -> bool {
        self.now().is_some_and(|c| c.failure.borrow().is_some())
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Which timing change the subtitle menu asked for (PX-03).
#[derive(Debug, Clone, Copy)]
enum TimingCall {
    Sync,
    Original,
    Offset,
}

/// What the player says when the server went away under the item: the
/// reason, and that nothing needs doing. GStreamer's own text for it was
/// element paths, a source line and the server's id.
pub const SERVER_LOST: &str = "Can't reach the server. It may be restarting; \
    playback starts again by itself once it's back.";

/// [`SERVER_LOST`] when the server said it was going down: a restart.
pub const SERVER_RESTARTING: &str = "The server is restarting. \
    Playback starts again by itself once it's back.";

/// How long after the connection reads as back a failed item is started
/// again, when it read so as the item failed.
const TRY_AGAIN_WHEN_BACK: Duration = Duration::from_secs(2);

/// Whether `error` says the server could not be reached, rather than that
/// it refused.
fn unreachable(error: &SdkError) -> bool {
    matches!(SourceNotice::of(error), Some(SourceNotice::Unreachable))
}

/// What the player says when a timing change is refused.
pub const TIMING_FAILED: &str = "Couldn't change the subtitle's timing";

/// What plays of `playback`: the tracks asked for, or the server's choice.
fn asked_or_chosen(current: &Current, playback: &spoolframe_client_sdk::Playback) -> Selection {
    current
        .requested
        .or(playback.chosen.as_ref().map(|c| c.selection))
        .unwrap_or_default()
}

/// The playback's external subtitle, fetched off the main loop.
fn fetch_subtitle(
    managed: ManagedPlayback,
) -> tokio::task::JoinHandle<Result<(SubtitleFormat, Vec<u8>), BackendError>> {
    relm4::spawn(async move {
        managed
            .subtitle_file()
            .await
            .map(|file| (file.format, file.bytes))
            .map_err(backend_error)
    })
}

/// The source's video as the server judged it, an RFC 6381 string
/// ("hvc1.2.4.L153.B0"), for the log: `None` with no video, or from a
/// server before 0.15.0, or for a plan that plays nothing.
fn source_codec(plan: &PlaybackPlan) -> Option<&str> {
    match plan {
        PlaybackPlan::Direct { source_codec, .. }
        | PlaybackPlan::Converted { source_codec, .. } => source_codec.as_deref(),
        _ => None,
    }
}

/// The streams of a download's file that carry `selection`, of the file's
/// tracks (`file_tracks`): the file has every subtitle it took as a
/// stream of its own, an external one too, in that order, so a track's
/// place is its stream. `map_selection` needs a plan, and a download has
/// none; the SDK's `LocalDownload::stream_picks` takes the item's places,
/// and the player holds the file's (`LocalDownload::file_selection`).
fn file_picks(tracks: Option<&MediaTracks>, selection: Selection) -> StreamPicks {
    let carried = tracks.map_or(0, |t| t.subtitles.len());
    let subtitle = selection
        .subtitle
        .map(|n| n as usize)
        .filter(|&n| n < carried);
    StreamPicks {
        audio_stream: selection.audio.map(|a| a as usize),
        subtitle: subtitle.map_or(SubtitleHandling::None, SubtitleHandling::Embedded),
    }
}

/// The answer to starting an item, with its track list when asked for.
type Started =
    Result<(Result<ManagedPlayback, SdkError>, Option<MediaTracks>), tokio::task::JoinError>;

/// What happens to a playback from outside its own calls: the server's
/// answers. One entry point, [`Playback::on`]; each handler checks the
/// item is still the one playing before acting. The backend's own events
/// come to [`Playback::heard`].
enum Event {
    Started {
        current: Weak<Current>,
        from: Option<Duration>,
        answer: Started,
    },
    Subtitle {
        current: Weak<Current>,
        answer: Result<(SubtitleFormat, Vec<u8>), BackendError>,
    },
    NextEpisode {
        current: Weak<Current>,
        answer: Box<Result<Option<Item>, BackendError>>,
    },
}

impl Playback {
    fn on(self: &Rc<Self>, event: Event) {
        match event {
            Event::Started {
                current,
                from,
                answer,
            } => self.started(current, from, answer),
            Event::Subtitle { current, answer } => self.subtitle_arrived(current, answer),
            Event::NextEpisode { current, answer } => self.next_episode_found(current, *answer),
        }
    }

    /// What the backend told, on the main loop. Events about a load are
    /// the current load's: the backend drops a retired one's.
    fn heard(self: &Rc<Self>, event: &BackendEvent) {
        // A backend drops what a retired load says; this holds it to that.
        if let Some(load) = event.load()
            && load != self.backend.current_load()
        {
            return tracing::debug!(?event, "a retired load's event");
        }
        match event {
            BackendEvent::Duration(_, d) => self.duration_changed(*d),
            BackendEvent::Position(_, at) => self.position_reported(*at),
            BackendEvent::State(_, state) => self.state_changed(*state),
            BackendEvent::MediaInfo(info) => self.media_info_updated(info),
            BackendEvent::Buffering(_, percent) => self.buffering(*percent),
            BackendEvent::SeekDone(_, at) => self.seek_done(*at),
            BackendEvent::Ended(_) => self.ended(),
            BackendEvent::Volume(volume) => self.emit(&Change::Volume(*volume)),
            // Muted while a resume waits for its subtitle: the app's own.
            BackendEvent::Muted(_)
                if self
                    .now()
                    .is_some_and(|c| c.waiting_for_subtitle.get().is_some()) => {}
            BackendEvent::Muted(muted) => self.emit(&Change::Muted(*muted)),
            BackendEvent::FirstFrame(_) => {
                if let Some(current) = self.now()
                    && !current.pictured.replace(true)
                {
                    tracing::debug!(ms = current.since_asked(), "first picture");
                    self.start_went_on();
                }
                self.emit(&Change::FirstFrame);
            }
            BackendEvent::Error(_, error) => match error.category {
                // The subtitle's own source failing need not end the item.
                ErrorCategory::Subtitle => self.subtitle_failed(&error.message),
                ErrorCategory::Visualization => self.visualizer_failed(&error.message),
                ErrorCategory::Media => self.failed(&error.message),
            },
            BackendEvent::Source(_, SourceNotice::Stopped) => {
                tracing::info!("the server's admin stopped the playback");
                self.emit(&Change::Stopped);
            }
            BackendEvent::Source(_, SourceNotice::Unreachable) => self.lost_server(),
            BackendEvent::Source(_, SourceNotice::SignedOut) => {
                tracing::info!("the session ended under the playback");
                self.emit(&Change::SignedOut);
            }
            // The controller follows the playback's change with a new
            // reader by itself; the old reader's error only says so.
            BackendEvent::Source(_, SourceNotice::Resumed(at)) => {
                tracing::info!(
                    at = at.as_secs(),
                    "the server ended the playback; it was started again"
                );
            }
            BackendEvent::Source(_, SourceNotice::Replanned) => {
                tracing::info!(
                    at = self.position.get().as_secs(),
                    "the playback was planned again for the link"
                );
            }
            BackendEvent::PickRefused(_, refused) => self.pick_refused(*refused),
        }
    }
}

impl Playback {
    /// Refuses a pick made from `from` unless it lists one of the item
    /// playing's loads: a menu left from the item before names another
    /// file's tracks, whose ids or places may match this one's.
    fn pick_from_this_item(&self, from: &MediaInfo) -> Result<(), engine::BackendError> {
        let ours = self
            .now()
            .is_some_and(|c| c.load_ids.borrow().contains(&from.load));
        if ours {
            Ok(())
        } else {
            Err(engine::BackendError::media(
                "the pick is from the menu of an item no longer playing",
            ))
        }
    }
}

impl crate::tracks::Picker for Playback {
    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), engine::BackendError> {
        self.pick_from_this_item(from)?;
        self.backend.select_audio(from, position)?;
        self.emit(&Change::AudioPicked);
        Ok(())
    }

    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), engine::BackendError> {
        self.pick_from_this_item(from)?;
        self.backend.select_subtitle(from, position)
    }

    fn current_audio(&self) -> Option<TrackId> {
        self.backend.current_audio()
    }

    fn current_subtitle(&self) -> Option<TrackId> {
        self.backend.current_subtitle()
    }
}

/// A reader of `playback` as it is planned now. `from`: where a direct
/// play will seek, read ahead first.
fn playback_reader(
    playback: ManagedPlayback,
    from: Option<Duration>,
    length: Option<Duration>,
) -> Result<Box<dyn ByteSource>, String> {
    let start = playback.snapshot();
    match &start.plan {
        PlaybackPlan::Converted {
            delivery: Delivery::Progressive,
            video,
            ..
        } => {
            let bitrate = match video {
                Some(ConvertedVideo::Encode { max_bitrate, .. }) => *max_bitrate,
                _ => None,
            };
            Ok(Box::new(ProgressiveReader::new(playback, spawn(), bitrate)))
        }
        PlaybackPlan::Direct { .. } => {
            let reader = MediaReader::new(playback, spawn(), length);
            if let (Some(at), Some(length)) = (from, length) {
                reader.expect(reader::guess_offset(start.size, length, at));
            }
            Ok(Box::new(reader))
        }
        PlaybackPlan::Converted { delivery, .. } => Err(format!(
            "the server planned {delivery:?} delivery, which this player does not take"
        )),
        PlaybackPlan::Unsupported { reasons } => {
            Err(format!("cannot play: {}", reasons.join("; ")))
        }
        PlaybackPlan::Unknown => {
            Err("the server planned playback this version cannot take; update it".into())
        }
        other => {
            tracing::debug!(plan = ?other, "a playback plan this build does not know");
            Err("the server planned playback this version cannot take; update it".into())
        }
    }
}

/// Fetches run on Relm4's tokio runtime, where the SDK's networking lives.
fn spawn() -> Spawn {
    Arc::new(|future| {
        relm4::spawn(future);
    })
}

#[cfg(test)]
mod tests {
    use gst::prelude::*;
    use spoolframe_linux_core::testing::TestDir;
    use std::path::Path;

    use spoolframe_linux_core::backend::{Kinds, PlaylistPage};
    use spoolframe_linux_core::mock::playback::{DownloadCall, MockDownloads, MockPlayback};
    use spoolframe_linux_core::mock::{self, playback::PlaylistCall};

    use super::*;
    use crate::playback_backend::fake::{Call as FakeCall, FakeBackend, FakeEngine};
    use crate::playback_backend::gst_common::source;

    /// The engine under `playback`, for its native probes, whichever it
    /// is.
    fn probes(playback: &Playback) -> &dyn engine::EngineProbes {
        engine::probes(&*playback.backend)
    }

    /// Waits for `future` on a main loop of the test's own: tests run on
    /// threads of their own, and the default one is the first's.
    fn ready<T>(future: impl std::future::Future<Output = T>) -> T {
        glib::MainContext::new().block_on(future)
    }

    /// All, `songs` of them in order, the server's place on the first.
    fn all(songs: u32) -> PlaylistPage {
        let kinds = Kinds {
            tracks: true,
            ..Kinds::default()
        };
        let tracks = (1..=songs).map(|n| mock::track(&format!("song {n}"), &format!("Song {n}")));
        let mut page = mock::page(mock::playlist("all", "All", kinds), tracks.collect());
        page.place = Some(page.entries[0].entry);
        page
    }

    /// `entry`, as the server answers it to play.
    fn playing(entry: &PlaylistEntry) -> PlaylistNext {
        PlaylistNext {
            entry: entry.entry,
            item: entry.item.clone(),
            markers: Default::default(),
            liked: false,
        }
    }

    /// A cursor on `server`'s playlist `page`, from its first entry, with
    /// `settings` or, `None`, the server's.
    fn following(
        server: &Arc<MockPlayback>,
        page: &PlaylistPage,
        settings: Option<PlaySettings>,
    ) -> PlaylistCursor {
        let first = playing(&page.entries[0]);
        let id = &page.playlist.id;
        ready(managed::follow_playlist(
            server.clone(),
            id.as_str(),
            first,
            settings,
        ))
        .unwrap()
    }

    /// Up next while shuffling names the songs the server says play next,
    /// in its order, under a heading that says so.
    #[test]
    fn up_next_while_shuffling_is_what_next_plays() {
        let mut page = all(5);
        page.settings.shuffle = true;
        let dealt: Vec<_> = [3, 1, 4, 2].map(|n| page.entries[n].clone()).into();
        let server = MockPlayback::new(None, [])
            .with_playlist(page.clone())
            .with_upcoming(dealt.clone());
        let cursor = following(&Arc::new(server), &page, None);
        let settings = cursor.settings();
        let ahead = playlist_ahead("All", settings, ready(read_up_next(&cursor)).unwrap());
        let dealt: Vec<_> = dealt.iter().map(|e| e.entry).collect();
        assert_eq!(
            (ahead.heading.as_str(), entries_of(&ahead), settings.shuffle),
            ("In All · Shuffle on", dealt, true)
        );
    }

    /// Repeat All goes round, the server's list again and again: Up next
    /// lists each song once, up to the one playing.
    #[test]
    fn up_next_from_the_server_stops_where_the_song_playing_comes_again() {
        let round = PlaySettings {
            repeat: spoolframe_linux_core::backend::Repeat::All,
            ..PlaySettings::default()
        };
        let page = all(4);
        let rest = &page.entries[1..];
        let again = [rest, &page.entries[..], rest].concat();
        let server = MockPlayback::new(None, [])
            .with_playlist(page.clone())
            .with_upcoming(again);
        let cursor = following(&Arc::new(server), &page, Some(round));
        let ahead = playlist_ahead("All", round, ready(read_up_next(&cursor)).unwrap());
        let rest: Vec<_> = rest.iter().map(|e| e.entry).collect();
        assert_eq!((entries_of(&ahead), ahead.note), (rest, None));
    }

    /// Reads of what comes up asked for while a save waits are sent once,
    /// after it: the last one asked for runs, and the others not at all.
    #[test]
    fn only_the_last_read_asked_for_is_sent_after_the_save_before_it() {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let calls = Serial::default();
                let reads = Rc::new(Latest::default());
                let sent = Rc::new(RefCell::new(Vec::new()));
                let (go, held) = tokio::sync::oneshot::channel::<()>();
                let read = |n: u64| {
                    let (reads, sent) = (reads.clone(), sent.clone());
                    move || async move {
                        if reads.is(n) {
                            sent.borrow_mut().push("read");
                        }
                    }
                };
                {
                    let sent = sent.clone();
                    calls.queue(move || async move {
                        let _ = held.await;
                        sent.borrow_mut().push("next");
                    });
                }
                calls.queue(read(reads.ask()));
                {
                    let sent = sent.clone();
                    calls.queue(move || async move { sent.borrow_mut().push("save") });
                }
                calls.queue(read(reads.ask()));
                let idle = calls.idle();
                go.send(()).unwrap();
                context.block_on(idle).unwrap();
                assert_eq!(*sent.borrow(), ["next", "save", "read"]);
            })
            .unwrap();
    }

    /// A download's file has every subtitle it took as a stream of its
    /// own, an external one too, in the file's order: of an item's [en in
    /// the file, fr external, de in the file], a file with fr and de has
    /// them as its streams 0 and 1.
    #[test]
    fn a_downloads_subtitle_is_the_files_stream_at_its_place() {
        let track = |language: &str, external| spoolframe_types::SubtitleTrack {
            language: Some(language.into()),
            title: None,
            forced: false,
            default: false,
            external,
            role: Default::default(),
            timing: None,
            download: None,
        };
        let file = MediaTracks {
            subtitles: vec![track("fra", true), track("deu", false)],
            ..Default::default()
        };
        let pick = |subtitle| {
            file_picks(
                Some(&file),
                Selection {
                    audio: None,
                    subtitle: Some(subtitle),
                },
            )
            .subtitle
        };
        assert_eq!(
            [pick(1), pick(0), pick(2)],
            [
                SubtitleHandling::Embedded(1),
                SubtitleHandling::Embedded(0),
                SubtitleHandling::None
            ]
        );
    }

    /// Four seconds of H.264 in Matroska.
    fn clip(path: &Path) {
        clip_lasting(path, 4);
    }

    /// `seconds` of H.264 in Matroska.
    fn clip_lasting(path: &Path, seconds: u32) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! videoconvert ! x264enc ! h264parse ! matroskamux ! filesink location={}",
            seconds * 30,
            path.display()
        ))
        .unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(30),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the clip is written");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// Eight seconds of H.264 in Matroska with a text subtitle stream, one
    /// cue throughout: what a conversion with `copy:srt` sends.
    fn clip_with_subtitle(path: &Path) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=240 ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! videoconvert ! x264enc ! h264parse ! matroskamux name=mux ! filesink location={} \
             appsrc name=text format=time caps=text/x-raw,format=utf8 ! mux.subtitle_%u",
            path.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        // appsrc by its action signals: no gstreamer-app crate for a test.
        let text = pipeline.by_name("text").unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut cue = gst::Buffer::from_slice(b"the copied cue".to_vec());
        {
            let cue = cue.get_mut().unwrap();
            cue.set_pts(gst::ClockTime::ZERO);
            cue.set_duration(gst::ClockTime::from_seconds(8));
        }
        let _ = text.emit_by_name::<gst::FlowReturn>("push-buffer", &[&cue]);
        let _ = text.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(30),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the clip is written");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// Runs the main loop until `done` or `limit`.
    fn run_until(limit: Duration, done: impl Fn() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_visualizer_error_resumes_the_same_song_without_the_effect() {
        // Visualizers are SpoolframeGst's alone; it is not the default
        // where Clapper is built.
        #[cfg(any(feature = "clapper", feature = "mpv"))]
        engine::choose_for_this_test(engine::Engine::SpoolframeGst);
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-visualizer-recovery");
        let path = dir.join("tone.mkv");
        tone(&path);
        let item = song();
        let id = item.id().clone();
        let server = Arc::new(MockPlayback::new(Some(path), [item.clone()]));
        let playback = Playback::start(Playlist {
            session: server,
            items: vec![item],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        assert!(run_until(Duration::from_secs(8), || playback.position()
            > Duration::from_millis(500)));
        assert!(playback.set_visualization(Some("wavescope")));
        let at = playback.position();
        let uri = probes(&playback).playback_uri().unwrap();
        probes(&playback).native_error(
            &uri,
            "Error from element /GstPlayBin3:playbin3/GstPlaySink:playsink/GstBin:visbin/\
             GstQueue:visqueue: simulated visualizer negotiation error",
            None,
        );
        assert!(!probes(&playback).visualization_active());
        assert!(run_until(Duration::from_secs(8), || playback.is_playing()
            && playback.position() > at + Duration::from_millis(250)));
        assert_eq!(playback.current().unwrap().id(), &id);
        assert!(playback.now().unwrap().failure.borrow().is_none());
        playback.stop();
    }

    fn entries_of(ahead: &PlaylistAhead) -> Vec<EntryId> {
        ahead.entries.iter().map(|e| e.entry).collect()
    }

    /// Of a playlist of sixty and one, Up next shows fifty: each is a row
    /// built anew on every change.
    #[test]
    fn up_next_from_a_huge_playlist_shows_the_next_fifty() {
        let page = all(61);
        let server = Arc::new(MockPlayback::new(None, []).with_playlist(page.clone()));
        let cursor = following(&server, &page, None);
        let up = ready(read_up_next(&cursor)).unwrap();
        assert_eq!(up.entries.len(), PREVIEW_AHEAD);
    }

    /// Up next's playlist part in this app's words, by what the cursor
    /// says: the heading by shuffle, a note when no songs or the one
    /// playing are named.
    #[test]
    fn up_next_from_the_playlist_follows_its_repeat_and_shuffle_modes() {
        use spoolframe_linux_core::backend::Repeat;
        let entries = all(3).entries;
        let shuffled = PlaySettings {
            shuffle: true,
            ..PlaySettings::default()
        };
        let one = PlaySettings {
            repeat: Repeat::One,
            ..PlaySettings::default()
        };
        let up = |entries: &[PlaylistEntry], note| PlaylistUpNext {
            entries: entries.to_vec(),
            note,
        };
        // (label, settings, what the cursor says, want heading, entries, note)
        let cases = [
            (
                "shuffled on a server that cannot say names no songs and says why",
                shuffled,
                up(&[], UpNextNote::Shuffled),
                "In On Repeat · Shuffle on",
                Vec::new(),
                Some("Songs play in a shuffled order"),
            ),
            (
                "shuffled names what the server plays next",
                shuffled,
                up(&entries[..2], UpNextNote::None),
                "In On Repeat · Shuffle on",
                vec![entries[0].entry, entries[1].entry],
                None,
            ),
            (
                "repeat one is the song playing again",
                one,
                up(&entries[..1], UpNextNote::PlaysAgain),
                "Next from On Repeat",
                vec![entries[0].entry],
                Some("This song plays again"),
            ),
            (
                "the end says nothing",
                PlaySettings::default(),
                up(&[], UpNextNote::Ends),
                "Next from On Repeat",
                Vec::new(),
                None,
            ),
        ];
        for (label, settings, said, heading, listed, note) in cases {
            let ahead = playlist_ahead("On Repeat", settings, said);
            assert_eq!(
                (ahead.heading.as_str(), entries_of(&ahead), ahead.note),
                (heading, listed, note),
                "{label}"
            );
        }
    }

    /// A job queued behind a slow one waits for it, and reads what it
    /// needs as it runs: a save of the modes behind a Next sends the
    /// entry Next moved to, not the one playing when it was asked for.
    #[test]
    fn a_queued_call_waits_for_the_one_before_and_reads_the_state_it_finds() {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let calls = Serial::default();
                let entry = Rc::new(Cell::new(1u64));
                let sent = Rc::new(RefCell::new(Vec::new()));
                let (answer, answered) = tokio::sync::oneshot::channel::<u64>();
                {
                    // Next: its answer, when it comes, moves the entry on.
                    let (entry, sent) = (entry.clone(), sent.clone());
                    calls.queue(move || async move {
                        sent.borrow_mut().push(("next", entry.get()));
                        entry.set(answered.await.unwrap());
                    });
                }
                {
                    // A save of the modes, asked for while Next is out.
                    let (entry, sent) = (entry.clone(), sent.clone());
                    calls.queue(move || async move {
                        sent.borrow_mut().push(("save", entry.get()));
                    });
                }
                let idle = calls.idle();
                while context.iteration(false) {}
                assert_eq!(
                    *sent.borrow(),
                    [("next", 1)],
                    "the save went out beside Next"
                );
                answer.send(2).unwrap();
                context.block_on(idle).unwrap();
                assert_eq!(*sent.borrow(), [("next", 1), ("save", 2)]);
            })
            .unwrap();
    }

    /// A download's places go out in order on the runtime.
    #[test]
    fn calls_on_the_runtime_run_in_order() {
        let calls = Serial::default();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (go, held) = tokio::sync::oneshot::channel::<()>();
        let first = {
            let order = order.clone();
            calls.send(async move {
                let _ = held.await;
                order.lock().unwrap().push("first");
            })
        };
        let second = {
            let order = order.clone();
            calls.send(async move { order.lock().unwrap().push("second") })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(order.lock().unwrap().is_empty(), "went past the first");
        go.send(()).unwrap();
        glib::MainContext::new().block_on(async {
            for call in [first, second] {
                call.await.unwrap();
            }
        });
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_media_error_under_a_visualizer_fails_the_song() {
        // Visualizers are SpoolframeGst's alone; it is not the default
        // where Clapper is built.
        #[cfg(any(feature = "clapper", feature = "mpv"))]
        engine::choose_for_this_test(engine::Engine::SpoolframeGst);
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-visualizer-media-error");
        let path = dir.join("tone.mkv");
        tone(&path);
        let item = song();
        let server = Arc::new(MockPlayback::new(Some(path), [item.clone()]));
        let playback = Playback::start(Playlist {
            session: server,
            items: vec![item],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        assert!(run_until(Duration::from_secs(8), || playback.position()
            > Duration::from_millis(500)));
        assert!(playback.set_visualization(Some("wavescope")));
        let uri = probes(&playback).playback_uri().unwrap();
        probes(&playback).native_error(
            &uri,
            "Error from element /GstPlayBin3:playbin3/GstURIDecodeBin3:uridecodebin3/\
             GstDecodebin3:decodebin3-0: the file is damaged",
            None,
        );
        assert!(playback.now().unwrap().failure.borrow().is_some());
        assert!(
            probes(&playback).visualization_active(),
            "the visualizer was blamed"
        );
        playback.stop();
    }

    #[test]
    fn queued_music_plays_before_the_playlists_next_entry() {
        assert_eq!(
            [
                next_from(true, true),
                next_from(false, true),
                next_from(false, false),
                next_from(true, false),
            ],
            [
                NextFrom::Here,
                NextFrom::Playlist,
                NextFrom::Nothing,
                NextFrom::Here
            ]
        );
    }

    /// Playback on a mock server, end to end. One test: GTK binds itself
    /// to the first thread that starts it, and each test has its own.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn playback_on_a_mock_server() {
        gtk::init().unwrap();
        init().unwrap();
        dropping_a_start_cleans_up_its_server_handle();
        a_start_the_next_overtook_never_plays();
        a_playback_plays_and_tells_a_late_view_where_it_is();
        a_server_that_goes_away_fails_the_playback();
        a_playback_the_admin_stopped_says_so();
        a_session_ended_under_a_playback_says_so();
        pausing_saves_where_playback_got_to();
        resuming_plays_from_where_it_stopped();
        a_restored_queue_waits_paused_where_it_was();
        a_converted_playback_restarts_its_encode_on_a_seek();
        a_converted_playback_the_server_ended_plays_on();
        a_direct_play_planned_again_plays_on_converted();
        a_quality_chosen_while_playing_plans_it_again();
        a_quality_chosen_before_playing_starts_with_it();
        audio_changed_by_the_server_plays_on_from_there();
        audio_started_again_without_change_audio_plays_on_from_there();
        a_converted_playback_waits_for_its_subtitle_and_opens_once_with_it();
        a_converted_playback_shows_the_catalogs_length();
        the_intro_is_offered_and_skipped_on_asking();
        an_automatic_intro_skip_happens_once_and_undoes();
        undoing_a_converted_intro_skip_shows_where_it_goes_back_to();
        quitting_waits_for_the_last_progress();
        a_playlist_goes_on_to_the_servers_next_entry_then_ends();
        a_finished_download_plays_offline_to_its_end();
    }

    /// Movie night (two films, then an episode) from the top: each entry
    /// that ends plays the server's next, and the last one ends the
    /// playlist, once.
    fn a_playlist_goes_on_to_the_servers_next_entry_then_ends() {
        playlist_plays_to_the_end("Movie night", false, false, false);
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_music_playlist_goes_on_to_the_servers_next_entry_then_ends() {
        gtk::init().unwrap();
        init().unwrap();
        playlist_plays_to_the_end("All", false, false, false);
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn selecting_a_playlist_preview_entry_keeps_playing_the_playlist() {
        gtk::init().unwrap();
        init().unwrap();
        playlist_plays_to_the_end("All", true, false, false);
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_playlist_plays_the_manual_queue_then_resumes_its_entries() {
        gtk::init().unwrap();
        init().unwrap();
        playlist_plays_to_the_end("All", false, true, false);
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_restored_playlist_plays_its_queue_then_the_remaining_songs() {
        gtk::init().unwrap();
        init().unwrap();
        playlist_plays_to_the_end("All", false, true, true);
    }

    /// Twelve seconds of a tone, in Opus in Matroska.
    fn tone(path: &Path) {
        let generator = gst::parse::launch(&format!(
            "audiotestsrc num-buffers=600 ! audioconvert ! opusenc ! matroskamux ! filesink location={}",
            path.display()
        ))
        .unwrap();
        generator.set_state(gst::State::Playing).unwrap();
        generator
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos])
            .unwrap();
        generator.set_state(gst::State::Null).unwrap();
    }

    /// The settings shuffled, repeating all: not the defaults.
    fn shuffled_repeating() -> spoolframe_linux_core::backend::PlaySettings {
        spoolframe_linux_core::backend::PlaySettings {
            shuffle: true,
            repeat: spoolframe_linux_core::backend::Repeat::All,
            skip_watched: false,
        }
    }

    /// Playing `page`'s `entry` with `settings`, as started or saved.
    fn resume(
        page: &PlaylistPage,
        entry: EntryId,
        settings: PlaySettings,
    ) -> crate::saved_queue::PlaylistResume {
        crate::saved_queue::PlaylistResume {
            playing: Playing {
                id: page.playlist.id.to_string(),
                name: page.playlist.name.clone(),
                entry,
            },
            settings: Some(settings),
        }
    }

    /// A server following `page`, its items played from `media`.
    fn serving(media: Option<PathBuf>, page: &PlaylistPage) -> Arc<MockPlayback> {
        let items = page.entries.iter().map(|e| e.item.clone());
        Arc::new(MockPlayback::new(media, items).with_playlist(page.clone()))
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_started_playlist_plays_with_its_settings_at_once() {
        gtk::init().unwrap();
        init().unwrap();
        let page = all(4);
        let first = page.entries[0].clone();
        let modes = shuffled_repeating();
        let playback = Playback::start(Playlist {
            session: serving(None, &page),
            items: vec![first.item],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: Some(resume(&page, first.entry, modes)),
        })
        .unwrap();
        // Before the cursor first reads: Shuffle and Repeat are the
        // playlist's, not the local queue's.
        assert_eq!(
            (playback.is_shuffled(), playback.repeat()),
            (true, Repeat::All)
        );
        playback.stop();
    }

    /// The Recently played row shows the playlist a track was played
    /// from: the first track's start says so too, not only the ones after.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_playlist_s_first_track_is_started_from_the_playlist() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-playlist-source");
        let path = dir.join("tone.mkv");
        tone(&path);
        let page = all(4);
        let first = page.entries[0].clone();
        let server = serving(Some(path), &page);
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items: vec![first.item],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: Some(resume(&page, first.entry, Default::default())),
        })
        .unwrap();
        assert!(
            run_until(Duration::from_secs(20), || !server.starts().is_empty()),
            "the playback never started"
        );
        let id = playback.playing_from().unwrap().id;
        assert_eq!(
            server.starts()[0].options.source,
            Some(spoolframe_client_sdk::PlaySource::Playlist { id: id.into() })
        );
        playback.stop();
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn modes_changed_while_next_is_out_keep_the_servers_place_on_the_new_entry() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-playlist-modes");
        let path = dir.join("tone.mkv");
        tone(&path);
        let page = all(4);
        let first = page.entries[0].clone();
        let server = serving(Some(path), &page);
        let context = glib::MainContext::default();
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items: vec![first.item],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: Some(resume(&page, first.entry, Default::default())),
        })
        .unwrap();
        playback.next();
        playback.toggle_shuffle();
        playback.cycle_repeat();
        context.block_on(playback.playlist_calls.idle()).unwrap();
        let playing = playback.playing_from().unwrap().entry;
        assert_ne!(playing, first.entry);
        assert_eq!(
            (server.place(), server.settings()),
            (Some(playing), Some(shuffled_repeating()))
        );
        // The save went out once Next was answered, not beside it.
        let calls = server.playlist_calls();
        let next = PlaylistCall::Next { after: first.entry };
        let told = calls.iter().position(|c| *c == next);
        let saved = PlaylistCall::Save(shuffled_repeating());
        let saved = calls.iter().position(|c| *c == saved);
        assert!(told.is_some() && told < saved, "{calls:?}");
        playback.stop();
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_restored_playlist_leaves_the_servers_place_where_it_is() {
        gtk::init().unwrap();
        init().unwrap();
        // A song that plays, so nothing moves on by itself.
        let dir = TestDir::new_blocking("spoolframe-restored-playlist");
        let path = dir.join("tone.mkv");
        tone(&path);
        let page = all(4);
        let (saved, later) = (page.entries[0].clone(), page.entries[2].entry);
        // Played on, on another device, since the queue was saved.
        let moved_on = PlaylistPage {
            place: Some(later),
            ..page.clone()
        };
        let server = serving(Some(path), &moved_on);
        let queue = Queue::new(vec![saved.item], 0, None, Vec::new());
        let playback = Playback::restore(
            server.clone(),
            queue,
            Duration::ZERO,
            Some(resume(&page, saved.entry, shuffled_repeating())),
            None,
            Default::default(),
        )
        .unwrap();
        assert_eq!(
            (playback.is_shuffled(), playback.repeat()),
            (true, Repeat::All)
        );
        run_until(Duration::from_secs(1), || false);
        assert_eq!(
            server.place(),
            Some(later),
            "restoring moved the server's place"
        );
        let moving: Vec<_> = server
            .playlist_calls()
            .into_iter()
            .filter(|c| matches!(c, PlaylistCall::Play { .. } | PlaylistCall::Next { .. }))
            .collect();
        assert_eq!(moving, []);
        playback.stop();
    }

    /// Movie night: two films, then an episode.
    fn movie_night() -> PlaylistPage {
        let videos = Kinds {
            movies: true,
            episodes: true,
            ..Kinds::default()
        };
        let items = vec![
            mock::movie("1", "Arrival"),
            mock::movie("2", "Heat"),
            mock::episode("3", "Severance", 1, 1, "Good News About Hell"),
        ];
        let mut page = mock::page(mock::playlist("night", "Movie night", videos), items);
        page.place = Some(page.entries[0].entry);
        page
    }

    fn playlist_plays_to_the_end(
        name: &str,
        select_preview: bool,
        manual_queue: bool,
        restore: bool,
    ) {
        let dir = TestDir::new_blocking(if name == "All" {
            "spoolframe-music-playlist"
        } else {
            "spoolframe-playlist"
        });
        let path = dir.join("clip.mkv");
        let page = if name == "All" {
            let pipeline = gst::parse::launch(&format!(
                "audiotestsrc num-buffers=40 ! audioconvert ! opusenc ! matroskamux ! filesink location={}",
                path.display()
            )).unwrap();
            let bus = pipeline.bus().unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos])
                .unwrap();
            pipeline.set_state(gst::State::Null).unwrap();
            all(4)
        } else {
            clip(&path);
            movie_night()
        };
        let total = page.total;
        let first = page.entries[0].clone();
        let server = serving(Some(path), &page);
        let context = glib::MainContext::default();
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items: vec![first.item.clone()],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: Some(resume(&page, first.entry, PlaySettings::default())),
        })
        .unwrap();
        assert!(run_until(Duration::from_secs(5), || playback
            .playlist_up_next()
            .is_some()));
        let preview = playback.playlist_up_next().unwrap().entries;
        assert_eq!(preview.len(), total as usize - 1);
        assert_eq!(playback.playing_from().unwrap().entry, first.entry);
        assert_eq!(
            server.place(),
            Some(first.entry),
            "preview must not advance the server's position"
        );
        if name == "All" && !select_preview {
            let current = playback.current().unwrap().id().clone();
            playback.toggle_shuffle();
            playback.cycle_repeat();
            assert!(playback.is_shuffled());
            assert_eq!(playback.repeat(), Repeat::All);
            context.block_on(playback.playlist_calls.idle()).unwrap();
            let saved = server.settings().unwrap();
            assert!(saved.shuffle);
            assert_eq!(saved.repeat, Repeat::All);
            assert_eq!(playback.current().unwrap().id(), &current);
            assert_eq!(server.place(), Some(first.entry));
            playback.toggle_shuffle();
            playback.cycle_repeat();
            assert_eq!(playback.repeat(), Repeat::One);
            playback.cycle_repeat();
            assert_eq!(playback.repeat(), Repeat::Off);
            context.block_on(playback.playlist_calls.idle()).unwrap();
        }
        if select_preview {
            let chosen = preview[1].entry;
            playback.play_playlist_entry(chosen);
            assert!(run_until(Duration::from_secs(5), || playback
                .playing_from()
                .is_some_and(|p| p.entry == chosen)));
            assert_eq!(
                playback.playlist_up_next().unwrap().entries.len(),
                total as usize - 3
            );
        }
        let mut expected = Vec::new();
        if manual_queue {
            let next = preview[preview.len() - 2].item.clone();
            let last = preview[preview.len() - 1].item.clone();
            playback.add_to_queue(vec![last.clone()], None);
            playback.play_next(vec![next.clone()], None);
            assert_eq!(playback.up_next().queued.len(), 2);
            assert_eq!(
                playback.playlist_up_next().unwrap().entries.len(),
                preview.len()
            );
            expected.push(first.item.id().clone());
            expected.push(next.id().clone());
            expected.push(last.id().clone());
            expected.extend(preview.iter().map(|e| e.item.id().clone()));
        }
        let playback = if restore {
            let bytes =
                serde_json::to_vec(&(playback.snapshot(), playback.playlist_resume())).unwrap();
            let (queue, playlist) = serde_json::from_slice(&bytes).unwrap();
            let session = playback.session.clone().unwrap();
            playback.stop();
            let restored = Playback::restore(
                session,
                queue,
                Duration::ZERO,
                playlist,
                None,
                Default::default(),
            )
            .unwrap();
            assert!(restored.has_next());
            assert_eq!(restored.playing_from().unwrap().id, page.playlist.id);
            assert_eq!(restored.up_next().queued.len(), 2);
            assert!(run_until(Duration::from_secs(10), || probes(&restored)
                .paused()
                && restored.backend.duration().is_some()));
            assert!(!restored.is_playing());
            restored
        } else {
            playback
        };
        let (played, finished) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(0)));
        {
            let (played, finished) = (played.clone(), finished.clone());
            playback.subscribe(move |change| {
                match change {
                    Change::Item(item) => played.borrow_mut().push(item.id().clone()),
                    Change::PlaylistFinished(_) => finished.set(finished.get() + 1),
                    _ => {}
                }
                true
            });
        }
        if restore {
            playback.toggle();
        }
        assert!(
            run_until(Duration::from_secs(60), || finished.get() == 1),
            "the playlist did not end (played {:?}, position {:?}, state {:?}, reader {:?})",
            played.borrow(),
            playback.backend.position(),
            probes(&playback).native_state(),
            playback.reader_status()
        );
        let mut seen = played.borrow().clone();
        seen.dedup();
        assert_eq!(
            seen.len(),
            total as usize - if select_preview { 2 } else { 0 } + if manual_queue { 2 } else { 0 },
            "played {seen:?}"
        );
        if manual_queue {
            assert_eq!(
                seen, expected,
                "manual queue must play before the remaining playlist entries"
            );
        }
        assert!(playback.playing_from().is_none());
        playback.stop();
    }

    /// The button shown at each of `times` (in seconds) of an episode
    /// 2 700 s long played through, as [`Playback::check_markers`] folds
    /// the tracker's actions.
    fn shown_through(
        markers: Vec<Marker>,
        has_next: bool,
        times: &[u64],
    ) -> Vec<Option<MarkerOffer>> {
        let mut tracker = MarkerTracker::new(Markers::new(markers, has_next), false);
        let length = Some(Duration::from_secs(2_700));
        let (mut marked, mut up_next) = (None, false);
        times
            .iter()
            .map(|&at| {
                for action in tracker.on_position(Duration::from_secs(at), length, true) {
                    match action {
                        MarkerAction::Offer(offer) => marked = offer,
                        MarkerAction::UpNext(due) => up_next = due,
                        MarkerAction::AutoSkip { .. } => {}
                    }
                }
                shown_offer(marked, up_next)
            })
            .collect()
    }

    /// An episode with no markers went on to the next with no Next
    /// offered (a user, testing the 0.17 branch): Next shows for its last
    /// 30 s when something follows, and not before.
    #[test]
    fn with_no_credits_marker_next_shows_for_the_last_thirty_seconds() {
        assert_eq!(
            shown_through(Vec::new(), true, &[2_660, 2_675]),
            [None, Some(MarkerOffer::Next)]
        );
        assert_eq!(shown_through(Vec::new(), false, &[2_675]), [None]);
    }

    /// Credits a scene follows offer their skip; past them, Up next is due
    /// from where they started, so Next shows.
    #[test]
    fn past_credits_a_scene_follows_next_shows() {
        let credits = Marker {
            kind: spoolframe_linux_core::backend::MarkerKind::Credits,
            start: Duration::from_secs(2_600),
            end: Duration::from_secs(2_650),
            to_end: false,
        };
        assert_eq!(
            shown_through(vec![credits], true, &[2_610, 2_660]),
            [
                Some(MarkerOffer::SkipCredits {
                    to: Duration::from_secs(2_650)
                }),
                Some(MarkerOffer::Next)
            ]
        );
    }

    /// Credits that run to the end show Next in Up next's place.
    #[test]
    fn credits_to_the_end_show_next() {
        let credits = Marker {
            kind: spoolframe_linux_core::backend::MarkerKind::Credits,
            start: Duration::from_secs(2_600),
            end: Duration::from_secs(2_700),
            to_end: true,
        };
        assert_eq!(
            shown_through(vec![credits], true, &[2_599, 2_650]),
            [None, Some(MarkerOffer::Next)]
        );
    }

    /// An intro from 1 s to 2.5 s of the four-second clip.
    fn intro() -> Vec<spoolframe_linux_core::backend::Marker> {
        vec![spoolframe_linux_core::backend::Marker {
            kind: spoolframe_linux_core::backend::MarkerKind::Intro,
            start: Duration::from_millis(1_000),
            end: Duration::from_millis(2_500),
            to_end: false,
        }]
    }

    /// A film with an intro, playing from the start.
    fn play_with_intro(dir: &TestDir) -> Rc<Playback> {
        let path = dir.join("clip.mkv");
        clip(&path);
        start_film(&Arc::new(films(path).with_markers(intro())), None)
    }

    /// Inside the intro the player offers Skip Intro (P2-10), and taking
    /// it plays on from the intro's end.
    fn the_intro_is_offered_and_skipped_on_asking() {
        let dir = TestDir::new_blocking("spoolframe-offer");
        let playback = play_with_intro(&dir);
        let offered = Rc::new(Cell::new(None));
        {
            let offered = offered.clone();
            playback.subscribe(move |change| {
                if let Change::Offer(offer) = change {
                    offered.set(*offer);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || offered.get()
                == Some(MarkerOffer::SkipIntro {
                    to: Duration::from_millis(2_500)
                })),
            "Skip Intro was never offered (offered {:?})",
            offered.get()
        );
        playback.take_offer();
        assert!(
            run_until(Duration::from_secs(10), || playback.position()
                >= Duration::from_millis(2_500)
                && offered.get().is_none()),
            "taking the offer did not pass the intro (at {:?}, offered {:?})",
            playback.position(),
            offered.get()
        );
        playback.stop();
    }

    /// With skipping on, the intro is skipped by itself; Undo goes back
    /// into it, and it is not skipped again.
    fn an_automatic_intro_skip_happens_once_and_undoes() {
        let dir = TestDir::new_blocking("spoolframe-autoskip");
        let playback = play_with_intro(&dir);
        playback.set_skip_intros(true);
        let skips = Rc::new(Cell::new(0));
        {
            let skips = skips.clone();
            playback.subscribe(move |change| {
                if let Change::IntroSkipped = change {
                    skips.set(skips.get() + 1);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || skips.get() == 1
                && playback.position() >= Duration::from_millis(2_500)),
            "the intro was not skipped (skips {}, at {:?})",
            skips.get(),
            playback.position()
        );
        playback.undo_intro_skip();
        assert!(
            run_until(Duration::from_secs(10), || playback.position()
                < Duration::from_millis(2_000)),
            "Undo did not go back into the intro (at {:?})",
            playback.position()
        );
        // Through the rest of the intro without another skip.
        run_until(Duration::from_secs(2), || false);
        assert_eq!(skips.get(), 1);
        playback.stop();
    }

    /// Undo on a converted stream restarts its encode back in the intro,
    /// and views show where at once, before the new encode plays.
    fn undoing_a_converted_intro_skip_shows_where_it_goes_back_to() {
        let dir = TestDir::new_blocking("spoolframe-converted-undo");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = films(path).converting(64 * 1024).with_markers(intro());
        let playback = start_film(&Arc::new(server), None);
        playback.set_skip_intros(true);
        let skipped = Rc::new(Cell::new(false));
        {
            let skipped = skipped.clone();
            playback.subscribe(move |change| {
                if let Change::IntroSkipped = change {
                    skipped.set(true);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || skipped.get()),
            "the converted intro was not skipped (at {:?})",
            playback.position()
        );
        assert!(playback.position() >= Duration::from_millis(2_500));
        playback.undo_intro_skip();
        assert!(
            playback.position() < Duration::from_millis(2_000),
            "Undo did not show the intro at once (at {:?})",
            playback.position()
        );
        assert!(playback.now().unwrap().restarting());
        playback.stop();
    }

    /// Quitting mid-film: shutdown returns only once the server has the
    /// position, which used to be cancelled with the process.
    fn quitting_waits_for_the_last_progress() {
        let dir = TestDir::new_blocking("spoolframe-quit");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let playback = start_film(&server, None);
        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        assert!(run_until(Duration::from_secs(20), || played.get()
            > Duration::from_secs(1)));
        let before = server.reports().len();
        shutdown();
        assert!(
            server.reports().len() > before,
            "shutdown returned before the last progress reached the server"
        );
    }

    /// A playback dropped while its start is asked: the server's handle
    /// is closed as the answer comes, with no main loop to hear it. The
    /// drop waits for the server to have the start: one dropped before
    /// is overtaken by its end, and never asked.
    fn dropping_a_start_cleans_up_its_server_handle() {
        let dir = TestDir::new_blocking("spoolframe-abandoned-start");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path).converting(64 * 1024));
        let playback = start_film(&server, None);
        // Do not dispatch the main loop until the server has admitted the start.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while server.open() == 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.starts().len(), 1);
        drop(playback);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while server.open() > 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.open(), 0);
    }

    /// Next while the first film is still asked for: the second plays,
    /// nothing says it failed, and the first is closed on the server.
    fn a_start_the_next_overtook_never_plays() {
        let dir = TestDir::new_blocking("spoolframe-overtaken-start");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let items = vec![film(), second_film()];
        let second = items[1].id().clone();
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items,
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        let failed = Rc::new(Cell::new(false));
        {
            let failed = failed.clone();
            playback.subscribe(move |change| {
                if matches!(change, Change::Failed(_) | Change::Skipped(_)) {
                    failed.set(true);
                }
                true
            });
        }
        playback.next();
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_millis(500)),
            "the second film never played"
        );
        assert_eq!(playback.current().map(|i| i.id().clone()), Some(second));
        assert!(!failed.get(), "the overtaken start was shown as a failure");
        assert!(
            run_until(Duration::from_secs(5), || server.open() == 1),
            "the overtaken start was left open ({} open)",
            server.open()
        );
        playback.stop();
        assert!(run_until(Duration::from_secs(5), || server.open() == 0));
    }

    fn a_converted_playback_restarts_its_encode_on_a_seek() {
        let dir = TestDir::new_blocking("spoolframe-convert");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path).converting(64 * 1024));
        let playback = start_film(&server, None);
        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || played.get()
                > Duration::from_secs(1)),
            "the converted playback never got past a second"
        );
        assert!(matches!(
            playback.plan(),
            Some(PlaybackPlan::Converted { .. })
        ));
        let old_uri = probes(&playback).playback_uri().unwrap();
        let restarts = playback.restarts();
        playback.seek(Duration::from_secs(3));
        assert!(
            playback.now().unwrap().restarting(),
            "a seek did not restart the converted encode"
        );
        // The controller sends the restart once the seeks have gathered,
        // and the old reader is retired then: its read errors from there
        // on are the old epoch's.
        assert!(
            run_until(Duration::from_secs(5), || !probes(&playback)
                .accepts_error(&old_uri)),
            "the restart was never sent"
        );
        probes(&playback).native_error(&old_uri, "old epoch read failed", None);
        assert!(!playback.has_failed(), "the old epoch's error failed it");
        // The mock's encode starts again from the file's start (it has no
        // -copyts), so the position drops back; playback must go on.
        assert!(
            run_until(Duration::from_secs(20), || playback.restarts() > restarts
                && playback.is_playing()
                && played.get() < Duration::from_secs(3)
                && played.get() > Duration::from_millis(500)),
            "playback did not go on after the restart (playing {}, at {:?})",
            playback.is_playing(),
            played.get()
        );
        probes(&playback).native_error(&old_uri, "late old-reader error", None);
        assert!(!playback.has_failed());
        assert_eq!(server.seeks(), [Duration::from_secs(3)]);
        assert_eq!(server.open(), 1);
        playback.stop();
        run_until(Duration::from_secs(2), || server.open() == 0);
        assert_eq!(server.open(), 0, "the encode was not ended");
    }

    /// A converted output being encoded has no length of its own, and
    /// GstPlay may say none: the views show the catalog's from the start.
    fn a_converted_playback_shows_the_catalogs_length() {
        let dir = TestDir::new_blocking("spoolframe-converted-length");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 12);
        let server = Arc::new(films(path).converting(64 * 1024));
        let catalog = crate::views::Facts::of(&film())
            .length
            .expect("the film has a length");
        let playback = start_film(&server, None);
        let seen = Rc::new(Cell::new(false));
        {
            let seen = seen.clone();
            playback.subscribe(move |change| {
                if let Change::Position { length, .. } = change {
                    seen.set(seen.get() || *length == catalog);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(10), || seen.get()),
            "the views never had the catalog's length ({catalog:?})"
        );
        playback.stop();
    }

    /// A converted playback's subtitle, read as text by the server
    /// (P2-07), is waited for, and the encode is opened once with it: a
    /// subtitle handed over as it started made GstPlay restart, which on
    /// VA-API failed to link the overlay.
    fn a_converted_playback_waits_for_its_subtitle_and_opens_once_with_it() {
        let dir = TestDir::new_blocking("spoolframe-late-subtitle");
        let path = dir.join("clip.mkv");
        // Outlasts the SDK's wait before it asks for the subtitle again.
        clip_lasting(&path, 12);
        let server = films(path).converting(64 * 1024).reading_subtitle(1);
        let playback = start_film(&Arc::new(server), None);
        let played = Rc::new(Cell::new(Duration::ZERO));
        let waited = Rc::new(Cell::new(false));
        {
            let (played, waited) = (played.clone(), waited.clone());
            playback.subscribe(move |change| {
                match change {
                    Change::Position { at, .. } => played.set(*at),
                    Change::WaitingForSubtitles => waited.set(true),
                    _ => {}
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(30), || playback.is_playing()
                && played.get() > Duration::from_millis(300)),
            "the converted playback never played (at {:?})",
            played.get()
        );
        let shown = playback
            .now()
            .is_some_and(|c| c.subtitle_file.borrow().is_some())
            && playback.subtitles_on.get();
        assert_eq!(
            (waited.get(), playback.restarts(), shown),
            (true, 0, true),
            "(said it waits, restarts, subtitle shown)"
        );
        playback.stop();
    }

    /// The track failures `playback` tells of, from now on.
    fn track_failures(playback: &Rc<Playback>) -> Rc<RefCell<Vec<String>>> {
        let failed = Rc::new(RefCell::new(Vec::<String>::new()));
        let pushed = failed.clone();
        playback.subscribe(move |change| {
            if let Change::TrackFailed(message) = change {
                pushed.borrow_mut().push(message.to_string());
            }
            true
        });
        failed
    }

    /// A direct play whose subtitle the server has ready (read as text
    /// before): the player waits for it and opens the file with it, so
    /// GstPlay is never handed a subtitle mid-start. Handed one then, a
    /// VA-API decoder into a GL sink failed to negotiate ("DMABuf caps
    /// negotiated without … VideoMeta") and the start broke.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_subtitle_ready_at_the_start_is_in_the_first_load() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-ready-subtitle");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 6);
        let server = films(path).reading_subtitle(0);
        let playback = start_film(&Arc::new(server), None);
        let failed = track_failures(&playback);
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()
                && playback.position() > Duration::from_millis(300)),
            "the film never played"
        );
        let current = playback.now().unwrap();
        assert_eq!(
            (
                current.subtitle_file.borrow().is_some(),
                playback.subtitles_on.get(),
                current.subtitles_mid_play.get(),
                failed.borrow().clone(),
            ),
            (true, true, 0, Vec::<String>::new()),
            "(subtitle file, shown, handed mid-play, failures)"
        );
        playback.stop();
    }

    /// A direct play resumed with its subtitle ready seeks only once the
    /// overlay draws the subtitle, and plays from there. Paused after the
    /// preroll, the overlay rebuilds itself for the subtitle only when
    /// video flows again: the resume's seek met that rebuild, its flush
    /// was lost ("vqueue: Failed to push event"), and GstPlay stayed
    /// paused under the spinner (Banshee S04E04, on nimble).
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_resume_seeks_once_its_subtitle_is_drawn() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-resume-subtitle");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 6);
        let server = films(path).reading_subtitle(0);
        let from = Duration::from_secs(2);
        let playback = start_film(&Arc::new(server), Some(from));
        let failed = track_failures(&playback);
        // The overlay's state as each seek leaves the video sink.
        let seeks = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let (seeks, overlay) = (seeks.clone(), playback.backend.subtitle_readiness());
            probes(&playback).on_seek(Box::new(move || {
                seeks.lock().unwrap().push(*overlay.borrow());
            }));
        }
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()
                && playback.position() > from + Duration::from_millis(200)),
            "playing {} at {:?}",
            playback.is_playing(),
            playback.position()
        );
        assert_eq!(
            (
                seeks.lock().unwrap().first().copied(),
                failed.borrow().clone()
            ),
            (Some(SubtitleReadiness::Rendering), Vec::<String>::new()),
            "(the overlay as the resume's seek went out, failures)"
        );
        playback.stop();
    }

    /// The next film starts at its own start, though its subtitle is
    /// ready at once. It started where the last one was: the subtitle,
    /// handed to GstPlay as the new file was opening, made GstPlay start
    /// again and seek back to the position it still held, the last
    /// film's.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_next_film_starts_at_its_start_though_its_subtitle_is_ready_at_once() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-next-subtitle");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 12);
        let server = films(path).reading_subtitle(0);
        let playback = Playback::start(Playlist {
            session: Arc::new(server),
            items: vec![film(), second_film()],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_secs(4)),
            "the first film never got past 4 s"
        );
        playback.next();
        let second = second_film().id().clone();
        assert!(
            run_until(Duration::from_secs(20), || playback
                .current()
                .is_some_and(|i| *i.id() == second)
                && playback.is_playing()
                && playback.position() > Duration::from_millis(300)),
            "the second film never played"
        );
        assert!(
            playback.position() < Duration::from_secs(3),
            "the second film started at {:?}, where the first one was",
            playback.position()
        );
        playback.stop();
    }

    /// The volume chosen stays when the next film loads, and the next
    /// playback, on an engine of its own, starts at it. Run through each
    /// engine (`the_volume_chosen_is_kept_through_*`): one that sets its
    /// own volume on a load would lose it there.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_volume_chosen_is_kept_on_the_next_film_and_the_next_playback() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-kept-volume");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 12);
        let server = Arc::new(films(path));
        // Where the app keeps it: the settings file.
        let kept = Rc::new(Cell::new(1.0));
        let keep = |playback: &Rc<Playback>| {
            let kept = kept.clone();
            playback.keep_volume(kept.get(), move |volume| kept.set(volume));
        };
        let first = Playback::start(Playlist {
            session: server.clone(),
            items: vec![film(), second_film()],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        keep(&first);
        assert!(
            run_until(Duration::from_secs(20), || first.position()
                > Duration::from_secs(1)),
            "the first film never played"
        );
        first.set_volume(0.3);
        first.next();
        let second = second_film().id().clone();
        assert!(
            run_until(Duration::from_secs(20), || first
                .current()
                .is_some_and(|i| *i.id() == second)
                && first.position() > Duration::from_millis(500)),
            "the second film never played"
        );
        let on_the_next_film = first.volume();
        first.stop();
        drop(first);
        let next = start_film(&server, None);
        keep(&next);
        assert!(
            run_until(Duration::from_secs(20), || next.position()
                > Duration::from_millis(500)),
            "the next playback never played"
        );
        let on_the_next_playback = next.volume();
        next.stop();
        assert_eq!(
            (
                (on_the_next_film * 100.).round(),
                (on_the_next_playback * 100.).round()
            ),
            (30., 30.)
        );
    }

    /// `seconds` of H.264 in Matroska with two FLAC audio tracks and a
    /// text subtitle stream of its own, a cue each second ("inside N"),
    /// as an episode with tracks of its own has.
    fn clip_with_tracks(path: &Path, seconds: u32) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! videoconvert ! x264enc ! h264parse ! matroskamux name=mux ! filesink location={} \
             audiotestsrc num-buffers={audio} ! audioconvert ! flacenc ! flacparse ! mux. \
             audiotestsrc num-buffers={audio} freq=880 ! audioconvert ! flacenc ! flacparse ! mux. \
             appsrc name=text format=time caps=text/x-raw,format=utf8 ! mux.subtitle_%u",
            seconds * 30,
            path.display(),
            audio = seconds * 44_100 / 1024 + 1,
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let text = pipeline.by_name("text").unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        for n in 0..seconds {
            let mut cue = gst::Buffer::from_slice(format!("inside {n}").into_bytes());
            {
                let cue = cue.get_mut().unwrap();
                cue.set_pts(gst::ClockTime::from_seconds(n.into()));
                cue.set_duration(gst::ClockTime::from_mseconds(900));
            }
            let _ = text.emit_by_name::<gst::FlowReturn>("push-buffer", &[&cue]);
        }
        let _ = text.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(60),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the clip is written");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// The server's subtitle as an SRT with a cue each second ("outside
    /// N") for `seconds`.
    fn srt_lasting(seconds: u32) -> String {
        (0..seconds)
            .map(|n| {
                format!(
                    "{}\n00:00:{n:02},000 --> 00:00:{n:02},900\noutside {n}\n\n",
                    n + 1
                )
            })
            .collect()
    }

    /// The text that reaches playbin3's subtitle overlays from now on.
    fn cues_drawn(playbin: &gst::Element) -> Arc<std::sync::Mutex<Vec<String>>> {
        let cues = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = cues.clone();
        playbin
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .connect_deep_element_added(move |_, _, element| {
                if !element
                    .factory()
                    .is_some_and(|f| f.name() == "subtitleoverlay")
                {
                    return;
                }
                let kept = kept.clone();
                let pad = element.static_pad("subtitle_sink").unwrap();
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
                        && let Ok(map) = buffer.map_readable()
                    {
                        kept.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&map).into_owned());
                    }
                    gst::PadProbeReturn::Ok
                });
            });
        cues
    }

    /// A direct play's external subtitle shows from the start beside the
    /// file's own subtitles, which the engine would pick first. Through
    /// Clapper it failed at once ("Couldn't show this subtitle"): Clapper
    /// picks a stream on its own thread, later, so the subtitle's held
    /// cues were let through before playbin3 had selected it, and met
    /// not-linked.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_external_subtitle_shows_beside_the_files_own_subtitles() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-beside-own-subtitles");
        let path = dir.join("clip.mkv");
        clip_with_tracks(&path, 12);
        let server = films(path)
            .reading_subtitle(0)
            .with_subtitle_text(srt_lasting(12));
        let playback = start_film(&Arc::new(server), None);
        let playbin = probes(&playback)
            .playbin3()
            .expect("the test plays through a playbin3 engine");
        let cues = cues_drawn(&playbin);
        let failed = track_failures(&playback);
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_secs(3)
                || !failed.borrow().is_empty()),
            "the film never played past 3 s"
        );
        let shown = cues
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("outside"));
        assert_eq!(
            (shown, failed.borrow().clone()),
            (true, Vec::<String>::new()),
            "(the external subtitle drawn, failures)"
        );
        playback.stop();
    }

    /// A subtitle error once: the item plays on from where it was with
    /// the subtitle still, as a second start with it worked, and nothing
    /// is said. Twice: the subtitle goes, from GstPlay too, and that is
    /// said once. It said "not shown" while showing it, several times.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_subtitle_failing_once_plays_on_with_it_and_twice_says_so_once() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-failing-subtitle");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 12);
        let server = films(path).reading_subtitle(0);
        let playback = start_film(&Arc::new(server), None);
        let failed = track_failures(&playback);
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()
                && playback.subtitles_on.get()),
            "the film never played with its subtitle"
        );
        playback.subtitle_failed("not-linked");
        let kept = playback.now().unwrap().subtitle_file.borrow().is_some();
        assert_eq!((kept, failed.borrow().len()), (true, 0), "(kept, said)");
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()),
            "it did not play on after the first error"
        );
        playback.subtitle_failed("not-linked");
        playback.subtitle_failed("not-linked");
        let current = playback.now().unwrap();
        assert_eq!(
            (
                current.subtitle_file.borrow().is_some(),
                probes(&playback).has_subtitle(),
                failed.borrow().clone(),
            ),
            (false, false, vec![external_subtitle::NOT_SHOWN.to_owned()]),
            "(kept, given to GstPlay, said)"
        );
        playback.stop();
    }

    /// The film converted with no subtitle, as the episode started, on a
    /// server that copies a chosen one into the output; and the track
    /// failures it tells of. Played past its first second.
    fn converted_without_a_subtitle(path: PathBuf) -> (Rc<Playback>, Rc<RefCell<Vec<String>>>) {
        let server = films(path).converting(64 * 1024).copying_subtitle();
        // Without a subtitle, as the episode started.
        let playback = Playback::start(Playlist {
            session: Arc::new(server),
            items: vec![film()],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: Some(Selection::default()),
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        let failed = Rc::new(RefCell::new(Vec::<String>::new()));
        {
            let failed = failed.clone();
            playback.subscribe(move |change| {
                if let Change::TrackFailed(message) = change {
                    failed.borrow_mut().push(message.to_string());
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_secs(1)),
            "the converted playback never played"
        );
        assert!(
            !playback.plan().as_ref().is_some_and(carries_its_subtitle),
            "the first encode already had the subtitle"
        );
        (playback, failed)
    }

    /// Whether a converted output has its subtitle as a stream to show.
    fn carries_its_subtitle(plan: &PlaybackPlan) -> bool {
        tracks::map_selection(&MediaTracks::default(), plan, Selection::default()).subtitle
            == SubtitleHandling::InOutput
    }

    /// Whether `playback` shows the subtitle its output now carries.
    fn shows_the_copied_subtitle(playback: &Playback) -> bool {
        playback.plan().as_ref().is_some_and(carries_its_subtitle)
            && playback.is_playing()
            && playback.subtitles_on.get()
    }

    /// A subtitle chosen mid-play (one just downloaded) on a converted
    /// playback starts it again with the subtitle copied into the output
    /// (`copy:srt`), and the player shows that stream. It said "Couldn't
    /// turn on subtitles" instead: the first encode had none, so subtitles
    /// were off, and GstPlay refused the new encode's track until they
    /// were turned on.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_subtitle_chosen_mid_play_shows_from_the_converted_output() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-copied-subtitle");
        let path = dir.join("clip.mkv");
        clip_with_subtitle(&path);
        let (playback, failed) = converted_without_a_subtitle(path);
        playback.use_subtitle(0);
        assert!(
            run_until(Duration::from_secs(20), || shows_the_copied_subtitle(
                &playback
            ) || !failed.borrow().is_empty()),
            "the subtitle never showed (plan {:?}, playing {})",
            playback.plan(),
            playback.is_playing()
        );
        assert_eq!(*failed.borrow(), Vec::<String>::new());
        playback.stop();
    }

    /// The menu names a subtitle stream the server's way, by the item's
    /// track it carries: GstPlay knows only its format ("SubRip", Banshee
    /// S3E9), which said nothing of which track it was. A pick of it is
    /// what shows, for Timing and the next track asked for.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_carried_subtitle_is_named_as_the_server_names_it_and_a_pick_shows_it() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-named-subtitle");
        let path = dir.join("clip.mkv");
        clip_with_subtitle(&path);
        let (playback, failed) = converted_without_a_subtitle(path);
        playback.use_subtitle(1);
        assert!(
            run_until(Duration::from_secs(20), || shows_the_copied_subtitle(
                &playback
            ) || !failed.borrow().is_empty()),
            "the subtitle never showed (plan {:?})",
            playback.plan()
        );
        assert_eq!(*failed.borrow(), Vec::<String>::new());
        let info = || playback.now()?.media_info.borrow().clone();
        assert!(
            run_until(Duration::from_secs(20), || info()
                .is_some_and(|i| !i.subtitles.is_empty())),
            "GstPlay never listed the carried subtitle"
        );
        let (current, info) = (playback.now().unwrap(), info().unwrap());
        let name = {
            let tracks = current.track_list.borrow();
            spoolframe_linux_core::format::subtitle_track(&tracks.as_ref().unwrap().subtitles[1])
        };
        assert_eq!(playback.subtitle_streams(&info), [Some((1, name))]);
        playback.subtitle_picked()(None);
        let off = current.selected.get().and_then(|s| s.subtitle);
        playback.subtitle_picked()(Some(1));
        let on = current.selected.get().and_then(|s| s.subtitle);
        assert_eq!((off, on), (None, Some(1)));
        playback.stop();
    }

    /// A playback started without a subtitle offers the item's other
    /// tracks in its menu, a downloaded one among them, though its stream
    /// has none of them; picking one starts it again with that track,
    /// which shows. The menu listed only the stream's own, so a track
    /// downloaded before could be had only by searching for it again.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_menu_offers_a_track_the_stream_lacks_and_shows_it() {
        use gtk::prelude::*;
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-menu-track");
        let path = dir.join("clip.mkv");
        clip_with_subtitle(&path);
        let (playback, failed) = converted_without_a_subtitle(path);
        let info = playback.now().unwrap().media_info.borrow().clone().unwrap();
        let offered = playback.subtitles_elsewhere().map(|e| e.tracks);
        assert!(
            offered.as_ref().is_some_and(|t| !t.is_empty()),
            "the menu offers no track the stream lacks ({offered:?})"
        );
        let menu = playback.track_menu(&info);
        // Hung from a button, as the player's is.
        let button = gtk::MenuButton::new();
        button.set_popover(Some(&menu));
        // The menu's lists: audio, subtitles, quality.
        let mut lists = Vec::new();
        let mut stack = vec![menu.clone().upcast::<gtk::Widget>()];
        while let Some(widget) = stack.pop() {
            if widget.has_css_class("pick-list") {
                lists.push(widget.clone().downcast::<gtk::ListBox>().unwrap());
            }
            let mut child = widget.last_child();
            while let Some(c) = child {
                child = c.prev_sibling();
                stack.push(c);
            }
        }
        let subtitles = &lists[1];
        // Off, the stream's own, then the first track it lacks.
        let row = 1 + info.subtitles.len() as i32;
        subtitles.row_at_index(row).unwrap().emit_activate();
        assert!(
            run_until(Duration::from_secs(20), || shows_the_copied_subtitle(
                &playback
            ) || !failed.borrow().is_empty()),
            "the picked track never showed (plan {:?}, playing {})",
            playback.plan(),
            playback.is_playing()
        );
        assert_eq!(*failed.borrow(), Vec::<String>::new());
        button.set_popover(None::<&gtk::Popover>);
        drop((lists, button, menu));
        playback.stop();
    }

    /// A queue saved at the last run comes back prerolled at its position,
    /// paused, and plays on Play (P1-23).
    fn a_restored_queue_waits_paused_where_it_was() {
        let dir = TestDir::new_blocking("spoolframe-restore");
        let path = dir.join("clip.mkv");
        clip(&path);
        let queue = Queue::new(vec![film()], 0, None, Vec::new());
        let playback = Playback::restore(
            Arc::new(films(path)),
            queue,
            Duration::from_secs(2),
            None,
            None,
            Default::default(),
        )
        .unwrap();
        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        // Prerolled and sought, then left paused for a while.
        run_until(Duration::from_secs(5), || false);
        assert!(
            !playback.is_playing() && played.get() >= Duration::from_secs(2),
            "playing {} at {:?}",
            playback.is_playing(),
            played.get()
        );
        playback.toggle();
        assert!(
            run_until(Duration::from_secs(10), || playback.is_playing()
                && played.get() > Duration::from_millis(2_200)),
            "Play did not play on from the saved position"
        );
        playback.stop();
    }

    /// A resume prerolls paused, seeks, and plays from there by itself.
    fn resuming_plays_from_where_it_stopped() {
        let dir = TestDir::new_blocking("spoolframe-resume");
        let path = dir.join("clip.mkv");
        clip(&path);
        let playback = start_film(&Arc::new(films(path)), Some(Duration::from_secs(2)));
        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()
                && played.get() > Duration::from_millis(2_200)),
            "playing {} at {:?}",
            playback.is_playing(),
            played.get()
        );
        playback.stop();
    }

    /// Pausing reports the position at once, not at the next 10 s tick.
    fn pausing_saves_where_playback_got_to() {
        let dir = TestDir::new_blocking("spoolframe-pause");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let playback = start_film(&server, None);
        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        assert!(run_until(Duration::from_secs(20), || played.get()
            > Duration::from_secs(1)));
        playback.toggle();
        assert!(
            run_until(Duration::from_secs(3), || !server.reports().is_empty()),
            "pausing reported nothing"
        );
        let (_, position) = server.reports()[0].clone();
        assert!(position >= Duration::from_secs(1), "reported {position:?}");
        playback.stop();
    }

    /// Another audio track picked while a conversion plays (`change_audio`
    /// on a 0.20 server, or a new start with it on an older one) plays on
    /// from where the viewer was, with the new track, through the engine:
    /// the controller's new reader, resume and watchdog carry it as they
    /// carry a quality change or a subtitle only the server has.
    fn audio_picked_in_a_conversion_plays_on_from_there(serving: MockPlayback, starts: usize) {
        let server = Arc::new(serving);
        let playback = start_film(&server, None);
        assert!(
            run_until(Duration::from_secs(20), || playback.is_playing()
                && playback.position() > Duration::from_secs(2)),
            "the conversion never got past 2 s"
        );
        let at = playback.position();
        let info = playback.media_info().expect("the streams were listed");
        playback.pick_audio(&info, 2);
        let carried = || {
            matches!(
                playback.plan(),
                Some(PlaybackPlan::Converted { audio: Some(a), .. }) if a.index == 2
            )
        };
        assert!(
            run_until(Duration::from_secs(20), || playback.has_failed()
                || (carried()
                    && playback.is_playing()
                    && playback.position() > at + Duration::from_millis(500))),
            "(failed, carried track 2, playing, at): {:?}",
            (
                playback.has_failed(),
                carried(),
                playback.is_playing(),
                playback.position()
            )
        );
        assert_eq!(
            (playback.has_failed(), server.starts().len()),
            (false, starts),
            "(failed, starts)"
        );
        assert!(
            playback.position() > at.saturating_sub(Duration::from_millis(500)),
            "it went back to {:?} from {at:?}",
            playback.position()
        );
        playback.stop();
    }

    fn audio_changed_by_the_server_plays_on_from_there() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-change-audio");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 10);
        audio_picked_in_a_conversion_plays_on_from_there(
            films(path).converting(64 * 1024).changing_audio(),
            1,
        );
    }

    fn audio_started_again_without_change_audio_plays_on_from_there() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-restart-audio");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 10);
        audio_picked_in_a_conversion_plays_on_from_there(films(path).converting(64 * 1024), 2);
    }

    /// Choosing a bitrate while a film plays makes it a conversion that
    /// plays on from there, and Original brings the file back (P6-06).
    fn a_quality_chosen_while_playing_plans_it_again() {
        use spoolframe_client_sdk::PlaybackQuality;
        let dir = TestDir::new_blocking("spoolframe-quality");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let playback = start_film(&server, None);
        assert!(run_until(Duration::from_secs(20), || playback.position()
            > Duration::from_secs(1)));
        let failed = || playback.has_failed();
        let plays_as = |converted: bool| {
            run_until(Duration::from_secs(20), || {
                failed()
                    || (matches!(playback.plan(), Some(PlaybackPlan::Converted { .. }))
                        == converted
                        && playback.is_playing())
            }) && !failed()
        };
        playback.set_quality(PlaybackQuality::Bitrate(4_000_000));
        assert!(plays_as(true), "the 4 Mbit/s choice did not play converted");
        playback.set_quality(PlaybackQuality::Original);
        assert!(plays_as(false), "Original did not play the file again");
        let asked: Vec<_> = server
            .quality_changes()
            .into_iter()
            .map(|(q, _)| q)
            .collect();
        assert_eq!(
            asked,
            [
                PlaybackQuality::Bitrate(4_000_000),
                PlaybackQuality::Original
            ]
        );
        assert_eq!(server.open(), 1);
        playback.stop();
    }

    /// A quality picked on the item page is the one the playback starts
    /// with.
    fn a_quality_chosen_before_playing_starts_with_it() {
        let dir = TestDir::new_blocking("spoolframe-quality-start");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let capped = spoolframe_client_sdk::PlaybackQuality::Bitrate(2_000_000);
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items: vec![film()],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: capped,
            display: None,
            from_playlist: None,
        })
        .unwrap();
        assert!(
            run_until(Duration::from_secs(20), || playback.plan().is_some()),
            "the playback never started"
        );
        let asked: Vec<_> = server
            .starts()
            .into_iter()
            .map(|s| s.options.quality)
            .collect();
        assert_eq!(asked, [capped]);
        assert!(matches!(
            playback.plan(),
            Some(PlaybackPlan::Converted { .. })
        ));
        playback.stop();
    }

    /// A direct play the link is too slow for is planned again as a
    /// conversion (P6-06): the SDK swaps the plan in and the direct
    /// reader's read fails as restarted. The player reads the conversion
    /// from where the viewer was, instead of failing.
    fn a_direct_play_planned_again_plays_on_converted() {
        let dir = TestDir::new_blocking("spoolframe-replanned");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        let playback = start_film(&server, None);
        assert!(run_until(Duration::from_secs(20), || playback.position()
            > Duration::from_secs(1)));
        assert!(matches!(playback.plan(), Some(PlaybackPlan::Direct { .. })));
        let managed = playback.now().unwrap().managed.borrow().clone().unwrap();
        glib::MainContext::default()
            .block_on(managed.limit(1_000_000))
            .unwrap();
        // What the direct reader's next read tells the player.
        let uri = probes(&playback).playback_uri().unwrap();
        probes(&playback).native_error(&uri, "", Some((source::REPLANNED, None)));
        let failed = || playback.has_failed();
        assert!(
            run_until(Duration::from_secs(20), || failed()
                || (matches!(
                    playback.plan(),
                    Some(PlaybackPlan::Converted { .. })
                ) && playback.is_playing()
                    && playback.position() > Duration::from_millis(500))),
            "the conversion did not play (plan {:?}, playing {}, at {:?})",
            playback.plan(),
            playback.is_playing(),
            playback.position()
        );
        assert!(!failed());
        assert_eq!(server.open(), 1);
        playback.stop();
    }

    /// The server ends a converted playback mid-read, as one that idled
    /// out: the SDK starts it again, and its reader, whose bytes were the
    /// old encode's, is replaced from the new one's start. Playback goes
    /// on instead of failing.
    fn a_converted_playback_the_server_ended_plays_on() {
        let dir = TestDir::new_blocking("spoolframe-resumed");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = films(path).converting(16 * 1024).expiring_at(32 * 1024);
        let server = Arc::new(server);
        let playback = start_film(&server, None);
        let failed = Rc::new(RefCell::new(None));
        {
            let failed = failed.clone();
            playback.subscribe(move |change| {
                if let Change::Failed(error) = change {
                    failed.replace(Some(error.to_string()));
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_secs(1)
                || failed.borrow().is_some()),
            "the resumed playback never got past a second"
        );
        assert_eq!(failed.borrow().clone(), None);
        assert_eq!(server.starts().len(), 2);
        assert_eq!(server.open(), 1);
        playback.stop();
    }

    /// Paused playbacks on a mock server, apart from
    /// [`playback_on_a_mock_server`]: each waits paused for
    /// [`PAUSED_PAST_IDLE`], minutes of the SDK's real keep-alive.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink; waits 5 minutes"]
    fn paused_playbacks_on_a_mock_server() {
        gtk::init().unwrap();
        init().unwrap();
        a_paused_film_keeps_its_playback_alive();
        a_paused_song_keeps_its_playback_alive();
    }

    /// Paused past the server's idle limit, a film keeps its playback: the
    /// SDK sends the paused position every
    /// [`ManagedPlayback::KEEP_ALIVE`], which counts as use. With no reads
    /// or reports, the server ends a paused playback (5 minutes then).
    fn a_paused_film_keeps_its_playback_alive() {
        let dir = TestDir::new_blocking("spoolframe-paused-film");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path).with_handle_idle(PAUSED_IDLE));
        let playback = start_film(&server, None);
        assert!(run_until(Duration::from_secs(20), || playback.position()
            > Duration::from_secs(1)));
        playback.toggle();
        assert!(run_until(Duration::from_secs(3), || !playback.is_playing()));
        let paused_at = playback.position();
        run_until(PAUSED_PAST_IDLE, || false);
        assert_eq!(server.live(), 1, "the paused playback idled out");
        let reports = server.reports();
        assert!(
            reports.len() >= 3,
            "paused, the film reported only {reports:?}"
        );
        let (_, last) = reports.last().unwrap().clone();
        assert!(
            last.abs_diff(paused_at) < Duration::from_millis(500),
            "reported {last:?}, paused at {paused_at:?}"
        );
        playback.stop();
    }

    /// A paused song keeps its playback too, by reporting where it is
    /// paused: tracks are recorded now (PX-52).
    fn a_paused_song_keeps_its_playback_alive() {
        let dir = TestDir::new_blocking("spoolframe-paused-song");
        let path = dir.join("clip.mkv");
        clip(&path);
        let track = song();
        let track_id = &track.id().clone();
        let server = MockPlayback::new(Some(path), [track.clone()]);
        let server = Arc::new(server.with_handle_idle(PAUSED_IDLE));
        let playback = Playback::start(Playlist {
            session: server.clone(),
            items: vec![track],
            index: 0,
            queued: Vec::new(),
            from: None,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap();
        assert!(run_until(Duration::from_secs(20), || playback.position()
            > Duration::from_secs(1)));
        playback.toggle();
        assert!(run_until(Duration::from_secs(3), || !playback.is_playing()));
        run_until(PAUSED_PAST_IDLE, || false);
        assert_eq!(server.live(), 1, "the paused playback idled out");
        let reports = server.reports();
        assert!(
            reports.len() >= 2 && reports.iter().all(|(id, _)| id == track_id),
            "paused, the song reported only {reports:?}"
        );
        playback.stop();
    }

    /// The pause tests' server's idle limit: past the SDK's keep-alive
    /// and the 10 s tick that sends it.
    const PAUSED_IDLE: Duration = Duration::from_secs(75);

    /// How long the pause tests wait paused: twice their server's idle
    /// limit, and two keep-alives.
    const PAUSED_PAST_IDLE: Duration = Duration::from_secs(150);

    /// A film played from `clip`: it starts, plays, moves on, tells a
    /// view that attaches late where it is, and stops.
    fn a_playback_plays_and_tells_a_late_view_where_it_is() {
        let dir = TestDir::new_blocking("spoolframe-playback");
        let path = dir.join("clip.mkv");
        clip(&path);
        let playback = start_film(&Arc::new(films(path)), None);

        let played = Rc::new(Cell::new(Duration::ZERO));
        {
            let played = played.clone();
            playback.subscribe(move |change| {
                if let Change::Position { at, .. } = change {
                    played.set(*at);
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || played.get()
                > Duration::from_secs(1)),
            "playback never got past a second"
        );
        assert!(playback.is_playing());

        // A view made now hears the item and the position at once.
        let heard = Rc::new(RefCell::new((false, Duration::ZERO)));
        {
            let heard = heard.clone();
            playback.subscribe(move |change| {
                match change {
                    Change::Item(_) => heard.borrow_mut().0 = true,
                    Change::Position { at, .. } => heard.borrow_mut().1 = *at,
                    _ => {}
                }
                true
            });
        }
        let (item_heard, position) = *heard.borrow();
        assert!(item_heard && position > Duration::from_secs(1));

        playback.stop();
        run_until(Duration::from_secs(2), || !playback.is_playing());
        assert!(!playback.is_playing());
    }

    /// The admin stops the playback before the file is read: the player
    /// says it stopped, not that it failed.
    fn a_playback_the_admin_stopped_says_so() {
        let dir = TestDir::new_blocking("spoolframe-stopped");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = films(path).with_playbacks_stopped();
        let playback = start_film(&Arc::new(server), None);
        let (stopped, failed) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        {
            let (stopped, failed) = (stopped.clone(), failed.clone());
            playback.subscribe(move |change| {
                match change {
                    Change::Stopped => stopped.set(true),
                    Change::Failed(_) => failed.set(true),
                    _ => {}
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || stopped.get() || failed.get()),
            "neither stopped nor failed"
        );
        assert!(stopped.get() && !failed.get());
        playback.stop();
    }

    fn a_session_ended_under_a_playback_says_so() {
        let dir = TestDir::new_blocking("spoolframe-signed-out");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = films(path).with_sessions_ending();
        let playback = start_film(&Arc::new(server), None);
        let (stopped, failed) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        {
            let (stopped, failed) = (stopped.clone(), failed.clone());
            playback.subscribe(move |change| {
                match change {
                    Change::SignedOut => stopped.set(true),
                    Change::Failed(_) => failed.set(true),
                    _ => {}
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || stopped.get() || failed.get()),
            "neither stopped nor failed"
        );
        assert!(stopped.get() && !failed.get());
        playback.stop();
    }

    /// The server goes away before the file is read: the playback says it
    /// failed (the player shows the error) instead of waiting forever, and
    /// shutting down afterwards releases it.
    fn a_server_that_goes_away_fails_the_playback() {
        let dir = TestDir::new_blocking("spoolframe-gone");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = Arc::new(films(path));
        server.go_away();
        let playback = start_film(&server, None);
        let failed = Rc::new(RefCell::new(None::<String>));
        {
            let failed = failed.clone();
            playback.subscribe(move |change| {
                if let Change::Failed(error) = change {
                    failed.replace(Some(error.to_string()));
                }
                true
            });
        }
        assert!(
            run_until(Duration::from_secs(20), || failed.borrow().is_some()),
            "the playback never said it failed"
        );
        shutdown();
        assert!(!playback.is_playing());
    }

    /// A finished download (PX-38) plays from its file through playbin3
    /// with no session, alone: no queue to carry or save. Pausing keeps its
    /// place on the client, and playing to its end marks it watched there,
    /// which stopping at the end does not undo.
    fn a_finished_download_plays_offline_to_its_end() {
        let dir = TestDir::new_blocking("spoolframe-download");
        let path = dir.join("clip.mkv");
        clip(&path);
        let download = mock::playback::download("clip", film(), path);
        let client = Arc::new(MockDownloads::new(download.clone()));
        let item = LocalItem::of(&download, client.clone()).unwrap();
        let playback = Playback::play_local(item, None, None, None).unwrap();
        assert!(playback.session().is_none() && playback.carry().is_empty());
        let kept = |call: DownloadCall| client.calls().contains(&call);
        let kept_place = || {
            client.calls().iter().any(
                |call| matches!(call, DownloadCall::Position(at) if *at >= Duration::from_secs(1)),
            )
        };
        assert!(
            run_until(Duration::from_secs(20), || playback.position()
                > Duration::from_secs(1)),
            "the download never got past a second"
        );
        playback.toggle();
        assert!(
            run_until(Duration::from_secs(3), kept_place),
            "pausing kept no place ({:?})",
            client.calls()
        );
        playback.toggle();
        assert!(
            run_until(Duration::from_secs(20), || kept(DownloadCall::Watched(
                true
            ))),
            "the end did not mark it watched ({:?})",
            client.calls()
        );
        playback.stop();
        run_until(Duration::from_secs(1), || false);
        let calls = client.calls();
        let watched = calls.iter().position(|c| *c == DownloadCall::Watched(true));
        assert_eq!(
            calls.last(),
            Some(&DownloadCall::Watched(true)),
            "stopping at the end undid it ({calls:?}, watched at {watched:?})"
        );
    }

    /// A download resumed offline plays from where it was left, not from
    /// its start: thirty seconds of film resumed at twenty is past fifteen
    /// (the keyframe before twenty) within ten seconds, which from its
    /// start it could not be. The engine's own position, not the one the
    /// views are shown while the seek is in flight.
    fn a_download_resumes_where_it_was_left(engine: engine::Engine) {
        #[cfg(any(feature = "clapper", feature = "mpv"))]
        engine::choose_for_this_test(engine);
        #[cfg(not(any(feature = "clapper", feature = "mpv")))]
        let _ = engine;
        gtk::init().unwrap();
        init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-download-resume");
        let path = dir.join("clip.mkv");
        clip_lasting(&path, 30);
        let download = mock::playback::download("clip", film(), path);
        let client = Arc::new(MockDownloads::new(download.clone()));
        let item = LocalItem::of(&download, client).unwrap();
        let playback =
            Playback::play_local(item, Some(Duration::from_secs(20)), None, None).unwrap();
        let resumed = run_until(Duration::from_secs(10), || {
            playback.is_playing()
                && playback
                    .backend
                    .position()
                    .is_some_and(|at| at > Duration::from_secs(15))
        });
        let at = playback.backend.position();
        playback.stop();
        assert!(resumed, "the download did not resume at 20 s (at {at:?})");
    }

    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_download_resumes_where_it_was_left_through_spoolframe_gst() {
        a_download_resumes_where_it_was_left(engine::Engine::SpoolframeGst);
    }

    #[cfg(feature = "clapper")]
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_download_resumes_where_it_was_left_through_clapper() {
        a_download_resumes_where_it_was_left(engine::Engine::Clapper);
    }

    #[cfg(feature = "mpv")]
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_download_resumes_where_it_was_left_through_mpv() {
        gst::init().unwrap();
        a_download_resumes_where_it_was_left(engine::Engine::Mpv);
    }

    /// A download playing through the fake backend, on a main loop of the
    /// test's own: `test` drives the fake's engine and reads the playback.
    fn on_a_fake(test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>)) {
        on_a_fake_with(None, test)
    }

    /// [`on_a_fake`], the download's tracks `selection` asked for.
    fn on_a_fake_with(
        selection: Option<Selection>,
        test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>),
    ) {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let path = std::env::temp_dir().join("spoolframe-fake.mkv");
                let download = mock::playback::download("clip", film(), path);
                let client = Arc::new(MockDownloads::new(download.clone()));
                let item = LocalItem::of(&download, client).unwrap();
                let backend = FakeBackend::new();
                let engine = backend.engine();
                let playback = Playback::play_local_on(Box::new(backend), item, None, selection);
                test(&playback, &engine);
                playback.stop();
            })
            .unwrap();
    }

    /// How many first frames `playback` tells its views from now on.
    fn first_frames(playback: &Playback) -> Rc<Cell<u32>> {
        let told = Rc::new(Cell::new(0));
        let count = told.clone();
        playback.subscribe(move |change| {
            if let Change::FirstFrame = change {
                count.set(count.get() + 1);
            }
            true
        });
        told
    }

    #[test]
    fn a_loads_first_frame_ends_the_start() {
        on_a_fake(|playback, engine| {
            let told = first_frames(playback);
            engine.tell(BackendEvent::FirstFrame(engine.load()));
            assert_eq!(told.get(), 1);
        });
    }

    /// A late frame of the load before a reload must not end the new
    /// load's start: the player would show a black screen with no word.
    #[test]
    fn a_retired_loads_frame_does_not_end_a_new_start() {
        on_a_fake(|playback, engine| {
            let told = first_frames(playback);
            let retired = engine.load();
            playback.backend.load(LoadRequest {
                source: MediaSource::File("file:///again.mkv".into()),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            });
            engine.tell(BackendEvent::FirstFrame(retired));
            assert_eq!(told.get(), 0);
        });
    }

    /// The download opens through the backend as a file, as video, with
    /// no subtitle beside it: what a backend needs to open it is all in
    /// the request, nothing of GstPlay's.
    #[test]
    fn a_download_opens_as_a_file_through_any_backend() {
        on_a_fake(|_, engine| {
            let path = std::env::temp_dir().join("spoolframe-fake.mkv");
            let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(path));
            assert_eq!(
                engine.calls().first(),
                Some(&FakeCall::Load(
                    uri.to_string(),
                    MediaKind::Video,
                    None,
                    None
                ))
            );
        });
    }

    /// A canvas mode measures the audio and shows no effect; an effect is
    /// the backend's own by its id, unmeasured; the cover is neither.
    /// Nothing of it names an engine.
    #[test]
    fn a_visualizer_choice_reaches_the_backend_as_analysis_or_effect() {
        use crate::visualizer::{Choice, Mode};
        on_a_fake(|playback, engine| {
            let before = engine.calls().len();
            for choice in [
                Choice::Canvas(Mode::Radial),
                Choice::Effect("scope".into()),
                Choice::Cover,
            ] {
                assert!(playback.set_visualizer(Some(&choice)));
            }
            assert_eq!(
                engine.calls()[before..],
                [
                    FakeCall::Analysis(true),
                    FakeCall::Visualization(None),
                    FakeCall::Analysis(false),
                    FakeCall::Visualization(Some("scope".into())),
                    FakeCall::Analysis(false),
                    FakeCall::Visualization(None),
                ]
            );
        });
    }

    /// A resume from `from` with an external subtitle shown, on the fake,
    /// whose seek has gone out once the overlay draws the subtitle. Gives
    /// the seeks the fake was asked for so far.
    fn resumed_with_a_subtitle(
        playback: &Rc<Playback>,
        engine: &Rc<FakeEngine>,
        from: Duration,
    ) -> impl Fn() -> Vec<Duration> {
        // GstPlay's resume: it plays muted first and seeks once the overlay
        // draws the subtitle, which is the path that reads it again.
        engine.set_capabilities(engine::BackendCapabilities {
            subtitle_needs_flow: true,
            ..Default::default()
        });
        let current = playback.now().unwrap();
        current.resume.set(Some(from));
        current.resuming.set(true);
        current
            .subtitle_file
            .replace(Some(std::env::temp_dir().join("spoolframe-fake.srt")));
        playback.subtitles_on.set(true);
        let seeks = {
            let engine = engine.clone();
            move || {
                engine
                    .calls()
                    .into_iter()
                    .filter_map(|c| match c {
                        FakeCall::Seek(to) => Some(to),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            }
        };
        // The length is known: the resume waits for the overlay to draw
        // the subtitle, then seeks.
        engine.tell(BackendEvent::Duration(
            engine.load(),
            Some(Duration::from_secs(600)),
        ));
        engine.set_readiness(SubtitleReadiness::Rendering);
        let context = glib::MainContext::thread_default().unwrap();
        let waited = std::time::Instant::now();
        while seeks().is_empty() && waited.elapsed() < Duration::from_secs(2) {
            context.iteration(false);
        }
        assert_eq!(seeks(), [from], "the resume's seek went out");
        seeks
    }

    /// A resume said to land short on a file that never buffers: GstPlay
    /// plays on through the seek and reports no Playing again. The first
    /// position that has played on past where the resume went shows it
    /// landed, and the subtitle is read again from there. Positions from
    /// where playback still was do not, nor one at the resume itself:
    /// mid-seek, an engine reports the new segment's start without
    /// moving. Waiting only for Playing, the subtitle was read from 0:00
    /// for the whole resume.
    #[test]
    fn a_resume_said_to_land_short_is_read_again_once_it_plays_on_past_it() {
        on_a_fake(|playback, engine| {
            let from = Duration::from_secs(120);
            let seeks = resumed_with_a_subtitle(playback, engine, from);
            engine.tell(BackendEvent::SeekDone(
                engine.load(),
                Duration::from_millis(38),
            ));
            engine.tell(BackendEvent::Position(
                engine.load(),
                Duration::from_millis(40),
            ));
            let early = seeks();
            engine.tell(BackendEvent::Position(engine.load(), from));
            let at_the_resume = seeks();
            engine.tell(BackendEvent::Position(
                engine.load(),
                from + Duration::from_millis(500),
            ));
            assert_eq!(
                (early, at_the_resume, seeks()),
                (vec![from], vec![from], vec![from, from]),
                "(at 0:00.04, at the resume, played on past it)"
            );
        });
    }

    /// The viewer seeks while a resume's read again waits for the player
    /// to play: it is read again from where the viewer went, once that
    /// seek lands. Read again on Play, it went back to the resume, and
    /// out while the viewer's seek was still in flight.
    #[test]
    fn a_seek_before_the_resume_plays_takes_the_read_again_with_it() {
        on_a_fake(|playback, engine| {
            let (from, to) = (Duration::from_secs(120), Duration::from_secs(300));
            let seeks = resumed_with_a_subtitle(playback, engine, from);
            engine.tell(BackendEvent::SeekDone(
                engine.load(),
                Duration::from_millis(38),
            ));
            playback.seek(to);
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            let playing = seeks();
            engine.tell(BackendEvent::SeekDone(engine.load(), to));
            assert_eq!(
                (playing, seeks()),
                (vec![from, to], vec![from, to, to]),
                "(once it plays, once the viewer's seek lands)"
            );
        });
    }

    /// The subtitle fails for good while a resume's read again waits for
    /// the player to play: it plays on without it, and nothing is read
    /// again.
    #[test]
    fn a_resumes_subtitle_dropped_before_it_plays_is_not_read_again() {
        on_a_fake(|playback, engine| {
            let from = Duration::from_secs(120);
            let seeks = resumed_with_a_subtitle(playback, engine, from);
            engine.tell(BackendEvent::SeekDone(
                engine.load(),
                Duration::from_millis(38),
            ));
            playback.subtitle_failed("not-linked");
            playback.subtitle_failed("not-linked");
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            assert_eq!(seeks(), [from]);
        });
    }

    /// A reader read anew (the subtitle failed) while a resume's read
    /// again waits for the player to play: the new reader's Play does not
    /// seek to the old reader's resume. The new reader seeks to its own
    /// place once its length is known.
    #[test]
    fn a_reader_read_anew_drops_the_last_readers_read_again() {
        on_a_fake_server(|playback, engine, _| {
            let from = Duration::from_secs(120);
            let current = playback.now().unwrap();
            current
                .subtitle_file
                .replace(Some(std::env::temp_dir().join("spoolframe-fake.srt")));
            playback.subtitles_on.set(true);
            // The resume's seek was said done short (see
            // `a_resumes_subtitle_said_to_land_short_is_read_again_from_the_resume_once_it_plays`).
            current.reread.set(Reread::OncePlayedOn(ShortLanding {
                to: from,
                said: Duration::from_millis(38),
            }));
            playback.subtitle_failed("not-linked");
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            let seeks: Vec<Duration> = engine
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    FakeCall::Seek(to) => Some(to),
                    _ => None,
                })
                .collect();
            assert!(seeks.is_empty(), "sought {seeks:?}");
        });
    }

    /// GstPlay now and then says a resume's seek is done as it goes out,
    /// at where playback still was: the overlay's rebuild for the subtitle
    /// ends a state change just then. Read again there and then, the
    /// subtitle was read from 0:00.04 and the episode played from its
    /// start; read again to the resume, the second seek went out while
    /// the first was still in flight, and GstPlay, with a seek pending
    /// that no state change ended, stayed buffering for good. The read
    /// again waits until the player plays, and goes to the resume.
    #[test]
    fn a_resumes_subtitle_said_to_land_short_is_read_again_from_the_resume_once_it_plays() {
        on_a_fake(|playback, engine| {
            let from = Duration::from_secs(120);
            let seeks = resumed_with_a_subtitle(playback, engine, from);
            engine.tell(BackendEvent::SeekDone(
                engine.load(),
                Duration::from_millis(38),
            ));
            let early = seeks();
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            assert_eq!(
                (early, seeks()),
                (vec![from], vec![from, from]),
                "(as it is said to land, once it plays)"
            );
        });
    }

    /// What the fake lists for a load: `audio` audio tracks, no subtitles.
    fn listing(load: engine::LoadId, audio: usize) -> MediaInfo {
        MediaInfo {
            load,
            seekable: true,
            duration: None,
            video: Vec::new(),
            audio: (0..audio)
                .map(|n| engine::AudioTrack {
                    id: TrackId(format!("audio-{n}")),
                    language: None,
                    codec: None,
                    channels: None,
                    sample_rate: None,
                })
                .collect(),
            subtitles: Vec::new(),
        }
    }

    /// The film from the server, played through a fake backend on a main
    /// loop of the test's own, once the backend was handed its reader.
    fn on_a_fake_server(
        test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>, &dyn Fn(&dyn Fn() -> bool) -> bool),
    ) {
        on_a_fake_server_of(
            films,
            film(),
            Waits::default(),
            |playback, engine, until| {
                assert!(
                    until(&|| loads(engine) > 0),
                    "the backend was never handed the film"
                );
                test(playback, engine, until);
            },
        );
    }

    /// Readers the fake backend was handed.
    fn loads(engine: &FakeEngine) -> usize {
        engine
            .calls()
            .iter()
            .filter(|c| matches!(c, FakeCall::Load(..)))
            .count()
    }

    /// `item` from the server `serving` makes of a file, played through a
    /// fake backend on a main loop of the test's own, waiting as `waits`
    /// says; `test` gets it as soon as it is asked for.
    fn on_a_fake_server_of(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        item: Item,
        waits: Waits,
        test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>, &dyn Fn(&dyn Fn() -> bool) -> bool),
    ) {
        on_a_fake_server_queued(serving, vec![item], waits, test)
    }

    /// [`on_a_fake_server_of`], `items` queued from the first.
    fn on_a_fake_server_queued(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        items: Vec<Item>,
        waits: Waits,
        test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>, &dyn Fn(&dyn Fn() -> bool) -> bool),
    ) {
        on_a_mock_server(serving, items, waits, |playback, engine, _, until| {
            test(playback, engine, until)
        })
    }

    /// [`on_a_fake_server_queued`], with the server for `test` to ask
    /// what it was told.
    fn on_a_mock_server(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        items: Vec<Item>,
        waits: Waits,
        test: impl FnOnce(
            &Rc<Playback>,
            &Rc<FakeEngine>,
            &MockPlayback,
            &dyn Fn(&dyn Fn() -> bool) -> bool,
        ),
    ) {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let dir = TestDir::new_blocking("spoolframe-fake-server");
                let path = dir.join("clip.mkv");
                std::fs::write(&path, [0u8; 1024]).unwrap();
                let backend = FakeBackend::new();
                let engine = backend.engine();
                let start = Start {
                    from: None,
                    selection: None,
                    tracks: None,
                    quality: Default::default(),
                    display: None,
                };
                let queue = Queue::new(items, 0, None, Vec::new());
                let server = Arc::new(serving(path));
                let playback = Playback::build_on(
                    Box::new(backend),
                    Some(server.clone()),
                    None,
                    queue,
                    start,
                    true,
                    None,
                );
                // Before the server answers, which the loop below waits for.
                playback.waits.set(waits);
                let until = |done: &dyn Fn() -> bool| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while !done() && std::time::Instant::now() < deadline {
                        context.iteration(false);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    done()
                };
                test(&playback, &engine, &server, &until);
                playback.stop();
            })
            .unwrap();
    }

    /// The film's start waits for its subtitle, which the server reads as
    /// text: from `serving`, waiting as `waits` says. `test` gets it once
    /// it waits.
    fn waiting_for_a_subtitle(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        waits: Waits,
        test: impl FnOnce(&Rc<Playback>, &Rc<FakeEngine>, &dyn Fn(&dyn Fn() -> bool) -> bool),
    ) {
        on_a_fake_server_of(serving, film(), waits, |playback, engine, until| {
            let waiting = || {
                playback
                    .now()
                    .is_some_and(|c| c.subtitle_wait.borrow().is_some())
            };
            assert!(until(&waiting), "the start never waited for its subtitle");
            test(playback, engine, until);
        });
    }

    /// What the fake backend was handed as external subtitles: with each
    /// load, and as it played.
    fn subtitles_handed(engine: &FakeEngine) -> Vec<Option<PathBuf>> {
        engine
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                FakeCall::Load(_, _, subtitle, _) | FakeCall::ExternalSubtitle(subtitle) => {
                    Some(subtitle)
                }
                _ => None,
            })
            .collect()
    }

    /// A subtitle the server never finishes reading.
    fn never_read(path: PathBuf) -> MockPlayback {
        films(path).reading_subtitle(u32::MAX)
    }

    /// A start's wait for a subtitle that does not come ends when the
    /// viewer chooses to play without it: the file opens without one,
    /// and the subtitle is off. A film sat on "Waiting for subtitles"
    /// for two minutes, with no way on.
    #[test]
    fn playing_without_subtitles_opens_the_file_without_the_one_waited_for() {
        waiting_for_a_subtitle(never_read, Waits::default(), |playback, engine, until| {
            playback.play_without_subtitles();
            until(&|| loads(engine) > 0);
            assert_eq!(
                (subtitles_handed(engine), playback.subtitles_on.get()),
                (vec![None], false),
                "(subtitles handed, subtitles on)"
            );
        });
    }

    /// The viewer chose to play without the subtitle as it arrived, both
    /// before the wait looked again: the choice holds. Either one came
    /// first by chance; tried often enough that chance cannot pass it.
    #[test]
    fn playing_without_subtitles_holds_when_the_subtitle_arrives_at_once() {
        let mut handed = Vec::new();
        for _ in 0..16 {
            let at_once = |path| films(path).reading_subtitle(0);
            waiting_for_a_subtitle(at_once, Waits::default(), |playback, engine, until| {
                // The subtitle is read on the runtime meanwhile; the main
                // loop, where the wait runs, is not turned.
                std::thread::sleep(Duration::from_millis(200));
                playback.play_without_subtitles();
                until(&|| loads(engine) > 0);
                handed.push((subtitles_handed(engine), playback.subtitles_on.get()));
            });
        }
        assert_eq!(handed, vec![(vec![None], false); 16]);
    }

    /// Nobody chooses: after [`Waits::subtitles`] the file opens without
    /// the subtitle, and the user is told why.
    #[test]
    fn a_subtitle_that_takes_too_long_is_given_up_and_said_so() {
        let waits = Waits {
            subtitles: Duration::from_millis(200),
            ..Waits::default()
        };
        waiting_for_a_subtitle(never_read, waits, |playback, engine, until| {
            let failures = track_failures(playback);
            until(&|| loads(engine) > 0);
            assert_eq!(
                (subtitles_handed(engine), failures.borrow().clone()),
                (vec![None], vec![SUBTITLES_TOOK_TOO_LONG.to_owned()]),
                "(subtitles handed, said)"
            );
        });
    }

    /// The subtitle comes once the start went on without it (the SDK asks
    /// again after [`ManagedPlayback::SUBTITLE_RETRY`]): it is not shown,
    /// nor the file opened again for it, whether the viewer chose to go
    /// on or the wait gave up.
    #[test]
    fn a_subtitle_that_comes_after_the_start_went_on_without_it_is_not_shown() {
        let after_the_retry = ManagedPlayback::SUBTITLE_RETRY + Duration::from_secs(2);
        let mut handed = Vec::new();
        let ways = [
            (Waits::default(), true),
            (
                Waits {
                    subtitles: Duration::from_millis(200),
                    ..Waits::default()
                },
                false,
            ),
        ];
        for (waits, chose) in ways {
            let late = |path| films(path).reading_subtitle(1);
            waiting_for_a_subtitle(late, waits, |playback, engine, until| {
                if chose {
                    playback.play_without_subtitles();
                }
                until(&|| loads(engine) > 0);
                let past = std::time::Instant::now() + after_the_retry;
                until(&|| std::time::Instant::now() > past);
                let written = playback
                    .now()
                    .is_some_and(|c| c.subtitle_file.borrow().is_some());
                handed.push((subtitles_handed(engine), written));
            });
        }
        assert_eq!(
            handed,
            [(vec![None], false), (vec![None], false)],
            "(subtitles handed, written) when chosen, when given up"
        );
    }

    /// How long the stall tests take a start to have stalled.
    const STALL: Duration = Duration::from_millis(200);

    /// `item` from the server `serving` makes of a file, played through a
    /// fake engine that says what `told` tells it (given a way to let time
    /// pass on the main loop), its start taken as stalled after
    /// [`STALL`]: how many readers the engine was handed a second on.
    fn started_on_a_fake(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        item: Item,
        told: impl FnOnce(&Rc<Playback>, &FakeEngine, &dyn Fn(Duration)),
    ) -> usize {
        started_on_a_fake_stalled_after(STALL, serving, item, told)
    }

    /// [`started_on_a_fake`], its start taken as stalled after `stall`.
    fn started_on_a_fake_stalled_after(
        stall: Duration,
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        item: Item,
        told: impl FnOnce(&Rc<Playback>, &FakeEngine, &dyn Fn(Duration)),
    ) -> usize {
        let waits = Waits {
            start_stall: stall,
            ..Waits::default()
        };
        let mut handed = 0;
        on_a_fake_server_of(serving, item, waits, |playback, engine, until| {
            assert!(until(&|| loads(engine) > 0), "the item was never loaded");
            let pass = |time: Duration| {
                let past = std::time::Instant::now() + time;
                until(&|| std::time::Instant::now() > past);
            };
            told(playback, engine, &pass);
            pass(Duration::from_secs(1));
            handed = loads(engine);
        });
        handed
    }

    /// [`started_on_a_fake`] for a song.
    fn song_started_on_a_fake(told: impl FnOnce(&FakeEngine)) -> usize {
        let songs = |path| MockPlayback::new(Some(path), [song()]);
        started_on_a_fake(songs, song(), |_, engine, _| told(engine))
    }

    /// [`started_on_a_fake`] for a film.
    fn film_started_on_a_fake(told: impl FnOnce(&FakeEngine, &dyn Fn(Duration))) -> usize {
        started_on_a_fake(films, film(), |_, engine, pass| told(engine, pass))
    }

    /// A server playback whose end comes as the main loop it played on is
    /// freed leaves nothing of that loop to the runtime. The end drops the
    /// last of the playback on the runtime, whose watch woke the SDK
    /// controller's future there; racing the loop's free, that wake held
    /// the last of the future's glib task, which was dropped off its
    /// thread, and glib aborted the process. The end is let go at a
    /// different moment before the free each round, to meet the race.
    #[test]
    fn a_playback_ending_as_its_main_loop_is_freed_aborts_nothing() {
        let dir = TestDir::new_blocking("spoolframe-late-end");
        let path = dir.join("clip.mkv");
        std::fs::write(&path, [0u8; 1024]).unwrap();
        for round in 0..500u64 {
            let go = Arc::new(tokio::sync::Notify::new());
            let server = Arc::new(films(path.clone()).holding_stops(go.clone()));
            let context = glib::MainContext::new();
            let ends = context
                .with_thread_default(|| {
                    let backend = FakeBackend::new();
                    let engine = backend.engine();
                    let queue = Queue::new(vec![film()], 0, None, Vec::new());
                    let start = Start {
                        from: None,
                        selection: None,
                        tracks: None,
                        quality: Default::default(),
                        display: None,
                    };
                    let session: Arc<dyn Session> = server.clone();
                    let playback = Playback::build_on(
                        Box::new(backend),
                        Some(session),
                        None,
                        queue,
                        start,
                        true,
                        None,
                    );
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while loads(&engine) == 0 && std::time::Instant::now() < deadline {
                        context.iteration(false);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(loads(&engine) > 0, "the film was never loaded");
                    while context.iteration(false) {}
                    playback.stop_waitable()
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(2));
            go.notify_one();
            let spin = std::time::Instant::now() + Duration::from_micros(round % 100);
            while std::time::Instant::now() < spin {}
            drop(context);
            let ended = ready(async {
                for end in ends {
                    end.await.is_ok().then_some(()).ok_or("an end failed")?;
                }
                Ok::<_, &str>(())
            });
            assert_eq!(ended, Ok(()), "round {round}");
        }
    }

    /// A reader of the fake's that has `ready_bytes` ready and `in_flight`
    /// fetches out.
    fn reading(ready_bytes: u64, in_flight: usize) -> reader::Status {
        reader::Status {
            ready_bytes,
            ready: None,
            target: None,
            in_flight,
            throughput: None,
        }
    }

    /// A start slower than the stall's wait, still buffering on, is left
    /// to start: over a slow link a direct play's first picture can take
    /// longer, and it was thrown away and asked of the server again, as
    /// slowly, then failed.
    #[test]
    fn a_slow_start_still_buffering_is_not_started_again() {
        let handed = film_started_on_a_fake(|engine, pass| {
            for percent in (10..=90).step_by(10) {
                engine.tell(BackendEvent::Buffering(engine.load(), percent));
                pass(STALL / 2);
            }
            engine.tell(BackendEvent::FirstFrame(engine.load()));
        });
        assert_eq!(handed, 1, "readers handed");
    }

    /// A start slower than the stall's wait whose reader still brings in
    /// bytes is left to start.
    #[test]
    fn a_slow_start_whose_reader_still_reads_is_not_started_again() {
        let handed = film_started_on_a_fake(|engine, pass| {
            for block in 1..=8 {
                engine.set_reader_status(reading(block * reader::BLOCK, 1));
                pass(STALL / 2);
            }
            engine.tell(BackendEvent::FirstFrame(engine.load()));
        });
        assert_eq!(handed, 1, "readers handed");
    }

    /// A block still on its way over a slow link, none in yet, is a start
    /// moving too, for a few waits: a block is 8 MiB.
    #[test]
    fn a_slow_start_waiting_on_its_first_block_is_not_started_again() {
        let handed = film_started_on_a_fake(|engine, pass| {
            engine.set_reader_status(reading(0, 1));
            pass(STALL * 2);
            engine.tell(BackendEvent::FirstFrame(engine.load()));
        });
        assert_eq!(handed, 1, "readers handed");
    }

    /// A start that stops moving is still a stall: once its buffering
    /// and its reader stand still, it is started again.
    #[test]
    fn a_start_that_stops_moving_is_started_again() {
        let handed = film_started_on_a_fake(|engine, pass| {
            for percent in [10, 20, 30, 40] {
                engine.tell(BackendEvent::Buffering(engine.load(), percent));
                engine.set_reader_status(reading(percent as u64, 0));
                pass(STALL / 2);
            }
        });
        assert_eq!(handed, 2, "readers handed");
    }

    /// A start whose reader read ahead once and then stood still is
    /// restarted one wait after, not a wait later: its first bytes are
    /// not a start still on its way once they are in. A long wait, so a
    /// busy main loop has room on both sides: the restart is due at
    /// 1.2 s (moved at the first poll, a fifth of the wait in), a wait
    /// later at 2.2 s, and the readers are counted at 1.7 s.
    #[test]
    fn a_stall_is_restarted_a_wait_after_the_start_last_moved() {
        const WAIT: Duration = Duration::from_secs(1);
        let mut by_then = 0;
        started_on_a_fake_stalled_after(WAIT, films, film(), |_, engine, pass| {
            engine.set_reader_status(reading(reader::BLOCK, 0));
            pass(WAIT * 17 / 10);
            by_then = loads(engine);
        });
        assert_eq!(by_then, 2, "readers handed a wait and seven tenths on");
    }

    /// A fetch that never comes back is no progress for good.
    #[test]
    fn a_start_whose_fetch_never_comes_back_is_started_again() {
        let handed = film_started_on_a_fake(|engine, pass| {
            engine.set_reader_status(reading(0, 1));
            pass(STALL * (START_STALL_FETCH_WAITS + 1));
        });
        assert_eq!(handed, 2, "readers handed");
    }

    /// A film whose sound plays on with no picture yet has started: it
    /// was started again, then failed, though it played.
    #[test]
    fn a_film_playing_on_before_its_first_picture_is_not_started_again() {
        let handed = film_started_on_a_fake(|engine, _| {
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            engine.tell(BackendEvent::Position(engine.load(), Duration::ZERO));
            engine.tell(BackendEvent::Position(
                engine.load(),
                Duration::from_millis(100),
            ));
        });
        assert_eq!(handed, 1, "readers handed");
    }

    /// An item whose restart after a stall played gets its one restart
    /// again the next time it is started: it failed at once with "playback
    /// did not start" when its start stalled once more later on.
    #[test]
    fn an_item_restarted_once_that_played_may_be_restarted_again_later() {
        let mut failed = true;
        let handed = started_on_a_fake(films, film(), |playback, engine, pass| {
            let until_loads = |n| {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while loads(engine) < n && std::time::Instant::now() < deadline {
                    pass(Duration::from_millis(1));
                }
                assert!(
                    loads(engine) >= n,
                    "never {n} readers: {:?}",
                    engine.calls()
                );
            };
            until_loads(2);
            engine.tell(BackendEvent::FirstFrame(engine.load()));
            // The viewer starts it again by hand.
            playback.play_context_at(0);
            until_loads(3);
            // It stalls again: started again, not failed.
            until_loads(4);
            failed = playback.has_failed();
            engine.tell(BackendEvent::FirstFrame(engine.load()));
        });
        assert_eq!((handed, failed), (4, false), "(readers handed, failed)");
    }

    /// What the stalled load says while its item is asked of the server
    /// again is not the new start's: the stall stops it first, as a step
    /// to another item does. Its late error failed the new start, whose
    /// answer was then dropped, and the one retry never opened.
    #[test]
    fn a_stalled_loads_late_error_does_not_fail_its_restart() {
        let handed = started_on_a_fake(films, film(), |playback, engine, pass| {
            let stalled = playback.now().expect("a film playing");
            let restarted = || {
                playback
                    .now()
                    .is_some_and(|now| !Rc::ptr_eq(&now, &stalled))
            };
            while !restarted() {
                pass(Duration::from_millis(1));
            }
            engine.tell(BackendEvent::Error(
                engine.load(),
                engine::BackendError::media("the stalled pipeline gave up"),
            ));
        });
        assert_eq!(handed, 2, "readers handed");
    }

    /// A song whose start stalls (GStreamer 1.28.8's uridecodebin3 race
    /// now and then stops one before it plays, with no error) is started
    /// again, once: it has no first picture to wait for, so its position
    /// not moving is the sign.
    #[test]
    fn a_song_that_never_plays_on_is_started_again_once() {
        let handed = song_started_on_a_fake(|engine| {
            // Playing, says the engine, but at the start still.
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            engine.tell(BackendEvent::Position(engine.load(), Duration::ZERO));
        });
        assert_eq!(handed, 2, "readers handed");
    }

    /// A song that plays on is left to play.
    #[test]
    fn a_song_that_plays_on_is_not_started_again() {
        let handed = song_started_on_a_fake(|engine| {
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            engine.tell(BackendEvent::Position(engine.load(), Duration::ZERO));
            engine.tell(BackendEvent::Position(
                engine.load(),
                Duration::from_millis(100),
            ));
        });
        assert_eq!(handed, 1, "readers handed");
    }

    /// A subtitle that fails again before the reload for its first failure
    /// has sought back reloads from where the viewer was. It reloaded from
    /// that reload's first positions, the start of the file: Clapper tells
    /// a position as each load starts, and on nimble an episode went back
    /// to its beginning as a subtitle was switched.
    #[test]
    fn a_subtitle_failing_again_before_the_resume_lands_keeps_the_place() {
        on_a_fake_server(|playback, engine, until| {
            let at = Duration::from_secs(5);
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            engine.tell(BackendEvent::Position(engine.load(), at));
            assert!(until(&|| playback.position() == at), "never at {at:?}");
            playback.subtitle_failed("not-linked");
            // The reload's own first position, before its resume seek.
            engine.tell(BackendEvent::Position(engine.load(), Duration::ZERO));
            playback.subtitle_failed("not-linked");
            engine.tell(BackendEvent::Duration(
                engine.load(),
                Some(Duration::from_secs(60)),
            ));
            engine.tell(BackendEvent::State(engine.load(), BackendState::Paused));
            let seeks: Vec<Duration> = engine
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    FakeCall::Seek(to) => Some(to),
                    _ => None,
                })
                .collect();
            assert_eq!(seeks.last(), Some(&at), "sought {seeks:?}");
        });
    }

    /// An audio track picked from the menu is told to the views, which
    /// name what plays: the streams stay the same, so no media info says
    /// it, and the diagnostics kept naming the first audio track.
    #[test]
    fn an_audio_track_picked_from_the_menu_is_told() {
        on_a_fake(|playback, engine| {
            let info = listing(engine.load(), 2);
            engine.tell(BackendEvent::MediaInfo(info.clone()));
            let told = Rc::new(Cell::new(0));
            {
                let told = told.clone();
                playback.subscribe(move |change| {
                    if let Change::AudioPicked = change {
                        told.set(told.get() + 1);
                    }
                    true
                });
            }
            let picker: &dyn crate::tracks::Picker = &**playback;
            picker.select_audio(&info, 1).unwrap();
            assert_eq!(
                (told.get(), playback.current_audio()),
                (1, Some(info.audio[1].id.clone()))
            );
        });
    }

    /// The film from a server (`serving`) through a fake backend, its
    /// engine listing `streams` audio streams once it has a load; `test`
    /// gets that listing.
    fn audio_picked_on(
        serving: impl FnOnce(PathBuf) -> MockPlayback,
        streams: usize,
        test: impl FnOnce(
            &Rc<Playback>,
            &Rc<FakeEngine>,
            &MockPlayback,
            &MediaInfo,
            &dyn Fn(&dyn Fn() -> bool) -> bool,
        ),
    ) {
        on_a_mock_server(
            serving,
            vec![film()],
            Waits::default(),
            |playback, engine, server, until| {
                assert!(
                    until(&|| loads(engine) > 0 && playback.plan().is_some()),
                    "the backend was never handed the film"
                );
                let info = listing(engine.load(), streams);
                engine.tell(BackendEvent::MediaInfo(info.clone()));
                test(playback, engine, server, &info, until);
            },
        );
    }

    /// Audio picked in a direct play switches the file's stream here and
    /// is kept on the server as the person's pick, with no new stream.
    #[test]
    fn audio_picked_in_a_direct_play_switches_here_and_is_kept() {
        audio_picked_on(films, 3, |playback, engine, server, info, until| {
            playback.pick_audio(info, 2);
            assert!(until(&|| !server.overrides().is_empty()), "nothing kept");
            assert_eq!(
                (
                    engine.calls().contains(&FakeCall::Audio(2)),
                    server.overrides(),
                    server.audio_changes(),
                    loads(engine),
                ),
                (
                    true,
                    vec![(
                        film().id().clone(),
                        Selection {
                            audio: Some(2),
                            subtitle: None
                        }
                    )],
                    Vec::new(),
                    1
                ),
                "(switched here, kept, asked of the server, loads)"
            );
        });
    }

    /// The audio playing picked again changes nothing and keeps nothing.
    #[test]
    fn the_audio_playing_picked_again_keeps_nothing() {
        audio_picked_on(films, 3, |playback, engine, server, info, until| {
            playback.pick_audio(info, 1);
            assert!(
                until(&|| server.overrides().len() == 1),
                "the first pick was not kept"
            );
            let switches = || {
                engine
                    .calls()
                    .iter()
                    .filter(|c| matches!(c, FakeCall::Audio(_)))
                    .count()
            };
            let before = switches();
            playback.pick_audio(info, 1);
            // A few hundred turns of the loop: anything kept would be by then.
            let turns = Cell::new(0);
            until(&|| {
                turns.set(turns.get() + 1);
                turns.get() > 300 || server.overrides().len() > 1
            });
            assert_eq!(
                (server.overrides().len(), switches() - before),
                (1, 0),
                "(kept, switched again)"
            );
        });
    }

    /// A conversion carries one audio track: another is asked of the
    /// server (`change_audio`), which plans it again where the viewer is
    /// and keeps the pick itself.
    #[test]
    fn audio_picked_in_a_conversion_is_planned_again_by_the_server() {
        let serving = |path| films(path).converting(256).changing_audio();
        audio_picked_on(serving, 1, |playback, engine, server, info, until| {
            playback.pick_audio(info, 2);
            let carried = || {
                matches!(
                    playback.plan(),
                    Some(PlaybackPlan::Converted { audio: Some(a), .. }) if a.index == 2
                ) && loads(engine) > 1
            };
            assert!(
                until(&carried),
                "the conversion never carried track 2 to a new reader"
            );
            assert_eq!(
                (
                    server
                        .audio_changes()
                        .into_iter()
                        .map(|(a, _)| a)
                        .collect::<Vec<_>>(),
                    server.overrides(),
                    server.starts().len()
                ),
                (vec![2], Vec::new(), 1),
                "(asked to change, kept by the app, starts)"
            );
        });
    }

    /// A server without ChangeAudio (before 0.20) has the playback
    /// started again with the track, where the viewer is, and then the
    /// pick is kept.
    #[test]
    fn without_change_audio_the_playback_starts_again_with_the_track_then_keeps_it() {
        let serving = |path| films(path).converting(256);
        audio_picked_on(serving, 1, |playback, _, server, info, until| {
            playback.pick_audio(info, 2);
            assert!(
                until(&|| server.starts().len() == 2 && !server.overrides().is_empty()),
                "starts {}, kept {:?}",
                server.starts().len(),
                server.overrides()
            );
            let started = server.starts()[1].clone();
            assert_eq!(
                (
                    started.selection.and_then(|s| s.audio),
                    server.overrides()[0].1.audio
                ),
                (Some(2), Some(2)),
                "(the new start's audio, the kept audio)"
            );
        });
    }

    /// A pick from the menu of the item before (still attached until the
    /// next one's streams are listed) is refused: its positions are of
    /// another file, and the engine is told nothing.
    #[test]
    fn a_pick_from_the_last_items_menu_is_refused() {
        let items = vec![film(), second_film()];
        on_a_fake_server_queued(films, items, Waits::default(), |playback, engine, until| {
            assert!(until(&|| loads(engine) == 1), "the first film never loaded");
            let before = listing(engine.load(), 2);
            engine.tell(BackendEvent::MediaInfo(before.clone()));
            playback.next();
            assert!(until(&|| loads(engine) == 2), "the next film never loaded");
            let picker: &dyn crate::tracks::Picker = &**playback;
            let picked = picker.select_audio(&before, 1);
            let told = engine.calls().contains(&FakeCall::Audio(1));
            assert_eq!((picked.is_err(), told), (true, false));
        });
    }

    /// A pick the engine refuses after it returned (SpoolframeGst's on its
    /// commands' thread, mpv's in its reply) is told as a failed pick, and
    /// the menu shows what shows: the subtitle said on stayed on, with
    /// none drawn, and nothing was said.
    #[test]
    fn a_pick_refused_later_is_told_and_the_menu_follows() {
        on_a_fake(|playback, engine| {
            let failures = track_failures(playback);
            playback.subtitles_on.set(true);
            engine.tell(BackendEvent::PickRefused(
                engine.load(),
                engine::Refused::Subtitle { shown: false },
            ));
            engine.tell(BackendEvent::PickRefused(
                engine.load(),
                engine::Refused::Audio,
            ));
            assert_eq!(
                (playback.subtitles_on.get(), failures.borrow().clone()),
                (
                    false,
                    vec![SUBTITLES_FAILED.to_owned(), AUDIO_FAILED.to_owned()]
                ),
                "(subtitles shown, said)"
            );
        });
    }

    /// The tracks asked for are picked once the backend lists them, by
    /// their place, and not before: an engine lists streams as they turn
    /// up, and a pick before was refused ("Couldn't switch the audio
    /// track").
    #[test]
    fn a_downloads_tracks_are_picked_once_the_backend_lists_them() {
        let selection = Selection {
            audio: Some(1),
            subtitle: None,
        };
        on_a_fake_with(Some(selection), |_, engine| {
            let picks = || {
                engine
                    .calls()
                    .into_iter()
                    .filter(|c| matches!(c, FakeCall::Audio(_) | FakeCall::Subtitle(_)))
                    .collect::<Vec<_>>()
            };
            engine.tell(BackendEvent::MediaInfo(listing(engine.load(), 1)));
            let early = picks();
            engine.tell(BackendEvent::MediaInfo(listing(engine.load(), 2)));
            assert_eq!(
                (early, picks()),
                (vec![], vec![FakeCall::Audio(1), FakeCall::Subtitle(None)])
            );
        });
    }

    /// The play button plays and pauses through the backend by what the
    /// backend says it does, not by what was last asked.
    #[test]
    fn the_controls_drive_the_backend_by_its_state() {
        on_a_fake(|playback, engine| {
            engine.tell(BackendEvent::State(engine.load(), BackendState::Playing));
            let playing = playback.is_playing();
            playback.toggle();
            engine.tell(BackendEvent::State(engine.load(), BackendState::Paused));
            assert_eq!(
                (
                    playing,
                    playback.is_playing(),
                    engine.calls().last().cloned()
                ),
                (true, false, Some(FakeCall::Pause))
            );
        });
    }

    /// A view made mid-play hears the engine's volume and mute at once.
    #[test]
    fn a_late_view_hears_the_volume_and_the_mute() {
        on_a_fake(|playback, _| {
            playback.set_volume(0.4);
            playback.set_muted(true);
            let heard = Rc::new(RefCell::new((None, None)));
            let kept = heard.clone();
            playback.subscribe(move |change| {
                match change {
                    Change::Volume(v) => kept.borrow_mut().0 = Some(*v),
                    Change::Muted(m) => kept.borrow_mut().1 = Some(*m),
                    _ => {}
                }
                true
            });
            assert_eq!(*heard.borrow(), (Some(0.4), Some(true)));
        });
    }

    /// The server's admin stopping the playback and the session ending
    /// reach the views as themselves, from whichever engine reads.
    #[test]
    fn a_readers_notices_reach_the_views() {
        on_a_fake(|playback, engine| {
            let said = Rc::new(RefCell::new(Vec::new()));
            let kept = said.clone();
            playback.subscribe(move |change| {
                match change {
                    Change::Stopped => kept.borrow_mut().push("stopped"),
                    Change::SignedOut => kept.borrow_mut().push("signed out"),
                    _ => {}
                }
                true
            });
            engine.tell(BackendEvent::Source(engine.load(), SourceNotice::Stopped));
            engine.tell(BackendEvent::Source(engine.load(), SourceNotice::SignedOut));
            assert_eq!(*said.borrow(), ["stopped", "signed out"]);
        });
    }

    /// The media's error fails the item; a retired load's does not.
    #[test]
    fn only_the_current_loads_error_fails_the_item() {
        on_a_fake(|playback, engine| {
            let error = |load| {
                BackendEvent::Error(load, engine::BackendError::media("the file is damaged"))
            };
            engine.tell(error(engine::LoadId::default()));
            let retired = playback.has_failed();
            engine.tell(error(engine.load()));
            assert_eq!((retired, playback.has_failed()), (false, true));
        });
    }

    /// Try again starts the failed item anew from where it was.
    #[test]
    fn a_failed_item_tried_again_loads_from_where_it_was() {
        on_a_fake(|playback, engine| {
            let at = Duration::from_secs(90);
            engine.tell(BackendEvent::Position(engine.load(), at));
            engine.tell(BackendEvent::Error(
                engine.load(),
                engine::BackendError::media("cannot be reached"),
            ));
            playback.retry();
            let resumed_from = engine
                .calls()
                .into_iter()
                .rev()
                .find_map(|call| match call {
                    FakeCall::Load(_, _, _, from) => Some(from),
                    _ => None,
                });
            assert_eq!(
                (resumed_from, playback.has_failed()),
                (Some(Some(at)), false)
            );
        });
    }

    /// The loads `engine` was asked for, and where each starts.
    fn load_starts(engine: &FakeEngine) -> Vec<Option<Duration>> {
        engine
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::Load(_, _, _, from) => Some(from),
                _ => None,
            })
            .collect()
    }

    /// Runs the thread's main context until it has nothing ready.
    fn settle() {
        let context = glib::MainContext::ref_thread_default();
        while context.iteration(false) {}
    }

    /// `playback` following a connection that is reconnecting, at 1:30
    /// when the server goes away: the sender of the connection's state.
    fn lost_at_90s(
        playback: &Rc<Playback>,
        engine: &FakeEngine,
    ) -> tokio::sync::watch::Sender<ConnectionState> {
        lost_at_90s_while(
            playback,
            engine,
            ConnectionState::Reconnecting { attempt: 1 },
        )
    }

    /// [`lost_at_90s`], the connection reading `state` as the server goes.
    fn lost_at_90s_while(
        playback: &Rc<Playback>,
        engine: &FakeEngine,
        state: ConnectionState,
    ) -> tokio::sync::watch::Sender<ConnectionState> {
        let (states, followed) = tokio::sync::watch::channel(state);
        playback.follow_connection(followed);
        engine.tell(BackendEvent::Position(
            engine.load(),
            Duration::from_secs(90),
        ));
        engine.tell(BackendEvent::Source(
            engine.load(),
            SourceNotice::Unreachable,
        ));
        settle();
        states
    }

    #[test]
    fn a_server_gone_under_the_item_says_so_plainly() {
        on_a_fake(|playback, engine| {
            let said = Rc::new(RefCell::new(None));
            let kept = said.clone();
            playback.subscribe(move |change| {
                if let Change::Failed(error) = change {
                    kept.replace(Some(error.to_string()));
                }
                true
            });
            let _states = lost_at_90s(playback, engine);
            assert_eq!(said.borrow().as_deref(), Some(SERVER_LOST));
        });
    }

    /// What the player says when the server goes away under the item.
    fn said_when_lost(state: ConnectionState) -> Option<String> {
        let mut said = None;
        on_a_fake(|playback, engine| {
            let heard = Rc::new(RefCell::new(None));
            let kept = heard.clone();
            playback.subscribe(move |change| {
                if let Change::Failed(error) = change {
                    kept.replace(Some(error.to_string()));
                }
                true
            });
            let _states = lost_at_90s_while(playback, engine, state);
            said = heard.take();
        });
        said
    }

    #[test]
    fn a_server_restarting_under_the_item_is_said_to_be_restarting() {
        assert_eq!(
            said_when_lost(ConnectionState::ServerRestarting { attempt: 1 }).as_deref(),
            Some(SERVER_RESTARTING)
        );
    }

    #[test]
    fn the_item_starts_again_once_a_restarted_server_is_back() {
        on_a_fake(|playback, engine| {
            let states = lost_at_90s_while(
                playback,
                engine,
                ConnectionState::ServerRestarting { attempt: 1 },
            );
            let before = load_starts(engine).len();
            states.send(ConnectionState::Connected).unwrap();
            settle();
            assert_eq!(load_starts(engine).len(), before + 1);
        });
    }

    #[test]
    fn the_item_starts_again_from_where_it_was_once_the_server_is_back() {
        on_a_fake(|playback, engine| {
            let states = lost_at_90s(playback, engine);
            let before = load_starts(engine).len();
            states.send(ConnectionState::Connected).unwrap();
            settle();
            let after = load_starts(engine);
            assert_eq!(
                (after.len() - before, after.last().copied()),
                (1, Some(Some(Duration::from_secs(90))))
            );
        });
    }

    /// Clapper said 0 after the read failed (Nimble, 2026-12-15): Try
    /// again started the item from the top, not from where it failed.
    #[test]
    fn the_failed_engine_s_zero_does_not_move_where_it_starts_again() {
        on_a_fake(|playback, engine| {
            let at = Duration::from_secs(90);
            engine.tell(BackendEvent::Position(engine.load(), at));
            engine.tell(BackendEvent::Error(
                engine.load(),
                engine::BackendError::media("Could not read from resource."),
            ));
            engine.tell(BackendEvent::Position(engine.load(), Duration::ZERO));
            playback.retry();
            assert_eq!(load_starts(engine).last().copied(), Some(Some(at)));
        });
    }

    #[test]
    fn the_item_waits_while_the_server_is_away() {
        on_a_fake(|playback, engine| {
            let states = lost_at_90s(playback, engine);
            let before = load_starts(engine).len();
            states
                .send(ConnectionState::Reconnecting { attempt: 2 })
                .unwrap();
            settle();
            assert_eq!(
                (load_starts(engine).len(), playback.has_failed()),
                (before, true)
            );
        });
    }

    /// A damaged file fails for good: the connection coming back does
    /// not start it again.
    #[test]
    fn another_failure_is_not_started_again_when_the_connection_is_back() {
        on_a_fake(|playback, engine| {
            let (states, followed) =
                tokio::sync::watch::channel(ConnectionState::Reconnecting { attempt: 1 });
            playback.follow_connection(followed);
            engine.tell(BackendEvent::Error(
                engine.load(),
                engine::BackendError::media("the file is damaged"),
            ));
            let before = load_starts(engine).len();
            states.send(ConnectionState::Connected).unwrap();
            settle();
            assert_eq!(load_starts(engine).len(), before);
        });
    }

    /// Try again does nothing to an item that plays.
    #[test]
    fn an_item_that_plays_is_not_tried_again() {
        on_a_fake(|playback, engine| {
            let loads = || {
                engine
                    .calls()
                    .iter()
                    .filter(|c| matches!(c, FakeCall::Load(..)))
                    .count()
            };
            let before = loads();
            playback.retry();
            assert_eq!(loads(), before);
        });
    }

    /// The film on a mock server that reads its subtitle as text (so it
    /// comes as a file), resumed at 2 s on a fake that says whether its
    /// subtitle needs video to flow: the fake's calls from its first load
    /// on, once the length is told and the film has been listed.
    fn resumed_with_a_subtitle_on_a_fake(subtitle_needs_flow: bool) -> Vec<FakeCall> {
        resumed_with_a_subtitle_on_a_fake_then(subtitle_needs_flow, |_, _, _| {})
    }

    /// [`resumed_with_a_subtitle_on_a_fake`], with `then` called once the
    /// film has been listed, before its calls are read.
    fn resumed_with_a_subtitle_on_a_fake_then(
        subtitle_needs_flow: bool,
        then: impl FnOnce(&Rc<Playback>, &FakeEngine, &glib::MainContext),
    ) -> Vec<FakeCall> {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                // Never read: the fake opens nothing. The server sizes it.
                let dir = TestDir::new_blocking("spoolframe-fake-resume");
                let path = dir.join("film.mkv");
                std::fs::write(&path, [0_u8; 4096]).unwrap();
                let server: Arc<dyn Session> = Arc::new(films(path).reading_subtitle(0));
                let backend = FakeBackend::new();
                let engine = backend.engine();
                engine.set_capabilities(engine::BackendCapabilities {
                    subtitle_needs_flow,
                    ..Default::default()
                });
                let queue = Queue::new(vec![film(), second_film()], 0, None, Vec::new());
                let start = Start {
                    from: Some(Duration::from_secs(2)),
                    selection: None,
                    tracks: None,
                    quality: Default::default(),
                    display: None,
                };
                let playback = Playback::build_on(
                    Box::new(backend),
                    Some(server),
                    None,
                    queue,
                    start,
                    true,
                    None,
                );
                let loaded = || {
                    engine
                        .calls()
                        .iter()
                        .any(|c| matches!(c, FakeCall::Load(..)))
                };
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !loaded() && std::time::Instant::now() < deadline {
                    context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                tell_listed_with_a_subtitle(&engine);
                while context.iteration(false) {}
                then(&playback, &engine, &context);
                let calls = engine.calls();
                let first = calls
                    .iter()
                    .position(|c| matches!(c, FakeCall::Load(..)))
                    .expect("the film was never loaded");
                playback.stop();
                calls[first..].to_vec()
            })
            .unwrap()
    }

    /// An engine that draws a subtitle wherever it starts opens the resume
    /// there with its subtitle, and the resume seeks paused, then plays:
    /// no muted play from the film's start first.
    #[test]
    fn a_resume_opens_where_it_resumes_with_its_subtitle_when_it_needs_no_flow() {
        let calls = resumed_with_a_subtitle_on_a_fake(false);
        let seek = calls
            .iter()
            .position(|c| *c == FakeCall::Seek(Duration::from_secs(2)));
        let first_play = calls.iter().position(|c| *c == FakeCall::Play);
        assert!(
            matches!(
                &calls[0],
                FakeCall::Load(_, MediaKind::Video, Some(_), Some(at)) if *at == Duration::from_secs(2)
            ) && !calls.contains(&FakeCall::Muted(true))
                && seek.is_some()
                && seek < first_play,
            "{calls:?}"
        );
    }

    /// On an engine that takes a subtitle only while video flows, the
    /// resume still plays muted before it seeks (the GStreamer engines).
    #[test]
    fn a_resume_plays_muted_first_where_its_subtitle_needs_flow() {
        let calls = resumed_with_a_subtitle_on_a_fake(true);
        let muted = calls.iter().position(|c| *c == FakeCall::Muted(true));
        let first_play = calls.iter().position(|c| *c == FakeCall::Play);
        assert!(
            muted.is_some()
                && first_play.is_some()
                && !calls.contains(&FakeCall::Seek(Duration::from_secs(2))),
            "{calls:?}"
        );
    }

    /// A resume that plays muted until its subtitle is drawn gives the
    /// mute back when its item is left before that: the next item does
    /// not play silent.
    #[test]
    fn a_resume_left_while_it_waits_for_its_subtitle_gives_the_mute_back() {
        let calls = resumed_with_a_subtitle_on_a_fake_then(true, |playback, _, context| {
            playback.next();
            past_the_subtitle_wait(context);
        });
        assert_eq!(last_mute(&calls), Some(false), "{calls:?}");
    }

    /// The user's mute during a resume's wait for its subtitle stands once
    /// the wait ends.
    #[test]
    fn a_mute_chosen_while_a_resume_waits_for_its_subtitle_stands() {
        let calls = resumed_with_a_subtitle_on_a_fake_then(true, |playback, _, context| {
            playback.set_muted(true);
            past_the_subtitle_wait(context);
        });
        assert_eq!(last_mute(&calls), Some(true), "{calls:?}");
    }

    /// A new reader of the item while its resume waits for the subtitle
    /// (the engine stopped on an error of its own) plays muted for its
    /// own subtitle: it does not sit paused on the last reader's wait.
    #[test]
    fn a_new_reader_while_a_resume_waits_for_its_subtitle_waits_for_its_own() {
        let calls = resumed_with_a_subtitle_on_a_fake_then(true, |playback, engine, context| {
            assert!(playback.read_anew(Duration::from_secs(2)));
            while context.iteration(false) {}
            tell_listed_with_a_subtitle(engine);
            while context.iteration(false) {}
        });
        let reload = calls
            .iter()
            .rposition(|c| matches!(c, FakeCall::Load(..)))
            .unwrap();
        assert!(
            reload > 0 && calls[reload..].contains(&FakeCall::Play),
            "{calls:?}"
        );
    }

    /// The last reader's wait for the subtitle, ending while the new
    /// reader's goes on, leaves the new one muted, and it does not seek.
    #[test]
    fn the_last_readers_subtitle_wait_leaves_the_new_ones_mute_and_place() {
        let calls = resumed_with_a_subtitle_on_a_fake_then(true, |playback, engine, context| {
            // Most of the first wait gone before the new reader comes.
            let late = std::time::Instant::now() + SUBTITLE_DRAWN_WAIT - Duration::from_millis(500);
            while std::time::Instant::now() < late {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(playback.read_anew(Duration::from_secs(2)));
            while context.iteration(false) {}
            tell_listed_with_a_subtitle(engine);
            // Past the first wait's end, not the second's.
            let past = std::time::Instant::now() + Duration::from_millis(1500);
            while std::time::Instant::now() < past {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let reload = calls
            .iter()
            .rposition(|c| matches!(c, FakeCall::Load(..)))
            .unwrap();
        let after = &calls[reload..];
        assert_eq!(
            (
                last_mute(&calls),
                after.contains(&FakeCall::Seek(Duration::from_secs(2)))
            ),
            (Some(true), false),
            "{calls:?}"
        );
    }

    /// The fake engine lists the film with its external subtitle, and its
    /// length, for its load now.
    fn tell_listed_with_a_subtitle(engine: &FakeEngine) {
        let mut info = listing(engine.load(), 1);
        info.subtitles.push(engine::SubtitleTrack {
            id: TrackId("file".into()),
            language: None,
            codec: None,
        });
        engine.tell(BackendEvent::MediaInfo(info));
        engine.tell(BackendEvent::Duration(
            engine.load(),
            Some(Duration::from_secs(6)),
        ));
    }

    /// Runs `context` until [`SUBTITLE_DRAWN_WAIT`] (and a little) passes.
    fn past_the_subtitle_wait(context: &glib::MainContext) {
        let past = std::time::Instant::now() + SUBTITLE_DRAWN_WAIT + Duration::from_millis(500);
        while std::time::Instant::now() < past {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The last mute the engine was told.
    fn last_mute(calls: &[FakeCall]) -> Option<bool> {
        calls.iter().rev().find_map(|c| match c {
            FakeCall::Muted(m) => Some(*m),
            _ => None,
        })
    }

    /// The film every film test plays, two hours long in the catalog.
    fn film() -> Item {
        let Item::Movie(movie) = mock::movie("1", "Arrival") else {
            unreachable!("a movie")
        };
        Item::Movie(spoolframe_types::Movie {
            duration: Some(Duration::from_secs(116 * 60)),
            ..movie
        })
    }

    /// The film after it.
    fn second_film() -> Item {
        mock::movie("2", "Heat")
    }

    /// A song.
    fn song() -> Item {
        mock::track("1", "Tone")
    }

    /// A server playing the films from `path`.
    fn films(path: PathBuf) -> MockPlayback {
        MockPlayback::new(Some(path), [film(), second_film()])
    }

    /// The film playing on `server`, from `from`.
    fn start_film(server: &Arc<MockPlayback>, from: Option<Duration>) -> Rc<Playback> {
        Playback::start(Playlist {
            session: server.clone(),
            items: vec![film()],
            index: 0,
            queued: Vec::new(),
            from,
            selection: None,
            tracks: None,
            album: None,
            quality: Default::default(),
            display: None,
            from_playlist: None,
        })
        .unwrap()
    }

    /// The controller's display tests that hold for any engine, again on
    /// Clapper: the reader's spoolframe:// URI, the reader's notices, the
    /// converted restarts, the external subtitle and the resume's wait for
    /// it, the watchdog and music, through Clapper's player. Each runs on
    /// a thread of its own, played through Clapper there only.
    #[cfg(feature = "clapper")]
    macro_rules! through_clapper {
        ($($name:ident => $test:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for gtk4paintablesink"]
            fn $name() {
                engine::choose_for_this_test(engine::Engine::Clapper);
                $test();
            }
        )*};
    }

    #[cfg(feature = "clapper")]
    through_clapper!(
        playback_on_a_mock_server_through_clapper => playback_on_a_mock_server,
        a_music_playlist_ends_through_clapper => a_music_playlist_goes_on_to_the_servers_next_entry_then_ends,
        a_subtitle_ready_at_the_start_through_clapper => a_subtitle_ready_at_the_start_is_in_the_first_load,
        audio_changed_by_the_server_through_clapper => audio_changed_by_the_server_plays_on_from_there,
        audio_started_again_through_clapper => audio_started_again_without_change_audio_plays_on_from_there,
        a_resume_seeks_once_its_subtitle_is_drawn_through_clapper => a_resume_seeks_once_its_subtitle_is_drawn,
        the_next_film_starts_at_its_start_through_clapper => the_next_film_starts_at_its_start_though_its_subtitle_is_ready_at_once,
        a_subtitle_failing_once_through_clapper => a_subtitle_failing_once_plays_on_with_it_and_twice_says_so_once,
        a_subtitle_chosen_mid_play_through_clapper => a_subtitle_chosen_mid_play_shows_from_the_converted_output,
        a_carried_subtitle_through_clapper => a_carried_subtitle_is_named_as_the_server_names_it_and_a_pick_shows_it,
        the_menu_offers_a_track_the_stream_lacks_through_clapper => the_menu_offers_a_track_the_stream_lacks_and_shows_it,
        the_external_subtitle_shows_beside_the_files_own_subtitles_through_clapper => the_external_subtitle_shows_beside_the_files_own_subtitles,
        the_volume_chosen_is_kept_through_clapper => the_volume_chosen_is_kept_on_the_next_film_and_the_next_playback,
    );

    /// The external-subtitle display tests on SpoolframeGst, which is no
    /// longer the default engine where Clapper is built: its loads after
    /// the first (a reload for a failed subtitle, the next film) open
    /// from a READY playbin3, where its subtitle once went missing.
    #[cfg(any(feature = "clapper", feature = "mpv"))]
    macro_rules! through_spoolframe_gst {
        ($($name:ident => $test:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for gtk4paintablesink"]
            fn $name() {
                engine::choose_for_this_test(engine::Engine::SpoolframeGst);
                $test();
            }
        )*};
    }

    #[cfg(any(feature = "clapper", feature = "mpv"))]
    through_spoolframe_gst!(
        a_subtitle_ready_at_the_start_through_spoolframe_gst => a_subtitle_ready_at_the_start_is_in_the_first_load,
        audio_changed_by_the_server_through_spoolframe_gst => audio_changed_by_the_server_plays_on_from_there,
        audio_started_again_through_spoolframe_gst => audio_started_again_without_change_audio_plays_on_from_there,
        a_resume_seeks_once_its_subtitle_is_drawn_through_spoolframe_gst => a_resume_seeks_once_its_subtitle_is_drawn,
        the_next_film_starts_at_its_start_through_spoolframe_gst => the_next_film_starts_at_its_start_though_its_subtitle_is_ready_at_once,
        a_subtitle_failing_once_through_spoolframe_gst => a_subtitle_failing_once_plays_on_with_it_and_twice_says_so_once,
        the_external_subtitle_shows_beside_the_files_own_subtitles_through_spoolframe_gst => the_external_subtitle_shows_beside_the_files_own_subtitles,
        the_volume_chosen_is_kept_through_spoolframe_gst => the_volume_chosen_is_kept_on_the_next_film_and_the_next_playback,
    );

    /// The same display tests on mpv, which reads the reader through its
    /// own stream protocol, takes the subtitle with the file and draws
    /// it wherever it starts (no resume played first: see
    /// `resume_plays_first`). GStreamer is started for the clips the
    /// tests write; mpv plays them without it.
    #[cfg(feature = "mpv")]
    macro_rules! through_mpv {
        ($($name:ident => $test:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for the paintable"]
            fn $name() {
                engine::choose_for_this_test(engine::Engine::Mpv);
                gst::init().unwrap();
                $test();
            }
        )*};
    }

    #[cfg(feature = "mpv")]
    through_mpv!(
        playback_on_a_mock_server_through_mpv => playback_on_a_mock_server,
        a_music_playlist_ends_through_mpv => a_music_playlist_goes_on_to_the_servers_next_entry_then_ends,
        a_subtitle_ready_at_the_start_through_mpv => a_subtitle_ready_at_the_start_is_in_the_first_load,
        audio_changed_by_the_server_through_mpv => audio_changed_by_the_server_plays_on_from_there,
        audio_started_again_through_mpv => audio_started_again_without_change_audio_plays_on_from_there,
        a_resume_seeks_once_its_subtitle_is_drawn_through_mpv => a_resume_seeks_once_its_subtitle_is_drawn,
        the_next_film_starts_at_its_start_through_mpv => the_next_film_starts_at_its_start_though_its_subtitle_is_ready_at_once,
        a_subtitle_failing_once_through_mpv => a_subtitle_failing_once_plays_on_with_it_and_twice_says_so_once,
        a_subtitle_chosen_mid_play_through_mpv => a_subtitle_chosen_mid_play_shows_from_the_converted_output,
        a_carried_subtitle_through_mpv => a_carried_subtitle_is_named_as_the_server_names_it_and_a_pick_shows_it,
        the_menu_offers_a_track_the_stream_lacks_through_mpv => the_menu_offers_a_track_the_stream_lacks_and_shows_it,
        the_volume_chosen_is_kept_through_mpv => the_volume_chosen_is_kept_on_the_next_film_and_the_next_playback,
    );
}
