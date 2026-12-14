//! The seam between the playback controller ([`crate::playback`]) and the
//! engine that plays: GstPlay (SpoolframeGst), Clapper or libmpv (mpv).
//!
//! Three layers, each with its own work:
//!
//! - **The views** (`player`, `minibar`, `nowplaying`, …) own the GTK
//!   widgets, the HUD, the track menu and every control. They read the
//!   controller's [`crate::playback::Change`]s and call the controller.
//! - **The controller** ([`crate::playback::Playback`]) owns the server's
//!   sessions, the readers, the plan, the queue, what the user asked for,
//!   watch progress, markers, quality and recovery.
//! - **A backend** ([`PlaybackBackend`]) opens and decodes the media, starts
//!   and seeks it, selects its own tracks, renders its picture and sound,
//!   reads its own diagnostics, translates its own errors and tears itself
//!   down. It has no controls of its own and no idea of a server.
//!
//! Nothing here names an engine's own types: what crosses the seam is the
//! plain data below. A backend may use GTK types for what it renders
//! ([`PlaybackBackend::paintable`]).
//!
//! # Events
//!
//! A backend tells what happens as [`BackendEvent`]s, on the GTK main
//! context, to every listener given to [`PlaybackBackend::subscribe`]. An
//! engine's own threads never call a listener. Commands never block the
//! main thread on the engine's state changes, nor on a network read.
//!
//! # Loads
//!
//! Every [`PlaybackBackend::load`] is a new [`LoadId`], a reload of the same
//! item too. Every event about one load names it ([`BackendEvent::load`]):
//! all but the volume and the mute, which are the engine's. A backend
//! decides whose an event is where the engine makes it, not when GTK hears
//! of it, and drops it once its load is retired (by the next load, or by a
//! stop: only the stop's own [`BackendState::Stopped`] is told after). A
//! late end, position, seek or error of the load before a restart never
//! moves the queue on, moves the position or fails the encode after it.
//! A play or pause with no load leaves the engine stopped: a retired load
//! is never played again.
//!
//! # Time
//!
//! There are two clocks. **Media time** is the film's own: where the
//! catalog, the markers, the server's progress and the views put the
//! viewer. **Stream time** is the engine's, in the stream it reads now. For
//! a file and for direct play they are the same. A converted encode keeps
//! the film's timestamps (the server's `-copyts`) but starts its stream
//! time at 0 where it begins, so it is behind media time by where the
//! encode starts.
//!
//! A backend reports media time: [`BackendEvent::Position`],
//! [`BackendEvent::SeekDone`] and [`PlaybackBackend::position`] already
//! carry the encode's start, which only the backend can see. So the
//! controller never adds a resume offset itself, and one is never added
//! twice. [`PlaybackBackend::seek`] is a seek in the stream the backend
//! reads; the controller seeks natively only where the stream can seek (a
//! file, direct play) and starts a new encode, with a new reader, where it
//! cannot. A length being known says the stream can be sought in, not that
//! a seek at startup is safe: when to seek at startup stays the
//! controller's, which waits for what the backend says is ready
//! ([`SubtitleReadiness`]).

#[cfg(feature = "clapper")]
pub mod clapper;
#[cfg(test)]
pub mod conformance;
#[cfg(test)]
pub mod fake;
pub mod gst_common;
#[cfg(feature = "mpv")]
pub mod mpv;
pub mod spoolframe_gst;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use spoolframe_linux_core::reader::{self, ByteSource};

/// An engine the app can play through. One is chosen per run, before the
/// SDK tells the server what this client plays, and it plays music and
/// video alike: no second engine for music, no fallback to another one.
/// Only the engines this build has are here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    SpoolframeGst,
    /// libclapper's player, over the same GStreamer.
    #[cfg(feature = "clapper")]
    Clapper,
    /// libmpv, with its own demuxers and FFmpeg's decoders.
    #[cfg(feature = "mpv")]
    Mpv,
}

