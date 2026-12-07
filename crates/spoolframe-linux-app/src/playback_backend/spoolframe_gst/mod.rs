//! The SpoolframeGst backend: GstPlay (playbin3), its message bus, the video
//! sink and the reader GstPlay reads by its spoolframe:// URI. It is the
//! only owner of these GStreamer objects, so the one rule they need holds
//! here by construction:
//!
//! **The GTK main thread never blocks on a pipeline state change, nor on
//! GstPlay's dispose.** gtk4paintablesink does part of a state change on
//! the main thread and waits for it; a NULL that blocked the main thread
//! deadlocked against a streaming thread changing the sink's state
//! (stopping just after a converted restart), and GstPlay's dispose joins
//! its thread, which can wait on the same change.
//! [`SpoolframeGst::dismantle`] takes the pipeline to NULL off the main
//! thread, and [`Drop`] hands the last reference to GstPlay to another
//! thread too. Nor does it wait on playsink's lock: every command to GstPlay
//! runs, in order, on a thread of its own ([`commands`]).
//!
//! GstPlay's messages are read by its bus's sync handler, on GstPlay's
//! own thread, as they are posted: each is put down to plain data there
//! and marked with the load it is about ([`lifecycle`]), then goes through
//! a channel to the main loop, where it is told only if that load is still
//! the one playing.

mod commands;
mod lifecycle;
pub mod tracks;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gst::prelude::*;
use gtk::glib;
use spoolframe_linux_core::reader;

use self::commands::Commands;
use self::lifecycle::{Attribution, Command, Coordinator, Native};
use super::gst_common::diagnostics;
use super::gst_common::external_subtitle::{self, ExternalSubtitle, Showable};
#[cfg(test)]
use super::gst_common::init;
use super::gst_common::source::{self, Published};
use super::gst_common::subtitle_style::{self, style_subtitles};
use super::gst_common::{StreamOffset, VideoSink, file_uri, visualization};
use crate::playback_backend::{
    AudioTrack, BackendCapabilities, BackendError, BackendEvent, BackendListener, BackendState,
    Decoder, ErrorCategory, Listeners, LoadId, LoadRequest, Measurements, MediaInfo, MediaKind,
    MediaSource, PlaybackBackend, PlaybackDiagnostics, Refused, SubtitleReadiness, SubtitleTrack,
    TrackId, VideoTrack, VisualizationCapabilities, VisualizationEffect, Waiting,
};

/// A pick GstPlay refused on the commands' thread, for the main loop to
/// tell ([`follow_refusals`]).
type Refusals = tokio::sync::mpsc::UnboundedSender<(LoadId, Refused)>;

pub struct SpoolframeGst {
    /// Where the commands' thread sends a pick GstPlay refused.
    refusals: Refusals,
    /// `None` only once dropped: [`Drop`] moves it to a worker.
    play: Option<gst_play::Play>,
    /// Which load GstPlay's messages are about ([`lifecycle`]).
    attribution: Arc<Mutex<Attribution>>,
    /// The last stop's fence sent, and the last GstPlay answered.
    fence: Cell<u64>,
    fenced: Arc<tokio::sync::watch::Sender<u64>>,
    /// Taken by whoever takes the pipeline to NULL, so a dismantle and the
    /// drop after it never do so at once.
    teardown: Arc<Mutex<()>>,
    dismantled: Cell<bool>,
    video: VideoSink,
    /// What the signal handlers reach, held weakly by them.
    shared: Rc<Shared>,
    /// The external subtitle GstPlay was given last.
    subtitle: RefCell<Option<PathBuf>>,
    /// The subtitle the next load opens with ([`set_subtitle_as_it_opens`]).
    loading_subtitle: LoadingSubtitles,
    analyzer: Option<visualization::Analyzer>,
    /// Whether a scope's old waveforms fade out behind the new one: kept
    /// for each effect set.
    trails: Cell<bool>,
    /// Where the subtitle overlay is with a subtitle stream; back to none
    /// on each load.
    overlay: std::sync::Arc<tokio::sync::watch::Sender<SubtitleReadiness>>,
}

/// `mutex`'s guard, poisoned or not.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The backend's state its signal handlers need: they outlive no load of
/// it, and hold it weakly.
struct Shared {
    listeners: Listeners,
    /// The load, what was asked of it and what it said ([`lifecycle`]).
    /// Never borrowed while listeners are told: they may command.
    commands: RefCell<Coordinator>,
    /// What the load is, for whose an error is.
    kind: Cell<MediaKind>,
    /// The load's first picture has been told.
    pictured: Cell<bool>,
    /// The load whose frame last reached the video sink ([`follow_sink`]).
    framed: Arc<Mutex<Option<LoadId>>>,
    /// The reader GstPlay reads, reachable by its URI while published.
    published: RefCell<Option<Published>>,
    /// The file GstPlay reads instead, by its `file://` URI: a download
    /// (PX-38), until stopped.
    file: RefCell<Option<String>>,
    /// Holds the external subtitle's buffers until it is shown (see
    /// [`external_subtitle`]).
    external: ExternalSubtitle,
    /// Whether an effect is shown, for whose an error is.
    visualization_active: Cell<bool>,
    /// How far GstPlay's positions are behind the film.
    offset: StreamOffset,
    /// Where GstPlay's commands run ([`commands`]).
    queue: Commands,
    /// The volume and the mute as last set or told: read here, as reading
    /// them from playbin3 takes playsink's lock.
    volume: Cell<f64>,
    muted: Cell<bool>,
}

impl Shared {
    fn tell(&self, event: &BackendEvent) {
        self.listeners.tell(event);
    }

    /// GstPlay's message `native`, about load `load`: told, unless that
    /// load was retired since ([`Coordinator::accepts`]).
    fn heard(&self, load: LoadId, native: Native) {
        let accepted = self.commands.borrow().accepts(load, &native);
        if !accepted {
            return tracing::debug!(?load, current = ?self.commands.borrow().current(), ?native, "a retired load's message");
        }
        let event = match native {
            Native::Duration(d) => BackendEvent::Duration(load, d),
            Native::Position(at) => BackendEvent::Position(load, self.film_time(at)),
            Native::State(state) => {
                let state = state_of(state);
                self.commands.borrow_mut().observed(state);
                // An external subtitle shown mid-play is read from where
                // playback is (see [`external_playing`]).
                if state == BackendState::Playing {
                    let external = self.external.clone();
                    self.queue
                        .run(move |play| external_playing(&external, play));
                }
                BackendEvent::State(load, state)
            }
            Native::MediaInfo(info) => BackendEvent::MediaInfo(info),
            Native::Buffering(percent) => BackendEvent::Buffering(load, percent),
            Native::SeekDone(at) => {
                let seek = self.commands.borrow_mut().seek_done();
                let at = self.film_time(at);
                tracing::debug!(?load, seek = ?seek.map(|s| s.id), ?at, "the seek landed");
                BackendEvent::SeekDone(load, at)
            }
            Native::Ended => BackendEvent::Ended(load),
            Native::Volume(volume) => {
                self.volume.set(volume);
                BackendEvent::Volume(volume)
            }
            Native::Muted(muted) => {
                self.muted.set(muted);
                BackendEvent::Muted(muted)
            }
            Native::Error { uri, error, marked } => {
                return self.native_error(load, &uri, error, marked);
            }
        };
        self.tell(&event);
    }

    /// A position GstPlay gives, in the film's time: a converted encode's
    /// are behind by where it starts ([`StreamOffset`]).
    fn film_time(&self, at: gst::ClockTime) -> Duration {
        Duration::from_nanos(at.nseconds()) + self.offset.get()
    }

    /// Whether an error from `uri` is the current load's: its reader, not
    /// yet retired, or its file.
    fn accepts_error(&self, uri: &str) -> bool {
        self.file.borrow().as_deref() == Some(uri)
            || self
                .published
                .borrow()
                .as_ref()
                .is_some_and(|p| p.reads(uri))
    }

    /// GstPlay's error `error` of load `load`, from `uri`, with the
    /// details the reader marked it with, if any: told as the load's, or
    /// dropped as a retired reader's.
    fn native_error(
        &self,
        load: LoadId,
        uri: &str,
        error: String,
        marked: Option<(String, Option<Duration>)>,
    ) {
        if !self.accepts_error(uri) {
            return;
        }
        if let Some(notice) = marked.and_then(|(name, at)| source::notice(&name, at)) {
            return self.tell(&BackendEvent::Source(load, notice));
        }
        let category = category(
            self.external.caused(&error),
            self.visualization_active.get()
                && visualization::caused(&error, self.kind.get() == MediaKind::Music),
        );
        if category == ErrorCategory::Subtitle {
            // What the pipeline was as the subtitle failed, where
            // GST_DEBUG_DUMP_DOT_DIR asks for it.
            tracing::warn!(?load, generation = self.external.generation(), stream = ?self.external.stream(), %error, "the external subtitle failed");
            self.queue.run(|play| {
                if let Ok(bin) = play.pipeline().downcast::<gst::Bin>() {
                    bin.debug_to_dot_file_with_ts(
                        gst::DebugGraphDetails::all(),
                        "spoolframe-subtitle-error",
                    );
                }
            });
        }
        self.tell(&BackendEvent::Error(
            load,
            BackendError {
                category,
                message: error,
            },
        ));
    }
}

/// Whose an error is, from whether it came from the external subtitle's
/// source and whether from the visualizer's branch. The subtitle's comes
/// first: its source is never in the visualizer's branch.
fn category(subtitle: bool, visualizer: bool) -> ErrorCategory {
    match (subtitle, visualizer) {
        (true, _) => ErrorCategory::Subtitle,
        (false, true) => ErrorCategory::Visualization,
        (false, false) => ErrorCategory::Media,
    }
}

/// GstPlay's media info, as the backend tells it, for load `load`.
pub fn media_info(load: LoadId, info: &gst_play::PlayMediaInfo) -> MediaInfo {
    use gst_play::prelude::*;
    let id = |s: &gst_play::PlayStreamInfo| TrackId(s.stream_id().to_string());
    let text = |s: Option<glib::GString>| s.map(|s| s.to_string());
    let positive = |n: i32| u32::try_from(n).ok().filter(|n| *n > 0);
    MediaInfo {
        load,
        seekable: info.is_seekable(),
        duration: info.duration().map(|d| Duration::from_nanos(d.nseconds())),
        video: info
            .video_streams()
            .iter()
            .map(|s| VideoTrack {
                id: id(s.upcast_ref()),
                codec: text(s.codec()),
                width: positive(s.width()),
                height: positive(s.height()),
            })
            .collect(),
        audio: info
            .audio_streams()
            .iter()
            .map(|s| AudioTrack {
                id: id(s.upcast_ref()),
                language: text(s.language()),
                codec: text(s.codec()),
                channels: positive(s.channels()),
                sample_rate: positive(s.sample_rate()),
            })
            .collect(),
        subtitles: info
            .subtitle_streams()
            .iter()
            .map(|s| SubtitleTrack {
                id: id(s.upcast_ref()),
                language: text(s.language()),
                codec: text(s.codec()),
            })
            .collect(),
    }
}

fn state_of(state: gst_play::PlayState) -> BackendState {
    match state {
        gst_play::PlayState::Buffering => BackendState::Buffering,
        gst_play::PlayState::Paused => BackendState::Paused,
        gst_play::PlayState::Playing => BackendState::Playing,
        _ => BackendState::Stopped,
    }
}

