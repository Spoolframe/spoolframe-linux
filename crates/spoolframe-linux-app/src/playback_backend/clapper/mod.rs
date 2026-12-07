//! The Clapper backend: libclapper's `ClapperPlayer`, which runs playbin3
//! on a thread of its own with its own state machine, queue and stream
//! lists. Clapper plays; the app's views draw everything around it, as
//! for SpoolframeGst: none of clapper-gtk's widgets are used.
//!
//! # What is Clapper's and what is shared
//!
//! Clapper decides the states, loads the item (its queue, one item at a
//! time), seeks, sets the volume and the mute, picks the streams (its
//! stream lists) and names the decoders it runs. What it does not offer is
//! taken from the playbin3 under it, as SpoolframeGst takes it from
//! GstPlay's, with the same code (`super::gst_common`):
//!
//! - the picture: gtk4paintablesink, given to Clapper as its video sink
//!   ([`VideoSink`]), so every view draws the same paintable;
//! - the reader: playbin3 makes `spoolframesrc` for a `spoolframe://` URI
//!   as it does for GstPlay; Clapper only passes the URI on;
//! - the bus, read beside Clapper's own watch through sync messages (which
//!   leave its watch every message): an error with the element it came
//!   from and the reader's notice in its details (Clapper's own error
//!   signal keeps neither), the end (Clapper only pauses there), the
//!   buffering and the stream collection, whose stream ids name the
//!   tracks (Clapper's lists do not show them, and list the collection in
//!   its order);
//! - the external subtitle's gate, the subtitle overlay's readiness and
//!   SRT's tags as styling, on playbin3's elements;
//! - the audio's measurements in playbin3's audio filter.
//!
//! Clapper does not offer playbin3, so it is found as Clapper makes it
//! ([`player_and_playbin`]).
//!
//! # Threads
//!
//! Clapper tells its properties and signals on the main context it was
//! made on, the GTK one; the bus's sync messages come on streaming threads
//! and reach the main loop through a channel. As with SpoolframeGst, the
//! main thread never blocks on a state change: playbin3 goes to NULL on a
//! blocking worker, and so does Clapper's dispose, which joins its thread.
//!
//! Nor on playsink's lock. playsink sets gtk4paintablesink up holding it,
//! and the sink waits there for the main thread; so playbin3's flags and
//! the streams picked, which take that lock, are sent from a thread of
//! the backend's own ([`Playsink`]), in order, and what waits on them
//! (the external subtitle's held buffers) is let go on the main thread
//! once they are done.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gst::prelude::*;
use gtk::glib;
use spoolframe_linux_core::reader;

use super::gst_common::external_subtitle::{ExternalSubtitle, Shown};
use super::gst_common::source::{self, Published};
use super::gst_common::visualization::Analyzer;
use super::gst_common::{self, StreamOffset, VideoSink};
use super::seconds;
use crate::playback_backend::{
    AudioTrack, BackendCapabilities, BackendError, BackendEvent, BackendListener, BackendState,
    Decoder, DecoderKind, ErrorCategory, Listeners, LoadId, LoadRequest, Measurements, MediaInfo,
    MediaKind, MediaSource, PlaybackBackend, PlaybackDiagnostics, SubtitleReadiness, SubtitleTrack,
    TrackId, VideoTrack, VisualizationCapabilities, Waiting,
};

/// Readies GStreamer as SpoolframeGst does (the registry's denylist, the
/// linked-in gtk4paintablesink, `spoolframesrc`: Clapper's playbin3 reads
/// the same registry), then libclapper. A libclapper that fails to start
/// fails the app's start with its words; no other engine plays instead.
pub fn init() -> anyhow::Result<()> {
    gst_common::init()?;
    clapper::init().map_err(|e| anyhow::anyhow!("libclapper: {e}"))?;
    tracing::info!(
        version = clapper::version_string().as_deref().unwrap_or("unknown"),
        "Clapper"
    );
    Ok(())
}

/// For `--self-check`, confined: libclapper starts, and its player starts
/// its thread and makes the playbin3 this backend finds. No video sink:
/// GTK is not up yet.
pub fn self_check() -> anyhow::Result<()> {
    init()?;
    let (player, _playbin) = player_and_playbin()?;
    // Its dispose joins its thread, which takes playbin3 (empty, at
    // READY at most) to NULL: no GTK sink, so no wait on the main thread.
    drop(player);
    Ok(())
}

/// The cube root of a linear volume: Clapper's volume is on a cubic
/// scale, the app's (and GstPlay's) linear, as playbin3's own is.
fn cubic(linear: f64) -> f64 {
    linear.max(0.).cbrt().min(2.)
}

fn linear(cubic: f64) -> f64 {
    cubic.max(0.).powi(3)
}

fn state_of(state: clapper::PlayerState) -> BackendState {
    match state {
        clapper::PlayerState::Buffering => BackendState::Buffering,
        clapper::PlayerState::Paused => BackendState::Paused,
        clapper::PlayerState::Playing => BackendState::Playing,
        _ => BackendState::Stopped,
    }
}

/// What the bus's sync messages hand to the main loop, each with the load
/// playbin3 read for as it was posted ([`Reading::open`]).
enum Bus {
    /// An error, in GstPlay's words ("Error from element <path>: …"),
    /// with the reader's mark if it has one, and the URI of the source it
    /// came from, if it came from inside one.
    Error {
        open: Option<LoadId>,
        source: Option<String>,
        message: String,
        marked: Option<(String, Option<Duration>)>,
    },
    /// The media played to its end.
    Ended(Option<LoadId>),
    Buffering(Option<LoadId>, i32),
    /// A new stream collection, or a preroll: the media info may have
    /// changed.
    Changed(Option<LoadId>),
}

/// What both the main loop and the bus's streaming threads read.
#[derive(Default)]
struct Reading {
    /// The URI playbin3 reads now: set as Clapper hands playbin3 a new
    /// one, after the pipeline before it went to READY.
    uri: Option<String>,
    /// The load whose URI playbin3 was handed last: its native open. What
    /// the bus says after that is this load's, whatever the main loop has
    /// sent Clapper since; a URI alone cannot say so, as the same file
    /// opened twice has one.
    open: Option<LoadId>,
    /// Loads sent to Clapper and not yet handed to playbin3, oldest
    /// first, with the URI each opens. Clapper hands them over in order,
    /// and may drop one unopened for the next.
    opens: VecDeque<(String, LoadId)>,
    /// The last stream collection on the bus: what Clapper lists, in its
    /// order. [`Self::open`]'s: it is cleared as a new URI is handed over.
    collection: Option<gst::StreamCollection>,
    /// An error was told for this run of the pipeline. The ones after it
    /// are its consequences ("Internal data stream error" downstream of a
    /// failed read): GstPlay takes playbin3 to NULL on its first error,
    /// which flushes them off the bus unread, while Clapper only goes to
    /// READY and reads them all. Cleared as playbin3 is given a new URI or
    /// starts again (READY to PAUSED).
    erred: bool,
    /// The open whose frame last reached the video sink ([`follow_sink`]).
    framed: Option<LoadId>,
}

impl Reading {
    /// playbin3 was handed `uri`: the open of the oldest load waiting for
    /// it. Those sent before that load were dropped unopened.
    fn handed(&mut self, uri: Option<String>) {
        let at = uri
            .as_deref()
            .and_then(|uri| self.opens.iter().position(|(sent, _)| sent == uri));
        self.open = at.and_then(|at| self.opens.drain(..=at).next_back().map(|(_, load)| load));
        self.uri = uri;
        self.erred = false;
        // The pipeline before is at READY: no collection of its own comes
        // after this, nor a frame.
        self.collection = None;
        self.framed = None;
    }

    /// The collection, if it is `load`'s.
    fn collection_of(&self, load: LoadId) -> Option<gst::StreamCollection> {
        self.collection.clone().filter(|_| self.open == Some(load))
    }
}

/// Whose Clapper's notifications are. Clapper tells its state on the main
/// context after its own thread changed it, and its notify handler reads
/// the state as of dispatch: what the main loop hears after a load may
/// still be the item before's (a Playing from before the stop), and a
/// change may be heard only as a later one (the stop and the new item's
/// start both read as its Paused, so no Stopped is ever heard between).
/// A load's own are told from the first heard once playbin3 has been
/// handed its URI ([`Reading::open`]), which Clapper's thread does in
/// order, after the item before is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// The current load's: told under its id.
    Open,
    /// Loaded: Clapper's states are the item before's, but a Stopped,
    /// until playbin3 has the load's URI.
    AwaitOpen,
    /// Stopped, or no load yet: nothing but Stopped is told.
    Retired,
}

impl Gate {
    /// The gate once Clapper says `state`, `opened` if playbin3 has the
    /// load's URI.
    fn heard(self, state: BackendState, opened: bool) -> Self {
        match self {
            Self::AwaitOpen if opened && state != BackendState::Stopped => Self::Open,
            gate => gate,
        }
    }

    /// Whether Clapper's `state`, heard at this gate (before [`Self::heard`]
    /// moves it on), is told as the current load's.
    fn tells_state(self, state: BackendState, opened: bool) -> bool {
        match self {
            Self::Open => true,
            Self::AwaitOpen => opened || state == BackendState::Stopped,
            Self::Retired => state == BackendState::Stopped,
        }
    }
}

/// The backend's state its signal handlers need, held weakly by them.
struct Shared {
    listeners: Listeners,
    load: Cell<LoadId>,
    pictured: Cell<bool>,
    published: RefCell<Option<Published>>,
    file: RefCell<Option<String>>,
    external: ExternalSubtitle,
    offset: StreamOffset,
    reading: Arc<Mutex<Reading>>,
    /// The media info told last, so the same one is not told again.
    told: RefCell<Option<MediaInfo>>,
    /// The item's length, once known.
    duration: Cell<Option<Duration>>,
    /// Clapper's state, for [`PlaybackBackend::stop_and_wait`].
    state: tokio::sync::watch::Sender<BackendState>,
    /// A load was sent that Clapper has not yet said it started: a
    /// Stopped in [`Self::state`] is from before the load, and a stop
    /// waited on now has to be seen carried out.
    loading: Cell<bool>,
    /// How many times playbin3 has settled at READY or below: each of
    /// Clapper's stops, counted on the bus as it is carried out.
    readied: Arc<tokio::sync::watch::Sender<u64>>,
    /// Dismantled: Clapper's state is not told any more.
    dismantled: Cell<bool>,
    /// Whose Clapper's notifications are: see [`Gate`].
    gate: Cell<Gate>,
    /// Whether the media can seek, from playbin3 after its preroll.
    seekable: Cell<bool>,
    /// Clapper's video, audio and subtitle lists ([`VIDEO`], [`AUDIO`],
    /// [`SUBTITLES`]). A media info is told
    /// once they list as many streams as it does: a track it names can be
    /// picked through them then.
    lists: [clapper::StreamList; 3],
    /// What waits on [`Playsink`]'s work sent so far, oldest first: each
    /// is run once the work sent before it is done.
    after_playsink: RefCell<VecDeque<Box<dyn FnOnce()>>>,
}

