//! The mpv engine: libmpv plays, behind [`super::PlaybackBackend`]. mpv
//! decodes, times, seeks, picks its tracks, reads the external subtitle
//! and draws it; the app's views draw everything around the picture, as
//! for the GStreamer engines: mpv's OSC, OSD and input are all off.
//!
//! # One core per backend
//!
//! Each backend has its own mpv core ([`core::Core`]) with:
//!
//! - `spoolframe://` as a stream protocol ([`stream`]): mpv reads the
//!   controller's reader through it, published as for GStreamer;
//! - a render context ([`render`]) that draws each frame into the one
//!   paintable every view shows;
//! - its properties observed, never read synchronously: the main thread
//!   renders, and a render thread must not wait on the core (render.h).
//!
//! # Events
//!
//! mpv wakes the main loop from its own threads (the core's wakeup, the
//! render context's update, a reader's note) through one channel; the
//! main loop takes mpv's events, renders, and tells [`BackendEvent`]s.
//! Commands are asynchronous and never told back while the controller's
//! call is under way.
//!
//! # Loads
//!
//! Every load is a `loadfile … replace`, which mpv numbers as a playlist
//! entry: the backend counts them (mpv's ids are allocated in order, from
//! 1), and keeps the [`LoadId`] each entry was sent for. mpv's reply says
//! the entry it made, which the load is bound to where it differs (a
//! playlist file opens as entries of mpv's own). An event is the load of the entry mpv says it is
//! about: a file's start and end name theirs, a property is the open
//! file's, a reply carries the entry or the seek it answers. One about
//! another load than the current one (a replaced file's end, its error),
//! or about a stopped load but its stop, is dropped.

pub mod capabilities;
pub(crate) mod core;
pub(crate) mod ffi;
mod gl;
mod render;
mod stream;
mod tracks;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gdk, glib};
use spoolframe_linux_core::reader;

use self::core::{Core, Event, Events, Set, Value};
use self::gl::GlRenderer;
use self::render::{MpvPaintable, Renderer};
use self::stream::{ReaderNote, Wake, Woken};
use self::tracks::{Kind, Track};
use super::gst_common::source::Published;
use super::seconds;
use crate::playback_backend::{
    BackendCapabilities, BackendError, BackendEvent, BackendListener, BackendState, Decoder,
    DecoderKind, DynamicRange, ErrorCategory, FrameCounts, Listeners, LoadId, LoadRequest,
    Measurements, MediaInfo, MediaKind, MediaSource, PlaybackBackend, PlaybackDiagnostics, Refused,
    SubtitleReadiness, TrackId, Waiting,
};

/// Readies libmpv for the process: it is the client API these bindings
/// declare, and a core of it starts. A libmpv that does not fails the
/// app's start with its words; no other engine plays instead. What
/// libmpv says it is, as the core that started read it.
pub fn init() -> anyhow::Result<String> {
    // SAFETY: takes nothing, returns a number.
    let version = unsafe { ffi::mpv_client_api_version() };
    let (major, minor) = (version >> 16, version & 0xffff);
    anyhow::ensure!(
        major == 2 && minor >= 5,
        "libmpv speaks client API {major}.{minor}; the mpv engine needs 2.5 or newer"
    );
    let version = capabilities::version()?;
    tracing::info!(%version, api = %format!("{major}.{minor}"), "mpv");
    Ok(version)
}

/// For `--self-check`, confined: libmpv starts a core, whose threads run
/// under the same filter, and says what it is.
pub fn self_check() -> anyhow::Result<String> {
    init()
}

/// The options every core starts with: mpv plays and draws, and nothing
/// of its own is shown, read or bound.
const OPTIONS: &[(&str, &str)] = &[
    // The render API: frames go to the backend's paintable.
    ("vo", "libmpv"),
    // No mpv.conf, input.conf or scripts of the user's.
    ("config", "no"),
    ("terminal", "no"),
    ("input-default-bindings", "no"),
    ("input-vo-keyboard", "no"),
    ("osd-level", "0"),
    ("osd-bar", "no"),
    // Waits for the next load rather than quitting.
    ("idle", "yes"),
    // Paused on the last frame at the end, as GStreamer's sink stays: a
    // seek back plays on. The end is told from `eof-reached`.
    ("keep-open", "yes"),
    // The views draw a cover; mpv shows none, and finds no files beside
    // the media.
    ("audio-display", "no"),
    ("sub-auto", "no"),
    ("audio-file-auto", "no"),
    ("cover-art-auto", "no"),
    // The stream's name in the desktop's mixer.
    ("audio-client-name", "Spoolframe"),
    // 100 % is the most, as for GstPlay: the views' slider never
    // overdrives.
    ("volume-max", "100"),
    // mpv hands a frame over at its time, and the main thread draws it
    // then without waiting (MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME=0).
    ("video-timing-offset", "0"),
];

/// Options that only some builds of libmpv have (Lua's).
const OPTIONAL: &[(&str, &str)] = &[("osc", "no"), ("load-scripts", "no"), ("ytdl", "no")];

/// The properties observed, by the userdata each is observed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
enum Prop {
    Pause = 1,
    PausedForCache,
    EofReached,
    TimePos,
    Duration,
    Seekable,
    StartTime,
    Volume,
    Mute,
    TrackList,
    Width,
    Height,
    Hwdec,
    Gamma,
    FrameDrops,
    DecoderDrops,
}

const OBSERVED: &[(Prop, &str, ffi::mpv_format)] = &[
    (Prop::Pause, "pause", ffi::MPV_FORMAT_FLAG),
    (
        Prop::PausedForCache,
        "paused-for-cache",
        ffi::MPV_FORMAT_FLAG,
    ),
    (Prop::EofReached, "eof-reached", ffi::MPV_FORMAT_FLAG),
    (Prop::TimePos, "time-pos", ffi::MPV_FORMAT_DOUBLE),
    (Prop::Duration, "duration", ffi::MPV_FORMAT_DOUBLE),
    (Prop::Seekable, "seekable", ffi::MPV_FORMAT_FLAG),
    (
        Prop::StartTime,
        "demuxer-start-time",
        ffi::MPV_FORMAT_DOUBLE,
    ),
    (Prop::Volume, "volume", ffi::MPV_FORMAT_DOUBLE),
    (Prop::Mute, "mute", ffi::MPV_FORMAT_FLAG),
    (Prop::TrackList, "track-list", ffi::MPV_FORMAT_NODE),
    (Prop::Width, "dwidth", ffi::MPV_FORMAT_INT64),
    (Prop::Height, "dheight", ffi::MPV_FORMAT_INT64),
    (Prop::Hwdec, "hwdec-current", ffi::MPV_FORMAT_STRING),
    (Prop::Gamma, "video-params/gamma", ffi::MPV_FORMAT_STRING),
    (Prop::FrameDrops, "frame-drop-count", ffi::MPV_FORMAT_INT64),
    (
        Prop::DecoderDrops,
        "decoder-frame-drop-count",
        ffi::MPV_FORMAT_INT64,
    ),
];

impl Prop {
    fn of(userdata: u64) -> Option<Self> {
        OBSERVED
            .iter()
            .map(|(prop, _, _)| *prop)
            .find(|prop| *prop as u64 == userdata)
    }
}

/// What an asynchronous call's reply is about: the kind in the top byte,
/// a number of its own below.
const REPLY_KIND: u32 = 56;
const REPLY_LOAD: u64 = 1;
const REPLY_STOP: u64 = 2;
const REPLY_SEEK: u64 = 3;
const REPLY_LANDED: u64 = 4;
const REPLY_TRACKS: u64 = 5;
/// An audio track picked (aid), numbered by the load's entry, above the
/// pick's own number ([`PICK_BITS`]).
const REPLY_AUDIO: u64 = 6;
/// A subtitle picked (sid), numbered as an audio track is.
const REPLY_SUBTITLE: u64 = 7;
/// A subtitle file read mid-play (sub-add), numbered as a pick is.
const REPLY_SUB_ADD: u64 = 8;
/// mpv's playlist, read after its queue overflowed.
const REPLY_PLAYLIST: u64 = 9;

/// The bits of a reply's own number.
const REPLY_N: u64 = (1 << REPLY_KIND) - 1;

/// A pick's own number, below its load's entry.
const PICK_BITS: u32 = 24;
const PICK_N: u64 = (1 << PICK_BITS) - 1;

fn reply(kind: u64, n: u64) -> u64 {
    (kind << REPLY_KIND) | (n & REPLY_N)
}

fn reply_of(userdata: u64) -> (u64, u64) {
    (userdata >> REPLY_KIND, userdata & REPLY_N)
}

/// The hardware decoding mpv runs, by its name; `None` in software.
fn hwdec_of(props: &Props) -> Option<&str> {
    props
        .hwdec
        .as_deref()
        .filter(|h| !h.is_empty() && *h != "no")
}

/// How long a teardown waits for mpv's stop before it frees the renderer
/// all the same (see `Shared::teardown`).
const STOP_WAIT: Duration = Duration::from_secs(2);

/// How often a playing position is told: as GstPlay's.
const POSITION_EVERY: Duration = Duration::from_millis(250);

/// mpv's volume (0–100) is cubic, the seam's linear, as Clapper's.
fn mpv_volume(linear: f64) -> f64 {
    (linear.max(0.).cbrt() * 100.).min(100.)
}

fn linear_volume(mpv: f64) -> f64 {
    (mpv.max(0.) / 100.).powi(3)
}

/// The range of mpv's `video-params/gamma`: SDR only for a transfer
/// known to be one, so `auto` (not known) is none.
fn range_of(gamma: &str) -> Option<DynamicRange> {
    match gamma {
        "pq" => Some(DynamicRange::Pq),
        "hlg" => Some(DynamicRange::Hlg),
        "bt.1886" | "srgb" | "linear" | "prophoto" | "st428" => Some(DynamicRange::Sdr),
        gamma if gamma.starts_with("gamma") => Some(DynamicRange::Sdr),
        _ => None,
    }
}

/// mpv's own words for what it reads, for `loadfile`'s options: a
/// value in mpv's length-prefixed form, so no character in it is read
/// as the list's.
fn quoted(value: &str) -> String {
    format!("%{}%{value}", value.len())
}

/// An external subtitle mpv can be given, and one it cannot: the backend
/// hands mpv paths as UTF-8 strings, so one that is not is no subtitle at
/// all (not sid=no with nothing to show in its place), and said to fail.
fn usable_subtitle(path: Option<PathBuf>) -> (Option<PathBuf>, Option<PathBuf>) {
    match path {
        Some(path) if path.to_str().is_none() => (None, Some(path)),
        path => (path, None),
    }
}

/// `loadfile`'s options for a load, for its file only (mpv sets them back
/// after it): where it starts, whether it has a picture, its tracks as
/// mpv picks them, its external subtitle, and paused until the
/// controller says to play. In the load's own request, as mpv may run
/// separate requests in any order (client.h, "Asynchronous calls").
fn load_options(kind: MediaKind, start: Option<Duration>, subtitle: Option<&str>) -> String {
    let mut options = vec![
        format!(
            "vid={}",
            if kind == MediaKind::Music {
                "no"
            } else {
                "auto"
            }
        ),
        "aid=auto".to_owned(),
        // An external subtitle is shown once the controller says (as on
        // the GStreamer engines); a stream's, as mpv picks.
        format!("sid={}", if subtitle.is_some() { "no" } else { "auto" }),
        "pause=yes".to_owned(),
    ];
    if let Some(subtitle) = subtitle {
        options.push(format!("sub-files-append={}", quoted(subtitle)));
    }
    if let Some(start) = start {
        options.push(format!(
            "start={}",
            quoted(&format!("{:.3}", start.as_secs_f64()))
        ));
    }
    options.join(",")
}

/// mpv's properties as last observed.
#[derive(Default)]
struct Props {
    pause: bool,
    paused_for_cache: bool,
    eof: bool,
    time_pos: Option<f64>,
    duration: Option<f64>,
    seekable: bool,
    start_time: Option<f64>,
    tracks: Vec<Track>,
    size: (i32, i32),
    hwdec: Option<String>,
    gamma: Option<String>,
    drops: u64,
    decoder_drops: u64,
}