impl SpoolframeGst {
    pub fn new() -> anyhow::Result<Self> {
        let video = VideoSink::new()?;
        let renderer = gst_play::PlayVideoOverlayVideoRenderer::with_sink(&video.outer);
        let play = gst_play::Play::new(Some(renderer));
        let analyzer = visualization::Analyzer::attach(&play.pipeline())
            .map_err(|error| tracing::warn!(%error, "audio analysis unavailable"))
            .ok();
        style_subtitles(&play.pipeline());
        let overlay = std::sync::Arc::new(tokio::sync::watch::Sender::new(SubtitleReadiness::None));
        let external = ExternalSubtitle::default();
        external.watch(&play.pipeline());
        follow_external_overlay(&play.pipeline(), &overlay, &external);
        let loading_subtitle = LoadingSubtitles::default();
        set_subtitle_as_it_opens(&play.pipeline(), &loading_subtitle);
        let mut config = play.config();
        config.set_position_update_interval(250);
        play.set_config(config)?;
        let attribution = Arc::new(Mutex::new(Attribution::default()));
        let fenced = Arc::new(tokio::sync::watch::Sender::new(0));
        let framed = Arc::new(Mutex::new(None));
        follow_sink(&video.outer, &attribution, &framed);
        // Read before anything plays: playsink sets nothing up yet.
        let (volume, muted) = (play.volume(), play.is_muted());
        let queue = Commands::start(play.clone())?;
        let shared = Rc::new(Shared {
            listeners: Listeners::default(),
            commands: RefCell::new(Coordinator::default()),
            kind: Cell::new(MediaKind::Video),
            pictured: Cell::new(false),
            framed,
            published: RefCell::new(None),
            file: RefCell::new(None),
            external,
            visualization_active: Cell::new(false),
            offset: video.offset.clone(),
            queue,
            volume: Cell::new(volume),
            muted: Cell::new(muted),
        });
        connect(&play, &shared, attribution.clone(), fenced.clone());
        follow_frames(&video.paintable, &shared);
        let refusals = follow_refusals(&shared);
        Ok(Self {
            refusals,
            play: Some(play),
            attribution,
            fence: Cell::new(0),
            fenced,
            teardown: Arc::new(Mutex::new(())),
            dismantled: Cell::new(false),
            video,
            shared,
            subtitle: RefCell::new(None),
            loading_subtitle,
            analyzer,
            trails: Cell::new(true),
            overlay,
        })
    }

    fn play(&self) -> &gst_play::Play {
        self.play
            .as_ref()
            .expect("GstPlay is held until the backend drops")
    }

    /// The effect's trails as [`Self::set_visualization_trails`] last set
    /// them: only a scope has any.
    fn apply_trails(&self) {
        let trails = self.trails.get();
        self.shared
            .queue
            .run(move |play| apply_trails(play, trails));
    }

    /// GstPlay opens `uri`, with `subtitle` beside it.
    fn open(&self, uri: &str, subtitle: Option<&Path>) {
        let subtitle_uri = subtitle.map(file_uri);
        self.shared.external.attach(subtitle_uri.clone(), false);
        self.overlay.send_replace(SubtitleReadiness::None);
        // GstPlay clears the last one itself as it takes the URI.
        self.loading_subtitle.expect(uri, subtitle_uri);
        self.subtitle.replace(subtitle.map(Path::to_path_buf));
        let load = self.shared.commands.borrow().current();
        tracing::debug!(?load, uri, ?subtitle, "GstPlay opens");
        let (attribution, uri, off) =
            (self.attribution.clone(), uri.to_owned(), subtitle.is_some());
        self.shared.queue.run(move |play| {
            // Shown once GstPlay lists it; see [`hand_subtitle`].
            if off {
                tracks::enable_subtitles(play, false);
            }
            // Before GstPlay has it: it may answer at once.
            locked(&attribution).sent(Command::Load(load));
            play.set_uri(Some(&uri));
        });
    }

    /// The external subtitle at `path`, or none: attached now, and handed
    /// to GstPlay ([`hand_subtitle`]) as a command.
    fn give_subtitle(&self, path: Option<&Path>) {
        let uri = path.map(file_uri);
        self.shared.external.attach(uri.clone(), true);
        self.overlay.send_replace(SubtitleReadiness::None);
        self.subtitle.replace(path.map(Path::to_path_buf));
        self.shared
            .queue
            .run(move |play| hand_subtitle(play, uri.as_deref()));
    }

    /// Retires the load: its reads end now, its subtitle's held buffers
    /// go, nothing it says is told but its stop, and GstPlay stops.
    fn quiesce(&self) {
        if let Some(published) = self.shared.published.borrow().as_ref() {
            published.retire();
        }
        // A file's errors from here on are the last item's.
        self.shared.file.replace(None);
        let (load, intent, seek) = {
            let commands = self.shared.commands.borrow();
            (
                commands.active(),
                commands.intent(),
                commands.pending_seek(),
            )
        };
        if self.shared.commands.borrow_mut().retire() {
            tracing::debug!(?load, ?intent, ?seek, "the load is retired");
        }
        self.shared.external.attach(None, false);
        self.shared.queue.run(|play| play.stop());
    }

    /// playbin3 itself, for a test's probes.
    #[cfg(test)]
    pub fn element(&self) -> gst::Element {
        self.play().pipeline()
    }

    /// The video sink, for a test's probes.
    #[cfg(test)]
    pub fn video(&self) -> &VideoSink {
        &self.video
    }
}

#[cfg(test)]
impl crate::playback_backend::EngineProbes for SpoolframeGst {
    /// The URI GstPlay reads the reader by.
    fn playback_uri(&self) -> Option<String> {
        self.shared.published.borrow().as_ref().map(Published::uri)
    }
    /// GstPlay's error `error` from `uri`, as the bus handler hands it on:
    /// for a test to make one as GstPlay would.
    fn native_error(&self, uri: &str, error: &str, marked: Option<(&str, Option<Duration>)>) {
        let load = self.shared.commands.borrow().current();
        self.shared.heard(
            load,
            Native::Error {
                uri: uri.to_owned(),
                error: error.to_owned(),
                marked: marked.map(|(name, at)| (name.to_owned(), at)),
            },
        );
    }
    /// Whether an error from `uri` would be told.
    fn accepts_error(&self, uri: &str) -> bool {
        self.shared.accepts_error(uri)
    }
    fn visualization_active(&self) -> bool {
        self.shared.visualization_active.get()
    }
    /// Whether GstPlay has an external subtitle.
    fn has_subtitle(&self) -> bool {
        self.subtitle.borrow().is_some()
    }
    fn paused(&self) -> bool {
        use gst::prelude::*;
        SpoolframeGst::element(self).current_state() == gst::State::Paused
    }
    fn native_state(&self) -> String {
        use gst::prelude::*;
        format!("{:?}", SpoolframeGst::element(self).current_state())
    }
    fn on_seek(&self, seen: Box<dyn Fn() + Send + Sync>) {
        crate::playback_backend::on_seek_upstream_of(&SpoolframeGst::video(self).gtk, seen);
    }
    fn playbin3(&self) -> Option<gst::Element> {
        Some(SpoolframeGst::element(self))
    }
}