/// The engine a settings file that names none plays through: Clapper, in a
/// build that has it. On nimble it played every test through, where
/// SpoolframeGst still met GstPlay's own restart races; SpoolframeGst
/// stays one choice away in Settings › Playback.
impl Default for Engine {
    fn default() -> Self {
        #[cfg(feature = "clapper")]
        return Self::Clapper;
        #[cfg(not(feature = "clapper"))]
        Self::SpoolframeGst
    }
}

impl Engine {
    /// Every engine this build has.
    pub const ALL: &[Engine] = &[
        Engine::SpoolframeGst,
        #[cfg(feature = "clapper")]
        Engine::Clapper,
        #[cfg(feature = "mpv")]
        Engine::Mpv,
    ];

    /// Its name in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Self::SpoolframeGst => "spoolframe-gst",
            #[cfg(feature = "clapper")]
            Self::Clapper => "clapper",
            #[cfg(feature = "mpv")]
            Self::Mpv => "mpv",
        }
    }

    /// The engine named `name`; an error that says so for a name this
    /// build has none of, never another engine in its place.
    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|engine| engine.name() == name.trim())
            .ok_or_else(|| {
                let known: Vec<_> = Self::ALL.iter().map(|e| e.name()).collect();
                anyhow::anyhow!(
                    "the playback engine \"{name}\" is not in this build (it has: {})",
                    known.join(", ")
                )
            })
    }

    /// Its name as the user is shown it.
    pub fn label(self) -> &'static str {
        match self {
            Self::SpoolframeGst => "SpoolframeGst",
            #[cfg(feature = "clapper")]
            Self::Clapper => "Clapper",
            #[cfg(feature = "mpv")]
            Self::Mpv => "mpv",
        }
    }

    /// Readies the engine for the process: once, after GTK is up, before
    /// any backend is made or its decoders are read.
    pub fn init(self) -> anyhow::Result<()> {
        match self {
            Self::SpoolframeGst => gst_common::init(),
            #[cfg(feature = "clapper")]
            Self::Clapper => clapper::init(),
            #[cfg(feature = "mpv")]
            Self::Mpv => mpv::init().map(drop),
        }
    }

    /// A backend of this engine, for one playback.
    pub fn create(self) -> anyhow::Result<Box<dyn PlaybackBackend>> {
        match self {
            Self::SpoolframeGst => Ok(Box::new(spoolframe_gst::SpoolframeGst::new()?)),
            #[cfg(feature = "clapper")]
            Self::Clapper => Ok(Box::new(clapper::Clapper::new()?)),
            #[cfg(feature = "mpv")]
            Self::Mpv => Ok(Box::new(mpv::Mpv::new()?)),
        }
    }

    /// What it decodes here, for the server to plan by. Clapper decodes
    /// through the same GStreamer registry (its playbin3 picks from it,
    /// after the same denylist), so it advertises what SpoolframeGst does,
    /// read the same way. mpv says what its own FFmpeg decodes.
    pub fn decoders(self) -> spoolframe_types::Decoders {
        match self {
            Self::SpoolframeGst => gst_common::capabilities::decoders(),
            #[cfg(feature = "clapper")]
            Self::Clapper => gst_common::capabilities::decoders(),
            #[cfg(feature = "mpv")]
            Self::Mpv => mpv::capabilities::decoders(),
        }
    }
}

/// The engine this run plays through: chosen once at startup
/// ([`choose`]), since the server is told what the client plays when the
/// SDK opens. Changing it takes a restart.
static CHOSEN: std::sync::OnceLock<Engine> = std::sync::OnceLock::new();

/// Chooses the engine for this run; false if one was chosen already,
/// which stays.
pub fn choose(engine: Engine) -> bool {
    CHOSEN.set(engine).is_ok()
}

/// The engine chosen for this run, or the default before one is.
pub fn chosen() -> Engine {
    #[cfg(test)]
    if let Some(engine) = TEST_ENGINE.get() {
        return engine;
    }
    CHOSEN.get().copied().unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    /// The engine a test's thread plays through, in place of the run's:
    /// tests share a process, and each runs on a thread of its own.
    static TEST_ENGINE: std::cell::Cell<Option<Engine>> = const { std::cell::Cell::new(None) };
}