/// The state that is one load's: each load starts with it afresh
/// ([`Loading::reset`]), and nothing of it is the engine's.
#[derive(Default)]
struct Loading {
    /// The load's file is loaded, its tracks listed.
    loaded: Cell<bool>,
    /// mpv opened the load's file (its tracks may not be read).
    opened: Cell<bool>,
    /// mpv restarted playback in the file: its first picture queued.
    restarted: Cell<bool>,
    /// A frame of the file was drawn.
    rendered: Cell<bool>,
    /// A frame was drawn with the file's entry open, loaded or not.
    drawn_open: Cell<bool>,
    /// The load's first picture was told.
    pictured: Cell<bool>,
    /// Its reader failed or gave a notice, or mpv failed it: its end is
    /// not an end.
    failed: Cell<bool>,
    ended: Cell<bool>,
    seeking: Cell<bool>,
    told_info: RefCell<Option<MediaInfo>>,
    told_duration: Cell<Option<Option<Duration>>>,
    position_told: Cell<Option<Instant>>,
    /// The controller's track picks since the load, before mpv lists
    /// them as selected.
    audio_pick: RefCell<Option<TrackId>>,
    subtitle_pick: RefCell<Option<Option<TrackId>>>,
    /// The number of the last audio and subtitle pick sent to mpv: only
    /// its answer settles what is picked; an earlier pick's, whenever it
    /// comes, is not the controller's to hear.
    audio_sent: Cell<u64>,
    subtitle_sent: Cell<u64>,
    /// The number of the last subtitle file given mid-play (sub-add), and
    /// the file each one on its way is: only the last one's answer is
    /// heard, and an earlier one's track, read after it was replaced, is
    /// removed.
    sidecar_sent: Cell<u64>,
    sidecars: RefCell<Vec<(u64, PathBuf)>>,
    /// Files mpv read after they were replaced, whose tracks are removed
    /// as soon as mpv lists them.
    stale_sidecars: RefCell<Vec<PathBuf>>,
    /// mpv's last error message, for a failed file.
    last_error: RefCell<Option<String>>,
    /// Where the load opened, until the controller's seek there comes.
    start: Cell<Option<Duration>>,
}

impl Loading {
    /// Starts a load that opens at `start`.
    fn reset(&self, start: Option<Duration>) {
        // Named in full, so a field added and not reset here fails to
        // build rather than leaking one load's state into the next.
        let Self {
            loaded,
            opened,
            restarted,
            rendered,
            drawn_open,
            pictured,
            failed,
            ended,
            seeking,
            told_info,
            told_duration,
            position_told,
            audio_pick,
            subtitle_pick,
            audio_sent,
            subtitle_sent,
            sidecar_sent,
            sidecars,
            stale_sidecars,
            last_error,
            start: opened_at,
        } = self;
        for flag in [
            loaded, opened, restarted, rendered, drawn_open, pictured, failed, ended, seeking,
        ] {
            flag.set(false);
        }
        told_info.replace(None);
        told_duration.set(None);
        position_told.set(None);
        audio_pick.replace(None);
        subtitle_pick.replace(None);
        audio_sent.set(0);
        subtitle_sent.set(0);
        sidecar_sent.set(0);
        sidecars.replace(Vec::new());
        stale_sidecars.replace(Vec::new());
        last_error.replace(None);
        opened_at.set(start);
    }
}

impl Props {
    /// Forgets what was observed of the last file: the next one's comes.
    fn forget_file(&mut self) {
        self.tracks.clear();
        self.time_pos = None;
        self.duration = None;
        self.eof = false;
        self.start_time = None;
    }
}

/// The backend's state its main-loop task reaches, held weakly by it.
struct Shared {
    /// `None` once dismantled: every call is then a no-op.
    core: RefCell<Option<Arc<Core>>>,
    /// The core's one taker of events; out while the main loop takes
    /// them.
    events: RefCell<Option<Events>>,
    wake: RefCell<Option<Arc<Wake>>>,
    renderer: RefCell<Option<Renderer>>,
    paintable: MpvPaintable,
    listeners: Listeners,
    load: Cell<LoadId>,
    /// The last load's playlist entry id: counted as it is sent, and
    /// mpv's own once it answers.
    entries: Cell<i64>,
    /// The current load's entry; 0 before the first.
    load_entry: Cell<i64>,
    /// The load each of the last entries was sent for, oldest first.
    entry_loads: RefCell<VecDeque<(i64, LoadId)>>,
    /// The current load was stopped: it tells nothing more but its
    /// [`BackendState::Stopped`].
    retired: Cell<bool>,
    /// The entry mpv has open (between its start and its end).
    open_entry: Cell<Option<i64>>,
    /// A load sent whose file has not started.
    awaiting: Cell<Option<i64>>,
    /// `stop`s sent and not yet answered.
    stops: Cell<u32>,
    /// mpv answered the current load (or none was sent).
    answered: Cell<bool>,
    /// A play or pause waiting for that answer.
    held_pause: Cell<Option<bool>>,
    /// Stops mpv answered with an error: their waiters fail.
    stop_failures: tokio::sync::watch::Sender<u64>,
    /// What is the current load's alone, started afresh with each.
    loading: Loading,
    published: RefCell<Option<Published>>,
    /// The load the reader was published for.
    published_load: Cell<LoadId>,
    /// A converted encode: its stream time starts at 0 where it starts in
    /// the film.
    converted: Cell<bool>,
    props: RefCell<Props>,
    /// The state last told, and the load it was told for.
    told_state: Cell<Option<(LoadId, BackendState)>>,
    /// Whether mpv has nothing open, nothing coming and no stop under way.
    quiet: tokio::sync::watch::Sender<bool>,
    /// Seeks sent; the one a landing is told for.
    seeks: Cell<u64>,
    /// The last seek mpv took (its command run): a restart after it is
    /// that seek's or a later one's. 0, as `seeks`, before any.
    seek_taken: Cell<u64>,
    /// The load the last seek was sent for.
    seek_load: Cell<LoadId>,
    volume: Cell<f64>,
    muted: Cell<bool>,
    /// The external subtitle given last.
    subtitle: RefCell<Option<PathBuf>>,
    readiness: tokio::sync::watch::Sender<SubtitleReadiness>,
    /// A frame was due before the picture's size was known.
    missed: Cell<bool>,
    dismantled: Cell<bool>,
    /// A test's watch on the seeks the controller sends.
    #[cfg(test)]
    seek_hooks: RefCell<Vec<Box<dyn Fn() + Send + Sync>>>,
}

impl Shared {
    fn core(&self) -> Option<Arc<Core>> {
        self.core.borrow().clone()
    }

    fn tell(&self, event: &BackendEvent) {
        if let Some(load) = event.load()
            && !self.tells(load, event)
        {
            return tracing::debug!(?event, "a retired load's event");
        }
        self.listeners.tell(event);
    }

    /// Whether `event`, about `load`, is told: the current load's, and
    /// once that is stopped only its stop.
    fn tells(&self, load: LoadId, event: &BackendEvent) -> bool {
        load == self.load.get()
            && (!self.retired.get()
                || matches!(event, BackendEvent::State(_, BackendState::Stopped)))
    }

    /// The load playlist entry `entry` was sent for.
    fn load_of(&self, entry: i64) -> Option<LoadId> {
        self.entry_loads
            .borrow()
            .iter()
            .find(|(sent, _)| *sent == entry)
            .map(|(_, load)| *load)
    }

    /// The load of the file mpv has open, if it is the current one's.
    fn open_load(&self) -> Option<LoadId> {
        self.open_entry
            .get()
            .filter(|_| self.current())
            .and_then(|entry| self.load_of(entry))
    }

    /// [`Self::open_load`], once its file is loaded.
    fn loaded_load(&self) -> Option<LoadId> {
        self.open_load().filter(|_| self.loading.loaded.get())
    }

    /// Whether `n` numbers the last seek sent.
    fn is_last_seek(&self, n: u64) -> bool {
        n == self.seeks.get() & REPLY_N
    }

    /// The load sent as playlist entry `entry`, or an earlier one, is no
    /// longer awaited.
    fn awaited_up_to(&self, entry: i64) {
        if self.awaiting.get().is_some_and(|a| a <= entry) {
            self.awaiting.set(None);
        }
    }

    /// What a failure of `code` says: mpv's last error message, else the
    /// code's own.
    fn error_text(&self, code: i32) -> String {
        self.loading
            .last_error
            .take()
            .unwrap_or_else(|| self::core::error_string(code))
    }

    /// What mpv does for the load, in a line for the diagnostics panel.
    fn describe(&self) -> String {
        if self.load_entry.get() == 0 || self.retired.get() {
            return "stopped".to_owned();
        }
        let entry = self.load_entry.get();
        let file = match self.open_entry.get() {
            Some(open) if open == entry && self.loading.loaded.get() => "open",
            Some(open) if open == entry => "opening",
            Some(_) => "an older file still open",
            None if self.awaiting.get().is_some() => "asked for",
            None => "closed",
        };
        let told = self
            .told_state
            .get()
            .map_or("nothing yet".to_owned(), |(_, state)| {
                format!("{state:?}").to_lowercase()
            });
        let seeking = match self.loading.seeking.get() {
            true => format!(" · seek {} waiting", self.seeks.get()),
            false => String::new(),
        };
        format!(
            "load {:?}: entry {entry} {file}, {told} told{seeking}",
            self.load.get()
        )
    }

    /// Whether mpv's open file is the current load's.
    fn current(&self) -> bool {
        self.load_entry.get() != 0 && self.open_entry.get() == Some(self.load_entry.get())
    }

    /// Media time of mpv's `at` (see "Time" in the seam's docs): a
    /// converted encode's starts where it does in the film.
    fn media_time(&self, at: f64) -> Duration {
        let offset = match self.converted.get() {
            true => self.props.borrow().start_time.unwrap_or(0.),
            false => 0.,
        };
        seconds(at + offset)
    }

    fn duration_now(&self) -> Option<Duration> {
        self.props
            .borrow()
            .duration
            .map(seconds)
            .filter(|d| !d.is_zero())
    }

    fn state_now(&self) -> BackendState {
        if self.dismantled.get() {
            return BackendState::Stopped;
        }
        let props = self.props.borrow();
        match self.open_entry.get() {
            None if self.awaiting.get().is_some() => BackendState::Buffering,
            None => BackendState::Stopped,
            Some(_) if !self.current() || !self.loading.loaded.get() || props.paused_for_cache => {
                BackendState::Buffering
            }
            Some(_) if props.pause || props.eof => BackendState::Paused,
            Some(_) => BackendState::Playing,
        }
    }

    fn update_state(&self) {
        // Dismantled, mpv says nothing more: nothing is left to wait for.
        self.quiet.send_replace(
            self.dismantled.get()
                || (self.open_entry.get().is_none()
                    && self.awaiting.get().is_none()
                    && self.stops.get() == 0),
        );
        // What mpv does for the current load: a file of an older one still
        // open is the current one coming (buffering).
        let state = self.state_now();
        let load = self.load.get();
        if self.told_state.replace(Some((load, state))) != Some((load, state)) {
            self.tell(&BackendEvent::State(load, state));
        }
    }

    fn media_info(&self, load: LoadId) -> MediaInfo {
        let props = self.props.borrow();
        let (video, audio, subtitles) = tracks::lists(&props.tracks);
        MediaInfo {
            load,
            seekable: props.seekable,
            duration: self.duration_now(),
            video,
            audio,
            subtitles,
        }
    }

    /// Tells the media info, once the file is loaded, if it changed.
    fn tell_media_info(&self) {
        let Some(load) = self.loaded_load() else {
            return;
        };
        let info = self.media_info(load);
        if self.loading.told_info.borrow().as_ref() == Some(&info) {
            return;
        }
        self.loading.told_info.replace(Some(info.clone()));
        self.tell(&BackendEvent::MediaInfo(info));
    }

    fn tell_duration(&self) {
        let Some(load) = self.loaded_load() else {
            return;
        };
        let duration = self.duration_now();
        if self.loading.told_duration.replace(Some(duration)) != Some(duration) {
            self.tell(&BackendEvent::Duration(load, duration));
        }
    }

    /// The load's first picture, once mpv restarted with it and it was
    /// drawn, whichever comes last.
    fn maybe_first_frame(&self) {
        let Some(load) = self.loaded_load() else {
            return;
        };
        if self.loading.restarted.get()
            && self.loading.rendered.get()
            && !self.loading.pictured.replace(true)
        {
            self.tell(&BackendEvent::FirstFrame(load));
        }
    }

    fn failure(&self, load: LoadId, error: BackendError) {
        if self.loading.failed.replace(true) {
            return;
        }
        self.tell(&BackendEvent::Error(load, error));
    }