impl PlaybackBackend for SpoolframeGst {
    fn paintable(&self) -> gtk::gdk::Paintable {
        self.video.paintable.clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            visualization: VisualizationCapabilities {
                measurements: self.analyzer.is_some(),
                // Every effect offered is a scope (see `plugins`).
                effects: visualization::plugins()
                    .into_iter()
                    .map(|(id, label)| VisualizationEffect {
                        id,
                        label,
                        trails: true,
                    })
                    .collect(),
            },
            // playsink's subtitleoverlay takes a subtitle only as video
            // reaches it (see `follow_overlay`).
            subtitle_needs_flow: true,
        }
    }

    fn subscribe(&self, listener: BackendListener) {
        self.shared.listeners.subscribe(listener);
    }

    /// Stops what plays and opens the request in its place, with its
    /// subtitle beside it. The subtitle is handed over while stopped: any
    /// subtitle change on a running pipeline makes GstPlay restart and
    /// seek back, which a converted stream cannot do, so even clearing an
    /// unset one mid-play stalled it. One already given is given again,
    /// as a new URI may not keep it. A file (a download, PX-38) needs no
    /// reader; its subtitles are its own streams.
    fn load(&self, request: LoadRequest) -> LoadId {
        self.quiesce();
        let load = self.shared.commands.borrow_mut().load();
        self.shared.kind.set(request.kind);
        self.shared.pictured.set(false);
        // Opened at its start: a resume is sought when the controller
        // says, after the subtitle overlay draws (`subtitle_needs_flow`).
        tracing::debug!(?load, resume = ?request.start, "load");
        match request.source {
            MediaSource::Reader(reader) => {
                let published = Published::boxed(reader);
                self.open(&published.uri(), request.external_subtitle.as_deref());
                self.shared.published.replace(Some(published));
            }
            MediaSource::File(uri) => {
                // The last reader goes: nothing reads it now.
                self.shared.published.replace(None);
                self.open(&uri, request.external_subtitle.as_deref());
                self.shared.file.replace(Some(uri));
            }
        }
        load
    }

    fn current_load(&self) -> LoadId {
        self.shared.commands.borrow().current()
    }

    /// Plays the load; with none (stopped), sends nothing: GstPlay would
    /// play the retired load's URI again.
    fn play(&self) {
        if self.shared.commands.borrow_mut().play() {
            self.shared.queue.run(|play| play.play());
        } else {
            tracing::debug!("asked to play with no load");
        }
    }

    fn pause(&self) {
        if self.shared.commands.borrow_mut().pause() {
            self.shared.queue.run(|play| play.pause());
        } else {
            tracing::debug!("asked to pause with no load");
        }
    }

    fn seek(&self, to: Duration) {
        let Some(seek) = self.shared.commands.borrow_mut().seek(to) else {
            return tracing::debug!(?to, "asked to seek with no load");
        };
        tracing::debug!(seek = seek.id, ?to, "seeks");
        let to = gst::ClockTime::from_nseconds(to.as_nanos() as u64);
        self.shared.queue.run(move |play| play.seek(to));
    }

    fn stop(&self) {
        self.quiesce();
    }

    /// Retires the reads at once, then is done once GstPlay answers a
    /// fence sent after the stop (see [`lifecycle`]): a `Stopped` already
    /// seen, or one from a stop before, is not this one's. GTK is not
    /// blocked meanwhile. The fence is the URI GstPlay has, set again:
    /// GstPlay answers it only after the stop has run.
    fn stop_and_wait(&self) -> Waiting {
        let observed = self.shared.commands.borrow().observed_state();
        self.quiesce();
        // A Stopped seen already says nothing of this stop: fenced still.
        tracing::debug!(?observed, "stops and waits");
        if self.shared.commands.borrow().current() == LoadId::default() {
            // Never loaded: nothing to stop.
            return Box::pin(std::future::ready(Ok(())));
        }
        let fence = self.fence.get() + 1;
        self.fence.set(fence);
        let (attribution, fenced) = (self.attribution.clone(), self.fenced.clone());
        self.shared.queue.run(move |play| match play.uri() {
            Some(uri) => {
                locked(&attribution).sent(Command::Fence(fence));
                play.set_uri(Some(&uri));
            }
            // Its URI is GstPlay's by now; without one there is no stop to
            // wait for.
            None => {
                fenced.send_replace(fence);
            }
        });
        let mut fenced = self.fenced.subscribe();
        Box::pin(async move {
            match fenced.wait_for(|answered| *answered >= fence).await {
                Ok(_) => Ok(()),
                Err(_) => Err(BackendError::media(
                    "GstPlay went before it said it had stopped",
                )),
            }
        })
    }

    /// Down to NULL, not just stopped, so the sink lets go of its GL
    /// context and the pipeline of its threads now rather than whenever
    /// the last reference goes; after the commands sent before it, off the
    /// main thread (see the module docs). Once: a second call has nothing
    /// to let go of.
    fn dismantle(&self) -> Option<tokio::task::JoinHandle<()>> {
        if self.dismantled.replace(true) {
            return None;
        }
        self.quiesce();
        let (sink, teardown) = (self.video.gtk.clone(), self.teardown.clone());
        let (done, dismantled) = tokio::sync::oneshot::channel();
        self.shared.queue.run(move |play| {
            {
                let _turn = locked(&teardown);
                let pipeline = play.pipeline().set_state(gst::State::Null);
                let sink = sink.set_state(gst::State::Null);
                if let Err(error) = pipeline.and(sink) {
                    tracing::warn!(%error, "GstPlay's pipeline would not go to NULL");
                }
            }
            let _ = done.send(());
        });
        Some(relm4::spawn(async move {
            if dismantled.await.is_err() {
                tracing::warn!("GstPlay's commands ended before the dismantle ran");
            }
        }))
    }

    fn position(&self) -> Option<Duration> {
        self.play().position().map(|p| self.shared.film_time(p))
    }

    fn duration(&self) -> Option<Duration> {
        self.play()
            .duration()
            .map(|d| Duration::from_nanos(d.nseconds()))
    }

    fn volume(&self) -> f64 {
        self.shared.volume.get()
    }

    fn set_volume(&self, volume: f64) {
        self.shared.volume.set(volume);
        self.shared.queue.run(move |play| play.set_volume(volume));
    }

    fn is_muted(&self) -> bool {
        self.shared.muted.get()
    }

    fn set_muted(&self, muted: bool) {
        self.shared.muted.set(muted);
        self.shared.queue.run(move |play| play.set_mute(muted));
    }

    /// Picks the track now, among those GstPlay lists, and has GstPlay
    /// play it after the commands before ([`commands`]): what it plays
    /// says so once it has. GstPlay refusing it is told
    /// ([`BackendEvent::PickRefused`]).
    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError> {
        let id = tracks::resolve_audio(self.play(), from, position)
            .map_err(|e| BackendError::media(e.to_string()))?;
        let (load, refusals) = (self.current_load(), self.refusals.clone());
        self.shared.queue.run(move |play| {
            if let Err(error) = tracks::apply_audio(play, &id) {
                tracing::warn!(stream = id, %error, "GstPlay refused the audio");
                let _ = refusals.send((load, Refused::Audio));
            }
        });
        Ok(())
    }

    /// As [`Self::select_audio`]; refused, nothing changes
    /// ([`tracks::apply_subtitle`]), and whether a subtitle shows is told.
    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError> {
        let id = tracks::resolve_subtitle(self.play(), from, position)
            .map_err(|e| BackendError::media(e.to_string()))?;
        let (external, seekable) = (self.shared.external.clone(), from.seekable);
        let (load, refusals) = (self.current_load(), self.refusals.clone());
        self.shared.queue.run(move |play| {
            if tracks::apply_subtitle(play, id.as_deref(), seekable, &external).is_err() {
                let shown = tracks::text_enabled(play);
                let _ = refusals.send((load, Refused::Subtitle { shown }));
            }
        });
        Ok(())
    }

    fn current_audio(&self) -> Option<TrackId> {
        tracks::current_audio(self.play())
    }

    fn current_subtitle(&self) -> Option<TrackId> {
        tracks::current_subtitle(self.play())
    }

    /// Hands GstPlay an external subtitle mid-play, on, or takes it away.
    /// Only for a stream that can seek: GstPlay restarts and seeks back.
    fn set_external_subtitle(&self, path: Option<&Path>) {
        if self.subtitle.borrow().as_deref() != path {
            self.give_subtitle(path);
        }
    }

    /// Shows the external subtitle once GstPlay lists it in `info`, as it
    /// does not pick it itself (see [`external_subtitle`]): picked by a
    /// command, for the attachment `info` lists. Whether it is to be shown;
    /// GstPlay refusing it is told ([`BackendEvent::PickRefused`]), and it
    /// is tried again at the next listing.
    fn show_external_subtitle(&self, info: &MediaInfo) -> bool {
        if self.subtitle.borrow().is_none() {
            return false;
        }
        let Some(showable) = self.shared.external.showable(info) else {
            return false;
        };
        let external = self.shared.external.clone();
        let (load, refusals) = (self.current_load(), self.refusals.clone());
        self.shared.queue.run(move |play| {
            // Not shown, and not picked: GstPlay refused it. One picked but
            // not shown was replaced meanwhile, which is no refusal.
            if !show_external(&external, play, &showable)
                && tracks::current_subtitle(play).map(|t| t.0) != Some(showable.stream)
            {
                let shown = tracks::text_enabled(play);
                let _ = refusals.send((load, Refused::Subtitle { shown }));
            }
        });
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

    /// The decoders of the streams GstPlay plays, video first; one left
    /// from before a switch, or with no stream yet, is not shown
    /// ([`diagnostics::active`]).
    fn decoders(&self) -> Vec<Decoder> {
        let play = self.play();
        let selected: Vec<String> = [tracks::current_video(play), tracks::current_audio(play)]
            .into_iter()
            .flatten()
            .map(|TrackId(id)| id)
            .collect();
        diagnostics::active(diagnostics::running_decoders(&play.pipeline()), &selected)
    }

    /// The sink's (its frames are the load's: GstPlay takes the pipeline
    /// through READY for each, where the sink starts counting again), and
    /// the load's commands and subtitle in a line.
    fn diagnostics(&self) -> PlaybackDiagnostics {
        let sink = diagnostics::video_diagnostics(&self.video);
        let commands = self.shared.commands.borrow().describe();
        let state = match self.shared.external.describe() {
            Some(subtitle) => format!("{commands} · {subtitle}"),
            None => commands,
        };
        PlaybackDiagnostics {
            engine: Some(super::Engine::SpoolframeGst.label()),
            state: Some(state),
            ..sink
        }
    }

    fn set_visualization(&self, id: Option<&str>) -> Result<(), BackendError> {
        let failed = |e: glib::BoolError| BackendError {
            category: ErrorCategory::Visualization,
            message: e.to_string(),
        };
        // Construct and validate the replacement before touching the active
        // visualizer, so an unavailable plugin cannot stop the music.
        let visualizer = id
            .map(visualization::gst_visualizer)
            .transpose()
            .map_err(failed)?;
        let enabled = id.is_some();
        self.shared.queue.run(move |play| {
            if let Some(visualizer) = visualizer {
                play.set_visualization_enabled(false);
                play.pipeline().set_property("vis-plugin", &visualizer);
            }
            play.set_visualization_enabled(enabled);
        });
        self.shared.visualization_active.set(id.is_some());
        if id.is_some() {
            self.apply_trails();
        }
        Ok(())
    }

    fn set_visualization_trails(&self, enabled: bool) {
        self.trails.set(enabled);
        self.apply_trails();
    }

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

impl Drop for SpoolframeGst {
    fn drop(&mut self) {
        if let Some(play) = self.play.take() {
            // Nothing more is heard: the handler holds the channel to the
            // main loop, whose reader then ends, and the fences' sender,
            // whose waiters are then told no answer comes.
            play.message_bus().unset_sync_handler();
            // The subtitle's source is held no more.
            self.shared.external.attach(None, false);
            // NULL after the commands sent before; after a dismantle's
            // NULL, never beside it.
            let teardown = self.teardown.clone();
            self.shared.queue.run(move |play| {
                let _turn = locked(&teardown);
                let _ = play.pipeline().set_state(gst::State::Null);
            });
            // Not the last reference: the commands' thread holds GstPlay
            // until the queue goes with the shared state, after this, and
            // GstPlay's dispose, which joins its thread, runs there and
            // never on the main thread (see the module docs).
            drop(play);
        }
    }
}

/// GstPlay's messages, told as [`BackendEvent`]s. Each is read where
/// GstPlay posts it, marked with the load it is about, and put down to
/// plain data ([`lifecycle`]); the main loop tells it, or drops it as a
/// retired load's. A fence's answer is told to the stop waiting on it.
fn connect(
    play: &gst_play::Play,
    shared: &Rc<Shared>,
    attribution: Arc<Mutex<Attribution>>,
    fenced: Arc<tokio::sync::watch::Sender<u64>>,
) {
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    play.message_bus().set_sync_handler(move |_, message| {
        let Ok(message) = gst_play::PlayMessage::parse(message) else {
            return gst::BusSyncReply::Drop;
        };
        // Held only to read or move on: GstPlay is never called under it.
        let load = {
            let mut attribution = locked(&attribution);
            if let gst_play::PlayMessage::UriLoaded(_) = message {
                let answered = attribution.uri_loaded();
                tracing::debug!(?answered, "GstPlay loaded its URI");
                if let Some(Command::Fence(fence)) = answered {
                    fenced.send_replace(fence);
                }
                return gst::BusSyncReply::Drop;
            }
            attribution.native()
        };
        if let Some(native) = lifecycle::native(load, &message) {
            let _ = send.send((load, native));
        }
        // Read here, so nothing is left on the bus.
        gst::BusSyncReply::Drop
    });
    let weak = Rc::downgrade(shared);
    glib::spawn_future_local(async move {
        while let Some((load, native)) = receive.recv().await {
            let Some(shared) = weak.upgrade() else {
                break;
            };
            shared.heard(load, native);
        }
    });
}

/// Tells the picks GstPlay refused on the commands' thread, on the main
/// loop, while their load is current.
fn follow_refusals(shared: &Rc<Shared>) -> Refusals {
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let weak = Rc::downgrade(shared);
    glib::spawn_future_local(async move {
        while let Some((load, refused)) = receive.recv().await {
            let Some(shared) = weak.upgrade() else { break };
            if shared.commands.borrow().current() == load {
                shared.tell(&BackendEvent::PickRefused(load, refused));
            }
        }
    });
    send
}

/// Marks the load whose frames reach the video sink, as GstPlay's thread
/// says whose the pipeline is ([`lifecycle`]): a load's pipeline streams
/// only after its URI is loaded, the last one's stopped by then. Marked as
/// the frame reaches the sink, before the sink hands it to GTK.
fn follow_sink(
    sink: &gst::Element,
    attribution: &Arc<Mutex<Attribution>>,
    framed: &Arc<Mutex<Option<LoadId>>>,
) {
    let pad = sink.static_pad("sink").expect("a sink has a sink pad");
    let attribution = Arc::downgrade(attribution);
    let framed = Arc::downgrade(framed);
    let flushed = std::sync::atomic::AtomicBool::new(false);
    let probe = gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_FLUSH;
    pad.add_probe(probe, move |_, info| {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(gst::PadProbeData::Event(event)) = &info.data {
            if event.type_() == gst::EventType::FlushStop {
                flushed.store(true, Relaxed);
            }
            return gst::PadProbeReturn::Ok;
        }
        if flushed.swap(false, Relaxed)
            && let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
        {
            tracing::debug!(pts = ?buffer.pts(), "the first frame after a flush (a seek) reached the sink");
        }
        let (Some(attribution), Some(framed)) = (attribution.upgrade(), framed.upgrade()) else {
            return gst::PadProbeReturn::Remove;
        };
        let load = locked(&attribution)
            .native();
        let mut framed = locked(&framed);
        if *framed != Some(load) {
            tracing::debug!(?load, "the load's first frame reached the sink");
            *framed = Some(load);
        }
        gst::PadProbeReturn::Ok
    });
}

/// Sets the subtitle in `slot` as playbin3's suburi the moment GstPlay
/// clears the last one, as it takes a new URI (`set_uri_internal`): after
/// the URI, before the load opens, so uridecodebin3 puts both in the same
/// play item.
///
/// Not GstPlay's subtitle setter: it seeks the new load to GstPlay's last
/// position, which it never resets (a next film started where the last
/// one was). Not at source-setup either, as before: from READY (any load
/// after the first, within GstPlay's READY timeout) the play item is
/// already active there, and uridecodebin3 put the subtitle in a new item
/// that never played. Nothing is set to clear one: GstPlay's own clear
/// does that, and an empty suburi set at source-setup once left the next
/// item at EOS without its EOS message.
fn set_subtitle_as_it_opens(playbin: &gst::Element, slot: &LoadingSubtitles) {
    let slot = slot.clone();
    playbin.connect_notify(Some("suburi"), move |playbin, _| {
        if playbin.property::<Option<String>>("suburi").is_some() {
            return;
        }
        let uri = playbin.property::<Option<String>>("uri");
        if let Some(subtitle) = slot.take(uri.as_deref()) {
            playbin.set_property("suburi", Some(subtitle.as_str()));
        }
    });
}

/// The subtitles loads open with, for [`set_subtitle_as_it_opens`], by the
/// URI each load opens: GstPlay may not have taken one load's URI when
/// the next is sent, and a clear of the suburi (a fence's too) is not
/// tied to a load otherwise.
#[derive(Clone, Default)]
struct LoadingSubtitles(Arc<Mutex<Vec<Opening>>>);

/// A load's URI, and the subtitle it opens with, if any.
type Opening = (String, Option<String>);

impl LoadingSubtitles {
    /// The load of `uri` opens with `subtitle`, or with none: one entry
    /// for each load, in the order sent, so two loads of one file each
    /// open with their own.
    fn expect(&self, uri: &str, subtitle: Option<String>) {
        locked(&self.0).push((uri.to_owned(), subtitle));
    }

    /// The subtitle of the first load of `uri` still waiting, GstPlay
    /// taking it now. Loads sent before it go too: GstPlay opens them in
    /// order, so one it passed over never opens.
    fn take(&self, uri: Option<&str>) -> Option<String> {
        let mut waiting = locked(&self.0);
        let at = waiting
            .iter()
            .position(|(for_uri, _)| Some(for_uri.as_str()) == uri)?;
        waiting
            .drain(..=at)
            .next_back()
            .and_then(|(_, subtitle)| subtitle)
    }
}

/// The load's first picture, told once a load: the first time GTK is told
/// the paintable changed once a frame of the load has reached the sink
/// ([`follow_sink`]). The paintable alone changes for other reasons too
/// (the last load's frames still queued, a stop clearing it). A draw of
/// the last load's frame still queued when the new load's first frame
/// reaches the sink would be taken for the new one's: the main loop draws
/// a queued frame long before a new load prerolls (GstPlay stops the old
/// pipeline, opens the new one and prerolls it first), but nothing orders
/// the two.
fn follow_frames(paintable: &gtk::gdk::Paintable, shared: &Rc<Shared>) {
    let weak = Rc::downgrade(shared);
    gtk::prelude::PaintableExt::connect_invalidate_contents(paintable, move |_| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let Some(load) = shared.commands.borrow().active() else {
            return;
        };
        let framed = *locked(&shared.framed);
        if framed == Some(load) && !shared.pictured.replace(true) {
            shared.tell(&BackendEvent::FirstFrame(load));
        }
    });
}