/// Plays this test's thread through `engine` (see [`chosen`]).
#[cfg(all(test, any(feature = "clapper", feature = "mpv")))]
pub fn choose_for_this_test(engine: Engine) {
    TEST_ENGINE.set(Some(engine));
}

/// What a test reaches inside a backend, whichever engine it is: the
/// reader's URI, an error as the engine itself would bring it, and the
/// engine's own state where the seam says nothing of it.
#[cfg(test)]
pub trait EngineProbes {
    /// The URI the engine reads the reader by.
    fn playback_uri(&self) -> Option<String>;
    /// An error from `uri`, as the engine would bring it: `marked` with
    /// the reader's notice (`gst_common::source`'s names).
    fn native_error(&self, uri: &str, error: &str, marked: Option<(&str, Option<Duration>)>);
    /// Whether an error from `uri` would be told.
    fn accepts_error(&self, uri: &str) -> bool;
    fn visualization_active(&self) -> bool;
    /// Whether it has an external subtitle.
    fn has_subtitle(&self) -> bool;
    /// Whether it has opened its media and holds it paused (prerolled).
    fn paused(&self) -> bool;
    /// Its own state, in its own words, for a failure's message.
    fn native_state(&self) -> String;
    /// Calls `seen` as each seek leaves for the engine's picture.
    fn on_seek(&self, seen: Box<dyn Fn() + Send + Sync>);
    /// playbin3 itself, for a test that reaches into its elements; none
    /// for an engine that plays without it (mpv).
    fn playbin3(&self) -> Option<gst::Element> {
        None
    }
}

/// The probes of `backend`, whichever engine it is.
#[cfg(test)]
pub fn probes(backend: &dyn PlaybackBackend) -> &dyn EngineProbes {
    let any = backend.as_any();
    if let Some(gst) = any.downcast_ref::<spoolframe_gst::SpoolframeGst>() {
        return gst;
    }
    #[cfg(feature = "clapper")]
    if let Some(clapper) = any.downcast_ref::<clapper::Clapper>() {
        return clapper;
    }
    #[cfg(feature = "mpv")]
    if let Some(mpv) = any.downcast_ref::<mpv::Mpv>() {
        return mpv;
    }
    panic!("the test plays through no engine with probes")
}

/// Calls `seen` as each seek leaves `sink` (a playbin3 engine's video
/// sink) upstream.
#[cfg(test)]
pub fn on_seek_upstream_of(sink: &gst::Element, seen: Box<dyn Fn() + Send + Sync>) {
    use gst::prelude::*;
    let pad = sink.static_pad("sink").expect("a sink has a sink pad");
    pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data
            && event.type_() == gst::EventType::Seek
        {
            seen();
        }
        gst::PadProbeReturn::Ok
    });
}

/// One load of media into a backend: each [`PlaybackBackend::load`] has
/// its own, a reload of the same item too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LoadId(u64);

impl LoadId {
    /// The load after this one.
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl Default for LoadId {
    /// No load yet: the first real one is its [`LoadId::next`].
    fn default() -> Self {
        Self(0)
    }
}

/// What an item is: what the views show for it is the controller's choice
/// from the item, never from whether the engine found a picture in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Music,
}

/// Where a load reads from.
pub enum MediaSource {
    /// A reader of the server's file or encode, owned by the load: the
    /// backend lets go of it when the load is retired.
    Reader(Box<dyn ByteSource>),
    /// A file on this computer, by its `file://` URI (a download).
    File(String),
}

/// What [`PlaybackBackend::load`] opens. Whether to play and which tracks
/// to pick are the controller's commands after the load, in the order the
/// startup sequence needs them; so is the seek to where a resume starts,
/// which the controller sends once the length is known.
pub struct LoadRequest {
    pub source: MediaSource,
    pub kind: MediaKind,
    /// An external subtitle opened with the media, as a file.
    pub external_subtitle: Option<PathBuf>,
    /// Where the controller's resume will seek, in the stream's time (a
    /// file or direct play: the media's own): an engine that can open
    /// there at once does, and takes that seek, when it comes, as already
    /// made. Others ignore it and seek when told.
    pub start: Option<Duration>,
}