    /// Takes every queued event.
    fn take_events(&self) {
        let Some(wake) = self.wake.borrow().clone() else {
            return;
        };
        // Out while they are taken: a listener's own turn of the main loop
        // finds none, and leaves them to this one.
        let Some(mut events) = self.events.borrow_mut().take() else {
            return;
        };
        wake.taking_events();
        let core = events.core().clone();
        while let Some(event) = events.next() {
            self.on_event(&core, event);
            if self.core.borrow().is_none() {
                break;
            }
        }
        if self.core.borrow().is_none() {
            // Torn down by a listener meanwhile: these may be the last
            // holds, if the teardown's worker let go first. The core's end
            // waits for mpv's threads, and their callbacks reach `wake`
            // until then, so all go on a worker, the core first.
            relm4::spawn_blocking(move || {
                drop(core);
                drop(events);
                drop(wake);
            });
        } else {
            self.events.replace(Some(events));
            // A play or pause mpv had no room for, now it has.
            if self.answered.get()
                && let Some(paused) = self.held_pause.take()
            {
                self.set_pause(paused);
            }
        }
    }

    fn on_event(&self, core: &Core, event: Event) {
        match event {
            Event::Log {
                prefix,
                level,
                text,
            } => {
                let text = text.trim_end();
                match level.as_str() {
                    "fatal" | "error" => {
                        tracing::warn!(target: "mpv", module = %prefix, "{text}");
                        self.loading
                            .last_error
                            .replace(Some(format!("{prefix}: {text}")));
                    }
                    _ => tracing::debug!(target: "mpv", module = %prefix, %level, "{text}"),
                }
            }
            Event::CommandReply {
                userdata,
                error,
                result,
            } => self.command_done(userdata, error, &result),
            Event::PropertyReply {
                userdata,
                error,
                value,
            } => {
                let (kind, n) = reply_of(userdata);
                if kind == REPLY_PLAYLIST {
                    self.resync(if error < 0 { &Value::None } else { &value });
                } else if kind == REPLY_LANDED && self.is_last_seek(n) {
                    self.landed(if error < 0 { None } else { value.as_f64() });
                } else if kind == REPLY_TRACKS
                    && n as i64 == self.load_entry.get()
                    && self.current()
                {
                    if error >= 0 {
                        self.props.borrow_mut().tracks = tracks::parse(&value);
                    }
                    self.file_loaded();
                }
            }
            Event::SetReply { userdata, error } => self.set_done(userdata, error),
            Event::StartFile { entry } => {
                self.open_entry.set(Some(entry));
                self.awaited_up_to(entry);
                self.update_state();
            }
            Event::EndFile {
                entry,
                reason,
                error,
            } => {
                self.take_failed_reads();
                let ended = self
                    .load_of(entry)
                    .filter(|_| self.load_entry.get() == entry && self.current());
                if self.open_entry.get() == Some(entry) {
                    self.open_entry.set(None);
                }
                if let Some(load) = ended
                    && reason == ffi::MPV_END_FILE_REASON_ERROR
                {
                    self.failure(load, BackendError::media(self.error_text(error)));
                } else if let Some(load) = ended
                    && reason == ffi::MPV_END_FILE_REASON_EOF
                    && !self.loading.failed.get()
                    && !self.loading.ended.replace(true)
                {
                    self.tell(&BackendEvent::Ended(load));
                }
                self.update_state();
            }
            // mpv lists the file's tracks after it says it is loaded: the
            // load counts as loaded once the list is read.
            Event::FileLoaded => {
                self.loading.opened.set(self.current());
                if self.current()
                    && core
                        .get_async(
                            reply(REPLY_TRACKS, self.load_entry.get() as u64),
                            "track-list",
                        )
                        .is_err()
                {
                    self.file_loaded();
                }
            }
            Event::PlaybackRestart => {
                if self.current() {
                    self.loading.restarted.set(true);
                    self.maybe_first_frame();
                    // The last seek's restart once mpv took it: one before
                    // is an earlier seek's, and not where this one lands.
                    if self.loading.seeking.get() && self.is_last_seek(self.seek_taken.get()) {
                        let seek = self.seeks.get();
                        if core
                            .get_async(reply(REPLY_LANDED, seek), "time-pos")
                            .is_err()
                        {
                            self.landed(None);
                        }
                    }
                    self.update_state();
                }
            }
            Event::Property { userdata, value } => {
                if let Some(prop) = Prop::of(userdata) {
                    self.property(prop, value);
                }
            }
            Event::QueueOverflow => {
                tracing::warn!("mpv dropped events: its playlist is read again");
                if core
                    .get_async(reply(REPLY_PLAYLIST, 0), "playlist")
                    .is_err()
                {
                    self.resync(&Value::None);
                }
            }
            Event::Shutdown => self.quit(),
            Event::Other => {}
        }
    }

    /// What mpv has open, from its `playlist`, after it dropped events
    /// (a start, an end, a file's load or restart: never a reply or a
    /// property). The current load's file playing is taken as loaded and
    /// restarted (its picture is told as it is drawn); neither playing nor
    /// awaited any more, it ended unheard, and is told as failed.
    fn resync(&self, playlist: &Value) {
        let entries = playlist.as_array();
        let id = |e: &Value| e.get("id").and_then(Value::as_i64);
        let playing = entries
            .iter()
            .find(|e| e.get("playing").and_then(Value::as_bool) == Some(true))
            .and_then(id);
        self.open_entry.set(playing);
        match playing {
            Some(entry) => self.awaited_up_to(entry),
            None => {
                if let Some(awaited) = self.awaiting.get()
                    && !entries.iter().any(|e| id(e) == Some(awaited))
                {
                    self.awaiting.set(None);
                }
            }
        }
        let load = self.load_of(self.load_entry.get());
        if self.current() {
            self.loading.opened.set(true);
            self.loading.restarted.set(true);
            // A frame drawn since the file started, before its load was
            // heard, is taken as the file's: paused, no other may come.
            if self.loading.drawn_open.get() {
                self.loading.rendered.set(true);
            }
            if !self.loading.loaded.get()
                && self.core().is_none_or(|core| {
                    core.get_async(
                        reply(REPLY_TRACKS, self.load_entry.get() as u64),
                        "track-list",
                    )
                    .is_err()
                })
            {
                self.file_loaded();
            }
            self.landed(None);
        } else if let Some(load) = load
            && self.awaiting.get().is_none()
            && !self.retired.get()
            && !self.loading.ended.get()
        {
            self.failure(load, BackendError::media("mpv dropped the media's events"));
        }
        self.update_state();
    }

    /// mpv quit by itself: nothing it had open or on its way is answered
    /// any more, and what plays fails.
    fn quit(&self) {
        tracing::warn!("mpv quit");
        let live = self.load_of(self.load_entry.get()).filter(|_| {
            !self.retired.get()
                && (self.open_entry.get().is_some() || self.awaiting.get().is_some())
        });
        self.open_entry.set(None);
        self.awaiting.set(None);
        self.stops.set(0);
        self.loading.seeking.set(false);
        self.dismantled.set(true);
        if let Some(load) = live {
            self.failure(load, BackendError::media("mpv quit"));
        }
        self.update_state();
    }

    /// The current load's file is loaded, its tracks listed.
    fn file_loaded(&self) {
        if self.loading.loaded.replace(true) {
            return;
        }
        // The streams before the length and the pause: the controller
        // shows the external subtitle as it hears them, and seeks (a
        // resume) as it hears either of the others, so the seek finds the
        // subtitle selected.
        self.tell_media_info();
        self.tell_duration();
        self.update_state();
        self.follow_subtitle();
        self.maybe_first_frame();
    }

    fn command_done(&self, userdata: u64, error: i32, result: &Value) {
        let (kind, n) = reply_of(userdata);
        match kind {
            REPLY_LOAD => {
                let mut entry = n as i64;
                if let Some(id) = result.get("playlist_entry_id").and_then(Value::as_i64)
                    && id != entry
                {
                    self.renumber(entry, id);
                    entry = id;
                }
                if entry == self.load_entry.get() {
                    self.load_answered();
                }
                if error < 0
                    && entry == self.load_entry.get()
                    && let Some(load) = self.load_of(entry)
                {
                    self.take_failed_reads();
                    if self.awaiting.get() == Some(entry) {
                        self.awaiting.set(None);
                    }
                    self.failure(
                        load,
                        BackendError::media(format!(
                            "mpv could not open the media: {}",
                            self::core::error_string(error)
                        )),
                    );
                    self.update_state();
                }
            }
            REPLY_STOP => {
                if error < 0 {
                    tracing::warn!(error = %self::core::error_string(error), "mpv did not stop");
                    self.stop_failures.send_modify(|n| *n += 1);
                }
                self.stops.set(self.stops.get().saturating_sub(1));
                self.awaited_up_to(n as i64);
                self.update_state();
            }
            REPLY_SEEK if error >= 0 => self.seek_taken.set(self.seek_taken.get().max(n)),
            REPLY_SEEK if self.is_last_seek(n) => {
                tracing::debug!(error = %self::core::error_string(error), "mpv did not seek");
                let at = self.props.borrow().time_pos;
                self.landed(at);
            }
            REPLY_SUB_ADD => {
                let (entry, sent) = (n >> PICK_BITS, n & PICK_N);
                let Some(load) = self.load_of_now(entry) else {
                    return;
                };
                let path = {
                    let mut sidecars = self.loading.sidecars.borrow_mut();
                    let at = sidecars.iter().position(|(n, _)| *n == sent);
                    at.map(|at| sidecars.remove(at).1)
                };
                if sent != self.loading.sidecar_sent.get() {
                    // Replaced before mpv read it: its track goes too, but
                    // for a file given again since, whose track it is too.
                    let current = self.subtitle.borrow().clone();
                    if let Some(path) =
                        path.filter(|p| error >= 0 && current.as_deref() != Some(p.as_path()))
                    {
                        self.loading.stale_sidecars.borrow_mut().push(path);
                        self.sweep_sidecars();
                    }
                    return tracing::debug!(error, "the answer to a subtitle since replaced");
                }
                if error >= 0 {
                    return;
                }
                let message = self.error_text(error);
                self.tell(&BackendEvent::Error(
                    load,
                    BackendError {
                        category: ErrorCategory::Subtitle,
                        message: format!("mpv could not read the subtitle: {message}"),
                    },
                ));
            }
            _ => {}
        }
    }

    /// Pauses or plays: now, or once mpv answered the load (see `load`).
    fn set_pause(&self, paused: bool) {
        if !self.answered.get() {
            self.held_pause.set(Some(paused));
            return;
        }
        if let Some(core) = self.core()
            && let Err(error) = core.set_async(0, "pause", Set::Flag(paused))
        {
            // Its queue full, most likely: sent again once the main loop
            // took what is queued.
            tracing::warn!(%error, "mpv refused a pause");
            self.held_pause.set(Some(paused));
        }
    }

    /// mpv answered the current load: a play or pause held for it goes.
    fn load_answered(&self) {
        self.answered.set(true);
        if let Some(paused) = self.held_pause.take() {
            self.set_pause(paused);
        }
    }

    /// The load sent as entry `counted` is mpv's entry `id`: mpv numbered
    /// entries the backend did not count (a playlist file opens as entries
    /// of its own). Its reply comes before its file starts (mpv runs the
    /// `loadfile` and queues its answer before its play loop opens the
    /// file), so the start is heard by the entry mpv gave it.
    fn renumber(&self, counted: i64, id: i64) {
        tracing::debug!(counted, mpv = id, "mpv numbered a load otherwise");
        for (entry, _) in self.entry_loads.borrow_mut().iter_mut() {
            if *entry == counted {
                *entry = id;
            }
        }
        if self.load_entry.get() == counted {
            self.load_entry.set(id);
        }
        if self.awaiting.get() == Some(counted) {
            self.awaiting.set(Some(id));
        }
        self.entries.set(self.entries.get().max(id));
        self.update_state();
    }

    /// Removes the tracks of subtitle files mpv read after they were
    /// replaced, as far as mpv lists them yet.
    fn sweep_sidecars(&self) {
        let Some(core) = self.core() else {
            return;
        };
        let props = self.props.borrow();
        self.loading.stale_sidecars.borrow_mut().retain(|path| {
            let listed: Vec<i64> = (props.tracks.iter())
                .filter(|t| t.is_file(path))
                .map(|t| t.id)
                .collect();
            for id in &listed {
                let _ = core.command_async(0, &["sub-remove", &id.to_string()]);
            }
            listed.is_empty()
        });
    }

    /// The load whose entry is `n`, if it is still the current one: a
    /// reply about an older load is not told.
    fn load_of_now(&self, n: u64) -> Option<LoadId> {
        let entry = n as i64;
        (entry == self.load_entry.get())
            .then(|| self.load_of(entry))
            .flatten()
    }