impl Shared {
    fn tell(&self, event: &BackendEvent) {
        self.listeners.tell(event);
    }

    fn film_time(&self, at: Duration) -> Duration {
        at + self.offset.get()
    }

    /// Whether what came from `uri` is the current load's: its reader, not
    /// yet retired, or its file (as SpoolframeGst decides).
    fn accepts(&self, uri: Option<&str>) -> bool {
        let Some(uri) = uri else { return false };
        self.file.borrow().as_deref() == Some(uri)
            || self
                .published
                .borrow()
                .as_ref()
                .is_some_and(|p| p.reads(uri))
    }

    /// Whether what the bus said of `open` is the current load's, while
    /// it is not stopped.
    fn hears(&self, open: Option<LoadId>) -> bool {
        open == Some(self.load.get()) && self.gate.get() != Gate::Retired
    }

    /// An error playbin3 posted while it read for `open`, from inside the
    /// source of `from` if it names one: the media's, or the external
    /// subtitle's (a failure of the subtitle alone). A source of another
    /// URI is one of a load before.
    fn native_error(
        &self,
        open: Option<LoadId>,
        from: Option<&str>,
        message: String,
        marked: Option<(String, Option<Duration>)>,
    ) {
        let subtitle = from.is_some_and(|uri| self.external.is_uri(uri));
        let ours = match from {
            Some(uri) => subtitle || self.accepts(Some(uri)),
            None => self.accepts(self.reading.lock().unwrap().uri.as_deref()),
        };
        if open != Some(self.load.get()) || !ours {
            tracing::debug!(?open, ?from, %message, "an error of a retired load");
            return;
        }
        let load = self.load.get();
        if let Some(notice) = marked.and_then(|(name, at)| source::notice(&name, at)) {
            return self.tell(&BackendEvent::Source(load, notice));
        }
        let category = if subtitle || self.external.caused(&message) {
            ErrorCategory::Subtitle
        } else {
            ErrorCategory::Media
        };
        self.tell(&BackendEvent::Error(
            load,
            BackendError { category, message },
        ));
    }

    /// The streams of the last collection, as the backend tells them.
    fn media_info(&self, duration: Option<Duration>) -> MediaInfo {
        let collection = self.collection();
        let mut info = MediaInfo {
            load: self.load.get(),
            seekable: self.seekable.get(),
            duration,
            video: Vec::new(),
            audio: Vec::new(),
            subtitles: Vec::new(),
        };
        for stream in collection.iter().flat_map(|c| c.iter()) {
            let Some(id) = stream.stream_id() else {
                continue;
            };
            let id = TrackId(id.to_string());
            let caps = stream.caps();
            let s = caps.as_ref().and_then(|c| c.structure(0));
            let int = |name: &str| {
                s.and_then(|s| s.get::<i32>(name).ok())
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0)
            };
            let tags = stream.tags();
            let tag = |codec: Option<String>| codec.or_else(|| s.map(|s| s.name().to_string()));
            let language = tags
                .as_ref()
                .and_then(|t| t.get::<gst::tags::LanguageCode>())
                .map(|v| v.get().to_owned());
            match slot(stream.stream_type()) {
                Some(VIDEO) => info.video.push(VideoTrack {
                    id,
                    codec: tag(tags
                        .as_ref()
                        .and_then(|t| t.get::<gst::tags::VideoCodec>())
                        .map(|v| v.get().to_owned())),
                    width: int("width"),
                    height: int("height"),
                }),
                Some(AUDIO) => info.audio.push(AudioTrack {
                    id,
                    language,
                    codec: tag(tags
                        .as_ref()
                        .and_then(|t| t.get::<gst::tags::AudioCodec>())
                        .map(|v| v.get().to_owned())),
                    channels: int("channels"),
                    sample_rate: int("rate"),
                }),
                Some(SUBTITLES) => info.subtitles.push(SubtitleTrack {
                    id,
                    language,
                    codec: tag(tags
                        .as_ref()
                        .and_then(|t| t.get::<gst::tags::SubtitleCodec>())
                        .map(|v| v.get().to_owned())),
                }),
                _ => {}
            }
        }
        info
    }

    /// The ids of the last collection's streams, by kind as
    /// [`Self::lists`] holds them, in its order: what [`Self::media_info`]
    /// lists, without reading the rest.
    fn stream_ids(&self) -> [Vec<TrackId>; 3] {
        let collection = self.collection();
        let mut ids: [Vec<TrackId>; 3] = Default::default();
        for stream in collection.iter().flat_map(|c| c.iter()) {
            if let (Some(id), Some(slot)) = (stream.stream_id(), slot(stream.stream_type())) {
                ids[slot].push(TrackId(id.to_string()));
            }
        }
        ids
    }

    /// [`Self::stream_ids`] of one `kind` only (its place in
    /// [`Self::lists`]): the others' ids are not made.
    fn stream_ids_of(&self, kind: usize) -> Vec<TrackId> {
        self.collection()
            .iter()
            .flat_map(|c| c.iter())
            .filter(|stream| slot(stream.stream_type()) == Some(kind))
            .filter_map(|stream| stream.stream_id().map(|id| TrackId(id.to_string())))
            .collect()
    }

    /// The last stream collection, if it is the current load's: one of
    /// the item before, still held as the load is sent, lists streams the
    /// load may not have.
    fn collection(&self) -> Option<gst::StreamCollection> {
        self.reading.lock().unwrap().collection_of(self.load.get())
    }
}

/// How long [`PlaybackBackend::stop_and_wait`] waits for playbin3 to
/// settle at READY before it takes the stop as done.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Where each kind of stream is in [`Shared::lists`] and
/// [`Shared::stream_ids`].
const VIDEO: usize = 0;
const AUDIO: usize = 1;
const SUBTITLES: usize = 2;

/// The slot of a stream of `kind`; `None` for a kind not told.
fn slot(kind: gst::StreamType) -> Option<usize> {
    if kind.contains(gst::StreamType::VIDEO) {
        Some(VIDEO)
    } else if kind.contains(gst::StreamType::AUDIO) {
        Some(AUDIO)
    } else if kind.contains(gst::StreamType::TEXT) {
        Some(SUBTITLES)
    } else {
        None
    }
}

/// Whether Clapper's `list` lists as many streams as `now`: a pick by
/// place in `now` is the same stream in it then.
fn listed(list: &clapper::StreamList, now: &[TrackId]) -> Result<(), BackendError> {
    match list.n_streams() as usize == now.len() {
        true => Ok(()),
        false => Err(BackendError::media(
            "Clapper has not listed the streams yet",
        )),
    }
}

/// The track Clapper's `list` has selected, by its stream id.
fn current(list: &clapper::StreamList, ids: &[TrackId]) -> Option<TrackId> {
    (list.n_streams() as usize == ids.len())
        .then(|| ids.get(list.current_index() as usize).cloned())
        .flatten()
}

/// What [`Playsink`]'s thread does, in the order sent.
enum Work {
    /// playbin3's text flag on or off.
    Text(bool),
    /// These streams selected (select-streams).
    Select(Vec<String>),
    /// All sent before is done: told back to the main thread.
    Done,
}

/// The backend's own thread for what takes playsink's lock in playbin3:
/// its flags (a change reconfigures playsink) and the streams picked.
/// From the main thread they waited for the lock while playsink, holding
/// it, set gtk4paintablesink up, and the sink waited for the main thread:
/// neither went on. The thread ends as the backend drops.
struct Playsink {
    work: std::sync::mpsc::Sender<Work>,
}