/// A track's identity within one load, as the engine names it. Not the
/// server's track index: a converted output, a subtitle file and a local
/// download each number their streams their own way, and the controller
/// maps between them (`crate::tracks::stream_tracks`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TrackId(pub String);

impl std::fmt::Display for TrackId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    pub id: TrackId,
    pub language: Option<String>,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrack {
    pub id: TrackId,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    pub id: TrackId,
    pub language: Option<String>,
    pub codec: Option<String>,
}

/// The streams of the load, as the engine knows them so far: it may list
/// them as they turn up, so this is told again as it grows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInfo {
    pub load: LoadId,
    pub seekable: bool,
    pub duration: Option<Duration>,
    pub video: Vec<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
}

impl MediaInfo {
    /// Every audio and subtitle stream, by identity: a menu built for one
    /// list is built again when this changes, not only when the count
    /// does (a subtitle file joining is a new set of as many streams).
    pub fn stream_ids(&self) -> Vec<TrackId> {
        self.audio
            .iter()
            .map(|t| t.id.clone())
            .chain(self.subtitles.iter().map(|t| t.id.clone()))
            .collect()
    }

    /// Whether there are streams to pick from yet.
    pub fn has_streams(&self) -> bool {
        !self.audio.is_empty() || !self.subtitles.is_empty()
    }

    pub fn audio_position(&self, id: &TrackId) -> Option<usize> {
        self.audio.iter().position(|t| &t.id == id)
    }

    pub fn subtitle_position(&self, id: &TrackId) -> Option<usize> {
        self.subtitles.iter().position(|t| &t.id == id)
    }
}

/// Where in `now` the `position`th of `picked_from` is: the same track,
/// where the engine still lists it, else the same place. A pick is made
/// from a list that may be older than the engine's (a menu built before a
/// reload, a subtitle file joining with a new order): by identity first,
/// a position alone could pick another track than the one named.
pub fn resolve_track(picked_from: &[TrackId], now: &[TrackId], position: usize) -> Option<usize> {
    picked_from
        .get(position)
        .and_then(|id| now.iter().position(|t| t == id))
        .or((position < now.len()).then_some(position))
}

/// Where the engine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    Stopped,
    Buffering,
    Paused,
    Playing,
}

/// What a reader said about the server's playback under it, in place of
/// bytes: the controller acts on each by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceNotice {
    /// The server's admin stopped the playback.
    Stopped,
    /// The session ended under it.
    SignedOut,
    /// The SDK started the playback again after the server ended it; the
    /// new encode starts at this media time.
    Resumed(Duration),
    /// The playback was planned again under its reader.
    Replanned,
    /// The server could not be reached: it restarts, or the network went.
    /// The SDK dials again by itself; the item can start again once it is
    /// back, which a failure would not say.
    Unreachable,
}

impl SourceNotice {
    /// The notice a reader's failed read is, if it is one: else the read
    /// failed.
    pub fn of(error: &spoolframe_client_sdk::SdkError) -> Option<Self> {
        use spoolframe_client_sdk::SdkError;
        match error {
            SdkError::PlaybackStopped => Some(Self::Stopped),
            SdkError::SignInRequired => Some(Self::SignedOut),
            SdkError::PlaybackResumed { at } => Some(Self::Resumed(*at)),
            SdkError::PlaybackRestarted { .. } | SdkError::Replanned => Some(Self::Replanned),
            SdkError::Unreachable(_) | SdkError::TimedOut(_) => Some(Self::Unreachable),
            _ => None,
        }
    }
}

/// Whose an engine's error is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// The media's, or anything not told apart: the item fails.
    Media,
    /// The external subtitle's own reading: the item can play on.
    Subtitle,
    /// The visualization's: the music can play on without it.
    Visualization,
}