    /// The number of `kind`'s last pick sent, if it is a pick.
    fn sent(&self, kind: u64) -> Option<&Cell<u64>> {
        match kind {
            REPLY_AUDIO => Some(&self.loading.audio_sent),
            REPLY_SUBTITLE => Some(&self.loading.subtitle_sent),
            _ => None,
        }
    }

    /// mpv's answer to a property set: the last pick of its kind, refused,
    /// is undone and told ([`BackendEvent::PickRefused`]); an earlier
    /// pick's answer, in whatever order it comes, settles nothing.
    fn set_done(&self, userdata: u64, error: i32) {
        let (kind, n) = reply_of(userdata);
        let (entry, pick) = (n >> PICK_BITS, n & PICK_N);
        let Some(load) = self.load_of_now(entry) else {
            return;
        };
        let Some(sent) = self.sent(kind) else {
            return;
        };
        if pick != sent.get() {
            tracing::debug!(kind, "the answer to a pick since superseded");
            return;
        }
        if error >= 0 {
            return;
        }
        let refused = match kind {
            REPLY_AUDIO => {
                self.loading.audio_pick.replace(None);
                Refused::Audio
            }
            REPLY_SUBTITLE => {
                self.loading.subtitle_pick.replace(None);
                self.follow_subtitle();
                Refused::Subtitle {
                    shown: self.selected(Kind::Sub).is_some(),
                }
            }
            _ => return,
        };
        tracing::warn!(error = %self::core::error_string(error), ?refused, "mpv refused the track picked");
        self.tell(&BackendEvent::PickRefused(load, refused));
    }

    /// The track mpv lists for the external subtitle given last: its id
    /// on the seam, mpv's id, and whether mpv lists it as selected.
    fn subtitle_file_track(&self) -> Option<(TrackId, i64, bool)> {
        let path = self.subtitle.borrow().clone()?;
        let props = self.props.borrow();
        let track = props.tracks.iter().find(|t| t.is_file(&path))?;
        Some((track.track_id(), track.id, track.selected))
    }

    /// The track of `kind` mpv lists as selected.
    fn selected(&self, kind: Kind) -> Option<TrackId> {
        self.props
            .borrow()
            .tracks
            .iter()
            .find(|t| t.kind == kind && t.selected)
            .map(Track::track_id)
    }

    /// The seek landed at mpv's `at`.
    fn landed(&self, at: Option<f64>) {
        if !self.loading.seeking.replace(false) {
            return;
        }
        let at = at.or(self.props.borrow().time_pos).unwrap_or(0.);
        let at = self.media_time(at);
        self.loading.position_told.set(Some(Instant::now()));
        self.tell(&BackendEvent::SeekDone(self.seek_load.get(), at));
    }

    fn property(&self, prop: Prop, value: Value) {
        {
            let mut props = self.props.borrow_mut();
            match prop {
                Prop::Pause => props.pause = value.as_bool().unwrap_or(false),
                Prop::PausedForCache => props.paused_for_cache = value.as_bool().unwrap_or(false),
                Prop::EofReached => props.eof = value.as_bool().unwrap_or(false),
                Prop::TimePos => props.time_pos = value.as_f64(),
                Prop::Duration => props.duration = value.as_f64(),
                Prop::Seekable => props.seekable = value.as_bool().unwrap_or(false),
                Prop::StartTime => props.start_time = value.as_f64(),
                Prop::TrackList => props.tracks = tracks::parse(&value),
                Prop::Width => props.size.0 = value.as_i64().unwrap_or(0) as i32,
                Prop::Height => props.size.1 = value.as_i64().unwrap_or(0) as i32,
                Prop::Hwdec => props.hwdec = value.as_str().map(str::to_owned),
                Prop::Gamma => props.gamma = value.as_str().map(str::to_owned),
                Prop::FrameDrops => props.drops = value.as_i64().unwrap_or(0) as u64,
                Prop::DecoderDrops => props.decoder_drops = value.as_i64().unwrap_or(0) as u64,
                Prop::Volume | Prop::Mute => {}
            }
        }
        match prop {
            Prop::Pause | Prop::PausedForCache => self.update_state(),
            Prop::EofReached => {
                self.take_failed_reads();
                let eof = self.props.borrow().eof;
                if !eof {
                    self.loading.ended.set(false);
                } else if let Some(load) = self.loaded_load()
                    && !self.loading.failed.get()
                    && !self.loading.ended.replace(true)
                {
                    self.tell(&BackendEvent::Ended(load));
                }
                self.update_state();
            }
            Prop::TimePos => {
                let at = self.props.borrow().time_pos;
                let due = self
                    .loading
                    .position_told
                    .get()
                    .is_none_or(|told| told.elapsed() >= POSITION_EVERY);
                if let Some(at) = at
                    && due
                    && let Some(load) = self.loaded_load()
                    && !self.loading.seeking.get()
                {
                    self.loading.position_told.set(Some(Instant::now()));
                    self.tell(&BackendEvent::Position(load, self.media_time(at)));
                }
            }
            Prop::Duration => {
                self.tell_duration();
                self.tell_media_info();
            }
            Prop::Seekable => self.tell_media_info(),
            Prop::TrackList => {
                // The audio picked is mpv's own from here on: what it
                // lists as selected says what plays.
                let audio = self.selected(Kind::Audio);
                if audio.is_some() && *self.loading.audio_pick.borrow() == audio {
                    self.loading.audio_pick.replace(None);
                }
                self.sweep_sidecars();
                self.tell_media_info();
                self.follow_subtitle();
            }
            Prop::Volume => {
                if let Some(volume) = value.as_f64().map(linear_volume) {
                    self.volume.set(volume);
                    self.tell(&BackendEvent::Volume(volume));
                }
            }
            Prop::Mute => {
                if let Some(muted) = value.as_bool() {
                    self.muted.set(muted);
                    self.tell(&BackendEvent::Muted(muted));
                }
            }
            Prop::Width | Prop::Height if self.missed.get() => self.draw(),
            _ => {}
        }
    }

    /// The external subtitle's readiness, from what mpv selects: drawn
    /// as soon as it is selected (mpv reads a text subtitle whole).
    fn follow_subtitle(&self) {
        if self.subtitle.borrow().is_none() {
            self.readiness.send_replace(SubtitleReadiness::None);
            return;
        }
        let picked = self.loading.subtitle_pick.borrow().clone();
        let readiness = match self.subtitle_file_track() {
            // Picked and not yet listed as selected is drawn all the
            // same: mpv takes the pick before what comes after it.
            Some((id, _, selected))
                if selected || picked.as_ref().and_then(Option::as_ref) == Some(&id) =>
            {
                SubtitleReadiness::Rendering
            }
            Some(_) => SubtitleReadiness::Pending,
            None => SubtitleReadiness::None,
        };
        self.readiness.send_if_modified(|now| {
            let changed = *now != readiness;
            *now = readiness;
            changed
        });
    }

    /// What failed reads said, before anything of the stream's end is
    /// told: mpv took the failed read as the end.
    fn take_failed_reads(&self) {
        let Some(wake) = self.wake.borrow().clone() else {
            return;
        };
        for (uri, note) in wake.take_failed_reads() {
            self.reader_note(&uri, note);
        }
    }

    fn reader_note(&self, uri: &str, note: ReaderNote) {
        let ours = self
            .published
            .borrow()
            .as_ref()
            .is_some_and(|p| p.reads(uri));
        if !ours {
            tracing::debug!(%uri, ?note, "a note of a retired reader");
            return;
        }
        let load = self.published_load.get();
        match note {
            ReaderNote::Buffering(percent) => {
                self.tell(&BackendEvent::Buffering(load, percent.into()))
            }
            ReaderNote::Notice(notice) => {
                if !self.loading.failed.replace(true) {
                    self.tell(&BackendEvent::Source(load, notice));
                }
            }
            ReaderNote::Failed(message) => self.failure(load, BackendError::media(message)),
        }
    }

    /// Draws the frame mpv says is due.
    fn render(&self) {
        if let Some(wake) = self.wake.borrow().as_ref() {
            wake.taking_render();
        }
        let due = self
            .renderer
            .borrow()
            .as_ref()
            .is_some_and(Renderer::frame_due);
        if due {
            self.draw();
        }
    }

    fn draw(&self) {
        let size = self.props.borrow().size;
        let texture = match self.renderer.borrow().as_ref() {
            Some(renderer) => renderer.draw(size),
            None => return,
        };
        let Some(texture) = texture else {
            self.missed.set(true);
            return;
        };
        self.missed.set(false);
        self.paintable.show(texture);
        if self.current() {
            self.loading.drawn_open.set(true);
        }
        // A frame after mpv opened the file is the file's.
        if self.current() && self.loading.opened.get() {
            self.loading.rendered.set(true);
            self.maybe_first_frame();
        }
    }

    /// Lets go of the reader, so a read waiting on the server ends.
    fn quiesce(&self) {
        if let Some(published) = self.published.borrow().as_ref() {
            published.retire();
        }
    }

    /// Stops mpv, then frees the renderer here (render.h: before the core,
    /// on the thread that renders) and the core on a worker, which waits
    /// for mpv's threads to end. Done when the core is.
    ///
    /// Freeing the renderer while mpv shows a picture waits for mpv to
    /// take its video down, which its core thread does only once free (a
    /// file it opens may wait on a read): so a worker waits for the stop
    /// first, and the main loop frees the renderer after it, at most
    /// [`STOP_WAIT`] later. The core goes after the renderer, whoever
    /// lets go of it last: this teardown holds it until then.
    ///
    /// That needs the main loop to run on, as quitting's wait for the
    /// handle does. A backend dropped undismantled may be the last thing
    /// before the process ends, with no loop run again: its teardown
    /// (`at_once`) frees the renderer now, waiting as it may, so its core
    /// ends rather than run on while the process exits under it.
    fn teardown(&self, at_once: bool) -> Option<tokio::task::JoinHandle<()>> {
        self.quiesce();
        let core = self.core.borrow_mut().take()?;
        let renderer = self.renderer.borrow_mut().take();
        let wake = self.wake.borrow_mut().take();
        // None while the main loop takes them: it ends them as it would
        // the core.
        let events = self.events.borrow_mut().take();
        if at_once {
            let _ = core.command_async(0, &["stop"]);
            drop(renderer);
            return Some(relm4::spawn_blocking(move || {
                drop(core);
                drop(events);
                drop(wake);
            }));
        }
        let (stopped, on_stop) = tokio::sync::oneshot::channel();
        let stopping = core.clone();
        relm4::spawn_blocking(move || {
            if let Err(error) = stopping.command(&["stop"]) {
                tracing::debug!(%error, "mpv did not stop before its end");
            }
            let _ = stopped.send(());
        });
        let (done, on_done) = tokio::sync::oneshot::channel();
        glib::spawn_future_local(async move {
            if glib::future_with_timeout(STOP_WAIT, on_stop).await.is_err() {
                tracing::warn!("mpv did not stop in time: its renderer is freed anyway");
            }
            drop(renderer);
            let _ = relm4::spawn_blocking(move || {
                drop(core);
                drop(events);
                // mpv's callbacks reach it until the core is gone.
                drop(wake);
            })
            .await;
            let _ = done.send(());
        });
        Some(relm4::spawn(async move {
            let _ = on_done.await;
        }))
    }
}

pub struct Mpv {
    shared: Rc<Shared>,
}