/// Hands GstPlay `uri` as its external subtitle mid-play, or takes it
/// away. GstPlay restarts and seeks back.
///
/// Subtitles are off until [`show_external`] picks it: kept on,
/// GstPlay's restart for it shows the file's own subtitle first, and
/// decodebin3 moves its text output from a sparse stream to another only
/// on that stream's next buffer, which may not come for minutes.
fn hand_subtitle(play: &gst_play::Play, uri: Option<&str>) {
    tracks::enable_subtitles(play, false);
    play.set_subtitle_uri(uri);
}

/// The trails of the effect shown, as `trails` says: only a scope has any.
fn apply_trails(play: &gst_play::Play, trails: bool) {
    let Some(plugin) = play
        .pipeline()
        .property::<Option<gst::Element>>("vis-plugin")
    else {
        return;
    };
    let effect = plugin
        .downcast::<gst::Bin>()
        .ok()
        .and_then(|bin| bin.by_name("effect"));
    if let Some(effect) = effect
        && effect.find_property("shader").is_some()
    {
        let shader = if trails { "fade" } else { "none" };
        effect.set_property_from_str("shader", shader);
    }
}

/// [`follow_overlay`] for the external subtitle alone, as attached now:
/// what reaches an overlay for another stream (the file's own subtitles)
/// or for a subtitle since replaced says nothing of it.
///
/// What it tells is what the overlay shows, no more: its format reached
/// the overlay ([`SubtitleReadiness::Pending`]), then its segment, which
/// gets through only once the overlay has rebuilt itself for it
/// ([`SubtitleReadiness::Rendering`]). Not that a cue was drawn on a frame:
/// the overlay does not say so.
///
/// [`follow_overlay`]: super::gst_common::subtitle_style::follow_overlay
fn follow_external_overlay(
    pipeline: &gst::Element,
    state: &std::sync::Arc<tokio::sync::watch::Sender<SubtitleReadiness>>,
    external: &ExternalSubtitle,
) {
    let state = std::sync::Arc::downgrade(state);
    let external = external.clone();
    subtitle_style::on_subtitle_overlay(pipeline, move |pad| {
        let (state, external) = (state.clone(), external.clone());
        // The stream on the overlay's input now.
        let stream = Mutex::new(None::<String>);
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else {
                return gst::PadProbeReturn::Ok;
            };
            if let gst::EventView::StreamStart(start) = event.view() {
                *locked(&stream) = Some(start.stream_id().to_owned());
                return gst::PadProbeReturn::Ok;
            }
            let Some(now) = subtitle_style::readiness_of(event) else {
                return gst::PadProbeReturn::Ok;
            };
            let stream = locked(&stream).clone();
            let ours = stream
                .as_deref()
                .is_some_and(|stream| external.is_current_stream(stream));
            tracing::debug!(
                generation = external.generation(),
                ?stream,
                ours,
                ?now,
                "the subtitle overlay's input"
            );
            if ours && let Some(state) = state.upgrade() {
                state.send_replace(now);
            }
            gst::PadProbeReturn::Ok
        });
    });
}

/// Picks `showable` in GstPlay and lets the external subtitle's buffers
/// through, if its attachment is still the one given.
fn show_external(external: &ExternalSubtitle, play: &gst_play::Play, showable: &Showable) -> bool {
    external.pick_and_pass(showable, |id| {
        let current = || {
            play.current_subtitle_track()
                .map(|t| gst_play::prelude::PlayStreamInfoExt::stream_id(&t).to_string())
        };
        if current().as_deref() != Some(id) {
            // Picked while subtitles are off, GstPlay's selection does
            // not change yet and it reports that as a failure: what it
            // shows once on is what counts.
            let _ = play.set_subtitle_track_id(Some(id));
            tracks::enable_subtitles(play, true);
            if current().as_deref() != Some(id) {
                tracing::warn!(stream = %id, "GstPlay would not pick the external subtitle");
                return false;
            }
        }
        true
    })
}