/// An engine's error, with its own words for the log and the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub category: ErrorCategory,
    pub message: String,
}

impl BackendError {
    pub fn media(message: impl Into<String>) -> Self {
        Self {
            category: ErrorCategory::Media,
            message: message.into(),
        }
    }

    /// `engine` shows no visualization `id`: it renders none of its own.
    #[cfg(any(feature = "clapper", feature = "mpv"))]
    pub fn no_visualization(engine: &str, id: &str) -> Self {
        Self {
            category: ErrorCategory::Visualization,
            message: format!("{engine} has no visualization \"{id}\""),
        }
    }
}

/// Seconds as a `Duration`; zero for a time that is not one (negative,
/// or not a number).
#[cfg(any(feature = "clapper", feature = "mpv"))]
fn seconds(at: f64) -> Duration {
    Duration::try_from_secs_f64(at).unwrap_or_default()
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackendError {}

/// What a backend tells its listeners, on the GTK main context.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// The length, once known; `None` while it is not.
    Duration(LoadId, Option<Duration>),
    /// Where playback is, in media time.
    Position(LoadId, Duration),
    State(LoadId, BackendState),
    MediaInfo(MediaInfo),
    /// Under 100 while the engine waits for data.
    Buffering(LoadId, i32),
    /// A seek landed, at this media time.
    SeekDone(LoadId, Duration),
    /// The media played to its end.
    Ended(LoadId),
    Volume(f64),
    Muted(bool),
    /// The load failed, or a part of it did ([`ErrorCategory`]).
    Error(LoadId, BackendError),
    Source(LoadId, SourceNotice),
    /// The load's first picture is on screen.
    FirstFrame(LoadId),
    /// A track picked was refused once the engine came to it, after the
    /// pick had returned: nothing changed.
    PickRefused(LoadId, Refused),
}

/// What a [`BackendEvent::PickRefused`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Audio,
    /// A subtitle; `shown`: whether one shows now all the same.
    Subtitle {
        shown: bool,
    },
}

impl BackendEvent {
    /// The load it is about; `None` for the engine's own settings.
    pub fn load(&self) -> Option<LoadId> {
        match self {
            Self::Duration(load, _)
            | Self::Position(load, _)
            | Self::State(load, _)
            | Self::Buffering(load, _)
            | Self::SeekDone(load, _)
            | Self::Ended(load)
            | Self::Error(load, _)
            | Self::Source(load, _)
            | Self::FirstFrame(load)
            | Self::PickRefused(load, _) => Some(*load),
            Self::MediaInfo(info) => Some(info.load),
            Self::Volume(_) | Self::Muted(_) => None,
        }
    }
}

/// How far the external subtitle given now has reached the renderer. Some
/// engines take a subtitle only once video flows, and a startup seek
/// before then can be lost: the controller waits for
/// [`SubtitleReadiness::Rendering`] before a resume's seek. Only the
/// external subtitle's own stream counts (SpoolframeGst; Clapper still
/// counts any subtitle stream), and each subtitle given starts again at
/// [`SubtitleReadiness::None`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleReadiness {
    /// Its stream has not reached the renderer.
    None,
    /// Its format has; the renderer has not rebuilt itself for it yet.
    Pending,
    /// The renderer has rebuilt itself for it and taken its segment: its
    /// cues are drawn from here. That a cue reached a frame is not seen.
    Rendering,
}

/// A decoder the engine runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoder {
    pub name: String,
    pub kind: DecoderKind,
    /// Whether it runs in hardware; `None` where the engine cannot say.
    pub hardware: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderKind {
    Video,
    Audio,
}

/// The picture's dynamic range as decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicRange {
    Sdr,
    /// HDR10's transfer, SMPTE 2084.
    Pq,
    Hlg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCounts {
    pub shown: u64,
    pub dropped: u64,
}