impl Mpv {
    pub fn new() -> anyhow::Result<Self> {
        // GL where the display has it, and the decoder in hardware where
        // it is safe, its frames handed to GL as they are; else mpv's
        // software renderer, with a hardware decoder's frames copied back.
        let gl = GlRenderer::context()
            .inspect_err(|error| tracing::info!(%error, "no GL for mpv: it draws in software"))
            .ok();
        gdk::GLContext::clear_current();
        let core = Core::create()?;
        core.set_option(
            "hwdec",
            if gl.is_some() {
                "auto-safe"
            } else {
                "auto-copy-safe"
            },
        )?;
        for (name, value) in OPTIONS {
            core.set_option(name, value)?;
        }
        for (name, value) in OPTIONAL {
            if let Err(error) = core.set_option(name, value) {
                tracing::debug!(%error, "an option this libmpv lacks");
            }
        }
        core.initialize()?;
        core.request_log_messages("warn")?;
        for (prop, name, format) in OBSERVED {
            core.observe(*prop as u64, name, *format)?;
        }
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let wake = Arc::new(Wake::new(send));
        let data = Arc::as_ptr(&wake).cast_mut().cast::<c_void>();
        // SAFETY: `wake` is kept until the core is destroyed (`teardown`,
        // or the failure below).
        let renderer = unsafe {
            core.set_wakeup(stream::wake_events, data);
            stream::register(core.raw(), data.cast_const().cast())
                .and_then(|()| Renderer::new(&core, gl, stream::wake_render, data))
        };
        let renderer = match renderer {
            Ok(renderer) => renderer,
            Err(error) => {
                // The core's end still calls its wakeup, so it goes before
                // `wake`: dropped as locals are, `wake` went first.
                drop(core);
                drop(wake);
                return Err(error);
            }
        };
        let (core, events) = core.share();
        let shared = Rc::new(Shared {
            core: RefCell::new(Some(core)),
            events: RefCell::new(Some(events)),
            wake: RefCell::new(Some(wake)),
            renderer: RefCell::new(Some(renderer)),
            paintable: MpvPaintable::default(),
            listeners: Listeners::default(),
            load: Cell::new(LoadId::default()),
            entries: Cell::new(0),
            load_entry: Cell::new(0),
            entry_loads: RefCell::new(VecDeque::new()),
            retired: Cell::new(false),
            open_entry: Cell::new(None),
            awaiting: Cell::new(None),
            stops: Cell::new(0),
            answered: Cell::new(true),
            held_pause: Cell::new(None),
            stop_failures: tokio::sync::watch::Sender::new(0),
            loading: Loading::default(),
            published: RefCell::new(None),
            published_load: Cell::new(LoadId::default()),
            converted: Cell::new(false),
            props: RefCell::new(Props::default()),
            told_state: Cell::new(None),
            quiet: tokio::sync::watch::Sender::new(true),
            seeks: Cell::new(0),
            seek_taken: Cell::new(0),
            seek_load: Cell::new(LoadId::default()),
            volume: Cell::new(1.),
            muted: Cell::new(false),
            subtitle: RefCell::new(None),
            readiness: tokio::sync::watch::Sender::new(SubtitleReadiness::None),
            missed: Cell::new(false),
            dismantled: Cell::new(false),
            #[cfg(test)]
            seek_hooks: RefCell::new(Vec::new()),
        });
        let weak = Rc::downgrade(&shared);
        glib::spawn_future_local(async move {
            while let Some(woken) = receive.recv().await {
                let Some(shared) = weak.upgrade() else { break };
                match woken {
                    Woken::Events => shared.take_events(),
                    Woken::Render => shared.render(),
                    Woken::Reader(uri, note @ ReaderNote::Buffering(_)) => {
                        shared.reader_note(&uri, note)
                    }
                    // Taken with every other one not yet taken: one may
                    // have been taken already, as mpv ended the stream.
                    Woken::Reader(..) => shared.take_failed_reads(),
                }
            }
        });
        Ok(Self { shared })
    }

    /// Sends `args`; an error where mpv never got them (the core is
    /// gone, its queue is full, or it refused the command's form): no
    /// reply comes, so what waits for one is the caller's to undo.
    fn command(&self, userdata: u64, args: &[&str]) -> anyhow::Result<()> {
        let core = self
            .shared
            .core()
            .ok_or_else(|| anyhow::anyhow!("mpv: the core is gone"))?;
        core.command_async(userdata, args)
            .inspect_err(|error| tracing::warn!(%error, "mpv refused a command"))
    }

    fn set(&self, name: &str, value: Set<'_>) {
        if let Some(core) = self.shared.core()
            && let Err(error) = core.set_async(0, name, value)
        {
            tracing::warn!(%error, "mpv refused a property");
        }
    }

    /// Picks `value` as the track of `kind` (`REPLY_AUDIO`'s aid, or
    /// `REPLY_SUBTITLE`'s sid), numbered as the load's next pick of it; an
    /// error where mpv never got it, which is then not the last pick.
    fn pick(&self, kind: u64, value: &str) -> Result<(), BackendError> {
        let sent = self.shared.sent(kind).expect("a pick's kind");
        let name = if kind == REPLY_AUDIO { "aid" } else { "sid" };
        let n = sent.get() + 1;
        let entry = self.shared.load_entry.get() as u64;
        let core = self
            .shared
            .core()
            .ok_or_else(|| BackendError::media("mpv: the core is gone"))?;
        core.set_async(
            reply(kind, (entry << PICK_BITS) | (n & PICK_N)),
            name,
            Set::Str(value),
        )
        .map_err(|error| {
            tracing::warn!(%error, "mpv refused a pick");
            BackendError::media(error.to_string())
        })?;
        sent.set(n & PICK_N);
        Ok(())
    }

    /// The external subtitle at `path`, which mpv cannot be given, is told
    /// as `load`'s subtitle failing: from the main loop, not inside the
    /// call that gave it.
    fn subtitle_unusable(&self, load: LoadId, path: &Path) {
        tracing::warn!(
            ?path,
            "a subtitle path that is not UTF-8; mpv is not given it"
        );
        let message = format!("the subtitle's path is not UTF-8: {}", path.display());
        self.subtitle_failed(load, message);
    }

    /// `load`'s subtitle failed, as `message` says: told from the main
    /// loop, not inside the call that gave it.
    fn subtitle_failed(&self, load: LoadId, message: String) {
        let weak = Rc::downgrade(&self.shared);
        glib::idle_add_local_once(move || {
            if let Some(shared) = weak.upgrade()
                && shared.load.get() == load
            {
                shared.tell(&BackendEvent::Error(
                    load,
                    BackendError {
                        category: ErrorCategory::Subtitle,
                        message,
                    },
                ));
            }
        });
    }

    /// [`PlaybackBackend::stop`]; an error where mpv never got the stop,
    /// with nothing left waiting for its answer.
    fn stop_sent(&self) -> anyhow::Result<()> {
        let shared = &self.shared;
        shared.quiesce();
        shared.retired.set(true);
        shared.loading.start.set(None);
        shared.stops.set(shared.stops.get() + 1);
        shared.quiet.send_replace(false);
        let sent = self.command(reply(REPLY_STOP, shared.entries.get() as u64), &["stop"]);
        if sent.is_err() {
            shared.stops.set(shared.stops.get() - 1);
            shared.update_state();
        }
        sent
    }

    /// A load mpv never got: its entry was never made, so the next load's
    /// takes its number; nothing of it is awaited, and it fails, told from
    /// the main loop.
    fn unsent_load(&self, load: LoadId, error: &anyhow::Error) {
        let shared = &self.shared;
        shared.entries.set(shared.entries.get() - 1);
        shared.entry_loads.borrow_mut().pop_back();
        shared.load_entry.set(0);
        shared.awaiting.set(None);
        shared.load_answered();
        shared.update_state();
        if shared.dismantled.get() {
            return;
        }
        let message = format!("mpv could not open the media: {error}");
        let weak = Rc::downgrade(shared);
        glib::idle_add_local_once(move || {
            if let Some(shared) = weak.upgrade() {
                shared.failure(load, BackendError::media(message));
            }
        });
    }

    /// The reply id of a `kind` about the current load.
    fn about_load(&self, kind: u64) -> u64 {
        reply(kind, self.shared.load_entry.get() as u64)
    }

    /// mpv's id of the `position`th track of `kind` in `picked_from`.
    fn resolve(
        &self,
        kind: Kind,
        picked_from: &[TrackId],
        position: usize,
    ) -> Result<(TrackId, i64), BackendError> {
        let (now, mpv): (Vec<TrackId>, Vec<i64>) = self
            .shared
            .props
            .borrow()
            .tracks
            .iter()
            .filter(|t| t.kind == kind && !t.album_art)
            .map(|t| (t.track_id(), t.id))
            .unzip();
        let index = super::resolve_track(picked_from, &now, position)
            .ok_or_else(|| BackendError::media(format!("no stream {position}")))?;
        Ok((now[index].clone(), mpv[index]))
    }

    fn seek_to(&self, to: Duration) {
        let seek = self.shared.seeks.get() + 1;
        self.shared.seeks.set(seek);
        self.shared.seek_load.set(self.shared.load.get());
        self.shared.loading.seeking.set(true);
        let at = format!("{:.3}", to.as_secs_f64());
        if self
            .command(reply(REPLY_SEEK, seek), &["seek", &at, "absolute+exact"])
            .is_err()
        {
            // Lands where it is, as a seek mpv refused, from the main
            // loop: not inside the controller's call.
            let weak = Rc::downgrade(&self.shared);
            glib::idle_add_local_once(move || {
                if let Some(shared) = weak.upgrade()
                    && shared.is_last_seek(seek)
                {
                    let at = shared.props.borrow().time_pos;
                    shared.landed(at);
                }
            });
        }
    }
}

#[cfg(test)]
impl crate::playback_backend::EngineProbes for Mpv {
    fn playback_uri(&self) -> Option<String> {
        self.shared.published.borrow().as_ref().map(Published::uri)
    }

    /// As the reader's note would come: the server's notice by the names
    /// the GStreamer source marks its errors with, else a failed read.
    fn native_error(&self, uri: &str, error: &str, marked: Option<(&str, Option<Duration>)>) {
        use crate::playback_backend::gst_common::source;
        let note = match marked.and_then(|(name, at)| source::notice(name, at)) {
            Some(notice) => ReaderNote::Notice(notice),
            None => ReaderNote::Failed(error.to_owned()),
        };
        self.shared.reader_note(uri, note);
    }

    fn accepts_error(&self, uri: &str) -> bool {
        self.shared
            .published
            .borrow()
            .as_ref()
            .is_some_and(|p| p.reads(uri))
    }

    fn visualization_active(&self) -> bool {
        false
    }

    fn has_subtitle(&self) -> bool {
        self.shared.subtitle.borrow().is_some()
    }

    fn paused(&self) -> bool {
        self.shared.state_now() == BackendState::Paused
    }

    fn native_state(&self) -> String {
        format!(
            "{:?}, entry {:?} of load entry {}",
            self.shared.state_now(),
            self.shared.open_entry.get(),
            self.shared.load_entry.get()
        )
    }

    fn on_seek(&self, seen: Box<dyn Fn() + Send + Sync>) {
        self.shared.seek_hooks.borrow_mut().push(seen);
    }
}

impl PlaybackBackend for Mpv {
    fn paintable(&self) -> gtk::gdk::Paintable {
        self.shared.paintable.clone().upcast()
    }