impl Playsink {
    /// The thread for `playbin`, and what it says is done.
    fn start(playbin: &gst::Element) -> (Self, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (work, queued) = std::sync::mpsc::channel();
        let (done, told) = tokio::sync::mpsc::unbounded_channel();
        let playbin = playbin.clone();
        std::thread::Builder::new()
            .name("clapper-playsink".into())
            .spawn(move || {
                for work in queued {
                    match work {
                        Work::Text(on) => set_text_flag(&playbin, on),
                        Work::Select(streams) => select_streams(&playbin, &streams),
                        Work::Done => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("a thread for playsink's work");
        (Self { work }, told)
    }

    fn send(&self, work: Work) {
        // The thread ends only once this is dropped.
        let _ = self.work.send(work);
    }
}

/// playbin3's text flag on or off, as GstPlay turns subtitles on and off.
fn set_text_flag(playbin: &gst::Element, on: bool) {
    let flags = playbin.property_value("flags");
    let Some(class) = glib::FlagsClass::with_type(flags.type_()) else {
        return;
    };
    let builder = class.builder_with_value(flags);
    let flags = match on {
        true => builder.and_then(|b| b.set_by_nick("text").build()),
        false => builder.and_then(|b| b.unset_by_nick("text").build()),
    };
    if let Some(flags) = flags {
        playbin.set_property_from_value("flags", &flags);
    }
}

fn select_streams(playbin: &gst::Element, streams: &[String]) {
    let event = gst::event::SelectStreams::new(streams.iter().map(String::as_str));
    if !playbin.send_event(event) {
        tracing::debug!(?streams, "playbin3 refused the streams picked");
    }
}

/// `ClapperPlayer`, sent to a worker to be let go of there. Its dispose
/// joins Clapper's thread, which takes playbin3 to NULL: never on the GTK
/// main thread (see the module docs).
struct Disposal(clapper::Player);

// SAFETY: ClapperPlayer is a GstObject made to be used from any thread
// (its calls post to its own thread); the bindings leave it !Send only as
// gir's default. It is sent once every handler this backend connected,
// whose closures are not Send, was disconnected on the main thread.
unsafe impl Send for Disposal {}

impl Disposal {
    /// Lets go of the player here. A method, so a closure that calls it
    /// takes the whole Disposal (Send), not its field.
    fn dispose(self) {
        drop(self.0);
    }
}

pub struct Clapper {
    /// `None` only once dropped: [`Drop`] moves it to a worker.
    player: Option<clapper::Player>,
    playbin: gst::Element,
    playsink: Playsink,
    video: VideoSink,
    shared: Rc<Shared>,
    /// The handlers connected to the player, disconnected before it goes.
    handlers: RefCell<Vec<glib::SignalHandlerId>>,
    /// The same, on its stream lists.
    list_handlers: RefCell<Vec<glib::SignalHandlerId>>,
    /// The item playing, and its duration's handler.
    item: RefCell<Option<(clapper::MediaItem, glib::SignalHandlerId)>>,
    /// The external subtitle given last.
    subtitle: RefCell<Option<PathBuf>>,
    analyzer: Option<Analyzer>,
    overlay: Arc<tokio::sync::watch::Sender<SubtitleReadiness>>,
}

impl Clapper {
    pub fn new() -> anyhow::Result<Self> {
        let video = VideoSink::new()?;
        let (player, playbin) = player_and_playbin()?;
        player.set_video_sink(Some(&video.outer));
        // One item at a time, paused at its end: the app's queue decides
        // what comes next.
        if let Some(queue) = player.queue() {
            queue.set_progression_mode(clapper::QueueProgressionMode::None);
        }
        player.set_autoplay(false);
        let analyzer = Analyzer::attach(&playbin)
            .map_err(|error| tracing::warn!(%error, "audio analysis unavailable"))
            .ok();
        gst_common::subtitle_style::style_subtitles(&playbin);
        let overlay = Arc::new(tokio::sync::watch::Sender::new(SubtitleReadiness::None));
        gst_common::subtitle_style::follow_overlay(&playbin, &overlay);
        let external = ExternalSubtitle::default();
        external.watch(&playbin);
        let shared = Rc::new(Shared {
            listeners: Listeners::default(),
            load: Cell::new(LoadId::default()),
            pictured: Cell::new(false),
            published: RefCell::new(None),
            file: RefCell::new(None),
            external,
            offset: video.offset.clone(),
            reading: Arc::default(),
            told: RefCell::new(None),
            duration: Cell::new(None),
            state: tokio::sync::watch::Sender::new(BackendState::Stopped),
            loading: Cell::new(false),
            readied: Arc::new(tokio::sync::watch::Sender::new(0)),
            dismantled: Cell::new(false),
            gate: Cell::new(Gate::Retired),
            seekable: Cell::new(false),
            lists: [
                player.video_streams(),
                player.audio_streams(),
                player.subtitle_streams(),
            ]
            .map(|list| list.expect("Clapper has its stream lists from the start")),
            after_playsink: RefCell::new(VecDeque::new()),
        });
        let (playsink, done) = Playsink::start(&playbin);
        let backend = Self {
            player: Some(player),
            playbin,
            playsink,
            video,
            shared,
            handlers: RefCell::new(Vec::new()),
            list_handlers: RefCell::new(Vec::new()),
            item: RefCell::new(None),
            subtitle: RefCell::new(None),
            analyzer,
            overlay,
        };
        backend.connect();
        backend.follow_bus();
        backend.follow_frames();
        backend.follow_playsink(done);
        Ok(backend)
    }

    /// What waits on [`Playsink`]'s work, run as it is done.
    fn follow_playsink(&self, mut done: tokio::sync::mpsc::UnboundedReceiver<()>) {
        let weak = Rc::downgrade(&self.shared);
        glib::spawn_future_local(async move {
            while done.recv().await.is_some() {
                let Some(shared) = weak.upgrade() else { break };
                let next = shared.after_playsink.borrow_mut().pop_front();
                if let Some(next) = next {
                    next();
                }
            }
        });
    }

    /// `then`, on the main thread, once playbin3 has what was sent to
    /// [`Playsink`] before.
    fn after_playsink(&self, then: impl FnOnce() + 'static) {
        self.shared
            .after_playsink
            .borrow_mut()
            .push_back(Box::new(then));
        self.playsink.send(Work::Done);
    }

    /// The external subtitle's buffers let through once playbin3 shows
    /// it, then `then`, told whether it came back after they were
    /// dropped.
    fn once_shown(&self, shown: Shown, then: impl FnOnce(bool) + 'static) {
        self.after_playsink(move || then(shown.done()));
    }

    fn player(&self) -> &clapper::Player {
        self.player
            .as_ref()
            .expect("Clapper is held until the backend drops")
    }

    /// Clapper's properties and signals, told as [`BackendEvent`]s.
    fn connect(&self) {
        let player = self.player();
        let mut handlers = self.handlers.borrow_mut();
        let weak = Rc::downgrade(&self.shared);
        let external = self.shared.external.clone();
        handlers.push(player.connect_state_notify(move |player| {
            let Some(shared) = weak.upgrade() else { return };
            if shared.dismantled.get() {
                return;
            }
            let state = state_of(player.state());
            // Kept with no one subscribed: stop_and_wait subscribes later.
            shared.state.send_replace(state);
            let gate = shared.gate.get();
            let opened = shared.reading.lock().unwrap().open == Some(shared.load.get());
            let next = gate.heard(state, opened);
            // Clapper started the load, or carried out the stop after it:
            // nothing is loading.
            if (next == Gate::Open && gate != Gate::Open)
                || (gate == Gate::Retired && state == BackendState::Stopped)
            {
                shared.loading.set(false);
            }
            shared.gate.set(next);
            if !gate.tells_state(state, opened) {
                return;
            }
            // A subtitle shown mid-play is read again from where playback
            // is (see ExternalSubtitle::take_reread).
            if state == BackendState::Playing && external.take_reread() {
                player.seek(player.position());
            }
            shared.tell(&BackendEvent::State(shared.load.get(), state));
        }));
        let weak = Rc::downgrade(&self.shared);
        handlers.push(player.connect_position_notify(move |player| {
            if let Some(shared) = weak.upgrade()
                && shared.gate.get() == Gate::Open
            {
                let at = shared.film_time(seconds(player.position()));
                shared.tell(&BackendEvent::Position(shared.load.get(), at));
            }
        }));
        let weak = Rc::downgrade(&self.shared);
        let playbin = self.playbin.clone();
        handlers.push(player.connect_seek_done(move |player| {
            if let Some(shared) = weak.upgrade()
                && shared.gate.get() == Gate::Open
            {
                // Where it landed, from playbin3 itself: Clapper's position
                // is refreshed on its own tick.
                let at = playbin
                    .query_position::<gst::ClockTime>()
                    .map(|t| Duration::from_nanos(t.nseconds()))
                    .unwrap_or_else(|| seconds(player.position()));
                shared.tell(&BackendEvent::SeekDone(
                    shared.load.get(),
                    shared.film_time(at),
                ));
            }
        }));
        let weak = Rc::downgrade(&self.shared);
        handlers.push(player.connect_volume_notify(move |player| {
            if let Some(shared) = weak.upgrade() {
                shared.tell(&BackendEvent::Volume(linear(player.volume())));
            }
        }));
        let weak = Rc::downgrade(&self.shared);
        handlers.push(player.connect_mute_notify(move |player| {
            if let Some(shared) = weak.upgrade() {
                shared.tell(&BackendEvent::Muted(player.is_muted()));
            }
        }));
        let mut listed = self.list_handlers.borrow_mut();
        for list in &self.shared.lists {
            let weak = Rc::downgrade(&self.shared);
            // Told once Clapper has refreshed its lists, not from inside:
            // a pick made in there (the external subtitle's, as the
            // controller hears of it) is put back to Clapper's own first
            // choice, and never sent to playbin3 ("Trying to select stream
            // before initial selection").
            let handler = list.connect_n_streams_notify(move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(shared) = weak.upgrade() {
                        tell_media_info(&shared, shared.duration.get());
                    }
                });
            });
            listed.push(handler);
        }
    }

    /// playbin3's bus, beside Clapper's watch: see the module docs. The
    /// URI playbin3 reads is followed as Clapper sets it.
    fn follow_bus(&self) {
        let reading = self.shared.reading.clone();
        self.playbin.connect_notify(Some("uri"), move |playbin, _| {
            let uri = playbin.property::<Option<String>>("uri");
            reading.lock().unwrap().handed(uri);
        });
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let bus = self.playbin.bus().expect("a pipeline has a bus");
        bus.enable_sync_message_emission();
        let reading = self.shared.reading.clone();
        let readied = self.shared.readied.clone();
        let pipeline = self.playbin.downgrade();
        bus.connect_sync_message(None, move |_, message| {
            let open = || reading.lock().unwrap().open;
            let pipelines = || {
                message.src().map(|s| s.as_ptr())
                    == pipeline
                        .upgrade()
                        .map(|p| p.upcast::<gst::Object>().as_ptr())
            };
            let told = match message.view() {
                gst::MessageView::StateChanged(change)
                    if change.old() == gst::State::Ready
                        && change.current() == gst::State::Paused
                        && pipelines() =>
                {
                    reading.lock().unwrap().erred = false;
                    return;
                }
                // Clapper's stop carried out: posted on every stop, READY
                // to READY too, as it happens, not read later as Clapper's
                // state is.
                gst::MessageView::StateChanged(change)
                    if change.current() <= gst::State::Ready
                        && change.pending() == gst::State::VoidPending
                        && pipelines() =>
                {
                    readied.send_modify(|n| *n += 1);
                    return;
                }
                gst::MessageView::Error(_)
                    if std::mem::replace(&mut reading.lock().unwrap().erred, true) =>
                {
                    return;
                }
                gst::MessageView::Error(error) => {
                    let path = message
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_default();
                    let text = match error.debug() {
                        Some(debug) => {
                            format!("Error from element {path}: {}\n{debug}", error.error())
                        }
                        None => format!("Error from element {path}: {}", error.error()),
                    };
                    let marked = error.details().map(|d| {
                        let at = d.get::<u64>(source::RESUMED_AT).ok();
                        (d.name().to_string(), at.map(Duration::from_millis))
                    });
                    Bus::Error {
                        open: open(),
                        source: source_uri(message.src()),
                        message: text,
                        marked,
                    }
                }
                gst::MessageView::Eos(_) => Bus::Ended(open()),
                gst::MessageView::Buffering(b) => Bus::Buffering(open(), b.percent()),
                gst::MessageView::StreamCollection(c) => {
                    let mut reading = reading.lock().unwrap();
                    reading.collection = Some(c.stream_collection());
                    Bus::Changed(reading.open)
                }
                gst::MessageView::AsyncDone(_) => Bus::Changed(open()),
                _ => return,
            };
            let _ = send.send(told);
        });
        let weak = Rc::downgrade(&self.shared);
        // Weak: the bus is playbin3's and its handler holds the sender
        // this waits on, so a strong one here kept both for good.
        let playbin = self.playbin.downgrade();
        glib::spawn_future_local(async move {
            while let Some(told) = receive.recv().await {
                let (Some(shared), Some(playbin)) = (weak.upgrade(), playbin.upgrade()) else {
                    break;
                };
                match told {
                    Bus::Error {
                        open,
                        source,
                        message,
                        marked,
                    } => shared.native_error(open, source.as_deref(), message, marked),
                    Bus::Ended(open) if shared.hears(open) => {
                        shared.tell(&BackendEvent::Ended(shared.load.get()))
                    }
                    Bus::Buffering(open, percent) if shared.hears(open) => {
                        shared.tell(&BackendEvent::Buffering(shared.load.get(), percent))
                    }
                    // Queries, not state changes: answered by the demuxer
                    // and the source without waiting on a streaming
                    // thread.
                    Bus::Changed(open) if shared.hears(open) => {
                        let mut seeking = gst::query::Seeking::new(gst::Format::Time);
                        if playbin.query(&mut seeking) {
                            shared.seekable.set(seeking.result().0);
                        }
                        // Clapper's item learns its length on its own
                        // thread and tells it a little later.
                        if let Some(d) = playbin.query_duration::<gst::ClockTime>() {
                            shared
                                .duration
                                .set(Some(Duration::from_nanos(d.nseconds())));
                        }
                        tell_media_info(&shared, shared.duration.get());
                    }
                    _ => {}
                }
            }
        });
    }

    /// The load's first picture, told once a load, as SpoolframeGst's: the
    /// first time GTK is told the paintable changed once a frame of the
    /// load's URI has reached the sink ([`follow_sink`]). The paintable
    /// alone changes for other reasons too: over an item still playing,
    /// its frames until Clapper stops it, and the sink clearing itself.
    fn follow_frames(&self) {
        follow_sink(&self.video.outer, &self.shared.reading);
        let weak = Rc::downgrade(&self.shared);
        gtk::prelude::PaintableExt::connect_invalidate_contents(&self.video.paintable, move |_| {
            let Some(shared) = weak.upgrade() else { return };
            let framed = shared.reading.lock().unwrap().framed;
            if shared.hears(framed) && !shared.pictured.replace(true) {
                shared.tell(&BackendEvent::FirstFrame(shared.load.get()));
            }
        });
    }

    fn quiesce(&self) {
        if let Some(published) = self.shared.published.borrow().as_ref() {
            published.retire();
        }
        self.shared.file.replace(None);
        self.shared.gate.set(Gate::Retired);
        self.player().stop();
    }

    /// Clapper opens `uri`, with `subtitle` beside it, as the only item of
    /// its queue.
    fn open(&self, uri: &str, subtitle: Option<&Path>) {
        let player = self.player();
        let subtitle_uri = subtitle.map(gst_common::file_uri);
        self.shared.external.attach(subtitle_uri.clone(), false);
        self.overlay.send_replace(SubtitleReadiness::None);
        self.subtitle.replace(subtitle.map(Path::to_path_buf));
        self.shared.told.replace(None);
        self.shared.duration.set(None);
        self.shared.seekable.set(false);
        let item = clapper::MediaItem::new(uri);
        if let Some(subtitle) = &subtitle_uri {
            item.set_suburi(subtitle);
        }
        let weak = Rc::downgrade(&self.shared);
        // This item's, whenever Clapper learns it: the load it opened for.
        let load = self.shared.load.get();
        let duration = item.connect_duration_notify(move |item| {
            if let Some(shared) = weak.upgrade()
                && shared.load.get() == load
                && shared.gate.get() != Gate::Retired
            {
                let duration = Some(seconds(item.duration())).filter(|d| !d.is_zero());
                shared.duration.set(duration);
                shared.tell(&BackendEvent::Duration(load, duration));
                tell_media_info(&shared, duration);
            }
        });
        if let Some((old, handler)) = self.item.replace(Some((item.clone(), duration))) {
            old.disconnect(handler);
        }
        if let Some(queue) = player.queue() {
            queue.clear();
            queue.add_item(&item);
            queue.select_item(Some(&item));
        }
    }

    /// The item's length as Clapper knows it, else as playbin3 said.
    fn duration_now(&self) -> Option<Duration> {
        self.item
            .borrow()
            .as_ref()
            .map(|(item, _)| seconds(item.duration()))
            .filter(|d| !d.is_zero())
            .or(self.shared.duration.get())
    }

    /// The `position`th of `kind` in Clapper's list, picked by the place
    /// of the same track in the collection it lists.
    fn select(
        &self,
        list: &clapper::StreamList,
        picked_from: &[TrackId],
        now: &[TrackId],
        position: usize,
    ) -> Result<(), BackendError> {
        let index = super::resolve_track(picked_from, now, position)
            .ok_or_else(|| BackendError::media(format!("no stream {position}")))?;
        self.select_index(list, now, index)
    }

    /// The `index`th of `list` picked, once Clapper lists as many streams
    /// as `now` holds.
    fn select_index(
        &self,
        list: &clapper::StreamList,
        now: &[TrackId],
        index: usize,
    ) -> Result<(), BackendError> {
        listed(list, now)?;
        match self.pick(list, index) {
            true => Ok(()),
            false => Err(BackendError::media(format!(
                "Clapper refused stream {index}"
            ))),
        }
    }

    /// Picks the `index`th of `list`, unless it is picked, and sends the
    /// pick to playbin3 now ([`Self::select_now`]); false if Clapper
    /// refused it.
    fn pick(&self, list: &clapper::StreamList, index: usize) -> bool {
        if list.current_index() as usize == index {
            return true;
        }
        if !list.select_index(index as u32) {
            return false;
        }
        self.select_now();
        true
    }

    /// Subtitles on or off, on playbin3 as GstPlay sets them (through
    /// [`Playsink`], before anything waiting on it), and in Clapper, which
    /// sets playbin3's flags from its own thread later. Off there,
    /// playbin3 leaves the subtitle's output unlinked: the external
    /// subtitle let through before Clapper turned them on met not-linked,
    /// and failed.
    fn show_subtitles(&self, on: bool) {
        self.player().set_subtitles_enabled(on);
        self.playsink.send(Work::Text(on));
    }

    /// What Clapper's lists pick, sent to playbin3 as GstPlay sends a pick
    /// (through [`Playsink`], before anything waiting on it). Clapper
    /// sends it too, from its own thread, later: the external subtitle's
    /// buffers let through meanwhile met decodebin3 with the stream not
    /// yet selected, and its not-linked failed the subtitle. Clapper's
    /// own, after this, picks the same streams: it reads its lists as it
    /// sends.
    fn select_now(&self) {
        let ids = self.shared.stream_ids();
        let streams: Vec<String> = (self.shared.lists.iter().zip(&ids))
            .filter_map(|(list, ids)| current(list, ids))
            .map(|t| t.0)
            .collect();
        if !streams.is_empty() {
            self.playsink.send(Work::Select(streams));
        }
    }
}

#[cfg(test)]
impl crate::playback_backend::EngineProbes for Clapper {
    fn playback_uri(&self) -> Option<String> {
        self.shared.published.borrow().as_ref().map(Published::uri)
    }
    /// As playbin3 would post it now, from inside a source of `uri`.
    fn native_error(&self, uri: &str, error: &str, marked: Option<(&str, Option<Duration>)>) {
        self.shared.native_error(
            Some(self.shared.load.get()),
            Some(uri),
            error.to_owned(),
            marked.map(|(name, at)| (name.to_owned(), at)),
        );
    }
    fn accepts_error(&self, uri: &str) -> bool {
        self.shared.accepts(Some(uri))
    }
    /// Never: Clapper shows no effects.
    fn visualization_active(&self) -> bool {
        false
    }
    fn has_subtitle(&self) -> bool {
        self.subtitle.borrow().is_some()
    }
    fn paused(&self) -> bool {
        use gst::prelude::*;
        self.playbin.current_state() == gst::State::Paused
    }
    fn native_state(&self) -> String {
        use gst::prelude::*;
        format!("{:?}", self.playbin.current_state())
    }
    fn on_seek(&self, seen: Box<dyn Fn() + Send + Sync>) {
        crate::playback_backend::on_seek_upstream_of(&self.video.gtk, seen);
    }
    fn playbin3(&self) -> Option<gst::Element> {
        Some(self.playbin.clone())
    }
}

/// Tells the media info for `duration`, if it changed, and not before
/// Clapper lists as many streams: every track told can be picked then.
fn tell_media_info(shared: &Shared, duration: Option<Duration>) {
    if shared.gate.get() == Gate::Retired {
        return;
    }
    let info = shared.media_info(duration);
    let listed = shared.lists.each_ref().map(|l| l.n_streams() as usize);
    if listed != [info.video.len(), info.audio.len(), info.subtitles.len()]
        || shared.told.borrow().as_ref() == Some(&info)
    {
        return;
    }
    shared.told.replace(Some(info.clone()));
    shared.tell(&BackendEvent::MediaInfo(info));
}

/// Marks the open playbin3 reads for as a frame reaches the video sink,
/// before the sink hands it to GTK: Clapper gives playbin3 a new URI only
/// once the pipeline before it is at READY, so a frame is the open's then.
fn follow_sink(sink: &gst::Element, reading: &Arc<Mutex<Reading>>) {
    let pad = sink.static_pad("sink").expect("a sink has a sink pad");
    let reading = Arc::downgrade(reading);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let Some(reading) = reading.upgrade() else {
            return gst::PadProbeReturn::Remove;
        };
        let mut reading = reading.lock().unwrap();
        if reading.framed != reading.open {
            tracing::debug!(open = ?reading.open, "the open's first frame reached the sink");
            reading.framed = reading.open;
        }
        gst::PadProbeReturn::Ok
    });
}