/// The engine's side of the diagnostics panel. Whatever it cannot say is
/// `None`, shown as unknown, never made up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackDiagnostics {
    /// Which engine plays, as the user is shown it ([`Engine::label`]).
    pub engine: Option<&'static str>,
    /// How frames reach GTK: in which memory, and through what.
    pub video_path: Option<String>,
    /// The frames shown and dropped since the sink last started: the
    /// load's where each load starts it again (SpoolframeGst's do).
    pub frames: Option<FrameCounts>,
    /// The picture's range as decoded; `None` where its transfer is not
    /// known, which is not SDR.
    pub range: Option<DynamicRange>,
    /// What the engine was asked of the load and last heard of it, and
    /// where its external subtitle is, in a line: for reading, not for
    /// deciding. High-volume detail goes to the log, not here.
    pub state: Option<String>,
}

/// A visualization the engine renders itself into its picture
/// ([`PlaybackBackend::paintable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualizationEffect {
    /// The engine's name for it, for [`PlaybackBackend::set_visualization`].
    pub id: String,
    /// What the user is shown.
    pub label: String,
    /// Whether it can leave fading trails
    /// ([`PlaybackBackend::set_visualization_trails`]).
    pub trails: bool,
}

/// What a backend can show over music besides the cover: the audio's
/// measurements for the app's own canvas, and effects it renders itself.
/// Either may be missing; music plays the same without them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisualizationCapabilities {
    pub measurements: bool,
    pub effects: Vec<VisualizationEffect>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub visualization: VisualizationCapabilities,
    /// Whether the engine takes an external subtitle only while video
    /// flows (GStreamer's subtitleoverlay, see [`SubtitleReadiness`]). The
    /// controller then plays a resume muted from the start until the
    /// subtitle is drawn, and seeks after; an engine that draws it from
    /// the first frame wherever it starts is picked and sought paused.
    pub subtitle_needs_flow: bool,
}

/// Hears a backend's events; false to stop hearing them.
pub type BackendListener = Box<dyn Fn(&BackendEvent) -> bool>;

/// An engine's listeners, told on the main loop.
#[derive(Default)]
pub struct Listeners {
    list: RefCell<Vec<BackendListener>>,
    /// Events told while the listeners are told, for each in turn after.
    waiting: RefCell<std::collections::VecDeque<BackendEvent>>,
    telling: std::cell::Cell<bool>,
}

impl Listeners {
    pub fn subscribe(&self, listener: BackendListener) {
        self.list.borrow_mut().push(listener);
    }

    /// Tells each listener `event`, dropping those that return false. An
    /// event told while they are told (a listener that stops the engine)
    /// waits until this one has reached them all.
    pub fn tell(&self, event: &BackendEvent) {
        if self.telling.replace(true) {
            self.waiting.borrow_mut().push_back(event.clone());
            return;
        }
        self.tell_each(event);
        loop {
            let Some(event) = self.waiting.borrow_mut().pop_front() else {
                break;
            };
            self.tell_each(&event);
        }
        self.telling.set(false);
    }

    fn tell_each(&self, event: &BackendEvent) {
        // Listeners may subscribe while they run: they go to the emptied
        // list and are kept after.
        let mut listeners = std::mem::take(&mut *self.list.borrow_mut());
        listeners.retain(|listener| listener(event));
        let mut current = self.list.borrow_mut();
        listeners.append(&mut current);
        *current = listeners;
    }
}

/// A future a caller may wait on off the main thread: an error if the
/// engine went, or failed, before it could say it was done.
pub type Waiting = Pin<Box<dyn std::future::Future<Output = Result<(), BackendError>> + Send>>;

/// The audio's measurements, as the canvas draws them.
pub use crate::visualizer::Measurements;

/// An engine that plays media for the controller. See the module docs for
/// what is its and what is not.
pub trait PlaybackBackend {
    /// Its picture, for a `GtkPicture`: one source for any number of
    /// views, so the player and the bar along the bottom show the same
    /// playback without a second engine or a second load.
    fn paintable(&self) -> gtk::gdk::Paintable;
    fn capabilities(&self) -> BackendCapabilities;
    /// `listener` hears every event from now on, until it returns false
    /// or the backend is dropped.
    fn subscribe(&self, listener: BackendListener);