/// GstPlay plays again. An external subtitle shown mid-play is read from where
/// playback is, once: GstPlay restarts for it and seeks the media
/// back before it is picked, and that seek does not reach it, so it
/// was read from its start. Its first, long past cues came, and none
/// after until the next seek (a retimed subtitle, Banshee S3E9 sixteen
/// minutes in).
///
/// The seek waits until the subtitle is drawn: GstPlay may say it plays
/// before playsink has rebuilt itself for the subtitle just picked,
/// and a seek into that rebuild left the pipeline still, no cue drawn
/// and no seek done. Runs on GstPlay's command thread (or a test's),
/// which it holds for at most [`external_subtitle::DRAWN_WAIT`].
fn external_playing(external: &ExternalSubtitle, play: &gst_play::Play) {
    if !external.take_reread() {
        return;
    }
    if !external.wait_drawn(external_subtitle::DRAWN_WAIT) {
        tracing::debug!(
            wait = ?external_subtitle::DRAWN_WAIT,
            "the external subtitle is not drawn yet; read again anyway"
        );
    }
    if let Some(at) = play.position() {
        tracing::debug!(?at, "the external subtitle is read again from here");
        play.seek(at);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// The shared conformance cases ([`crate::playback_backend::conformance`])
    /// on a SpoolframeGst backend of their own, each on the clip GstPlay's track
    /// tests write.
    macro_rules! conformance {
        ($($case:ident),* $(,)?) => {$(
            #[test]
            #[ignore = "needs a display for gtk4paintablesink"]
            fn $case() {
                gtk::init().unwrap();
                init().unwrap();
                let dir = spoolframe_linux_core::testing::TestDir::new_blocking(
                    concat!("spoolframe-conformance-", stringify!($case)),
                );
                let clip = dir.join("clip.mkv");
                super::super::gst_common::tests::clip(&clip);
                let backend = SpoolframeGst::new().unwrap();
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

    /// A backend's shared state alone, reading `file`, for what GstPlay's
    /// thread hands the main loop; and what it tells.
    fn shared_reading(file: &str) -> (Shared, Rc<RefCell<Vec<String>>>) {
        gst::init().unwrap();
        let shared = Shared {
            listeners: Listeners::default(),
            commands: RefCell::new(Coordinator::default()),
            kind: Cell::new(MediaKind::Video),
            pictured: Cell::new(false),
            framed: Default::default(),
            published: RefCell::new(None),
            file: RefCell::new(Some(file.to_owned())),
            external: ExternalSubtitle::default(),
            visualization_active: Cell::new(false),
            offset: StreamOffset::default(),
            queue: Commands::start(gst_play::Play::new(None::<gst_play::PlayVideoRenderer>))
                .unwrap(),
            volume: Cell::new(1.0),
            muted: Cell::new(false),
        };
        let told = Rc::new(RefCell::new(Vec::new()));
        let kept = told.clone();
        shared
            .listeners
            .subscribe(Box::new(move |event: &BackendEvent| {
                kept.borrow_mut().push(format!("{event:?}"));
                true
            }));
        (shared, told)
    }

    /// Two loads with subtitles sent before GstPlay takes the first URI
    /// each open with their own subtitle: the slot was one for whatever
    /// load came next, so the first took the second's subtitle, and the
    /// second opened with none. GstPlay's own steps, as it takes a URI,
    /// are played here on a bare playbin3: the URI, then the suburi
    /// cleared.
    #[test]
    fn each_load_opens_with_its_own_subtitle_however_many_wait() {
        gst::init().unwrap();
        let playbin = gst::ElementFactory::make("playbin3").build().unwrap();
        let slot = LoadingSubtitles::default();
        set_subtitle_as_it_opens(&playbin, &slot);
        slot.expect("file:///a.mkv", Some("file:///a.srt".to_owned()));
        slot.expect("file:///b.mkv", Some("file:///b.srt".to_owned()));
        let take = |uri: &str| {
            playbin.set_property("uri", uri);
            playbin.set_property("suburi", None::<&str>);
            playbin.property::<Option<String>>("suburi")
        };
        assert_eq!(
            [take("file:///a.mkv"), take("file:///b.mkv")],
            [
                Some("file:///a.srt".to_owned()),
                Some("file:///b.srt".to_owned())
            ]
        );
    }

    /// Two loads of one file waiting at once (a reload with a retimed
    /// subtitle; one with none, then one with) each open with their own:
    /// the second's no longer takes the first's place, for the first to
    /// open with.
    #[test]
    fn two_loads_of_one_file_open_each_with_its_own_subtitle() {
        gst::init().unwrap();
        let playbin = gst::ElementFactory::make("playbin3").build().unwrap();
        let slot = LoadingSubtitles::default();
        set_subtitle_as_it_opens(&playbin, &slot);
        let take = || {
            playbin.set_property("uri", "file:///a.mkv");
            playbin.set_property("suburi", None::<&str>);
            playbin.property::<Option<String>>("suburi")
        };
        slot.expect("file:///a.mkv", Some("file:///old.srt".to_owned()));
        slot.expect("file:///a.mkv", Some("file:///new.srt".to_owned()));
        let retimed = [take(), take()];
        slot.expect("file:///a.mkv", None);
        slot.expect("file:///a.mkv", Some("file:///a.srt".to_owned()));
        let given = [take(), take()];
        assert_eq!(
            (retimed, given),
            (
                [
                    Some("file:///old.srt".to_owned()),
                    Some("file:///new.srt".to_owned())
                ],
                [None, Some("file:///a.srt".to_owned())]
            )
        );
    }

    fn info_of(load: LoadId) -> MediaInfo {
        MediaInfo {
            load,
            seekable: true,
            duration: None,
            video: Vec::new(),
            audio: Vec::new(),
            subtitles: Vec::new(),
        }
    }

    /// A → B of the same file: what GstPlay said of A reaches the main
    /// loop after B is loaded, and none of it is told. Its error names the
    /// very URI B reads, so the URI alone could not tell it apart.
    #[test]
    fn the_last_loads_late_messages_are_not_told_after_a_reload_of_the_same_file() {
        let file = "file:///films/episode.mkv";
        let (shared, told) = shared_reading(file);
        let a = shared.commands.borrow_mut().load();
        shared.commands.borrow_mut().retire();
        shared.commands.borrow_mut().load();
        let late = [
            Native::Ended,
            Native::Position(gst::ClockTime::from_seconds(40)),
            Native::SeekDone(gst::ClockTime::from_seconds(40)),
            Native::MediaInfo(info_of(a)),
            Native::State(gst_play::PlayState::Stopped),
            Native::Duration(Some(Duration::from_secs(60))),
            Native::Buffering(10),
            Native::Error {
                uri: file.to_owned(),
                error: "Internal data stream error.".to_owned(),
                marked: None,
            },
        ];
        for native in late {
            shared.heard(a, native);
        }
        assert_eq!(*told.borrow(), Vec::<String>::new());
    }

    /// The volume and the mute are the engine's, whichever load said so.
    #[test]
    fn the_volume_is_told_whichever_load_said_so() {
        let (shared, told) = shared_reading("file:///a.mkv");
        let a = shared.commands.borrow_mut().load();
        shared.commands.borrow_mut().load();
        shared.heard(a, Native::Volume(0.5));
        shared.heard(a, Native::Muted(true));
        assert_eq!(*told.borrow(), ["Volume(0.5)", "Muted(true)"]);
    }

    /// The current load's messages are told as its own, its position in
    /// film time.
    #[test]
    fn the_current_loads_messages_are_told_as_its_own() {
        let (shared, told) = shared_reading("file:///a.mkv");
        let a = shared.commands.borrow_mut().load();
        shared.heard(a, Native::Position(gst::ClockTime::from_seconds(3)));
        shared.heard(a, Native::Ended);
        assert_eq!(
            *told.borrow(),
            [format!("Position({a:?}, 3s)"), format!("Ended({a:?})")]
        );
    }

    /// Stopped, a load tells that it stopped, and nothing else it says:
    /// not a late end, which would move the queue on.
    #[test]
    fn a_stopped_load_tells_its_stop_and_not_its_late_end() {
        let (shared, told) = shared_reading("file:///a.mkv");
        let a = shared.commands.borrow_mut().load();
        shared.commands.borrow_mut().retire();
        shared.heard(a, Native::Ended);
        shared.heard(a, Native::State(gst_play::PlayState::Stopped));
        assert_eq!(*told.borrow(), [format!("State({a:?}, Stopped)")]);
    }

    /// A reader with no bytes for anyone. Each read waits until it is
    /// flushed, or, `deaf`, that long whatever flushing says (a read held
    /// up where flushing does not reach); `reading` says while one is
    /// under way.
    struct Stuck {
        flushing: Mutex<bool>,
        changed: std::sync::Condvar,
        deaf: Option<Duration>,
        reading: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Stuck {
        fn new(deaf: Option<Duration>) -> (Self, Arc<std::sync::atomic::AtomicBool>) {
            let reading = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stuck = Self {
                flushing: Mutex::new(false),
                changed: std::sync::Condvar::new(),
                deaf,
                reading: reading.clone(),
            };
            (stuck, reading)
        }
    }

    impl reader::ByteSource for Stuck {
        fn read_reporting(
            &self,
            _: u64,
            _: u64,
            _: &mut dyn FnMut(u8),
        ) -> Result<Vec<u8>, reader::ReadError> {
            use std::sync::atomic::Ordering::SeqCst;
            self.reading.store(true, SeqCst);
            match self.deaf {
                Some(deaf) => std::thread::sleep(deaf),
                None => {
                    let flushing = self.flushing.lock().unwrap();
                    let _flushing = self.changed.wait_while(flushing, |f| !*f).unwrap();
                }
            }
            self.reading.store(false, SeqCst);
            Err(reader::ReadError::Flushing)
        }
        fn set_flushing(&self, flushing: bool) {
            *self.flushing.lock().unwrap() = flushing;
            self.changed.notify_all();
        }
        fn size(&self) -> Option<u64> {
            Some(1 << 20)
        }
        fn status(&self) -> reader::Status {
            reader::Status {
                ready_bytes: 0,
                ready: None,
                target: None,
                in_flight: 1,
                throughput: None,
            }
        }
    }

    fn file_request(clip: &Path) -> LoadRequest {
        LoadRequest {
            source: MediaSource::File(file_uri(clip)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        }
    }

    fn stuck_request(stuck: Stuck) -> LoadRequest {
        LoadRequest {
            source: MediaSource::Reader(Box::new(stuck)),
            kind: MediaKind::Video,
            external_subtitle: None,
            start: None,
        }
    }

    /// A display, GStreamer, the backend and the clip the conformance
    /// cases play, in a directory named for the test.
    fn backend_and_clip(
        name: &str,
    ) -> (
        SpoolframeGst,
        spoolframe_linux_core::testing::TestDir,
        PathBuf,
    ) {
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(name);
        let clip = dir.join("clip.mkv");
        super::super::gst_common::tests::clip(&clip);
        (SpoolframeGst::new().unwrap(), dir, clip)
    }

    /// Waits for `future` on the main loop, at most ten seconds; `None`
    /// if it did not end by then.
    fn within_ten_seconds<T>(future: impl std::future::Future<Output = T>) -> Option<T> {
        glib::MainContext::default()
            .block_on(glib::future_with_timeout(Duration::from_secs(10), future))
            .ok()
    }

    fn is_reading(reading: &std::sync::atomic::AtomicBool) -> bool {
        reading.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A → B of the same file, with A's last positions, its end and its
    /// last frames still waiting for GTK as B is loaded (the main loop
    /// was busy while A played out): none of it is told, nor taken for
    /// B's first picture, which comes only once a frame of B's has
    /// reached the sink. On the code before load-scoped events, A's late
    /// position was told after B was asked for, and B's first picture
    /// before any frame of B's reached the sink.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_reload_of_the_same_file_tells_nothing_of_the_last_load() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, clip) = backend_and_clip("spoolframe-same-reload");
        let heard = Heard::on(&backend);
        let a = backend.load(file_request(&clip));
        // The trait's: `SpoolframeGst::play` is GstPlay itself.
        PlaybackBackend::play(&backend);
        let moved = heard.wait(Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::Position(_, at) if *at > Duration::from_millis(300)))
                .then_some(())
        });
        assert!(moved.is_some(), "A never played: {:?}", heard.events());
        // GTK is busy while A plays to its end (the clip is two seconds).
        std::thread::sleep(Duration::from_millis(2500));
        // Frames reaching the sink from here on: A's ended.
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let frames = frames.clone();
            backend.video().outer.static_pad("sink").unwrap().add_probe(
                gst::PadProbeType::BUFFER,
                move |_, _| {
                    frames.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    gst::PadProbeReturn::Ok
                },
            );
        }
        heard.clear();
        // B's frames that had reached the sink as its first picture was told.
        let at_first_picture = Rc::new(Cell::new(None));
        {
            let (frames, seen) = (frames.clone(), at_first_picture.clone());
            backend.subscribe(Box::new(move |event| {
                if matches!(event, BackendEvent::FirstFrame(_)) {
                    seen.set(Some(frames.load(std::sync::atomic::Ordering::SeqCst)));
                }
                true
            }));
        }
        let b = backend.load(file_request(&clip));
        PlaybackBackend::play(&backend);
        let pictured = heard.wait(Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::FirstFrame(_)))
                .then_some(())
        });
        let events = heard.events();
        let _ = within_ten_seconds(backend.stop_and_wait());
        assert!(pictured.is_some(), "B never showed a picture: {events:?}");
        let not_bs: Vec<_> = events
            .iter()
            .filter(|e| e.load().is_some_and(|load| load != b))
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            (
                not_bs,
                at_first_picture.get().is_some_and(|n| n > 0),
                a == b
            ),
            (Vec::<String>::new(), true, false),
            "(told after B was asked for that is not B's, B's frame at its first picture, A is B)"
        );
    }

    /// Played after a stop with no load since, nothing plays: GstPlay
    /// would play the stopped load's URI again, a retired reader's or the
    /// last file's.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_play_after_a_stop_does_not_play_the_stopped_load_again() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, clip) = backend_and_clip("spoolframe-play-after-stop");
        let heard = Heard::on(&backend);
        let a = backend.load(file_request(&clip));
        PlaybackBackend::play(&backend);
        let played = heard.wait(Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::Position(_, at) if *at > Duration::from_millis(300)))
                .then_some(())
        });
        assert!(played.is_some(), "it never played");
        backend.stop();
        let stopped = heard.wait(Duration::from_secs(10), |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::State(l, BackendState::Stopped) if *l == a))
                .then_some(())
        });
        heard.clear();
        PlaybackBackend::play(&backend);
        let again = heard.wait(Duration::from_secs(2), |events| {
            events
                .iter()
                .any(|e| {
                    matches!(
                        e,
                        BackendEvent::State(_, BackendState::Playing) | BackendEvent::Position(..)
                    )
                })
                .then_some(())
        });
        let state = backend.element().current_state();
        let _ = within_ten_seconds(backend.stop_and_wait());
        assert_eq!(
            (
                stopped.is_some(),
                again.is_some(),
                state <= gst::State::Ready
            ),
            (true, false, true),
            "(the stop was told, it played again, GstPlay at READY or below): {:?}",
            heard.events()
        );
    }

    /// A stop is done once GstPlay has carried it out: its reader is read
    /// no more. A read held up past the flush keeps GstPlay's stop waiting
    /// for it, and the wait must not end before, as it did on a state of
    /// `Stopped` from before the stop. The main loop is not blocked
    /// meanwhile.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_stop_is_done_once_gstplay_has_stopped_reading() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, _clip) = backend_and_clip("spoolframe-stop-done");
        let heard = Heard::on(&backend);
        let (stuck, reading) = Stuck::new(Some(Duration::from_millis(1500)));
        backend.load(stuck_request(stuck));
        backend.pause();
        let blocked = heard.wait(Duration::from_secs(10), |_| {
            is_reading(&reading).then_some(())
        });
        assert!(blocked.is_some(), "the reader was never read");
        let asked = std::time::Instant::now();
        let stopped = backend.stop_and_wait();
        let returned = asked.elapsed();
        let done = within_ten_seconds(stopped);
        let still_reading = is_reading(&reading);
        assert!(
            returned < Duration::from_millis(500),
            "stopping blocked for {returned:?}"
        );
        assert_eq!(
            (done.map(|d| d.is_ok()), still_reading),
            (Some(true), false),
            "(the stop was done, the reader still read as it was)"
        );
    }

    /// Dropped while a stop waits on it, the backend says the stop was
    /// never seen done, rather than that it was.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_stop_the_backend_did_not_live_to_see_fails() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, _clip) = backend_and_clip("spoolframe-stop-dropped");
        let heard = Heard::on(&backend);
        let (stuck, reading) = Stuck::new(Some(Duration::from_millis(1500)));
        backend.load(stuck_request(stuck));
        backend.pause();
        let blocked = heard.wait(Duration::from_secs(10), |_| {
            is_reading(&reading).then_some(())
        });
        assert!(blocked.is_some(), "the reader was never read");
        let stopped = backend.stop_and_wait();
        drop(backend);
        let done = within_ten_seconds(stopped);
        assert!(
            matches!(done, Some(Err(_))),
            "the stop was {done:?} for a backend gone before it"
        );
    }

    /// Stopped while its reader waits for bytes that never come, the
    /// backend stops without blocking the main loop, and is done once
    /// GstPlay has; the next load plays as its own; stops repeat, each
    /// done; and only the first dismantle has anything to do.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_stop_during_a_blocked_read_stops_and_the_next_load_is_its_own() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, clip) = backend_and_clip("spoolframe-blocked-stop");
        let heard = Heard::on(&backend);
        let never_loaded = within_ten_seconds(backend.stop_and_wait());
        let (stuck, reading) = Stuck::new(None);
        backend.load(stuck_request(stuck));
        backend.pause();
        let blocked = heard.wait(Duration::from_secs(10), |_| {
            is_reading(&reading).then_some(())
        });
        assert!(blocked.is_some(), "the reader was never read");
        let asked = std::time::Instant::now();
        let stopped = backend.stop_and_wait();
        let returned = asked.elapsed();
        let done = within_ten_seconds(stopped);
        let state = backend.element().current_state();
        let next = backend.load(file_request(&clip));
        backend.pause();
        let listed = heard.wait(Duration::from_secs(20), |events| {
            events.iter().find_map(|e| match e {
                BackendEvent::MediaInfo(info) if info.audio.len() == 2 => Some(info.load),
                _ => None,
            })
        });
        let (first_stop, second_stop) = (backend.stop_and_wait(), backend.stop_and_wait());
        let stops_again = (
            within_ten_seconds(first_stop),
            within_ten_seconds(second_stop),
        );
        let first = backend.dismantle();
        let second = backend.dismantle();
        if let Some(first) = first {
            let _ = within_ten_seconds(first);
        }
        assert!(
            returned < Duration::from_millis(500),
            "stopping blocked for {returned:?}"
        );
        let ok = |done: Option<Result<(), BackendError>>| done.is_some_and(|d| d.is_ok());
        assert_eq!(
            (
                ok(never_loaded),
                ok(done),
                state <= gst::State::Ready,
                listed,
                (ok(stops_again.0), ok(stops_again.1)),
                second.is_none()
            ),
            (true, true, true, Some(next), (true, true), true),
            "(a stop with nothing loaded done, the blocked stop done, GstPlay at READY or below, \
             the next load listed, two stops more done, a second dismantle did nothing)"
        );
    }

    /// Seeks, pauses and plays sent as the load opens, before it has
    /// prerolled, end where the last of them says: playing, from the last
    /// seek, every event the load's own.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn commands_sent_as_a_load_opens_end_where_the_last_says() {
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, clip) = backend_and_clip("spoolframe-early-commands");
        let heard = Heard::on(&backend);
        let load = backend.load(file_request(&clip));
        backend.seek(Duration::from_millis(500));
        backend.pause();
        PlaybackBackend::play(&backend);
        backend.seek(Duration::from_secs(1));
        backend.pause();
        backend.seek(Duration::from_millis(1500));
        PlaybackBackend::play(&backend);
        let there = heard.wait(Duration::from_secs(20), |events| {
            let playing = events
                .iter()
                .any(|e| matches!(e, BackendEvent::State(_, BackendState::Playing)));
            let at = events.iter().rev().find_map(|e| match e {
                BackendEvent::Position(_, at) => Some(*at),
                _ => None,
            });
            (playing && at.is_some_and(|at| at >= Duration::from_millis(1500))).then_some(())
        });
        let events = heard.events();
        let _ = within_ten_seconds(backend.stop_and_wait());
        let others: Vec<_> = events
            .iter()
            .filter(|e| e.load().is_some_and(|l| l != load) || matches!(e, BackendEvent::Error(..)))
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            (there.is_some(), others),
            (true, Vec::<String>::new()),
            "(playing from the last seek, events not the load's or errors): {events:?}"
        );
    }

    /// `clip` loaded with `srt` beside it, to play.
    fn with_external_subtitle(clip: &Path, srt: &Path) -> LoadRequest {
        LoadRequest {
            source: MediaSource::File(file_uri(clip)),
            kind: MediaKind::Video,
            external_subtitle: Some(srt.to_owned()),
            start: None,
        }
    }

    /// The load's listing once it names the external subtitle's stream.
    fn listed_with_the_external_subtitle(
        heard: &crate::playback_backend::conformance::Heard,
        backend: &SpoolframeGst,
    ) -> Option<MediaInfo> {
        heard.wait(Duration::from_secs(20), |events| {
            let external = backend.external_subtitle_track()?;
            events.iter().rev().find_map(|e| match e {
                BackendEvent::MediaInfo(info) if info.subtitle_position(&external).is_some() => {
                    Some(info.clone())
                }
                _ => None,
            })
        })
    }

    /// A load with an external subtitle, opened while playbin3 is still
    /// READY from the load before (well inside GstPlay's ready timeout),
    /// lists its subtitle as the first load does. Set at source-setup, the
    /// subtitle went to a play item of uridecodebin3's that never played:
    /// from READY the item is already active there, so its suburi made a
    /// new one.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_load_after_the_first_lists_its_external_subtitle() {
        use crate::playback_backend::conformance::Heard;
        let (backend, dir, clip) = backend_and_clip("spoolframe-later-load-subtitle");
        let srt = dir.join("external.srt");
        external_srt(&srt);
        let heard = Heard::on(&backend);
        let listed = |load: LoadId| {
            heard
                .wait(Duration::from_secs(20), |events| {
                    let external = backend.external_subtitle_track()?;
                    events.iter().find_map(|e| match e {
                        BackendEvent::MediaInfo(info)
                            if info.load == load && info.subtitle_position(&external).is_some() =>
                        {
                            Some(())
                        }
                        _ => None,
                    })
                })
                .is_some()
        };
        let first = backend.load(with_external_subtitle(&clip, &srt));
        PlaybackBackend::play(&backend);
        let first_listed = listed(first);
        let second = backend.load(with_external_subtitle(&clip, &srt));
        PlaybackBackend::play(&backend);
        let second_listed = listed(second);
        let _ = within_ten_seconds(backend.stop_and_wait());
        assert_eq!(
            (first_listed, second_listed),
            (true, true),
            "(the first load listed its subtitle, the second)"
        );
    }

    /// playbin3's properties that playsink answers under its own lock are
    /// never set on the GTK main thread, whatever the backend is asked:
    /// while playsink sets its video chain up it holds that lock and waits
    /// for the main thread (gtk4paintablesink's state change), and a main
    /// thread waiting for the lock then hangs both (seen under Clapper).
    /// On the code before, the text flag was set here as a load opened
    /// with its subtitle off.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn nothing_reaches_playsink_from_the_main_thread() {
        use crate::playback_backend::conformance::Heard;
        let (backend, dir, clip) = backend_and_clip("spoolframe-playsink-off-main");
        let srt = dir.join("external.srt");
        external_srt(&srt);
        let main = std::thread::current().id();
        let on_main = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let set = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for property in ["flags", "volume", "mute", "vis-plugin"] {
            let (on_main, set) = (on_main.clone(), set.clone());
            backend
                .element()
                .connect_notify(Some(property), move |_, _| {
                    set.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if std::thread::current().id() == main {
                        on_main.lock().unwrap().push(property);
                    }
                });
        }
        let heard = Heard::on(&backend);
        backend.load(with_external_subtitle(&clip, &srt));
        PlaybackBackend::play(&backend);
        let info = listed_with_the_external_subtitle(&heard, &backend);
        if let Some(info) = &info {
            backend.show_external_subtitle(info);
            let _ = backend.select_subtitle(info, Some(0));
            let _ = backend.select_subtitle(info, None);
        }
        backend.set_volume(0.3);
        backend.set_muted(true);
        backend.set_external_subtitle(None);
        // The commands run meanwhile.
        heard.wait(Duration::from_secs(2), |_| None::<()>);
        let _ = within_ten_seconds(backend.stop_and_wait());
        let set = set.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            (info.is_some(), set > 0, on_main.lock().unwrap().clone()),
            (true, true, Vec::<&str>::new()),
            "(listed, playsink's properties were set, those set on the main thread)"
        );
    }

    /// The external subtitle, shown, then the file's own picked, then
    /// none, then the external one again: each pick lands, the external
    /// cues reach the overlay again from where playback is, nothing
    /// fails, and the subtitle file is as it was.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn an_external_subtitle_switched_away_and_back_is_drawn_again() {
        use crate::playback_backend::conformance::Heard;
        gtk::init().unwrap();
        init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-switch-back");
        let (file, srt) = (dir.join("film.mkv"), dir.join("external.srt"));
        file_lasting(&file, 20);
        external_srt(&srt);
        let written = std::fs::read(&srt).unwrap();
        let backend = SpoolframeGst::new().unwrap();
        // The external cues that reach an overlay.
        let cues = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let cues = cues.clone();
            backend
                .element()
                .downcast_ref::<gst::Bin>()
                .unwrap()
                .connect_deep_element_added(move |_, _, element| {
                    let overlay = element
                        .factory()
                        .is_some_and(|f| f.name() == "subtitleoverlay");
                    if let (true, Some(pad)) = (overlay, element.static_pad("subtitle_sink")) {
                        let cues = cues.clone();
                        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                            if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
                                && let Ok(map) = buffer.map_readable()
                                && String::from_utf8_lossy(&map).contains("external cue")
                            {
                                cues.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                            gst::PadProbeReturn::Ok
                        });
                    }
                });
        }
        let count = || cues.load(std::sync::atomic::Ordering::SeqCst);
        let heard = Heard::on(&backend);
        backend.load(with_external_subtitle(&file, &srt));
        PlaybackBackend::play(&backend);
        let info = listed_with_the_external_subtitle(&heard, &backend)
            .expect("the external subtitle was never listed");
        let external = backend.external_subtitle_track().unwrap();
        let (ours, own) = (
            info.subtitle_position(&external).unwrap(),
            (0..info.subtitles.len())
                .find(|p| info.subtitles[*p].id != external)
                .expect("the file's own subtitle"),
        );
        assert!(backend.show_external_subtitle(&info), "not shown");
        let drawn = heard.wait(Duration::from_secs(10), |_| (count() > 0).then_some(()));
        let picked = |position: Option<usize>| {
            backend.select_subtitle(&info, position).unwrap();
            let id = position.map(|p| info.subtitles[p].id.clone());
            heard
                .wait(Duration::from_secs(5), |_| {
                    (position.is_none() || backend.current_subtitle() == id).then_some(())
                })
                .is_some()
        };
        let own_picked = picked(Some(own));
        let none_picked = picked(None);
        let before = count();
        let back = picked(Some(ours));
        let drawn_again = heard.wait(Duration::from_secs(10), |_| {
            (count() > before).then_some(())
        });
        let failed: Vec<String> = heard
            .events()
            .iter()
            .filter(|e| matches!(e, BackendEvent::Error(..)))
            .map(|e| format!("{e:?}"))
            .collect();
        let _ = within_ten_seconds(backend.stop_and_wait());
        assert_eq!(
            (
                drawn.is_some(),
                own_picked,
                none_picked,
                back,
                drawn_again.is_some(),
                failed,
                std::fs::read(&srt).unwrap() == written
            ),
            (true, true, true, true, true, Vec::<String>::new(), true),
            "(drawn, own picked, none picked, external picked again, drawn again, errors, file intact)"
        );
    }

    /// Stopped while its external subtitle waits to be shown (its source
    /// held), the subtitle's source is let go, and its file is as it was.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn a_stop_while_the_subtitle_waits_to_be_shown_lets_its_source_go() {
        use crate::playback_backend::conformance::Heard;
        let (backend, dir, clip) = backend_and_clip("spoolframe-stop-held");
        let srt = dir.join("external.srt");
        external_srt(&srt);
        let written = std::fs::read(&srt).unwrap();
        let heard = Heard::on(&backend);
        backend.load(with_external_subtitle(&clip, &srt));
        backend.pause();
        let held = heard.wait(Duration::from_secs(20), |_| {
            (backend.shared.external.held() > 0).then_some(())
        });
        let stopped = within_ten_seconds(backend.stop_and_wait());
        assert_eq!(
            (
                held.is_some(),
                stopped.is_some_and(|s| s.is_ok()),
                backend.shared.external.held(),
                std::fs::read(&srt).unwrap() == written
            ),
            (true, true, 0, true),
            "(held, stopped, holds left, file intact)"
        );
    }

    /// The decoders shown are the selected streams': one for the video
    /// and one for the audio, after a switch to the second audio track
    /// too, each with what its factory says of hardware.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn the_decoders_shown_are_the_selected_streams() {
        use crate::playback_backend::DecoderKind;
        use crate::playback_backend::conformance::Heard;
        let (backend, _dir, clip) = backend_and_clip("spoolframe-active-decoders");
        let heard = Heard::on(&backend);
        let load = backend.load(file_request(&clip));
        backend.pause();
        let info = heard
            .wait(Duration::from_secs(20), |events| {
                events.iter().rev().find_map(|e| match e {
                    BackendEvent::MediaInfo(info) if info.load == load && info.audio.len() == 2 => {
                        Some(info.clone())
                    }
                    _ => None,
                })
            })
            .expect("the clip's streams");
        let kinds = |decoders: Vec<crate::playback_backend::Decoder>| {
            decoders
                .iter()
                .map(|d| (d.kind, d.hardware.is_some()))
                .collect::<Vec<_>>()
        };
        let wanted = vec![(DecoderKind::Video, true), (DecoderKind::Audio, true)];
        let before = heard.wait(Duration::from_secs(10), |_| {
            let now = kinds(backend.decoders());
            (now == wanted).then_some(now)
        });
        backend.select_audio(&info, 1).unwrap();
        PlaybackBackend::play(&backend);
        let switched = heard.wait(Duration::from_secs(10), |_| {
            (backend.current_audio() == Some(info.audio[1].id.clone())).then_some(())
        });
        // Long enough for the second track's decoder to have output.
        heard.wait(Duration::from_millis(800), |_| None::<()>);
        let after = kinds(backend.decoders());
        let _ = within_ten_seconds(backend.stop_and_wait());
        assert_eq!(
            (before, switched.is_some(), after),
            (Some(wanted.clone()), true, wanted),
            "(decoders before, switched, decoders after)"
        );
    }

    /// The player and the bar show one playback: every view is given the
    /// same picture, not a second sink or a second load.
    #[test]
    #[ignore = "needs a display for gtk4paintablesink"]
    fn every_view_gets_the_same_picture() {
        gtk::init().unwrap();
        init().unwrap();
        let backend = SpoolframeGst::new().unwrap();
        let (player, bar) = (backend.paintable(), backend.paintable());
        assert_eq!(player, bar);
    }

    #[test]
    fn an_error_is_the_subtitles_then_the_visualizers_then_the_medias() {
        assert_eq!(
            [
                category(true, true),
                category(true, false),
                category(false, true),
                category(false, false),
            ],
            [
                ErrorCategory::Subtitle,
                ErrorCategory::Subtitle,
                ErrorCategory::Visualization,
                ErrorCategory::Media
            ]
        );
    }

    /// Eight seconds of tiny raw video with a subtitle track of its own,
    /// as the episode that failed had eleven.
    fn file_with_its_own_subtitles(path: &Path) {
        file_lasting(path, 8);
    }

    /// [`file_with_its_own_subtitles`], `seconds` long.
    fn file_lasting(path: &Path, seconds: u32) {
        let mux = gst::parse::launch(&format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=64,height=48,framerate=10/1 \
             ! matroskamux name=mux ! filesink location={} \
             appsrc name=text format=time caps=text/x-raw,format=utf8 ! mux.subtitle_%u",
            seconds * 10,
            path.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let text = mux.by_name("text").unwrap();
        mux.set_state(gst::State::Playing).unwrap();
        let mut cue = gst::Buffer::from_slice(b"the file's own cue".to_vec());
        {
            let cue = cue.get_mut().unwrap();
            cue.set_pts(gst::ClockTime::ZERO);
            cue.set_duration(gst::ClockTime::from_seconds(8));
        }
        let _ = text.emit_by_name::<gst::FlowReturn>("push-buffer", &[&cue]);
        let _ = text.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        super::super::gst_common::tests::wait_for_eos(&mux);
    }

    /// A downloaded SRT's shape: a cue a second for ten minutes, with the
    /// ASS position tag the episode's had.
    fn external_srt(path: &Path) {
        srt_saying(path, "external cue");
    }

    /// [`external_srt`]'s shape, each cue saying `text`.
    fn srt_saying(path: &Path, text: &str) {
        let time = |s: u64| format!("{:02}:{:02}:{:02},417", s / 3600, s / 60 % 60, s % 60);
        let cues: String = (1..600)
            .map(|n| {
                format!(
                    "{n}\n{} --> {}\n{{\\an8}}[Vision] <i>{text} {n}</i>\n\n",
                    time(n - 1),
                    time(n)
                )
            })
            .collect();
        std::fs::write(path, cues).unwrap();
    }

    /// Fails a run of [`play_with_external_subtitle`] still going after
    /// 45 s (its own waits are 20 s at most) instead of letting it hang:
    /// it says the step the run reached and every element's state, writes
    /// the pipeline's dot file, and aborts the test process. A hang of
    /// turning_an_external_subtitle_off... (5 runs in 45 under load, none
    /// in 270 since) left nothing to read.
    struct Watchdog {
        step: Arc<std::sync::atomic::AtomicUsize>,
        done: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Watchdog {
        const STEPS: [&str; 7] = [
            "playing, the subtitle not yet given",
            "the subtitle given",
            "the subtitle shown",
            "subtitles turned off",
            "the loop over, reading the overlay",
            "stopping GstPlay",
            "setting playbin3 to NULL",
        ];
        const LIMIT: Duration = Duration::from_secs(45);

        fn watch(playbin: &gst::Element) -> Self {
            use std::sync::atomic::Ordering;
            let step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (at, finished) = (step.clone(), done.clone());
            // A strong reference, let go within 100 ms of the run's end. A
            // weak one changed what it watched: with it GstPlay's seek in
            // an_external_subtitle_picked_mid_play_does_not_stop_playback
            // failed 4 runs in 9, against none in 26 without.
            let playbin = playbin.clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                while !finished.load(Ordering::SeqCst) {
                    if started.elapsed() > Self::LIMIT {
                        let step = Self::STEPS[at.load(Ordering::SeqCst)];
                        Self::report(step, Some(playbin));
                        std::process::abort();
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            Self { step, done }
        }

        fn at(&self, step: usize) {
            self.step.store(step, std::sync::atomic::Ordering::SeqCst);
        }

        /// Straight to stderr: libtest captures `eprintln!`, from this
        /// thread too, and the abort would lose it.
        fn report(step: &str, playbin: Option<gst::Element>) {
            use std::io::Write;
            let mut err = std::io::stderr();
            let _ = writeln!(err, "still going after {:?}, at: {step}", Self::LIMIT);
            let Some(bin) = playbin.and_then(|p| p.downcast::<gst::Bin>().ok()) else {
                return;
            };
            for element in bin.iterate_recurse().into_iter().flatten() {
                let (result, current, pending) = element.state(gst::ClockTime::ZERO);
                let _ = writeln!(
                    err,
                    "  {}: {current:?}, pending {pending:?} ({result:?})",
                    element.path_string()
                );
            }
            let dot = std::env::temp_dir().join(format!(
                "spoolframe-external-subtitle-hang-{}.dot",
                std::process::id()
            ));
            let data = bin.debug_to_dot_data(gst::DebugGraphDetails::all());
            if std::fs::write(&dot, data.as_str()).is_ok() {
                let _ = writeln!(err, "  the pipeline: {}", dot.display());
            }
        }
    }

    impl Drop for Watchdog {
        fn drop(&mut self) {
            self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// How a playback given an external subtitle went.
    struct Played {
        failed: Option<String>,
        /// Whether the failure was told to be the subtitle's.
        subtitles_fault: bool,
        /// The external subtitle's cues that reached the overlay.
        cues: usize,
        /// Where playback was when the subtitle was given again
        /// ([`Then::GiveAgain`]), and the latest of its cues to reach the
        /// overlay.
        again: (Option<gst::ClockTime>, Option<gst::ClockTime>),
        /// Whether the overlay drawing them was silenced at the end.
        silenced: bool,
    }

    /// What happens once the external subtitle has shown a while.
    enum Then {
        Nothing,
        /// Subtitles are turned off from the menu.
        TurnOff,
        /// The subtitle is given again, from this file, as a timing change
        /// reads it again.
        GiveAgain(PathBuf),
    }

    /// Plays `uri` through GstPlay into fakesinks, and gives it `srt` as
    /// the app does once the item plays: mid-play, then picked when
    /// GstPlay lists it; `then` follows.
    fn play_with_external_subtitle(uri: &str, srt: &Path, then: Then) -> Played {
        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        let playbin = play.pipeline();
        let sink = |name| {
            gst::ElementFactory::make(name)
                .property("sync", true)
                .build()
                .unwrap()
        };
        playbin.set_property("video-sink", sink("fakesink"));
        playbin.set_property("audio-sink", sink("fakesink"));
        style_subtitles(&playbin);
        let external = ExternalSubtitle::default();
        external.watch(&playbin);
        let watchdog = Watchdog::watch(&playbin);
        let cues = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let latest_again = Arc::new(Mutex::new(None::<gst::ClockTime>));
        let overlays = Arc::new(Mutex::new(Vec::<gst::Element>::new()));
        let (counted, latest, seen) = (cues.clone(), latest_again.clone(), overlays.clone());
        playbin
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .connect_deep_element_added(move |_, _, element| {
                let overlay = element
                    .factory()
                    .is_some_and(|f| f.name() == "subtitleoverlay");
                if overlay {
                    seen.lock().unwrap().push(element.clone());
                }
                if let (true, Some(pad)) = (overlay, element.static_pad("subtitle_sink")) {
                    let (counted, latest) = (counted.clone(), latest.clone());
                    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                        if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
                            && let Ok(map) = buffer.map_readable()
                        {
                            let text = String::from_utf8_lossy(&map);
                            if text.contains("external cue") {
                                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            } else if text.contains("retimed cue") {
                                let mut latest = latest.lock().unwrap();
                                *latest = (*latest).max(buffer.pts());
                            }
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
            });
        let bus = play.message_bus();
        play.set_uri(Some(uri));
        play.play();
        let srt = file_uri(srt);
        let started = std::time::Instant::now();
        let (mut given, mut shown, mut turned_off) = (None, None, false);
        let mut failed = None;
        let mut given_again_at: Option<Option<gst::ClockTime>> = None;
        // Given again minutes in, as a resumed episode is: the new file's
        // first cues are then long past.
        let from = match then {
            Then::GiveAgain(_) => gst::ClockTime::from_seconds(120),
            _ => gst::ClockTime::ZERO,
        };
        let mut sought = from.is_zero();
        while started.elapsed() < Duration::from_secs(20)
            && given.is_none_or(|at: std::time::Instant| at.elapsed() < Duration::from_secs(4))
        {
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) else {
                if !sought && play.position().is_some() {
                    play.seek(from);
                    sought = true;
                }
                let one_second = from + gst::ClockTime::from_seconds(1);
                if given.is_none() && play.position().is_some_and(|p| p >= one_second) {
                    external.attach(Some(srt.clone()), true);
                    hand_subtitle(&play, Some(&srt));
                    given = Some(std::time::Instant::now());
                    watchdog.at(1);
                }
                let showing = shown.is_some_and(|at: std::time::Instant| {
                    at.elapsed() > Duration::from_millis(1500)
                });
                match &then {
                    Then::TurnOff if showing && !turned_off => {
                        let info = media_info(LoadId::default(), &play.media_info().unwrap());
                        tracks::apply_subtitle(&play, None, info.seekable, &external).unwrap();
                        turned_off = true;
                        watchdog.at(3);
                    }
                    Then::GiveAgain(again) if showing && given_again_at.is_none() => {
                        given_again_at = Some(play.position());
                        let uri = file_uri(again);
                        external.attach(Some(uri.clone()), true);
                        hand_subtitle(&play, Some(&uri));
                        given = Some(std::time::Instant::now());
                    }
                    _ => {}
                }
                continue;
            };
            match gst_play::PlayMessage::parse(&message) {
                Ok(gst_play::PlayMessage::MediaInfoUpdated(info))
                    if given.is_some() && !turned_off =>
                {
                    let info = media_info(LoadId::default(), info.media_info());
                    if external
                        .showable(&info)
                        .is_some_and(|showable| show_external(&external, &play, &showable))
                    {
                        shown.get_or_insert_with(std::time::Instant::now);
                        watchdog.at(2);
                    }
                }
                Ok(gst_play::PlayMessage::StateChanged(state))
                    if state.state() == gst_play::PlayState::Playing =>
                {
                    external_playing(&external, &play);
                }
                Ok(gst_play::PlayMessage::Error(e)) => {
                    failed = Some(e.error().to_string());
                    break;
                }
                Ok(gst_play::PlayMessage::EndOfStream(_)) => break,
                _ => {}
            }
        }
        watchdog.at(4);
        let silenced = overlays
            .lock()
            .unwrap()
            .last()
            .is_some_and(|o| o.property::<bool>("silent"));
        watchdog.at(5);
        play.stop();
        watchdog.at(6);
        let _ = playbin.set_state(gst::State::Null);
        drop(watchdog);
        Played {
            silenced,
            subtitles_fault: failed.as_deref().is_some_and(|e| external.caused(e)),
            failed,
            cues: cues.load(std::sync::atomic::Ordering::Relaxed),
            again: (given_again_at.flatten(), *latest_again.lock().unwrap()),
        }
    }

    fn file_and_srt(name: &str) -> (spoolframe_linux_core::testing::TestDir, PathBuf, PathBuf) {
        gst::init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking(name);
        let (file, srt) = (dir.join("episode.mkv"), dir.join("external.srt"));
        file_with_its_own_subtitles(&file);
        external_srt(&srt);
        (dir, file, srt)
    }

    /// VisionQuest S01E02: picking an external subtitle stopped playback
    /// with "streaming stopped, reason not-linked" from the subtitle's
    /// typefind.
    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn an_external_subtitle_picked_mid_play_does_not_stop_playback() {
        let (_dir, file, srt) = file_and_srt("spoolframe-external-subtitle");
        source::register().unwrap();
        let published = super::super::gst_common::source::tests::published(file);
        let played = play_with_external_subtitle(&published.uri(), &srt, Then::Nothing);
        assert_eq!(played.failed, None);
    }

    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn an_external_subtitle_picked_mid_play_is_shown() {
        let (_dir, file, srt) = file_and_srt("spoolframe-external-shown");
        let played = play_with_external_subtitle(&file_uri(&file), &srt, Then::Nothing);
        assert!(played.cues > 0, "no external cue reached the overlay");
    }

    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn a_broken_external_subtitle_is_told_from_the_media() {
        let (_dir, file, srt) = file_and_srt("spoolframe-external-broken");
        std::fs::write(
            &srt,
            (0..4096_u32)
                .map(|n| (n * 7919 % 251) as u8)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let played = play_with_external_subtitle(&file_uri(&file), &srt, Then::Nothing);
        assert!(played.subtitles_fault, "{:?}", played.failed);
    }

    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn turning_an_external_subtitle_off_silences_it_and_does_not_stop_playback() {
        let (_dir, file, srt) = file_and_srt("spoolframe-external-silenced");
        let played = play_with_external_subtitle(&file_uri(&file), &srt, Then::TurnOff);
        assert!(played.silenced, "silenced");
        assert_eq!(played.failed, None, "playback went on");
    }

    /// Adjusting a downloaded subtitle's timing reads it again into a new
    /// file, given mid-play as the first was. GstPlay restarts for it, but
    /// the new subtitle was not read from where playback was: its first,
    /// long past cues came, and none after until the next seek (Banshee
    /// S3E9, 16 minutes in).
    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn an_external_subtitle_given_again_mid_play_shows_from_where_playback_is() {
        let (dir, _, srt) = file_and_srt("spoolframe-external-again");
        let file = dir.join("long.mkv");
        file_lasting(&file, 150);
        let again = dir.join("retimed.srt");
        srt_saying(&again, "retimed cue");
        let played = play_with_external_subtitle(&file_uri(&file), &srt, Then::GiveAgain(again));
        assert_eq!(played.failed, None);
        let (at, latest) = played.again;
        assert!(
            at.is_some() && latest > at,
            "no cue from where playback was (given at {at:?}, latest cue {latest:?})"
        );
    }

    /// A pad's flow held whole, events and all, until [`let_go`]; not held
    /// at all once let go.
    #[derive(Clone, Default)]
    struct Held(Arc<Mutex<Hold>>);

    #[derive(Default)]
    struct Hold {
        let_go: bool,
        probe: Option<(gst::Pad, gst::PadProbeId)>,
    }

    fn hold(pad: &gst::Pad, held: &Held, blocked: impl Fn() + Send + Sync + 'static) {
        let probe = pad.add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::DATA_DOWNSTREAM,
            move |_, info| {
                // An event out of the flow's order is not what is held.
                if let Some(gst::PadProbeData::Event(event)) = &info.data
                    && !event.is_serialized()
                {
                    return gst::PadProbeReturn::Pass;
                }
                blocked();
                gst::PadProbeReturn::Ok
            },
        );
        let mut held = held.0.lock().unwrap();
        match probe {
            Some(probe) if held.let_go => pad.remove_probe(probe),
            probe => held.probe = probe.map(|probe| (pad.clone(), probe)),
        }
    }

    fn let_go(held: &Held) {
        let mut held = held.0.lock().unwrap();
        held.let_go = true;
        if let Some((pad, probe)) = held.probe.take() {
            pad.remove_probe(probe);
        }
    }

    /// A file opened with an external subtitle plays, and draws the
    /// subtitle once it is shown, though playbin3 asked playsink for a text
    /// pad on its own guess and nothing took the guess back (see
    /// [`tracks::enable_subtitles`]). Now and then such a start
    /// never showed its first picture, with no error: a resume of Banshee
    /// S04E04 on nimble, one start in ten.
    ///
    /// The order that takes is made here. The subtitle's file is held
    /// before it is read at all (its filesrc), until decodebin3 has
    /// answered the video's collection, so the subtitle's own collection
    /// comes after the only streams-selected; and the video is held until
    /// playsink has the text pad, so playsink builds for both at once.
    /// Held at urisourcebin's output instead, the subtitle's collection
    /// could come first (urisourcebin parses it inside), playbin3 then
    /// asked for no text pad, and the test proved nothing: the order is
    /// asserted, not hoped for. With GstPlay's subtitle switch alone (the
    /// text flag left on) this start never plays.
    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn a_start_plays_and_shows_its_subtitle_though_playbin_asked_for_a_text_pad_early() {
        gst::init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-text-pad");
        let (file, srt) = (dir.join("film.mkv"), dir.join("external.srt"));
        let mux = gst::parse::launch(&format!(
            "videotestsrc num-buffers=80 ! video/x-raw,width=64,height=48,framerate=10/1 \
             ! matroskamux ! filesink location={}",
            file.display()
        ))
        .unwrap();
        mux.set_state(gst::State::Playing).unwrap();
        super::super::gst_common::tests::wait_for_eos(&mux);
        external_srt(&srt);
        let srt_path = srt.clone();
        let srt = file_uri(&srt);

        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        let playbin = play.pipeline();
        let sink = || {
            gst::ElementFactory::make("fakesink")
                .property("sync", true)
                .build()
                .unwrap()
        };
        playbin.set_property("video-sink", sink());
        playbin.set_property("audio-sink", sink());
        let external = ExternalSubtitle::default();
        external.watch(&playbin);

        let (subtitle, video) = (Held::default(), Held::default());
        let text_pad_asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bin = playbin.downcast_ref::<gst::Bin>().unwrap();
        let child = |factory: &str| {
            bin.iterate_elements()
                .into_iter()
                .flatten()
                .find(|e| e.factory().is_some_and(|f| f.name() == factory))
                .unwrap()
        };
        let cues = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let (subtitle, srt_path, cues) = (subtitle.clone(), srt_path.clone(), cues.clone());
            bin.connect_deep_element_added(move |_, _, element| {
                let factory = element.factory().map(|f| f.name());
                if factory.as_deref() == Some("subtitleoverlay")
                    && let Some(pad) = element.static_pad("subtitle_sink")
                {
                    let cues = cues.clone();
                    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        cues.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        gst::PadProbeReturn::Ok
                    });
                }
                // The subtitle's file, before anything reads it.
                if factory.as_deref() == Some("filesrc")
                    && element
                        .property::<Option<String>>("location")
                        .is_some_and(|location| Path::new(&location) == srt_path.as_path())
                    && let Some(pad) = element.static_pad("src")
                {
                    hold(&pad, &subtitle, || {});
                }
            });
        }
        {
            let (subtitle, video) = (subtitle.clone(), video.clone());
            child("uridecodebin3").connect_pad_added(move |_, pad| {
                if pad.name().starts_with("video") {
                    // The video's first event comes after decodebin3
                    // answered its collection.
                    let subtitle = subtitle.clone();
                    hold(pad, &video, move || let_go(&subtitle));
                }
            });
        }
        {
            let (video, asked) = (video.clone(), text_pad_asked.clone());
            child("playsink").connect_pad_added(move |_, pad| {
                if pad.name() == "text_sink" {
                    asked.store(true, std::sync::atomic::Ordering::Relaxed);
                    let_go(&video);
                }
            });
        }

        // As the backend opens it: the subtitle beside the file from the
        // start, off until it is shown.
        external.attach(Some(srt.clone()), false);
        playbin.connect("source-setup", false, move |values| {
            let playbin = values[0].get::<gst::Element>().unwrap();
            playbin.set_property("suburi", &srt);
            None
        });
        tracks::enable_subtitles(&play, false);
        let bus = play.message_bus();
        play.set_uri(Some(&file_uri(&file)));
        play.play();

        let started = std::time::Instant::now();
        let mut played = false;
        let drawn = || cues.load(std::sync::atomic::Ordering::Relaxed) > 0;
        while !drawn() && started.elapsed() < Duration::from_secs(10) {
            // A playbin3 that asks for no text pad has nothing to wait for.
            if started.elapsed() > Duration::from_secs(5) {
                let_go(&subtitle);
                let_go(&video);
            }
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) else {
                continue;
            };
            match gst_play::PlayMessage::parse(&message) {
                Ok(gst_play::PlayMessage::StateChanged(state)) => {
                    played |= state.state() == gst_play::PlayState::Playing;
                }
                Ok(gst_play::PlayMessage::Error(e)) => {
                    panic!("{}", e.error());
                }
                _ => {}
            }
            // Shown once it plays, as the controller shows it.
            if played && let Some(info) = play.media_info() {
                let info = media_info(LoadId::default(), &info);
                if let Some(showable) = external.showable(&info) {
                    show_external(&external, &play, &showable);
                }
            }
        }
        let asked = text_pad_asked.load(std::sync::atomic::Ordering::Relaxed);
        let_go(&subtitle);
        let_go(&video);
        play.stop();
        let _ = playbin.set_state(gst::State::Null);
        assert_eq!(
            (asked, played, drawn()),
            (true, true, true),
            "(playbin3 asked for a text pad early, played, the subtitle reached the overlay once shown)"
        );
    }
}