/// The URI of the source `element` is in, if any: an error from inside a
/// source is its URI's, whichever load is current.
fn source_uri(element: Option<&gst::Object>) -> Option<String> {
    let mut at = element.cloned();
    while let Some(object) = at {
        if let Some(handler) = object.dynamic_cast_ref::<gst::URIHandler>()
            && handler.uri_type() == gst::URIType::Src
        {
            return handler.uri().map(|u| u.to_string());
        }
        at = object.parent();
    }
    None
}

/// A new `ClapperPlayer`, and the playbin3 it made. Clapper makes playbin3
/// on its thread while `clapper_player_new` waits for it, and adds its
/// playsink to it there: a GstBin "element-added" hook for that call alone
/// finds the one playbin3 with no parent. Backends are made one at a time,
/// on the main thread, so no other playbin3 is made meanwhile. Clapper told
/// to use playbin (USE_PLAYBIN3=0) makes none, and the backend fails:
/// its tracks and errors are read as playbin3 tells them.
fn player_and_playbin() -> anyhow::Result<(clapper::Player, gst::Element)> {
    use glib::gobject_ffi;
    use glib::translate::*;

    type Found = Mutex<Option<gst::Element>>;

    unsafe extern "C" fn hook(
        _hint: *mut gobject_ffi::GSignalInvocationHint,
        n_values: u32,
        values: *const gobject_ffi::GValue,
        data: glib::ffi::gpointer,
    ) -> glib::ffi::gboolean {
        // SAFETY: GLib passes the emission's values, the instance first,
        // and `data` is a reference to the Found, released only once no
        // emission runs the hook any more (`release`).
        let (values, found) = unsafe {
            (
                std::slice::from_raw_parts(values as *const glib::Value, n_values as usize),
                &*(data as *const Found),
            )
        };
        let bin = values.first().and_then(|v| v.get::<gst::Element>().ok());
        if let Some(bin) = bin
            && bin.parent().is_none()
            && bin.factory().is_some_and(|f| f.name() == "playbin3")
        {
            found.lock().unwrap().get_or_insert(bin);
        }
        glib::ffi::GTRUE
    }

    /// The hook's reference to its Found, let go by GLib once the hook is
    /// removed and no emission on another thread runs it any more: an
    /// element added to any bin of the process runs it, on that thread,
    /// and removing the hook does not wait for one in progress.
    unsafe extern "C" fn release(data: glib::ffi::gpointer) {
        // SAFETY: `data` is the Arc::into_raw given with the hook, released
        // once.
        drop(unsafe { Arc::from_raw(data as *const Found) });
    }

    let found: Arc<Found> = Arc::default();
    // SAFETY: the signal is looked up by name on GstBin's type; the hook
    // holds a reference of its own to `found`, released by `release`.
    let player = unsafe {
        let signal = gobject_ffi::g_signal_lookup(
            c"element-added".as_ptr(),
            gst::Bin::static_type().into_glib(),
        );
        anyhow::ensure!(signal != 0, "GstBin has no element-added signal");
        let id = gobject_ffi::g_signal_add_emission_hook(
            signal,
            0,
            Some(hook),
            Arc::into_raw(found.clone()) as glib::ffi::gpointer,
            Some(release),
        );
        let player = clapper::Player::new();
        gobject_ffi::g_signal_remove_emission_hook(signal, id);
        player
    };
    let playbin = found
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| anyhow::anyhow!("Clapper made no playbin3 that could be found"))?;
    Ok((player, playbin))
}