    /// Stops what plays, retires its load, and opens `request` in its
    /// place, paused until told to play.
    fn load(&self, request: LoadRequest) -> LoadId;
    /// The load events are about now.
    fn current_load(&self) -> LoadId;
    fn play(&self);
    fn pause(&self);
    /// A seek in the stream read now (see "Time" in the module docs).
    fn seek(&self, to: Duration);
    /// Stops, retiring the load, keeping the engine for the next one.
    fn stop(&self);
    /// [`Self::stop`], and done once the engine has carried out this
    /// stop (not an earlier one, nor a state it was in before): for the
    /// controller to wait on before the server changes the stream, without
    /// blocking the main thread. Done at once with nothing loaded.
    fn stop_and_wait(&self) -> Waiting;
    /// Lets go of the engine's renderer and threads now, off the main
    /// thread; the handle is for quitting, which waits for it. Only the
    /// first call has anything to do; later ones give `None`.
    fn dismantle(&self) -> Option<tokio::task::JoinHandle<()>>;

    /// Where playback is, in media time.
    fn position(&self) -> Option<Duration>;
    fn duration(&self) -> Option<Duration>;
    fn volume(&self) -> f64;
    fn set_volume(&self, volume: f64);
    fn is_muted(&self) -> bool;
    fn set_muted(&self, muted: bool);

    /// Plays the `position`th audio track of `from`, a list the engine
    /// told (see [`resolve_track`]).
    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError>;
    /// Shows the `position`th subtitle track of `from`, or none.
    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError>;
    fn current_audio(&self) -> Option<TrackId>;
    fn current_subtitle(&self) -> Option<TrackId>;

    /// Gives the media an external subtitle mid-play, or takes it away.
    /// Only for a stream that can seek.
    fn set_external_subtitle(&self, path: Option<&Path>);
    /// Shows the external subtitle once `info` lists it; whether it was
    /// shown now.
    fn show_external_subtitle(&self, info: &MediaInfo) -> bool;
    /// The external subtitle's track, once the engine reads it.
    fn external_subtitle_track(&self) -> Option<TrackId>;
    /// Whether the external subtitle is drawn yet, now and as it changes.
    fn subtitle_readiness(&self) -> tokio::sync::watch::Receiver<SubtitleReadiness>;

    /// The read-ahead of the load's reader, if it reads through one.
    fn reader_status(&self) -> Option<reader::Status>;
    /// The decoders running now. May walk the engine: for an open panel.
    fn decoders(&self) -> Vec<Decoder>;
    fn diagnostics(&self) -> PlaybackDiagnostics;

    /// Shows effect `id` from [`VisualizationCapabilities::effects`], or
    /// none. On error nothing changes.
    fn set_visualization(&self, id: Option<&str>) -> Result<(), BackendError>;
    fn set_visualization_trails(&self, enabled: bool);
    /// Measures the audio while a canvas mode is shown.
    fn set_analysis(&self, enabled: bool);
    /// What the canvas draws from, where the engine measures the audio.
    fn measurements(&self) -> Option<Measurements>;

    /// The concrete backend, for a test's native probes.
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn ids(names: &[&str]) -> Vec<TrackId> {
        names.iter().map(|n| TrackId((*n).to_owned())).collect()
    }

    #[test]
    fn an_engine_is_found_by_its_settings_name() {
        assert_eq!(
            Engine::from_name("spoolframe-gst").unwrap(),
            Engine::SpoolframeGst
        );
    }

    /// A choice this build cannot honour is said, not played through
    /// GstPlay in its place.
    #[test]
    fn an_engine_this_build_lacks_is_an_error() {
        let error = Engine::from_name("vlc").unwrap_err().to_string();
        assert!(
            error.contains("\"vlc\"") && error.contains("spoolframe-gst"),
            "{error}"
        );
    }