    /// No visualization: mpv hands no audio to the app, and draws none of
    /// its effects here. mpv draws an external subtitle from the first
    /// frame wherever it starts.
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            subtitle_needs_flow: false,
            ..Default::default()
        }
    }

    fn subscribe(&self, listener: BackendListener) {
        self.shared.listeners.subscribe(listener);
    }

    fn load(&self, request: LoadRequest) -> LoadId {
        let shared = &self.shared;
        shared.quiesce();
        let load = shared.load.get().next();
        shared.load.set(load);
        shared.retired.set(false);
        shared.loading.reset(request.start);
        shared.props.borrow_mut().forget_file();
        let uri = match request.source {
            MediaSource::Reader(reader) => {
                let published = Published::boxed(reader);
                shared.converted.set(published.reader().size().is_none());
                let uri = published.uri();
                shared.published.replace(Some(published));
                shared.published_load.set(load);
                uri
            }
            MediaSource::File(uri) => {
                shared.converted.set(false);
                shared.published.replace(None);
                uri
            }
        };
        let (subtitle, unusable) = usable_subtitle(request.external_subtitle);
        shared.readiness.send_replace(SubtitleReadiness::None);
        // A converted encode starts where it was asked: no start in it.
        let start = request.start.filter(|_| !shared.converted.get());
        let path = subtitle.as_deref().and_then(Path::to_str);
        let options = load_options(request.kind, start, path);
        shared.subtitle.replace(subtitle);
        // A play or a pause from now waits for mpv's answer to the load,
        // which opens the file paused: sent before it, mpv might run it
        // first, and the file would stay paused.
        shared.answered.set(false);
        shared.held_pause.set(None);
        let entry = shared.entries.get() + 1;
        shared.entries.set(entry);
        shared.load_entry.set(entry);
        {
            // A few: an older entry's end or reply comes soon after.
            let mut loads = shared.entry_loads.borrow_mut();
            loads.push_back((entry, load));
            while loads.len() > 8 {
                loads.pop_front();
            }
        }
        shared.awaiting.set(Some(entry));
        shared.quiet.send_replace(false);
        tracing::debug!(?load, entry, resume = ?start, "load");
        if let Err(error) = self.command(
            self.about_load(REPLY_LOAD),
            &["loadfile", &uri, "replace", "-1", &options],
        ) {
            self.unsent_load(load, &error);
        }
        if let Some(path) = unusable {
            self.subtitle_unusable(load, &path);
        }
        load
    }

    fn current_load(&self) -> LoadId {
        self.shared.load.get()
    }

    fn play(&self) {
        self.shared.set_pause(false);
    }

    fn pause(&self) {
        self.shared.set_pause(true);
    }

    /// The controller's first seek to where the load opened is already
    /// made: it lands where mpv opened.
    fn seek(&self, to: Duration) {
        #[cfg(test)]
        for seen in self.shared.seek_hooks.borrow().iter() {
            seen();
        }
        if self.shared.loading.start.take() == Some(to) && !self.shared.converted.get() {
            let shared = &self.shared;
            shared.seek_load.set(shared.load.get());
            shared.loading.seeking.set(true);
            if shared.loading.restarted.get() {
                // Landed then, unless a seek or a load came after it.
                let (weak, seek, load) =
                    (Rc::downgrade(shared), shared.seeks.get(), shared.load.get());
                glib::idle_add_local_once(move || {
                    if let Some(shared) = weak.upgrade()
                        && shared.seeks.get() == seek
                        && shared.load.get() == load
                    {
                        let at = shared.props.borrow().time_pos;
                        shared.landed(at);
                    }
                });
            }
            // Else told as the load's start lands (PlaybackRestart).
            return;
        }
        self.seek_to(to);
    }

    fn stop(&self) {
        let _ = self.stop_sent();
    }

    fn stop_and_wait(&self) -> Waiting {
        let mut quiet = self.shared.quiet.subscribe();
        let mut failed = self.shared.stop_failures.subscribe();
        if let Err(error) = self.stop_sent() {
            // Dismantled, nothing plays and the stop is done; else mpv
            // plays on, and no answer will say it stopped.
            let done = match self.shared.dismantled.get() {
                true => Ok(()),
                false => Err(BackendError::media(format!("mpv did not stop: {error}"))),
            };
            return Box::pin(std::future::ready(done));
        }
        Box::pin(async move {
            tokio::select! {
                quiet = quiet.wait_for(|quiet| *quiet) => quiet.map(drop).map_err(|_| {
                    BackendError::media("the mpv backend went before its stop was done")
                }),
                _ = failed.changed() => Err(BackendError::media("mpv failed to stop")),
            }
        })
    }

    /// The core goes, with its threads; mpv says nothing more, so the
    /// backend says it stopped itself.
    fn dismantle(&self) -> Option<tokio::task::JoinHandle<()>> {
        let shared = &self.shared;
        if !shared.dismantled.replace(true) {
            shared.update_state();
        }
        shared.teardown(false)
    }

    fn position(&self) -> Option<Duration> {
        let at = self.shared.props.borrow().time_pos?;
        Some(self.shared.media_time(at))
    }

    fn duration(&self) -> Option<Duration> {
        self.shared.duration_now()
    }

    fn volume(&self) -> f64 {
        self.shared.volume.get()
    }

    fn set_volume(&self, volume: f64) {
        self.shared.volume.set(volume);
        self.set("volume", Set::Double(mpv_volume(volume)));
    }

    fn is_muted(&self) -> bool {
        self.shared.muted.get()
    }

    fn set_muted(&self, muted: bool) {
        self.shared.muted.set(muted);
        self.set("mute", Set::Flag(muted));
    }

    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError> {
        let picked_from: Vec<TrackId> = from.audio.iter().map(|t| t.id.clone()).collect();
        let (id, mpv) = self.resolve(Kind::Audio, &picked_from, position)?;
        self.pick(REPLY_AUDIO, &mpv.to_string())?;
        self.shared.loading.audio_pick.replace(Some(id));
        Ok(())
    }

    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError> {
        let Some(position) = position else {
            self.pick(REPLY_SUBTITLE, "no")?;
            self.shared.loading.subtitle_pick.replace(Some(None));
            return Ok(());
        };
        let picked_from: Vec<TrackId> = from.subtitles.iter().map(|t| t.id.clone()).collect();
        let (id, mpv) = self.resolve(Kind::Sub, &picked_from, position)?;
        self.pick(REPLY_SUBTITLE, &mpv.to_string())?;
        if self.external_subtitle_track().as_ref() == Some(&id) {
            // As for `show_external_subtitle`.
            self.shared
                .readiness
                .send_replace(SubtitleReadiness::Rendering);
        }
        self.shared.loading.subtitle_pick.replace(Some(Some(id)));
        Ok(())
    }

    fn current_audio(&self) -> Option<TrackId> {
        self.shared
            .loading
            .audio_pick
            .borrow()
            .clone()
            .or_else(|| self.shared.selected(Kind::Audio))
    }

    fn current_subtitle(&self) -> Option<TrackId> {
        match self.shared.loading.subtitle_pick.borrow().clone() {
            Some(pick) => pick,
            None => self.shared.selected(Kind::Sub),
        }
    }

    /// mpv reads a subtitle file mid-play by itself (`sub-add`), and drops
    /// the one it replaces: no restart, no seek. A path that is not UTF-8
    /// is none, and said to fail ([`usable_subtitle`]).
    fn set_external_subtitle(&self, path: Option<&Path>) {
        let (path, unusable) = usable_subtitle(path.map(Path::to_path_buf));
        if let Some(unusable) = unusable {
            self.subtitle_unusable(self.shared.load.get(), &unusable);
        }
        let path = path.as_deref();
        if self.shared.subtitle.borrow().as_deref() == path {
            return;
        }
        let old = self.shared.subtitle.replace(path.map(Path::to_path_buf));
        if let Some(old) = old {
            let listed: Vec<i64> = (self.shared.props.borrow().tracks.iter())
                .filter(|t| t.is_file(&old))
                .map(|t| t.id)
                .collect();
            for id in listed {
                let _ = self.command(0, &["sub-remove", &id.to_string()]);
            }
        }
        let loading = &self.shared.loading;
        // A file given earlier and not yet read is replaced too: its
        // answer finds it so.
        let sent = (loading.sidecar_sent.get() + 1) & PICK_N;
        loading.sidecar_sent.set(sent);
        if let Some(path) = path {
            loading.stale_sidecars.borrow_mut().retain(|p| p != path);
        }
        if let Some(text) = path.and_then(Path::to_str) {
            let entry = self.shared.load_entry.get() as u64;
            let userdata = reply(REPLY_SUB_ADD, (entry << PICK_BITS) | sent);
            match self.command(userdata, &["sub-add", text, "select"]) {
                Ok(()) => (loading.sidecars.borrow_mut()).push((sent, text.into())),
                Err(error) => self.subtitle_failed(
                    self.shared.load.get(),
                    format!("mpv could not read the subtitle: {error}"),
                ),
            }
        }
        self.shared.loading.subtitle_pick.replace(None);
        self.shared.follow_subtitle();
    }

    fn show_external_subtitle(&self, info: &MediaInfo) -> bool {
        let Some((id, mpv, _)) = self.shared.subtitle_file_track() else {
            return false;
        };
        if info.subtitle_position(&id).is_none()
            || self.pick(REPLY_SUBTITLE, &mpv.to_string()).is_err()
        {
            return false;
        }
        self.shared.loading.subtitle_pick.replace(Some(Some(id)));
        // Drawn from the next frame on: mpv takes commands in order, so a
        // seek or a play sent after this finds it selected.
        self.shared
            .readiness
            .send_replace(SubtitleReadiness::Rendering);
        true
    }

    fn external_subtitle_track(&self) -> Option<TrackId> {
        self.shared.subtitle_file_track().map(|(id, _, _)| id)
    }

    fn subtitle_readiness(&self) -> tokio::sync::watch::Receiver<SubtitleReadiness> {
        self.shared.readiness.subscribe()
    }

    fn reader_status(&self) -> Option<reader::Status> {
        self.shared
            .published
            .borrow()
            .as_ref()
            .map(|p| p.reader().status())
    }

    /// The decoders mpv runs for the selected tracks, video first.
    fn decoders(&self) -> Vec<Decoder> {
        let props = self.shared.props.borrow();
        let hardware = hwdec_of(&props).is_some();
        let running = |kind: Kind| {
            props
                .tracks
                .iter()
                .find(|t| t.kind == kind && t.selected && !t.album_art)
                .and_then(|t| t.decoder.clone())
        };
        let video = running(Kind::Video).map(|name| Decoder {
            name,
            kind: DecoderKind::Video,
            hardware: Some(hardware),
        });
        let audio = running(Kind::Audio).map(|name| Decoder {
            name,
            kind: DecoderKind::Audio,
            hardware: None,
        });
        video.into_iter().chain(audio).collect()
    }

    fn diagnostics(&self) -> PlaybackDiagnostics {
        let renderer = self.shared.renderer.borrow();
        let props = self.shared.props.borrow();
        let video_path = renderer.as_ref().map(|r| match r.path() {
            render::Path::Gl => format!(
                "GPU: mpv's render API into GL textures ({})",
                match hwdec_of(&props) {
                    Some(hwdec) => format!("decoded in hardware, {hwdec}"),
                    None => "decoded in software".to_owned(),
                }
            ),
            render::Path::Software => {
                "CPU: mpv's software renderer, copied into a memory texture".to_owned()
            }
        });
        PlaybackDiagnostics {
            engine: Some(super::Engine::Mpv.label()),
            video_path,
            frames: renderer.as_ref().map(|r| FrameCounts {
                shown: r.drawn(),
                dropped: props.drops + props.decoder_drops,
            }),
            range: props.gamma.as_deref().and_then(range_of),
            state: Some(self.shared.describe()),
        }
    }

    fn set_visualization(&self, id: Option<&str>) -> Result<(), BackendError> {
        match id {
            None => Ok(()),
            Some(id) => Err(BackendError::no_visualization("mpv", id)),
        }
    }

    fn set_visualization_trails(&self, _enabled: bool) {}

    fn set_analysis(&self, _enabled: bool) {}

    fn measurements(&self) -> Option<Measurements> {
        None
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        self.shared.teardown(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared conformance cases ([`crate::playback_backend::conformance`])
    /// on an mpv backend of its own, each on the clip SpoolframeGst's track
    /// tests write.
    macro_rules! conformance {
        ($($case:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for the paintable"]
            fn $case() {
                gtk::init().unwrap();
                init().unwrap();
                crate::playback_backend::gst_common::init().unwrap();
                let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
                    concat!("spoolframe-mpv-conformance-", stringify!($case)),
                );
                let clip = dir.join("clip.mkv");
                crate::playback_backend::gst_common::tests::clip(&clip);
                let backend = Mpv::new().unwrap();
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

    use std::sync::atomic::Ordering;

    use crate::playback_backend::SourceNotice;
    use crate::playback_backend::conformance::Heard;
    use crate::playback_backend::gst_common;
    use stream::testing::{Shared as Kept, TestSource};

    const WAIT: Duration = Duration::from_secs(20);

    /// mpv's hwdec names hardware decoding unless it is empty or "no".
    #[test]
    fn hardware_decoding_is_any_hwdec_but_none() {
        let named = |hwdec: Option<&str>| {
            let props = Props {
                hwdec: hwdec.map(str::to_owned),
                ..Props::default()
            };
            hwdec_of(&props).map(str::to_owned)
        };
        assert_eq!(
            [
                named(None),
                named(Some("")),
                named(Some("no")),
                named(Some("vaapi"))
            ],
            [None, None, None, Some("vaapi".to_owned())]
        );
    }

    /// A reply's number keeps only its own bits, beside its kind.
    #[test]
    fn a_reply_carries_its_kind_and_its_number() {
        assert_eq!(
            reply_of(reply(REPLY_SEEK, (1 << REPLY_KIND) + 7)),
            (REPLY_SEEK, 7)
        );
    }

    /// A new load keeps nothing of the last one's but where it opens.
    #[test]
    fn a_new_load_starts_with_nothing_of_the_last() {
        let loading = Loading::default();
        for flag in [
            &loading.loaded,
            &loading.opened,
            &loading.restarted,
            &loading.rendered,
            &loading.pictured,
            &loading.failed,
            &loading.ended,
            &loading.seeking,
        ] {
            flag.set(true);
        }
        loading.told_duration.set(Some(None));
        loading.position_told.set(Some(Instant::now()));
        loading.audio_pick.replace(Some(TrackId("a".into())));
        loading.subtitle_pick.replace(Some(None));
        loading.last_error.replace(Some("failed".into()));
        loading.start.set(Some(Duration::from_secs(1)));
        loading.reset(Some(Duration::from_secs(9)));
        let fresh = Loading::default();
        fresh.start.set(Some(Duration::from_secs(9)));
        let state = |l: &Loading| {
            format!(
                "{:?}",
                (
                    [
                        l.loaded.get(),
                        l.opened.get(),
                        l.restarted.get(),
                        l.rendered.get(),
                        l.pictured.get(),
                        l.failed.get(),
                        l.ended.get(),
                        l.seeking.get(),
                    ],
                    l.told_info.borrow().is_some(),
                    l.told_duration.get(),
                    l.position_told.get(),
                    l.audio_pick.borrow(),
                    l.subtitle_pick.borrow(),
                    l.last_error.borrow(),
                    l.start.get(),
                )
            )
        };
        assert_eq!(state(&loading), state(&fresh));
    }

    /// A backend and the clip the conformance cases play, in `dir`.
    fn ready(dir: &spoolframe_linux_core::testing::TestDir) -> (Mpv, PathBuf) {
        gtk::init().unwrap();
        init().unwrap();
        gst_common::init().unwrap();
        let clip = dir.join("clip.mkv");
        gst_common::tests::clip(&clip);
        (Mpv::new().unwrap(), clip)
    }

    fn file_uri(path: &Path) -> String {
        gst_common::file_uri(path)
    }

    fn told(heard: &Heard, found: impl Fn(&BackendEvent) -> bool) -> bool {
        heard
            .wait(WAIT, |events| events.iter().any(&found).then_some(()))
            .is_some()
    }

    /// The clip's bytes, read through `spoolframe://` as a server's.
    fn reader_of(clip: &Path, source: TestSource) -> (Arc<TestSource>, MediaSource) {
        let source = Arc::new(TestSource {
            bytes: std::fs::read(clip).unwrap(),
            ..source
        });
        (source.clone(), MediaSource::Reader(Box::new(Kept(source))))
    }

    /// A reader of the server's file plays through mpv's own protocol to
    /// its end, its streams listed as for a file.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_reader_plays_through_its_uri_to_the_end() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-reader");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let (_, source) = reader_of(
            &clip,
            TestSource {
                sized: true,
                ..Default::default()
            },
        );
        let load = backend.load(LoadRequest {
            source,
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        backend.play();
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::MediaInfo(i) if i.load == load && i.audio.len() == 2 && i.seekable)
            ),
            "the reader's streams were never listed"
        );
        assert!(
            told(&heard, |e| matches!(e, BackendEvent::Ended(_))),
            "the reader never played to its end"
        );
    }

    /// The server's notice in place of bytes is told as the load's, and
    /// the stream it cut short is not told as ended.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_servers_notice_is_told_and_is_no_end() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-notice");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let size = std::fs::metadata(&clip).unwrap().len();
        let (_, source) = reader_of(
            &clip,
            TestSource {
                sized: true,
                fail_at: Some((size / 2, || {
                    spoolframe_client_sdk::SdkError::PlaybackStopped
                })),
                ..Default::default()
            },
        );
        let load = backend.load(LoadRequest {
            source,
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        backend.play();
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::Source(l, SourceNotice::Stopped) if *l == load)
            ),
            "the notice was never told"
        );
        // Long enough for the rest of the two seconds to play out.
        heard.wait(Duration::from_secs(3), |_| None::<()>);
        assert!(
            !told_now(&heard, |e| matches!(
                e,
                BackendEvent::Ended(_) | BackendEvent::Error(..)
            )),
            "the cut was told as an end or a failure"
        );
    }

    /// Whether a subtitle's error was told of `load`.
    fn subtitle_failed(heard: &Heard, load: LoadId) -> bool {
        told(heard, |e| {
            matches!(e, BackendEvent::Error(l, error)
                if *l == load && error.category == ErrorCategory::Subtitle)
        })
    }

    /// The clip, opened with `subtitle` beside it and playing.
    fn playing_with(backend: &Mpv, clip: &Path, subtitle: Option<PathBuf>) -> LoadId {
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(clip)),
            kind: MediaKind::Video,
            external_subtitle: subtitle,
            start: None,
        });
        backend.play();
        load
    }

    /// A subtitle file mpv cannot read, handed it mid-play, is told as
    /// the subtitle's failure: mpv's refusal of sub-add was never seen,
    /// so "Couldn't show this subtitle" was never said and the
    /// controller's recovery never ran.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_subtitle_mpv_cannot_read_mid_play_is_told_as_failed() {
        let dir =
            spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-sub-unread");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::MediaInfo(i) if i.load == load)
            ),
            "the clip's streams were never listed"
        );
        backend.set_external_subtitle(Some(&dir.join("missing.srt")));
        assert!(
            subtitle_failed(&heard, load),
            "the subtitle's failure was never told"
        );
    }

    /// A subtitle replaced before mpv had read it is not left beside the
    /// one that replaced it: only a listed track was removed, and the
    /// first was not listed yet.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_subtitle_replaced_before_it_was_read_goes() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-sub-twice");
        let (backend, clip) = ready(&dir);
        let (first, second) = (dir.join("first.srt"), dir.join("second.srt"));
        for path in [&first, &second] {
            std::fs::write(path, "1\n00:00:00,000 --> 00:00:02,000\nHello\n").unwrap();
        }
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::MediaInfo(i) if i.load == load)
        ));
        backend.set_external_subtitle(Some(&first));
        backend.set_external_subtitle(Some(&second));
        heard.wait(Duration::from_secs(3), |_| None::<()>);
        let files: Vec<PathBuf> = [&first, &second]
            .into_iter()
            .filter(|path| {
                backend
                    .shared
                    .props
                    .borrow()
                    .tracks
                    .iter()
                    .any(|t| t.is_file(path))
            })
            .cloned()
            .collect();
        assert_eq!(files, vec![second]);
    }

    /// A subtitle mpv cannot read, replaced before it said so, is not told
    /// as failed: the failure was told as the subtitle's that replaced it.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_replaced_subtitles_failure_is_not_told() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-sub-stale");
        let (backend, clip) = ready(&dir);
        let good = dir.join("good.srt");
        std::fs::write(&good, "1\n00:00:00,000 --> 00:00:02,000\nHello\n").unwrap();
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::MediaInfo(i) if i.load == load)
        ));
        backend.set_external_subtitle(Some(&dir.join("missing.srt")));
        backend.set_external_subtitle(Some(&good));
        heard.wait(Duration::from_secs(3), |_| None::<()>);
        assert!(
            !told_now(&heard, |e| matches!(e, BackendEvent::Error(..))),
            "a replaced subtitle's failure was told"
        );
    }

    /// A pick mpv refuses after a later pick of the same kind was sent is
    /// not told: the later one stands, and the menu follows it, not the
    /// refused one.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_refusal_of_a_pick_since_superseded_is_not_told() {
        let dir =
            spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-superseded");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        let info = heard
            .wait(WAIT, |events| {
                events.iter().find_map(|e| match e {
                    BackendEvent::MediaInfo(i) if i.load == load && !i.subtitles.is_empty() => {
                        Some(i.clone())
                    }
                    _ => None,
                })
            })
            .expect("the clip's streams were never listed");
        // A pick mpv refuses (no such track), then one it takes.
        backend.pick(REPLY_SUBTITLE, "not a track").unwrap();
        backend.select_subtitle(&info, Some(0)).unwrap();
        let picked = info.subtitles[0].id.clone();
        heard.wait(Duration::from_secs(2), |_| None::<()>);
        assert_eq!(
            (refusals(&heard), backend.current_subtitle()),
            (Vec::new(), Some(picked))
        );
    }

    /// A refused pick with none after it is told.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_refused_pick_is_told() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-refused");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::MediaInfo(i) if i.load == load)
            ),
            "the clip's streams were never listed"
        );
        backend.pick(REPLY_SUBTITLE, "not a track").unwrap();
        assert!(
            heard
                .wait(Duration::from_secs(5), |_| (!refusals(&heard).is_empty())
                    .then_some(()))
                .is_some(),
            "the refusal was never told"
        );
    }

    /// A pick mpv never got (the core gone) is an error, and is not taken
    /// as picked: it was said done, and the menu showed a track mpv was
    /// never asked to play.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_pick_mpv_never_got_is_an_error() {
        let dir =
            spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-unsent-pick");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        let info = heard
            .wait(WAIT, |events| {
                events.iter().find_map(|e| match e {
                    BackendEvent::MediaInfo(i) if i.load == load && i.audio.len() == 2 => {
                        Some(i.clone())
                    }
                    _ => None,
                })
            })
            .expect("the clip's streams were never listed");
        let before = backend.current_audio();
        let dismantled = backend.dismantle();
        let other = usize::from(before.as_ref() == Some(&info.audio[0].id));
        assert_eq!(
            (
                backend.select_audio(&info, other).is_err(),
                backend.current_audio()
            ),
            (true, before)
        );
        drop(dismantled);
    }

    /// The picks told as refused so far.
    fn refusals(heard: &Heard) -> Vec<Refused> {
        heard
            .events()
            .into_iter()
            .filter_map(|e| match e {
                BackendEvent::PickRefused(_, refused) => Some(refused),
                _ => None,
            })
            .collect()
    }

    /// A subtitle whose path is not UTF-8 is told as the subtitle's
    /// failure: mpv was handed none, the file's own were switched off for
    /// it, and nothing was said.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_subtitle_whose_path_is_not_utf8_is_told_as_failed() {
        use std::os::unix::ffi::OsStrExt;

        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-sub-bytes");
        let (backend, clip) = ready(&dir);
        let odd = dir.join(std::ffi::OsStr::from_bytes(b"subtitles-\xff"));
        std::fs::create_dir_all(&odd).unwrap();
        let subtitle = odd.join("outside.srt");
        std::fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:02,000\nOutside\n").unwrap();
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, Some(subtitle));
        assert!(
            subtitle_failed(&heard, load),
            "the subtitle's failure was never told"
        );
    }

    fn told_now(heard: &Heard, found: impl Fn(&BackendEvent) -> bool) -> bool {
        heard
            .wait(Duration::ZERO, |events| {
                events.iter().any(&found).then_some(())
            })
            .is_some()
    }

    /// A stop is waited for on its own, without dismantling: the main
    /// loop hears mpv close the file.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_stop_is_waited_for_by_itself() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-stop");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        backend.play();
        assert!(told(&heard, |e| matches!(
            e,
            BackendEvent::State(_, BackendState::Playing)
        )));
        let waited = backend.stop_and_wait();
        let stopped = glib::MainContext::default().block_on(async {
            matches!(glib::future_with_timeout(WAIT, waited).await, Ok(Ok(())))
        });
        assert!(stopped, "the stop was never done");
        assert!(told_now(&heard, |e| matches!(
            e,
            BackendEvent::State(_, BackendState::Stopped)
        )));
    }

    /// A load and a stop mpv never got (the core gone, as after a
    /// dismantle) leave nothing to wait for: the stop counted itself
    /// sent, and its waiter waited for an answer that never came.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_stop_mpv_never_got_is_not_waited_for() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-unsent");
        let (backend, clip) = ready(&dir);
        let dismantled = backend.dismantle();
        backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        let waited = backend.stop_and_wait();
        let settled = glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(5), waited)
                .await
                .is_ok()
        });
        assert!(settled, "the stop was waited for forever");
        drop(dismantled);
    }

    /// A load after one that mpv numbered otherwise than counted (a
    /// playlist file, which mpv opens as entries of its own) is still
    /// heard: its file's start, by the entry mpv gave it, was another
    /// load's, and it never got past buffering.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_load_is_the_entry_mpv_numbered_it() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-numbered");
        let (backend, clip) = ready(&dir);
        let list = dir.join("list.m3u");
        std::fs::write(&list, format!("{}\n", clip.display())).unwrap();
        let heard = Heard::on(&backend);
        let first = playing_with(&backend, &list, None);
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::State(l, BackendState::Buffering) if *l == first)
        ));
        heard.wait(Duration::from_secs(2), |_| None::<()>);
        let second = playing_with(&backend, &clip, None);
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::FirstFrame(l) if *l == second)
            ),
            "the second load never showed its picture: {}",
            backend.shared.describe()
        );
    }

    /// A load whose start mpv dropped from its full queue still plays
    /// and is heard: the start was lost with the rest, and the load stayed
    /// on buffering.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_load_is_heard_after_mpvs_queue_overflowed() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-overflow");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        // Answers mpv must keep take its queue's every place, with the main
        // loop not taking them, so what comes of the load has none.
        let core = backend.shared.core().unwrap();
        while core.set_async(0, "volume", Set::Double(50.)).is_ok() {}
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
            ),
            "the load was never heard: {}",
            backend.shared.describe()
        );
    }

    /// mpv quitting by itself leaves nothing waiting for it: a load it
    /// never opened stayed on buffering.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn mpv_quitting_leaves_nothing_waiting() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-quit");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        backend.command(0, &["quit"]).unwrap();
        assert!(
            told(
                &heard,
                |e| matches!(e, BackendEvent::State(l, BackendState::Stopped) if *l == load)
            ),
            "{}",
            backend.shared.describe()
        );
    }

    /// A dismantle while mpv opens a file whose read waits on the server
    /// does not wait on the main thread: freeing the renderer there, with
    /// mpv's picture still up, waited for mpv to take it down, which it
    /// did only once the read ended (about 200 ms). The core still ends,
    /// off the main thread.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_dismantle_does_not_wait_on_the_main_thread() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-free");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        let (kept, source) = reader_of(
            &clip,
            TestSource {
                sized: true,
                stalls: true,
                ..Default::default()
            },
        );
        backend.load(LoadRequest {
            source,
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        heard.wait(WAIT, |_| kept.entered.load(Ordering::SeqCst).then_some(()));
        let before = self::core::ENDED_HERE.get();
        let started = Instant::now();
        let dismantled = backend.dismantle().expect("nothing to dismantle");
        let took = started.elapsed();
        let ended = glib::MainContext::default()
            .block_on(async { glib::future_with_timeout(WAIT, dismantled).await.is_ok() });
        assert_eq!(
            (
                took < Duration::from_millis(50),
                ended,
                self::core::ENDED_HERE.get() - before
            ),
            (true, true, 0),
            "the dismantle took {took:?} on the main thread"
        );
    }

    /// A stop while mpv's read waits on a server that sends nothing is
    /// done all the same.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_stop_is_done_while_a_read_waits() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-stall");
        let (backend, clip) = ready(&dir);
        let (kept, source) = reader_of(
            &clip,
            TestSource {
                sized: true,
                stalls: true,
                ..Default::default()
            },
        );
        backend.load(LoadRequest {
            source,
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        let heard = Heard::on(&backend);
        heard.wait(WAIT, |_| kept.entered.load(Ordering::SeqCst).then_some(()));
        let waited = backend.stop_and_wait();
        let stopped = glib::MainContext::default().block_on(async {
            matches!(glib::future_with_timeout(WAIT, waited).await, Ok(Ok(())))
        });
        assert!(stopped, "the stop waited on the read");
    }

    /// A resume opens where it resumes, and the controller's seek there
    /// lands there without a second seek.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_resume_opens_where_it_resumes() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-start");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: Some(Duration::from_secs(1)),
        });
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        backend.seek(Duration::from_secs(1));
        let landed = heard.wait(WAIT, |events| {
            events.iter().find_map(|e| match e {
                BackendEvent::SeekDone(l, at) if *l == load => Some(*at),
                _ => None,
            })
        });
        let landed = landed.expect("the resume's seek never landed");
        assert!(
            landed.abs_diff(Duration::from_secs(1)) < Duration::from_millis(100)
                && backend.shared.seeks.get() == 0,
            "landed at {landed:?} after {} seeks",
            backend.shared.seeks.get()
        );
    }

    /// A seek made right after the resume's own lands as itself: the
    /// resume's landing, told from the main loop after it, took the
    /// later seek's place, at the resume's time.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_seek_after_the_resumes_lands_as_itself() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-reseek");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: Some(Duration::from_millis(1500)),
        });
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        backend.seek(Duration::from_millis(1500));
        backend.seek(Duration::from_millis(300));
        heard.wait(Duration::from_secs(3), |_| None::<()>);
        let landings: Vec<Duration> = heard
            .events()
            .into_iter()
            .filter_map(|e| match e {
                BackendEvent::SeekDone(l, at) if l == load => Some(at),
                _ => None,
            })
            .collect();
        assert!(
            landings.len() == 1
                && landings[0].abs_diff(Duration::from_millis(300)) < Duration::from_millis(200),
            "landed at {landings:?}"
        );
    }

    /// An external subtitle opened with the film is listed as its file,
    /// shown when the controller says, and drawn from then.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn an_external_subtitle_is_listed_shown_and_drawn() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-subtitle");
        let (backend, clip) = ready(&dir);
        let srt = dir.join("film.srt");
        std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:02,000\nHello\n").unwrap();
        let heard = Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: Some(srt),
            start: None,
        });
        let info = heard
            .wait(WAIT, |events| {
                events.iter().rev().find_map(|e| match e {
                    BackendEvent::MediaInfo(i) if i.load == load && i.subtitles.len() == 2 => {
                        Some(i.clone())
                    }
                    _ => None,
                })
            })
            .expect("the subtitle file was never listed");
        let file = backend
            .external_subtitle_track()
            .expect("no subtitle file track");
        assert!(
            backend.current_subtitle() != Some(file.clone()),
            "shown before it was asked"
        );
        assert!(backend.show_external_subtitle(&info));
        let mut readiness = backend.subtitle_readiness();
        let drawn = glib::MainContext::default().block_on(async {
            glib::future_with_timeout(
                WAIT,
                readiness.wait_for(|r| *r == SubtitleReadiness::Rendering),
            )
            .await
            .is_ok()
        });
        assert!(drawn && backend.current_subtitle() == Some(file));
    }

    /// Every view gets the same picture, and it is the load's frame.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn every_view_gets_the_same_picture_of_the_load() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-picture");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        let (player, bar) = (backend.paintable(), backend.paintable());
        assert_eq!(player, bar);
        assert_eq!(
            (player.intrinsic_width(), player.intrinsic_height()),
            (320, 240)
        );
    }

    /// The picture stands the right way up, whichever renderer drew it:
    /// the clip's colour bars (light) on top, its dark blocks below.
    /// Broadway has the software renderer; a display with GL, mpv's GL one.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn the_picture_is_upright() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-upright");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        let texture = backend.shared.paintable.texture().expect("no frame");
        let mut downloader = gdk::TextureDownloader::new(&texture);
        downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
        let (bytes, stride) = downloader.download_bytes();
        let (w, h) = (texture.width() as usize, texture.height() as usize);
        let light = |x: usize, y: usize| {
            let at = y * stride + x * 4;
            (u32::from(bytes[at]) + u32::from(bytes[at + 1]) + u32::from(bytes[at + 2])) / 3
        };
        let (top, bottom) = (light(w / 20, h / 20), light(w / 20, h - h / 20));
        assert!(
            top > 150 && bottom < 100,
            "top {top}, bottom {bottom}, through {:?}",
            backend.diagnostics().video_path
        );
    }

    /// A software frame mpv refuses to draw is no frame: it was a blank
    /// buffer shown as the picture, and counted as drawn.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_software_frame_mpv_does_not_draw_is_none() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-sw-fail");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        let load = playing_with(&backend, &clip, None);
        assert!(told(
            &heard,
            |e| matches!(e, BackendEvent::FirstFrame(l) if *l == load)
        ));
        let renderer = backend.shared.renderer.borrow();
        let renderer = renderer.as_ref().expect("no renderer");
        assert_eq!(
            renderer.path(),
            render::Path::Software,
            "Broadway has no GL"
        );
        assert!(
            renderer
                .draw_software((320, 240), c"no-such-format")
                .is_none()
        );
    }

    /// On a display with GL, frames reach GTK as GL textures mpv drew
    /// into, at the video's own size, and the pool's are reused.
    #[test]
    #[ignore = "needs a display with GL (a Wayland compositor)"]
    fn with_gl_frames_are_gl_textures_from_a_pool() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-gl");
        let (backend, clip) = ready(&dir);
        let heard = Heard::on(&backend);
        backend.load(LoadRequest {
            source: MediaSource::File(file_uri(&clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        });
        backend.play();
        assert!(told(&heard, |e| matches!(e, BackendEvent::Ended(_))));
        let texture = backend.shared.paintable.texture().expect("no frame");
        let drawn = backend
            .diagnostics()
            .frames
            .map_or(0, |frames| frames.shown);
        let live = backend
            .shared
            .renderer
            .borrow()
            .as_ref()
            .map_or(0, |r| r.textures_made());
        assert!(
            texture.is::<gdk::GLTexture>()
                && (texture.width(), texture.height()) == (320, 240)
                && drawn > 30
                && live < 8,
            "{:?}, {drawn} frames drawn into {live} textures",
            backend.diagnostics().video_path
        );
    }

    /// A backend its own listener drops, as the main loop takes mpv's
    /// events, ends its core on a worker, after which its callbacks' data
    /// goes: the main loop's hold on the core was the last when the
    /// teardown's worker had let go first, and it ended the core on the
    /// main thread, waiting there for mpv's threads, with the callbacks'
    /// data already freed.
    #[test]
    #[ignore = "needs a display for the paintable"]
    fn a_backend_dropped_by_its_listener_ends_its_core_off_the_main_thread() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-mpv-dropped");
        let (backend, clip) = ready(&dir);
        // The decoders' probe ends its core here, as it may.
        let before = self::core::ENDED_HERE.get();
        let held = Rc::new(RefCell::new(Some(backend)));
        let dropped = Rc::new(Cell::new(false));
        {
            let (held_by_listener, dropped) = (held.clone(), dropped.clone());
            let listener = move |event: &BackendEvent| {
                if matches!(event, BackendEvent::MediaInfo(_))
                    && let Some(backend) = held_by_listener.borrow_mut().take()
                {
                    drop(backend);
                    // Slow after it, as a view rebuilding itself is: the
                    // teardown's worker lets go of the core meanwhile.
                    std::thread::sleep(Duration::from_millis(500));
                    dropped.set(true);
                }
                true
            };
            let borrowed = held.borrow();
            let backend = borrowed.as_ref().unwrap();
            backend.subscribe(Box::new(listener));
            backend.load(LoadRequest {
                source: MediaSource::File(file_uri(&clip)),
                kind: MediaKind::Video,
                external_subtitle: None,
                start: None,
            });
        }
        let context = glib::MainContext::default();
        let deadline = Instant::now() + WAIT;
        while !dropped.get() && Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dropped.get(), "the streams were never told");
        // What the main loop still has to take, taken.
        let settle = Instant::now() + Duration::from_secs(2);
        while Instant::now() < settle {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            self::core::ENDED_HERE.get() - before,
            0,
            "cores ended on the main thread"
        );
    }

    #[test]
    fn the_volume_is_linear_on_the_seam_and_cubic_to_mpv() {
        let round = |v: f64| (v * 1e9).round() / 1e9;
        assert_eq!(
            (
                round(mpv_volume(0.125)),
                round(linear_volume(50.)),
                round(linear_volume(mpv_volume(0.25))),
                mpv_volume(8.)
            ),
            (50., 0.125, 0.25, 100.)
        );
    }

    /// A resume opens where it resumes; a music file opens with no
    /// picture; an external subtitle is read with the file and waits to
    /// be shown; every file opens paused. All in the load's own request:
    /// mpv may run separate requests in any order (client.h).
    #[test]
    fn a_load_says_where_it_starts_and_what_it_shows() {
        assert_eq!(
            [
                load_options(
                    MediaKind::Video,
                    Some(Duration::from_millis(12_500)),
                    Some("/x/a,b.srt")
                ),
                load_options(MediaKind::Music, None, None),
            ],
            [
                "vid=auto,aid=auto,sid=no,pause=yes,sub-files-append=%10%/x/a,b.srt,start=%6%12.500"
                    .to_owned(),
                "vid=no,aid=auto,sid=auto,pause=yes".to_owned(),
            ]
        );
    }

    /// A transfer mpv does not know (`auto`, before the picture's) is no
    /// range, not SDR; one it does is.
    #[test]
    fn only_a_known_transfer_has_a_range() {
        let cases = [
            ("auto", None),
            ("", None),
            ("bt.1886", Some(DynamicRange::Sdr)),
            ("gamma2.2", Some(DynamicRange::Sdr)),
            ("pq", Some(DynamicRange::Pq)),
            ("hlg", Some(DynamicRange::Hlg)),
        ];
        for (gamma, want) in cases {
            assert_eq!(range_of(gamma), want, "{gamma:?}");
        }
    }

    #[test]
    fn a_reply_is_told_apart_by_its_kind() {
        assert_eq!(
            [
                reply_of(reply(REPLY_LOAD, 7)),
                reply_of(reply(REPLY_STOP, 0))
            ],
            [(REPLY_LOAD, 7), (REPLY_STOP, 0)]
        );
    }
}