impl PlaybackBackend for Clapper {
    fn paintable(&self) -> gtk::gdk::Paintable {
        self.video.paintable.clone()
    }

    /// The canvas's measurements, as SpoolframeGst has them (the same
    /// audio filter in the same playbin3). No effects: Clapper has no
    /// visualization of its own, and playbin3's is not set behind it.
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            visualization: VisualizationCapabilities {
                measurements: self.analyzer.is_some(),
                effects: Vec::new(),
            },
            // playsink's subtitleoverlay takes a subtitle only as video
            // reaches it (see `follow_overlay`).
            subtitle_needs_flow: true,
        }
    }

    fn subscribe(&self, listener: BackendListener) {
        self.shared.listeners.subscribe(listener);
    }

    /// Every load starts with subtitles on, and the controller turns them
    /// off as it applies the selection. A pipeline that starts with them
    /// off has playsink build without a text chain, though playbin3 picks
    /// a text stream of its own; turned on later, they stalled it:
    ///
    /// - before the preroll, playsink added a text chain for a text
    ///   stream whose start had already gone past it, and the stream
    ///   synchronizer held the video for it (a converted restart whose
    ///   output carries the subtitle just picked);
    /// - after it, playsink put a subtitleoverlay into the video's path,
    ///   which waited for video already past it, and the pipeline lost its
    ///   state for good (an external subtitle shown once listed);
    /// - and a reload after subtitles were turned off sometimes did not
    ///   preroll at all: its video met not-linked in the stream
    ///   synchronizer as playsink took its text away.
    ///
    /// Turned on before the stop, so Clapper has them on before it
    /// starts the next item. Until the controller's pick, the file's own
    /// subtitle may show; an external one's cues stay held
    /// (ExternalSubtitle).
    fn load(&self, request: LoadRequest) -> LoadId {
        if !self.player().property::<bool>("subtitles-enabled") {
            self.show_subtitles(true);
        }
        self.quiesce();
        self.shared.loading.set(true);
        let load = self.shared.load.get().next();
        self.shared.load.set(load);
        self.shared.gate.set(Gate::AwaitOpen);
        self.shared.pictured.set(false);
        // The offset is the video sink's, and stands until the next video
        // segment: music has none, and kept a converted film's.
        if request.kind == MediaKind::Music {
            self.shared.offset.set(Duration::ZERO);
        }
        // Opened at its start: a resume is sought when the controller
        // says, after the subtitle overlay draws (`subtitle_needs_flow`).
        tracing::debug!(?load, resume = ?request.start, "load");
        let uri = match request.source {
            MediaSource::Reader(reader) => {
                let published = Published::boxed(reader);
                let uri = published.uri();
                self.shared.published.replace(Some(published));
                uri
            }
            MediaSource::File(uri) => {
                self.shared.published.replace(None);
                self.shared.file.replace(Some(uri.clone()));
                uri
            }
        };
        // Before Clapper is told: it may hand the URI over at once. A few:
        // one never handed over is let go of as later ones come.
        {
            let opens = &mut self.shared.reading.lock().unwrap().opens;
            opens.push_back((uri.clone(), load));
            while opens.len() > 8 {
                opens.pop_front();
            }
        }
        self.open(&uri, request.external_subtitle.as_deref());
        load
    }

    fn current_load(&self) -> LoadId {
        self.shared.load.get()
    }

    fn play(&self) {
        self.player().play();
    }

    fn pause(&self) {
        self.player().pause();
    }

    fn seek(&self, to: Duration) {
        self.player().seek(to.as_secs_f64());
    }

    fn stop(&self) {
        self.quiesce();
    }

    /// Done at once when Clapper says Stopped and no load is waiting to
    /// start. Otherwise done once playbin3 settles at READY after the
    /// call ([`Shared::readied`]): Clapper's own Stopped is no fence, as
    /// the one held then may be from before a load Clapper has yet to
    /// start (it tells nothing of an item it drops unstarted), and a load
    /// sent on that raced the stop: Clapper left the next item at READY,
    /// never started.
    ///
    /// The wait is bounded by [`STOP_WAIT`], and fails when it runs out:
    /// the controller says so and goes on, as waiting on for good would
    /// stall the server's step, and Clapper's thread carries the stop out
    /// before any load sent after it all the same.
    fn stop_and_wait(&self) -> Waiting {
        let stopped = *self.shared.state.borrow() == BackendState::Stopped;
        let settled = stopped && !self.shared.loading.get();
        let mut readied = self.shared.readied.subscribe();
        let before = *readied.borrow_and_update();
        self.quiesce();
        if settled {
            return Box::pin(std::future::ready(Ok(())));
        }
        // Timed on the main loop, where Clapper is: the wait may be polled
        // elsewhere.
        let (gave_up, mut given_up) = tokio::sync::oneshot::channel();
        let (weak, load) = (Rc::downgrade(&self.shared), self.shared.load.get());
        glib::timeout_add_local_once(STOP_WAIT, move || {
            let Some(shared) = weak.upgrade() else { return };
            if shared.load.get() == load {
                shared.loading.set(false);
            }
            if *shared.readied.borrow() == before {
                let _ = gave_up.send(());
            }
        });
        Box::pin(async move {
            tokio::select! {
                answered = readied.wait_for(|n| *n > before) => answered
                    .map(|_| ())
                    .map_err(|_| BackendError::media("Clapper went before it stopped")),
                _ = &mut given_up => Err(BackendError::media(format!(
                    "playbin3 did not settle at READY within {STOP_WAIT:?}"
                ))),
            }
        })
    }

    /// playbin3 to NULL behind Clapper, whose thread then never hears it
    /// stop: NULL flushes the bus its state changes come on. So the backend
    /// says it stopped itself, and tells nothing of Clapper's state after.
    /// Only the first call does anything.
    fn dismantle(&self) -> Option<tokio::task::JoinHandle<()>> {
        if self.shared.dismantled.replace(true) {
            return None;
        }
        // As a stop retires it: a read waiting on the server ends, and the
        // reader's errors as playbin3 goes are none of the load's.
        self.quiesce();
        self.shared.state.send_replace(BackendState::Stopped);
        self.shared.tell(&BackendEvent::State(
            self.shared.load.get(),
            BackendState::Stopped,
        ));
        let (playbin, sink) = (self.playbin.clone(), self.video.gtk.clone());
        Some(relm4::spawn_blocking(move || {
            for element in [playbin, sink] {
                if let Err(error) = element.set_state(gst::State::Null) {
                    tracing::warn!(%error, element = %element.name(), "did not go to NULL");
                }
            }
        }))
    }

    fn position(&self) -> Option<Duration> {
        Some(self.shared.film_time(seconds(self.player().position())))
    }

    fn duration(&self) -> Option<Duration> {
        self.duration_now()
    }

    fn volume(&self) -> f64 {
        linear(self.player().volume())
    }

    fn set_volume(&self, volume: f64) {
        self.player().set_volume(cubic(volume));
    }

    fn is_muted(&self) -> bool {
        self.player().is_muted()
    }

    fn set_muted(&self, muted: bool) {
        self.player().set_mute(muted);
    }

    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError> {
        let picked_from: Vec<TrackId> = from.audio.iter().map(|t| t.id.clone()).collect();
        let now = self.shared.stream_ids_of(AUDIO);
        self.select(&self.shared.lists[AUDIO], &picked_from, &now, position)
    }

    /// As SpoolframeGst picks: the external subtitle is told first, turned
    /// off it is hidden rather than deselected, and coming back after its
    /// buffers were dropped it is read again from where playback is.
    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError> {
        let player = self.player();
        let Some(position) = position else {
            if !self.shared.external.picking(None) {
                self.show_subtitles(false);
            }
            return Ok(());
        };
        let picked_from: Vec<TrackId> = from.subtitles.iter().map(|t| t.id.clone()).collect();
        let now = self.shared.stream_ids_of(SUBTITLES);
        let index = super::resolve_track(&picked_from, &now, position)
            .ok_or_else(|| BackendError::media(format!("no subtitle stream {position}")))?;
        // Checked before anything changes: a pick refused leaves the
        // external subtitle and the text flag as they were.
        let list = &self.shared.lists[SUBTITLES];
        listed(list, &now)?;
        let pick = self.shared.external.begin_pick(Some(&now[index].0));
        self.show_subtitles(true);
        if let Err(error) = self.select_index(list, &now, index) {
            self.shared.external.undo(pick);
            return Err(error);
        }
        if let Some(shown) = self.shared.external.picked_later(Some(&now[index].0)) {
            let (player, seekable) = (player.downgrade(), self.shared.seekable.get());
            self.once_shown(shown, move |dropped| {
                if let Some(player) = player.upgrade()
                    && dropped
                    && seekable
                {
                    player.seek(player.position());
                }
            });
        }
        Ok(())
    }

    fn current_audio(&self) -> Option<TrackId> {
        let ids = self.shared.stream_ids_of(AUDIO);
        current(&self.shared.lists[AUDIO], &ids)
    }

    fn current_subtitle(&self) -> Option<TrackId> {
        let ids = self.shared.stream_ids_of(SUBTITLES);
        current(&self.shared.lists[SUBTITLES], &ids)
    }

    /// Hands the item an external subtitle mid-play, or takes it away.
    /// Clapper restarts the item for it from its start, so it is sought
    /// back to where it was (a seek Clapper keeps until the restart's
    /// preroll). Only for a stream that can seek.
    fn set_external_subtitle(&self, path: Option<&Path>) {
        if self.subtitle.borrow().as_deref() == path {
            return;
        }
        let uri = path.map(gst_common::file_uri);
        self.shared.external.attach(uri.clone(), true);
        let player = self.player();
        self.show_subtitles(false);
        let at = player.position();
        if let Some((item, _)) = self.item.borrow().as_ref() {
            item.set_property("suburi", uri.as_deref());
        }
        player.seek(at);
        self.subtitle.replace(path.map(Path::to_path_buf));
    }

    /// Picked in Clapper's list now; true then. Its buffers are let
    /// through once playbin3 has the pick and subtitles on ([`Playsink`]).
    fn show_external_subtitle(&self, info: &MediaInfo) -> bool {
        if self.subtitle.borrow().is_none() {
            return false;
        }
        let ids = self.shared.stream_ids_of(SUBTITLES);
        let list = &self.shared.lists[SUBTITLES];
        let shown = self.shared.external.show_later(info, |id| {
            let Some(index) = ids.iter().position(|t| t.0 == id) else {
                return false;
            };
            if list.n_streams() as usize != ids.len() {
                return false;
            }
            self.show_subtitles(true);
            self.pick(list, index);
            list.current_index() as usize == index
        });
        let Some(shown) = shown else { return false };
        self.once_shown(shown, |_| {});
        true
    }

    fn external_subtitle_track(&self) -> Option<TrackId> {
        self.shared.external.stream().map(TrackId)
    }

    fn subtitle_readiness(&self) -> tokio::sync::watch::Receiver<SubtitleReadiness> {
        self.overlay.subscribe()
    }

    fn reader_status(&self) -> Option<reader::Status> {
        self.shared
            .published
            .borrow()
            .as_ref()
            .map(|p| p.reader().status())
    }

    /// The decoders Clapper says it runs now, video first.
    fn decoders(&self) -> Vec<Decoder> {
        let player = self.player();
        let video = player
            .current_video_decoder()
            .and_then(|e| e.factory())
            .map(|f| gst_common::diagnostics::video_decoder(&f));
        let audio = player
            .current_audio_decoder()
            .and_then(|e| e.factory())
            .map(|f| Decoder {
                name: f.name().to_string(),
                kind: DecoderKind::Audio,
                hardware: None,
            });
        video.into_iter().chain(audio).collect()
    }

    fn diagnostics(&self) -> PlaybackDiagnostics {
        PlaybackDiagnostics {
            engine: Some(super::Engine::Clapper.label()),
            ..gst_common::diagnostics::video_diagnostics(&self.video)
        }
    }

    fn set_visualization(&self, id: Option<&str>) -> Result<(), BackendError> {
        match id {
            None => Ok(()),
            Some(id) => Err(BackendError::no_visualization("Clapper", id)),
        }
    }

    fn set_visualization_trails(&self, _enabled: bool) {}

    fn set_analysis(&self, enabled: bool) {
        if let Some(analyzer) = &self.analyzer {
            analyzer.enable(enabled);
        }
    }

    fn measurements(&self) -> Option<Measurements> {
        self.analyzer
            .as_ref()
            .map(|analyzer| analyzer.levels.clone())
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for Clapper {
    fn drop(&mut self) {
        let Some(player) = self.player.take() else {
            return;
        };
        for handler in self.handlers.take() {
            player.disconnect(handler);
        }
        for (list, handler) in self.shared.lists.iter().zip(self.list_handlers.take()) {
            list.disconnect(handler);
        }
        if let Some((item, handler)) = self.item.take() {
            item.disconnect(handler);
        }
        let player = Disposal(player);
        let playbin = self.playbin.clone();
        relm4::spawn_blocking(move || {
            let _ = playbin.set_state(gst::State::Null);
            player.dispose();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared conformance cases ([`crate::playback_backend::conformance`])
    /// on a Clapper backend of their own, each on the clip SpoolframeGst's
    /// track tests write.
    macro_rules! conformance {
        ($($case:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for gtk4paintablesink"]
            fn $case() {
                gtk::init().unwrap();
                init().unwrap();
                let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
                    concat!("spoolframe-clapper-conformance-", stringify!($case)),
                );
                let clip = dir.join("clip.mkv");
                gst_common::tests::clip(&clip);
                let backend = Clapper::new().unwrap();
                crate::playback_backend::conformance::$case(&backend, &clip);
            }
        )*};
    }

    conformance!(
        a_file_opens_paused_with_its_streams,
        it_plays_seeks_and_pauses,
        it_tells_its_end,
        volume_and_mute_are_kept_and_told,
        tracks_are_picked_by_their_place,
        a_reload_is_a_new_load_and_it_tears_down,
        a_retired_load_tells_nothing_more,
        a_pgs_subtitle_is_drawn,
    );

    /// Clapper's own playbin3 is the one found: it holds the video sink
    /// Clapper was given, once Clapper has set it.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_playbin_found_is_clappers() {
        gtk::init().unwrap();
        init().unwrap();
        let backend = Clapper::new().unwrap();
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let sink = loop {
            context.iteration(false);
            let sink = backend
                .playbin
                .property::<Option<gst::Element>>("video-sink");
            if sink.is_some() || std::time::Instant::now() > deadline {
                break sink;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(sink.as_ref(), Some(&backend.video.outer));
    }

    /// Subtitles turned off and on again while playsink sets the video
    /// sink up: the main thread goes on, and so does the file. playsink
    /// sets gtk4paintablesink up holding its own lock, and the sink waits
    /// for the main thread (NULL to READY asks it for GDK's display);
    /// playbin3's flags set from the main thread waited for that lock, so
    /// neither went on (the Clapper tests of a pick from the menu hung).
    /// The video is held before playsink until the main thread has left
    /// its loop, so the two meet every time. Off then on: Clapper sets the
    /// flags from its thread too, and may change them first, which leaves
    /// one change nothing to do; the other then changes them.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn subtitles_turned_off_and_on_while_playsink_sets_the_video_up_leave_the_main_thread_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-flags-mid-setup",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let playsink = backend
            .playbin
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .iterate_elements()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == "playsink"))
            .unwrap();
        // Once armed, the video's next item waits at playsink's pad until
        // the main thread says it left its loop.
        let (armed, held) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (left, leaving) = std::sync::mpsc::channel::<()>();
        {
            let leaving = Arc::new(Mutex::new(leaving));
            let (armed, held) = (armed.clone(), held.clone());
            playsink.connect_pad_added(move |_, pad| {
                if pad.name() != "video_sink" {
                    return;
                }
                let (armed, held, leaving) = (armed.clone(), held.clone(), leaving.clone());
                pad.add_probe(
                    gst::PadProbeType::BLOCK | gst::PadProbeType::DATA_DOWNSTREAM,
                    move |_, info| {
                        let in_order = match &info.data {
                            Some(gst::PadProbeData::Event(event)) => event.is_serialized(),
                            _ => true,
                        };
                        if in_order && armed.swap(false, Ordering::SeqCst) {
                            held.store(true, Ordering::SeqCst);
                            let _ = leaving
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(10));
                        }
                        gst::PadProbeReturn::Pass
                    },
                );
            });
        }
        let context = glib::MainContext::default();
        let run_until = |limit: Duration, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + limit;
            while !done() && Instant::now() < deadline {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            done()
        };
        let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(&clip));
        let open = || {
            backend.load(LoadRequest {
                source: MediaSource::File(uri.to_string()),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            });
            backend.pause();
        };
        let paused = || *backend.shared.state.borrow() == BackendState::Paused;
        // The first open finds the sink ready, as VideoSink leaves it; the
        // next sets it up again from NULL.
        open();
        assert!(
            run_until(Duration::from_secs(20), &paused),
            "the first open never paused"
        );
        armed.store(true, Ordering::SeqCst);
        open();
        assert!(
            run_until(Duration::from_secs(10), &|| held.load(Ordering::SeqCst)),
            "no video reached playsink"
        );
        // Held from here on, as the app's main loop holds it while it
        // runs a handler, but not run: the sink, as playsink sets it up,
        // waits for it. (A context no thread holds is taken by the
        // thread that invokes on it.)
        let owned = context.acquire().unwrap();
        let _ = left.send(());
        let sink = backend.video.gtk.clone();
        let setting_up = || {
            sink.current_state() == gst::State::Null && sink.pending_state() == gst::State::Ready
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !setting_up() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            setting_up(),
            "playsink never set the video sink up again ({:?}, pending {:?})",
            sink.current_state(),
            sink.pending_state()
        );

        // A main thread stuck cannot fail the test itself: this does.
        let returned = Arc::new(AtomicBool::new(false));
        {
            let returned = returned.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(10));
                if !returned.load(Ordering::SeqCst) {
                    // Past the test's capture, which exit would lose.
                    use std::io::Write;
                    let _ = writeln!(
                        std::io::stderr(),
                        "turning subtitles off and on blocked the main thread for 10 s"
                    );
                    std::process::exit(1);
                }
            });
        }
        let info = backend.shared.media_info(backend.duration_now());
        assert_eq!(info.subtitles.len(), 1, "the clip's subtitle is not listed");
        backend.select_subtitle(&info, None).unwrap();
        // Clapper may not list the new load's streams yet, and say so:
        // what counts here is that it returns.
        let _ = backend.select_subtitle(&info, Some(0));
        returned.store(true, Ordering::SeqCst);

        let text_on = || {
            let flags = backend.playbin.property_value("flags");
            glib::FlagsClass::with_type(flags.type_())
                .is_some_and(|class| class.is_set_by_nick(&flags, "text"))
        };
        drop(owned);
        let settled = run_until(Duration::from_secs(20), &|| paused() && text_on());
        assert!(settled, "(paused {}, text shown {})", paused(), text_on());
    }

    /// A file opened with an external subtitle beside its own, its
    /// subtitle shown only once playbin3 has prerolled, plays on. It sat
    /// paused instead: subtitles turned on then made playsink put a
    /// subtitleoverlay into the video's path, which went async and waited
    /// for video that had already gone past it, and the pipeline, its
    /// state lost, never prerolled again. Through the controller it came
    /// one start in two, as Clapper's streams were heard before or after
    /// playbin3 played. Here the main loop is kept from running until
    /// playbin3 is there, so the pick always comes after.
    fn shown_once_prerolled_it_plays(playing: bool) {
        use std::time::Instant;

        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(&format!(
            "spoolframe-clapper-shown-once-prerolled-{playing}"
        ));
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let outside = dir.join("outside.srt");
        std::fs::write(&outside, "1\n00:00:00,000 --> 00:00:02,000\nOutside\n").unwrap();
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(&clip));
        backend.load(LoadRequest {
            source: MediaSource::File(uri.to_string()),
            kind: MediaKind::Video,
            external_subtitle: Some(outside),
            start: None,
        });
        let target = match playing {
            true => {
                backend.play();
                gst::State::Playing
            }
            false => {
                backend.pause();
                gst::State::Paused
            }
        };

        // Clapper takes playbin3 there on its own thread; the controller
        // hears of the streams only on the main loop.
        let there = || {
            backend.playbin.current_state() == target
                && backend.playbin.pending_state() == gst::State::VoidPending
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !there() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(there(), "playbin3 never got to {target:?}");

        // As the controller shows it: once the streams are listed.
        let shown = heard.wait(Duration::from_secs(10), |events| {
            let info = events.iter().rev().find_map(|e| match e {
                BackendEvent::MediaInfo(info) => Some(info.clone()),
                _ => None,
            })?;
            backend.show_external_subtitle(&info).then_some(())
        });
        assert!(shown.is_some(), "the external subtitle was never shown");
        if !playing {
            // Played once playsink has had the change, as a resume plays
            // once its subtitle is drawn.
            heard.wait(Duration::from_millis(500), |_| None::<()>);
            backend.play();
        }
        let moved = heard.wait(Duration::from_secs(10), |_| {
            backend.position().filter(|at| *at > Duration::from_secs(1))
        });
        assert!(
            moved.is_some(),
            "the file stopped at {:?} ({:?})",
            backend.position(),
            *backend.shared.state.borrow()
        );
    }

    /// See [`shown_once_prerolled_it_plays`]: opened paused, as a resume
    /// opens.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn an_external_subtitle_shown_while_paused_does_not_stop_the_file() {
        shown_once_prerolled_it_plays(false);
    }

    /// See [`shown_once_prerolled_it_plays`]: played at once, as a start
    /// plays.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn an_external_subtitle_shown_once_playing_does_not_stop_the_file() {
        shown_once_prerolled_it_plays(true);
    }

    /// A file played with subtitles off, loaded again and its subtitle
    /// turned on once that has prerolled, plays: a converted restart for
    /// a subtitle copied into the output, picked once listed. The reload
    /// did not even preroll most times: with subtitles off, playsink took
    /// its text away from a pipeline whose text stream playbin3 had picked
    /// anyway, and the video met not-linked.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_reload_after_subtitles_were_turned_off_plays_with_them_on() {
        use std::time::Instant;

        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-reload-subtitles-off",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(&clip));
        let open = || {
            backend.load(LoadRequest {
                source: MediaSource::File(uri.to_string()),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            })
        };
        let listed = |load| {
            heard.wait(Duration::from_secs(10), |events| {
                events.iter().rev().find_map(|e| match e {
                    BackendEvent::MediaInfo(info)
                        if info.load == load && info.subtitles.len() == 1 =>
                    {
                        Some(info.clone())
                    }
                    _ => None,
                })
            })
        };

        // Played with subtitles off, as the first encode had none.
        let first = open();
        backend.play();
        let info = listed(first).expect("the first load's streams");
        backend.select_subtitle(&info, None).unwrap();
        heard.wait(Duration::from_millis(500), |_| None::<()>);

        let second = open();
        backend.play();
        let prerolled = || {
            backend.playbin.current_state() >= gst::State::Paused
                && backend.playbin.pending_state() == gst::State::VoidPending
        };
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !prerolled() && Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(prerolled(), "the reload never prerolled");
        // As the controller picks the output's subtitle.
        backend.select_subtitle(&info, Some(0)).unwrap();

        assert!(
            listed(second).is_some(),
            "the reload's streams were never told"
        );
        let moved = heard.wait(Duration::from_secs(10), |_| {
            backend.position().filter(|at| *at > Duration::from_secs(1))
        });
        assert!(
            moved.is_some(),
            "the reload stopped at {:?} ({:?})",
            backend.position(),
            *backend.shared.state.borrow()
        );
    }

    /// A load over an item still playing tells no first picture until a
    /// frame of its own reaches the sink: the old item's frames, drawn
    /// until Clapper stopped it, and the sink clearing itself were told
    /// as the new load's, which hid the player's holdup over a stale or
    /// black picture. The new load here never has a frame: it opens no
    /// file.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_load_over_a_playing_item_tells_no_first_picture_of_the_old_ones() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-first-picture-over-playing",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let open = |path: &Path| {
            let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(path));
            backend.load(LoadRequest {
                source: MediaSource::File(uri.to_string()),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            })
        };
        let pictured = |load| {
            move |events: &[BackendEvent]| {
                events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::FirstFrame(l) if *l == load))
                    .then_some(())
            }
        };
        let first = open(&clip);
        backend.play();
        assert!(
            heard
                .wait(Duration::from_secs(20), pictured(first))
                .is_some(),
            "the clip never showed its first picture"
        );
        let playing = heard.wait(Duration::from_secs(10), |_| {
            backend
                .position()
                .filter(|at| *at > Duration::from_millis(500))
        });
        assert!(playing.is_some(), "the clip never played on");
        let second = open(&dir.join("missing.mkv"));
        backend.play();
        let told = heard.wait(Duration::from_secs(2), pictured(second));
        assert!(
            told.is_none(),
            "a picture told for a load that opened nothing"
        );
    }

    /// A server's file, read from memory: each load of one is a reader
    /// of its own, under a URI of its own.
    struct Bytes(Arc<[u8]>);

    impl reader::ByteSource for Bytes {
        fn read_reporting(
            &self,
            offset: u64,
            length: u64,
            _: &mut dyn FnMut(u8),
        ) -> Result<Vec<u8>, reader::ReadError> {
            let start = (offset as usize).min(self.0.len());
            let end = (start + length as usize).min(self.0.len());
            Ok(self.0[start..end].to_vec())
        }
        fn set_flushing(&self, _: bool) {}
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn status(&self) -> reader::Status {
            reader::Status {
                ready_bytes: 0,
                ready: None,
                target: None,
                in_flight: 0,
                throughput: None,
            }
        }
    }

    /// A stop waited on right after a load (a converted playback's second
    /// seek before the first restart has started) waits for that load's
    /// stop, not the Stopped heard before the load: the load after it
    /// hears nothing of the one stopped.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_stop_waited_on_right_after_a_load_is_that_loads() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-stop-after-load",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let bytes: Arc<[u8]> = std::fs::read(&clip).unwrap().into();
        let open = || {
            let load = backend.load(LoadRequest {
                source: MediaSource::Reader(Box::new(Bytes(bytes.clone()))),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            });
            backend.play();
            load
        };
        let stopped = || {
            let waited = backend.stop_and_wait();
            glib::MainContext::default()
                .block_on(glib::future_with_timeout(Duration::from_secs(10), waited))
                .expect("the stop was never carried out")
                .expect("Clapper went");
        };
        let first = open();
        assert!(
            heard
                .wait(Duration::from_secs(20), |events| events
                    .iter()
                    .any(|e| matches!(e, BackendEvent::FirstFrame(l) if *l == first))
                    .then_some(()))
                .is_some(),
            "the clip never showed its first picture"
        );
        stopped();
        open();
        let asked = std::time::Instant::now();
        stopped();
        let waited = asked.elapsed();
        let third = open();
        let played = heard.wait(Duration::from_secs(10), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::State(l, BackendState::Playing) if *l == third))
                .then_some(())
        });
        let told: Vec<_> = heard
            .events()
            .into_iter()
            .filter_map(|e| match e {
                BackendEvent::State(load, state) if load == third => Some(state),
                _ => None,
            })
            .collect();
        assert!(
            waited < STOP_WAIT && played.is_some() && !told.contains(&BackendState::Stopped),
            "stopped in {waited:?}; the load after it: {told:?}, Clapper {:?}, playbin3 {:?}",
            backend.player().state(),
            backend.playbin.current_state(),
        );
    }

    /// Only the first dismantle has anything to do, as the seam says:
    /// each spawned another NULL beside Clapper's own dispose.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn only_the_first_dismantle_has_anything_to_do() {
        gtk::init().unwrap();
        init().unwrap();
        let backend = Clapper::new().unwrap();
        let first = backend.dismantle();
        let second = backend.dismantle();
        assert_eq!((first.is_some(), second.is_some()), (true, false));
    }

    /// A dismantle retires the load's reader, as a stop does: an error
    /// its source posts as playbin3 goes to NULL is no failure to tell,
    /// and a read waiting on the server is let go of.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_dismantle_retires_the_loads_reader() {
        use crate::playback_backend::EngineProbes;
        gtk::init().unwrap();
        init().unwrap();
        let backend = Clapper::new().unwrap();
        backend.load(LoadRequest {
            source: MediaSource::Reader(Box::new(Bytes(Arc::from(&b"not media"[..])))),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        let uri = backend.playback_uri().unwrap();
        let _ = backend.dismantle();
        assert!(
            !backend.accepts_error(&uri),
            "the reader is still the load's"
        );
    }

    /// A backend dropped lets go of its playbin3 once Clapper's dispose
    /// is done: nothing of the backend's own keeps it.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_dropped_backend_lets_go_of_its_pipeline() {
        gtk::init().unwrap();
        init().unwrap();
        let backend = Clapper::new().unwrap();
        let playbin = backend.playbin.downgrade();
        drop(backend);
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while playbin.upgrade().is_some() && std::time::Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(playbin.upgrade().is_none(), "playbin3 is still held");
    }

    /// A music file played after a converted film, whose segments put
    /// its stream time behind the film's, reads its own clock: no video
    /// segment of its own comes to set the offset back.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn music_after_a_converted_film_reads_its_own_clock() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-music-after-converted",
        );
        let tone = dir.join("tone.mka");
        let writer = gst::parse::launch(&format!(
            "audiotestsrc num-buffers=200 ! audioconvert ! opusenc ! matroskamux ! filesink location={}",
            tone.display()
        ))
        .unwrap();
        writer.set_state(gst::State::Playing).unwrap();
        gst_common::tests::wait_for_eos(&writer);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        // As the converted film left it.
        backend.shared.offset.set(Duration::from_secs(600));
        let load = open_file(&backend, &tone, MediaKind::Music);
        backend.play();
        let at = heard.wait(Duration::from_secs(10), |events| {
            events.iter().rev().find_map(|e| match e {
                BackendEvent::Position(l, at) if *l == load && !at.is_zero() => Some(*at),
                _ => None,
            })
        });
        assert!(
            at.is_some_and(|at| at < Duration::from_secs(60)),
            "the music is at {at:?}"
        );
    }

    /// What Clapper says after a load (each state with whether playbin3
    /// had the load's URI as it was heard) and after a stop: which states
    /// are told, and where the gate ends. The second is a load whose stop
    /// and start were both heard as its Paused: told all the same.
    #[test]
    fn the_gate_tells_a_load_once_playbin3_has_its_uri() {
        use BackendState::{Buffering, Paused, Playing, Stopped};
        let heard = |mut gate: Gate, states: &[(BackendState, bool)]| {
            let told: Vec<bool> = states
                .iter()
                .map(|&(state, opened)| {
                    let told = gate.tells_state(state, opened);
                    gate = gate.heard(state, opened);
                    told
                })
                .collect();
            (told, gate)
        };
        assert_eq!(
            [
                heard(
                    Gate::AwaitOpen,
                    &[
                        (Playing, false),
                        (Stopped, false),
                        (Buffering, true),
                        (Playing, true)
                    ]
                ),
                heard(Gate::AwaitOpen, &[(Paused, true), (Paused, true)]),
                heard(Gate::Retired, &[(Playing, true), (Stopped, true)]),
            ],
            [
                (vec![false, true, true, true], Gate::Open),
                (vec![true, true], Gate::Open),
                (vec![false, true], Gate::Retired),
            ]
        );
    }

    /// Clapper's thread is held as playbin3 next settles at READY once
    /// armed (Clapper leaving the item before for a load), until released
    /// or five seconds pass: what the main loop hears meanwhile is heard
    /// before playbin3 has the load's URI.
    struct HeldAtReady {
        armed: Arc<std::sync::atomic::AtomicBool>,
        held: Arc<std::sync::atomic::AtomicBool>,
        release: std::sync::mpsc::Sender<()>,
    }

    impl HeldAtReady {
        fn on(playbin: &gst::Element) -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            let (armed, held) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = Mutex::new(released);
            let pipeline = playbin.downgrade();
            let (a, h) = (armed.clone(), held.clone());
            playbin
                .bus()
                .unwrap()
                .connect_sync_message(None, move |_, message| {
                    let ours = message.src().map(|s| s.as_ptr())
                        == pipeline
                            .upgrade()
                            .map(|p| p.upcast::<gst::Object>().as_ptr());
                    if let gst::MessageView::StateChanged(change) = message.view()
                        && ours
                        && change.current() <= gst::State::Ready
                        && change.pending() == gst::State::VoidPending
                        && a.swap(false, Ordering::SeqCst)
                    {
                        h.store(true, Ordering::SeqCst);
                        let _ = released
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5));
                        h.store(false, Ordering::SeqCst);
                    }
                });
            Self {
                armed,
                held,
                release,
            }
        }

        fn arm(&self) {
            self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        /// Waits (without the main loop) until Clapper's thread is held.
        fn wait_held(&self) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !self.held.load(std::sync::atomic::Ordering::SeqCst) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "Clapper never left the item before"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn release(&self) {
            let _ = self.release.send(());
        }
    }

    fn file_uri(path: &Path) -> String {
        gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(path)).to_string()
    }

    fn open_file(backend: &Clapper, path: &Path, kind: MediaKind) -> LoadId {
        backend.load(LoadRequest {
            source: MediaSource::File(file_uri(path)),
            kind,
            external_subtitle: None,
            start: None,
        })
    }

    fn first_frame(heard: &crate::playback_backend::conformance::Heard, load: LoadId) {
        let pictured = heard.wait(Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::FirstFrame(l) if *l == load))
                .then_some(())
        });
        assert!(
            pictured.is_some(),
            "the clip never showed its first picture"
        );
    }

    /// An end the bus says as Clapper leaves a file for the same file
    /// opened again is the first's: the reload, which has not played, is
    /// not ended. A URI alone cannot tell the two apart.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn an_end_heard_as_the_same_file_is_opened_again_is_not_the_reloads() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-end-before-reload",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let hold = HeldAtReady::on(&backend.playbin);
        let first = open_file(&backend, &clip, MediaKind::Video);
        backend.play();
        first_frame(&heard, first);
        hold.arm();
        let second = open_file(&backend, &clip, MediaKind::Video);
        hold.wait_held();
        let bus = backend.playbin.bus().unwrap();
        bus.post(gst::message::Eos::builder().src(&backend.playbin).build())
            .unwrap();
        heard.wait(Duration::from_millis(500), |_| None::<()>);
        hold.release();
        heard.wait(Duration::from_millis(500), |_| None::<()>);
        let ended: Vec<_> = heard
            .events()
            .into_iter()
            .filter(|e| matches!(e, BackendEvent::Ended(l) if *l == second))
            .collect();
        assert!(ended.is_empty(), "the reload was told {ended:?}");
    }

    /// A preroll the bus says as Clapper leaves one file for another
    /// lists the first file's streams: they are not told as the second
    /// load's, whose own come once playbin3 reads it.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn streams_heard_as_another_file_is_opened_are_not_its_own() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-streams-before-reload",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let other = dir.join("other.mkv");
        std::fs::copy(&clip, &other).unwrap();
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let hold = HeldAtReady::on(&backend.playbin);
        let infos = |load: LoadId| -> Vec<MediaInfo> {
            heard
                .events()
                .into_iter()
                .filter_map(|e| match e {
                    BackendEvent::MediaInfo(info) if info.load == load => Some(info),
                    _ => None,
                })
                .collect()
        };
        let first = open_file(&backend, &clip, MediaKind::Video);
        backend.play();
        first_frame(&heard, first);
        assert!(!infos(first).is_empty(), "the first file's streams");
        hold.arm();
        let second = open_file(&backend, &other, MediaKind::Video);
        backend.play();
        hold.wait_held();
        let bus = backend.playbin.bus().unwrap();
        bus.post(
            gst::message::AsyncDone::builder()
                .src(&backend.playbin)
                .build(),
        )
        .unwrap();
        heard.wait(Duration::from_millis(500), |_| None::<()>);
        hold.release();
        first_frame(&heard, second);
        heard.wait(Duration::from_millis(500), |_| None::<()>);
        let told = infos(second);
        let own = told.last().expect("the second file's streams").clone();
        let firsts = &infos(first)[0];
        assert!(
            told.iter().all(|info| info.audio == own.audio) && own.audio != firsts.audio,
            "told for the second file: {told:?}"
        );
    }

    /// A load over a playing item whose stop and start Clapper's
    /// notifications are both heard after the start, as its Paused (the
    /// main loop was busy meanwhile), is told: the old gate waited for a
    /// Stopped that was never heard, and told the load nothing more.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_load_whose_stop_was_not_heard_is_told_all_the_same() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-load-heard-late",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        // Music: no video sink to set up again (which waits for the main
        // thread), so Clapper gets to Paused while the main loop is busy.
        let other = dir.join("tone.mka");
        let tone = gst::parse::launch(&format!(
            "audiotestsrc num-buffers=200 ! audioconvert ! opusenc ! matroskamux ! filesink location={}",
            other.display()
        ))
        .unwrap();
        tone.set_state(gst::State::Playing).unwrap();
        gst_common::tests::wait_for_eos(&tone);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let first = open_file(&backend, &clip, MediaKind::Video);
        backend.play();
        first_frame(&heard, first);
        let second = open_file(&backend, &other, MediaKind::Music);
        backend.pause();
        // The main loop busy while Clapper stops the first and opens the
        // second.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let there = || {
            backend.playbin.property::<Option<String>>("uri") == Some(file_uri(&other))
                && backend.playbin.current_state() == gst::State::Paused
                && backend.playbin.pending_state() == gst::State::VoidPending
        };
        while !there() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(there(), "Clapper never opened the second file");
        std::thread::sleep(Duration::from_millis(200));
        let told = heard.wait(Duration::from_secs(5), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::State(l, BackendState::Paused) if *l == second))
                .then_some(())
        });
        assert!(told.is_some(), "the second load's pause was never told");
    }

    /// An external subtitle playbin3 cannot read fails as the subtitle's
    /// failure of the load: its source names the subtitle's URI, which
    /// was taken for a load before's and dropped, and Clapper, gone to
    /// READY, left the item stopped with nothing told.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_subtitle_that_cannot_be_read_is_told_as_the_subtitles_failure() {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
            "spoolframe-clapper-subtitle-unreadable",
        );
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        let backend = Clapper::new().unwrap();
        let heard = crate::playback_backend::conformance::Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: Some(dir.join("missing.srt")),
            start: None,
        });
        backend.play();
        let failed = heard.wait(Duration::from_secs(10), |events| {
            events.iter().find_map(|e| match e {
                BackendEvent::Error(l, error) if *l == load => Some(error.category),
                _ => None,
            })
        });
        assert_eq!(failed, Some(ErrorCategory::Subtitle));
    }

    #[test]
    fn the_volume_is_linear_on_the_seam_and_cubic_to_clapper() {
        let round = |v: f64| (v * 1e9).round() / 1e9;
        assert_eq!(
            (
                round(cubic(0.125)),
                round(linear(0.5)),
                round(linear(cubic(0.25)))
            ),
            (0.5, 0.125, 0.25)
        );
    }
}