    #[test]
    fn a_pick_lands_on_the_same_track_where_it_moved() {
        // A subtitle file joined between the menu's build and the pick.
        let picked_from = ids(&["e0", "e1"]);
        let now = ids(&["e0", "file", "e1"]);
        assert_eq!(resolve_track(&picked_from, &now, 1), Some(2));
    }

    #[test]
    fn a_pick_from_an_earlier_load_lands_by_its_place() {
        // A reload names every stream anew.
        let picked_from = ids(&["old0", "old1"]);
        let now = ids(&["new0", "new1"]);
        assert_eq!(resolve_track(&picked_from, &now, 1), Some(1));
    }

    #[test]
    fn a_pick_past_the_engines_tracks_lands_nowhere() {
        let picked_from = ids(&["a", "b", "c"]);
        let now = ids(&["x"]);
        assert_eq!(resolve_track(&picked_from, &now, 2), None);
    }

    fn info(audio: &[&str], subtitles: &[&str]) -> MediaInfo {
        MediaInfo {
            load: LoadId::default().next(),
            seekable: true,
            duration: None,
            video: Vec::new(),
            audio: ids(audio)
                .into_iter()
                .map(|id| AudioTrack {
                    id,
                    language: None,
                    codec: None,
                    channels: None,
                    sample_rate: None,
                })
                .collect(),
            subtitles: ids(subtitles)
                .into_iter()
                .map(|id| SubtitleTrack {
                    id,
                    language: None,
                    codec: None,
                })
                .collect(),
        }
    }

    #[test]
    fn a_new_set_of_as_many_streams_is_a_new_set() {
        let before = info(&["a0"], &["s0"]);
        let after = info(&["a0"], &["file"]);
        assert_ne!(before.stream_ids(), after.stream_ids());
    }

    #[test]
    fn a_track_is_found_by_its_identity() {
        let info = info(&["a0", "a1"], &["s0"]);
        assert_eq!(
            (
                info.audio_position(&TrackId("a1".into())),
                info.subtitle_position(&TrackId("a1".into()))
            ),
            (Some(1), None)
        );
    }

    /// A listener subscribed while the listeners are told hears what is
    /// told next; one that returned false hears nothing more.
    #[test]
    fn a_listener_subscribed_while_told_is_kept() {
        let listeners = Rc::new(Listeners::default());
        let heard = Rc::new(RefCell::new(Vec::new()));
        let (inner, log) = (listeners.clone(), heard.clone());
        listeners.subscribe(Box::new(move |event| {
            log.borrow_mut().push(format!("first {event:?}"));
            let log = log.clone();
            inner.subscribe(Box::new(move |event| {
                log.borrow_mut().push(format!("second {event:?}"));
                true
            }));
            false
        }));
        listeners.tell(&BackendEvent::Muted(true));
        listeners.tell(&BackendEvent::Muted(false));
        assert_eq!(
            *heard.borrow(),
            ["first Muted(true)", "second Muted(false)"]
        );
    }

    /// An event told while the listeners are told (a listener that stops
    /// the engine, which says it stopped) reaches every listener once the
    /// one before is told to all.
    #[test]
    fn an_event_told_while_told_reaches_every_listener_after() {
        let listeners = Rc::new(Listeners::default());
        let heard = Rc::new(RefCell::new(Vec::new()));
        for name in ["first", "second"] {
            let (inner, log) = (listeners.clone(), heard.clone());
            listeners.subscribe(Box::new(move |event| {
                log.borrow_mut().push(format!("{name} {event:?}"));
                if name == "first" && matches!(event, BackendEvent::Muted(true)) {
                    inner.tell(&BackendEvent::Muted(false));
                }
                true
            }));
        }
        listeners.tell(&BackendEvent::Muted(true));
        assert_eq!(
            *heard.borrow(),
            [
                "first Muted(true)",
                "second Muted(true)",
                "first Muted(false)",
                "second Muted(false)"
            ]
        );
    }

    #[test]
    fn each_load_after_the_first_is_new() {
        let first = LoadId::default().next();
        assert_ne!(first, first.next());
        assert_ne!(first, LoadId::default());
    }
}
