//! A backend with no engine, for the controller's and the views' tests:
//! it records what it is told and tells only what the test makes it
//! ([`FakeEngine::tell`]). It proves the shared code needs no GstPlay; it
//! does not stand in for a real renderer's tests.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use spoolframe_linux_core::reader;

use super::{
    BackendCapabilities, BackendError, BackendEvent, BackendListener, Decoder, Listeners, LoadId,
    LoadRequest, Measurements, MediaInfo, MediaKind, MediaSource, PlaybackBackend,
    PlaybackDiagnostics, SubtitleReadiness, TrackId, Waiting,
};

/// What the controller asked of the fake, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// A load: a file's URI, or "reader" for a reader; its kind, its
    /// external subtitle and where it is to start.
    Load(String, MediaKind, Option<PathBuf>, Option<Duration>),
    Play,
    Pause,
    Seek(Duration),
    Stop,
    Volume(f64),
    Muted(bool),
    Audio(usize),
    Subtitle(Option<usize>),
    ExternalSubtitle(Option<PathBuf>),
    Visualization(Option<String>),
    Analysis(bool),
}

/// The fake's state, shared with the test that drives it.
#[derive(Default)]
pub struct FakeEngine {
    listeners: Listeners,
    load: Cell<Option<LoadId>>,
    calls: RefCell<Vec<Call>>,
    volume: Cell<f64>,
    muted: Cell<bool>,
    position: Cell<Option<Duration>>,
    duration: Cell<Option<Duration>>,
    audio: RefCell<Option<TrackId>>,
    subtitle: RefCell<Option<TrackId>>,
    capabilities: RefCell<BackendCapabilities>,
    readiness: RefCell<Option<tokio::sync::watch::Sender<SubtitleReadiness>>>,
    paintable: RefCell<Option<gtk::gdk::Paintable>>,
    reader: Cell<Option<reader::Status>>,
    /// Stopped since the last load: what that load says is dropped, as
    /// an engine drops what a retired load says.
    retired: Cell<bool>,
}

impl FakeEngine {
    /// Tells the listeners `event`, as an engine would on the main loop;
    /// nothing of a load stopped since.
    pub fn tell(&self, event: BackendEvent) {
        if self.retired.get() && event.load().is_some() {
            return;
        }
        self.listeners.tell(&event);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }

    /// The load events are about now: the first is the default's next.
    pub fn load(&self) -> LoadId {
        self.load.get().unwrap_or_default()
    }

    fn call(&self, call: Call) {
        self.calls.borrow_mut().push(call);
    }

    fn sender(&self) -> tokio::sync::watch::Sender<SubtitleReadiness> {
        self.readiness
            .borrow_mut()
            .get_or_insert_with(|| tokio::sync::watch::Sender::new(SubtitleReadiness::None))
            .clone()
    }

    pub fn set_readiness(&self, readiness: SubtitleReadiness) {
        self.sender().send_replace(readiness);
    }

    /// What the fake says of its reader from now on.
    pub fn set_reader_status(&self, status: reader::Status) {
        self.reader.set(Some(status));
    }

    /// What the fake says it can do from now on.
    pub fn set_capabilities(&self, capabilities: BackendCapabilities) {
        self.capabilities.replace(capabilities);
    }
}

/// The backend the controller holds; the test keeps [`FakeBackend::engine`].
pub struct FakeBackend {
    engine: Rc<FakeEngine>,
}

impl FakeBackend {
    pub fn new() -> Self {
        let engine = FakeEngine::default();
        engine.volume.set(1.0);
        Self {
            engine: Rc::new(engine),
        }
    }

    pub fn engine(&self) -> Rc<FakeEngine> {
        self.engine.clone()
    }
}

impl PlaybackBackend for FakeBackend {
    /// An empty picture, made only when a view asks: it needs GTK.
    fn paintable(&self) -> gtk::gdk::Paintable {
        self.engine
            .paintable
            .borrow_mut()
            .get_or_insert_with(|| gtk::gdk::Paintable::new_empty(16, 9))
            .clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.engine.capabilities.borrow().clone()
    }

    fn subscribe(&self, listener: BackendListener) {
        self.engine.listeners.subscribe(listener);
    }

    fn load(&self, request: LoadRequest) -> LoadId {
        let source = match request.source {
            MediaSource::Reader(_) => "reader".to_owned(),
            MediaSource::File(uri) => uri,
        };
        self.engine.call(Call::Load(
            source,
            request.kind,
            request.external_subtitle,
            request.start,
        ));
        let load = self.engine.load().next();
        self.engine.load.set(Some(load));
        self.engine.retired.set(false);
        self.engine.set_readiness(SubtitleReadiness::None);
        load
    }

    fn current_load(&self) -> LoadId {
        self.engine.load()
    }

    fn play(&self) {
        self.engine.call(Call::Play);
    }

    fn pause(&self) {
        self.engine.call(Call::Pause);
    }

    fn seek(&self, to: Duration) {
        self.engine.call(Call::Seek(to));
    }

    fn stop(&self) {
        self.engine.call(Call::Stop);
        self.engine.retired.set(true);
    }

    fn stop_and_wait(&self) -> Waiting {
        self.engine.call(Call::Stop);
        self.engine.retired.set(true);
        Box::pin(std::future::ready(Ok(())))
    }

    fn dismantle(&self) -> Option<tokio::task::JoinHandle<()>> {
        None
    }

    fn position(&self) -> Option<Duration> {
        self.engine.position.get()
    }

    fn duration(&self) -> Option<Duration> {
        self.engine.duration.get()
    }

    fn volume(&self) -> f64 {
        self.engine.volume.get()
    }

    fn set_volume(&self, volume: f64) {
        self.engine.volume.set(volume);
        self.engine.call(Call::Volume(volume));
    }

    fn is_muted(&self) -> bool {
        self.engine.muted.get()
    }

    fn set_muted(&self, muted: bool) {
        self.engine.muted.set(muted);
        self.engine.call(Call::Muted(muted));
    }

    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError> {
        let track = from
            .audio
            .get(position)
            .ok_or_else(|| BackendError::media(format!("no audio stream {position}")))?;
        self.engine.audio.replace(Some(track.id.clone()));
        self.engine.call(Call::Audio(position));
        Ok(())
    }

    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError> {
        let track = match position {
            Some(n) => Some(
                from.subtitles
                    .get(n)
                    .ok_or_else(|| BackendError::media(format!("no subtitle stream {n}")))?
                    .id
                    .clone(),
            ),
            None => None,
        };
        self.engine.subtitle.replace(track);
        self.engine.call(Call::Subtitle(position));
        Ok(())
    }

    fn current_audio(&self) -> Option<TrackId> {
        self.engine.audio.borrow().clone()
    }

    fn current_subtitle(&self) -> Option<TrackId> {
        self.engine.subtitle.borrow().clone()
    }

    fn set_external_subtitle(&self, path: Option<&Path>) {
        self.engine
            .call(Call::ExternalSubtitle(path.map(Path::to_path_buf)));
    }

    fn show_external_subtitle(&self, _info: &MediaInfo) -> bool {
        false
    }

    fn external_subtitle_track(&self) -> Option<TrackId> {
        None
    }

    fn subtitle_readiness(&self) -> tokio::sync::watch::Receiver<SubtitleReadiness> {
        self.engine.sender().subscribe()
    }

    fn reader_status(&self) -> Option<reader::Status> {
        self.engine.reader.get()
    }

    fn decoders(&self) -> Vec<Decoder> {
        Vec::new()
    }

    fn diagnostics(&self) -> PlaybackDiagnostics {
        PlaybackDiagnostics::default()
    }

    fn set_visualization(&self, id: Option<&str>) -> Result<(), BackendError> {
        self.engine.call(Call::Visualization(id.map(str::to_owned)));
        Ok(())
    }

    fn set_visualization_trails(&self, _enabled: bool) {}

    fn set_analysis(&self, enabled: bool) {
        self.engine.call(Call::Analysis(enabled));
    }

    fn measurements(&self) -> Option<Measurements> {
        None
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
