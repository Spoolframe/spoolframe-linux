//! Whose GstPlay's messages are, and what the backend has asked of it.
//!
//! # Attribution
//!
//! GstPlay's messages name no load, and two loads of one file name the
//! same URI. What orders them is GstPlay itself: its commands run one
//! after another on its own thread, and every `set_uri` there stops the
//! pipeline (flushing its bus, joining its streaming threads), sets the
//! URI and then posts `uri-loaded`, whatever was playing. Every message
//! after that `uri-loaded` and before the next is about the URI it
//! loaded; every message before it is the last one's. So [`Attribution`]
//! keeps the commands sent, in order, and moves on to the next as each
//! `uri-loaded` comes, on GstPlay's thread as it posts it: a late
//! position, end of stream or seek of the last load is then still its
//! own, however late GTK hears of it, and dropped once that load is
//! retired. `gstplay_answers_every_set_uri_once_and_in_order` checks this
//! on the GstPlay the build runs.
//!
//! The same answer is what a stop waits for ([`Command::Fence`]): GstPlay
//! posts nothing for a stop of a pipeline already stopped, and a state of
//! `Stopped` seen before the stop ran is not the stop's. A `set_uri` sent
//! after the stop is answered only once GstPlay has carried the stop out.
//!
//! # Commands
//!
//! [`Coordinator`] is what the backend asked for, on the main thread: the
//! load it plays (if any is not retired), whether it is to play or pause,
//! the state it last told, and the seek it waits on. A play or pause with
//! no load is kept as intent and not sent: GstPlay would play the retired
//! load's URI again.

use std::collections::VecDeque;
use std::time::Duration;

use crate::playback_backend::{BackendState, LoadId, MediaInfo};

/// What was sent to GstPlay that it answers with `uri-loaded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    /// A load: what follows its answer is this load's.
    Load(LoadId),
    /// A stop's barrier, numbered: its answer says GstPlay has stopped.
    Fence(u64),
}

/// Which load GstPlay's messages are about now, on its own thread.
#[derive(Debug, Default)]
pub(super) struct Attribution {
    sent: VecDeque<Command>,
    /// The load the last `uri-loaded` answered.
    native: LoadId,
}

impl Attribution {
    /// Before the command is sent to GstPlay (the order matters: GstPlay
    /// can answer as soon as it has it).
    pub fn sent(&mut self, command: Command) {
        self.sent.push_back(command);
    }

    /// GstPlay posted `uri-loaded`: the oldest command sent is answered.
    /// A fence leaves the load as it was (the same URI, stopped).
    pub fn uri_loaded(&mut self) -> Option<Command> {
        let answered = self.sent.pop_front();
        match answered {
            Some(Command::Load(load)) => self.native = load,
            Some(Command::Fence(_)) => {}
            None => tracing::warn!("GstPlay loaded a URI it was not sent"),
        }
        answered
    }

    /// The load GstPlay's messages are about now.
    pub fn native(&self) -> LoadId {
        self.native
    }
}

/// One of GstPlay's messages, as plain data: made where it was posted, so
/// nothing in flight holds GstPlay.
#[derive(Debug, Clone)]
pub(super) enum Native {
    Duration(Option<Duration>),
    Position(gst::ClockTime),
    State(gst_play::PlayState),
    MediaInfo(MediaInfo),
    Buffering(i32),
    SeekDone(gst::ClockTime),
    Ended,
    Volume(f64),
    Muted(bool),
    Error {
        uri: String,
        error: String,
        marked: Option<(String, Option<Duration>)>,
    },
}

impl Native {
    /// Whether it is about the engine rather than a load: told whichever
    /// load is current.
    pub fn engine_wide(&self) -> bool {
        matches!(self, Self::Volume(_) | Self::Muted(_))
    }

    /// Whether it says GstPlay stopped: the one thing a stopped load
    /// still tells.
    pub fn stopped(&self) -> bool {
        matches!(self, Self::State(gst_play::PlayState::Stopped))
    }
}

/// GstPlay's message `message`, for load `load`; `None` for one the
/// backend does not tell.
pub(super) fn native(load: LoadId, message: &gst_play::PlayMessage) -> Option<Native> {
    use gst_play::PlayMessage as M;
    let nanos = |t: gst::ClockTime| Duration::from_nanos(t.nseconds());
    Some(match message {
        M::DurationChanged(m) => Native::Duration(m.duration().map(nanos)),
        M::PositionUpdated(m) => Native::Position(m.position()?),
        M::StateChanged(m) => Native::State(m.state()),
        M::MediaInfoUpdated(m) => Native::MediaInfo(super::media_info(load, m.media_info())),
        M::Buffering(m) => Native::Buffering(i32::try_from(m.percent()).unwrap_or(100)),
        M::SeekDone(m) => Native::SeekDone(m.position()?),
        M::EndOfStream(_) => Native::Ended,
        M::VolumeChanged(m) => Native::Volume(m.volume()),
        M::MuteChanged(m) => Native::Muted(m.is_muted()),
        M::Error(m) => Native::Error {
            uri: m.uri().to_string(),
            error: m.error().to_string(),
            marked: m.details().map(|d| {
                let at = d.get::<u64>(super::source::RESUMED_AT).ok();
                (d.name().to_string(), at.map(Duration::from_millis))
            }),
        },
        _ => return None,
    })
}

/// What the user asked of the load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Intent {
    Paused,
    Playing,
}

/// A seek the backend sent, numbered for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Seek {
    pub id: u64,
    pub to: Duration,
}

/// What the backend asked of GstPlay, and what it has heard back, on the
/// main thread (see the module docs).
#[derive(Debug)]
pub(super) struct Coordinator {
    /// The last load given; events are about it, or about none.
    current: LoadId,
    /// Whether `current` still plays: false once stopped.
    active: bool,
    intent: Intent,
    /// What the current load last told of its state.
    observed: Option<BackendState>,
    /// The latest seek not yet landed. GstPlay folds seeks sent before
    /// the last landed into the last, and tells one landing.
    seek: Option<Seek>,
    seeks: u64,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self {
            current: LoadId::default(),
            active: false,
            intent: Intent::Paused,
            observed: None,
            seek: None,
            seeks: 0,
        }
    }
}

impl Coordinator {
    /// A new load, paused until told to play.
    pub fn load(&mut self) -> LoadId {
        self.current = self.current.next();
        self.active = true;
        self.intent = Intent::Paused;
        self.observed = None;
        self.seek = None;
        self.current
    }

    /// The load is stopped: nothing it does from here on is told but the
    /// stop itself, and no command reaches it. Whether it still played.
    pub fn retire(&mut self) -> bool {
        self.seek = None;
        std::mem::replace(&mut self.active, false)
    }

    /// The last load given, retired or not.
    pub fn current(&self) -> LoadId {
        self.current
    }

    /// The load that plays, unless it was stopped.
    pub fn active(&self) -> Option<LoadId> {
        self.active.then_some(self.current)
    }

    /// Asked to play: whether to tell GstPlay, which only a load that
    /// plays may hear.
    pub fn play(&mut self) -> bool {
        self.intent = Intent::Playing;
        self.active
    }

    /// Asked to pause: as [`Self::play`].
    pub fn pause(&mut self) -> bool {
        self.intent = Intent::Paused;
        self.active
    }

    pub fn intent(&self) -> Intent {
        self.intent
    }

    /// Asked to seek to `to`: the seek to send, unless no load plays.
    pub fn seek(&mut self, to: Duration) -> Option<Seek> {
        if !self.active {
            return None;
        }
        self.seeks += 1;
        let seek = Seek { id: self.seeks, to };
        self.seek = Some(seek);
        Some(seek)
    }

    /// Whether `native`, about `load`, is told: the current load's while
    /// it plays, and its stop once stopped; the engine's settings always.
    pub fn accepts(&self, load: LoadId, native: &Native) -> bool {
        native.engine_wide() || (load == self.current && (self.active || native.stopped()))
    }

    /// The current load told its state.
    pub fn observed(&mut self, state: BackendState) {
        self.observed = Some(state);
    }

    pub fn observed_state(&self) -> Option<BackendState> {
        self.observed
    }

    /// The current load's seek landed: the seek it was, if one waited.
    pub fn seek_done(&mut self) -> Option<Seek> {
        self.seek.take()
    }

    pub fn pending_seek(&self) -> Option<Seek> {
        self.seek
    }

    /// The load, what it was asked, what it last told and the seek it
    /// waits on, in a line for the diagnostics panel.
    pub fn describe(&self) -> String {
        let Some(load) = self.active() else {
            return "stopped".to_owned();
        };
        let intent = match self.intent {
            Intent::Paused => "paused",
            Intent::Playing => "playing",
        };
        let observed = self.observed.map_or("nothing yet".to_owned(), |state| {
            format!("{state:?}").to_lowercase()
        });
        let seek = self.seek.map_or(String::new(), |seek| {
            format!(
                " · seek {} to {:.1}s waiting",
                seek.id,
                seek.to.as_secs_f64()
            )
        });
        format!("load {load:?}: {intent} asked, {observed} told{seek}")
    }
}

#[cfg(test)]
mod tests {
    use gst::prelude::*;

    use super::*;

    fn loads() -> (LoadId, LoadId) {
        let a = LoadId::default().next();
        (a, a.next())
    }

    /// A → B of the same file: what GstPlay posts before B's uri-loaded is
    /// A's, however late it reaches the main loop.
    #[test]
    fn what_comes_before_the_next_loads_answer_is_the_last_loads() {
        let (a, b) = loads();
        let mut attribution = Attribution::default();
        attribution.sent(Command::Load(a));
        attribution.uri_loaded();
        attribution.sent(Command::Load(b));
        let late = attribution.native();
        attribution.uri_loaded();
        assert_eq!((late, attribution.native()), (a, b));
    }

    /// Two loads sent before GstPlay answered either: each answer moves on
    /// by one, never straight to the newest.
    #[test]
    fn loads_sent_together_are_answered_in_turn() {
        let (a, b) = loads();
        let mut attribution = Attribution::default();
        attribution.sent(Command::Load(a));
        attribution.sent(Command::Load(b));
        attribution.uri_loaded();
        let first = attribution.native();
        attribution.uri_loaded();
        assert_eq!((first, attribution.native()), (a, b));
    }

    /// A stop's fence is answered in its turn and leaves the load as it is.
    #[test]
    fn a_fence_is_answered_after_the_load_before_it() {
        let (a, _) = loads();
        let mut attribution = Attribution::default();
        attribution.sent(Command::Load(a));
        attribution.sent(Command::Fence(1));
        let answered = [attribution.uri_loaded(), attribution.uri_loaded()];
        assert_eq!(
            (answered, attribution.native()),
            ([Some(Command::Load(a)), Some(Command::Fence(1))], a)
        );
    }

    /// What the module rests on, on the GstPlay this build runs: every
    /// `set_uri` is answered with its own `uri-loaded`, two sent at once
    /// too, and so is one sent to a GstPlay already stopped; and nothing
    /// of the playback stopped comes after that answer.
    #[test]
    fn gstplay_answers_every_set_uri_once_and_in_order() {
        gst::init().unwrap();
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-uri-loaded");
        let path = dir.join("clip.mkv");
        crate::playback_backend::gst_common::tests::clip(&path);
        let uri = gst::glib::filename_to_uri(&path, None).unwrap();
        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        for sink in ["video-sink", "audio-sink"] {
            play.pipeline()
                .set_property(sink, gst::ElementFactory::make("fakesink").build().unwrap());
        }
        let bus = play.message_bus();
        // What came, in order: `L` an answer, `P` a position, `S` stopped.
        let heard = |until: &dyn Fn(&str) -> bool| {
            let mut heard = String::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !until(&heard) && std::time::Instant::now() < deadline {
                let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) else {
                    continue;
                };
                match gst_play::PlayMessage::parse(&message) {
                    Ok(gst_play::PlayMessage::UriLoaded(_)) => heard.push('L'),
                    Ok(gst_play::PlayMessage::PositionUpdated(_)) => heard.push('P'),
                    Ok(gst_play::PlayMessage::StateChanged(s))
                        if s.state() == gst_play::PlayState::Stopped =>
                    {
                        heard.push('S')
                    }
                    _ => {}
                }
            }
            heard
        };
        play.set_uri(Some(&uri));
        play.set_uri(Some(&uri));
        play.play();
        let started = heard(&|h| h.contains('P'));
        // Stopped while playing, then fenced; then fenced again, stopped.
        play.stop();
        play.set_uri(Some(&uri));
        let first_fence = heard(&|h| h.contains('L'));
        play.stop();
        play.set_uri(Some(&uri));
        let second_fence = heard(&|h| h.contains('L'));
        let _ = play.pipeline().set_state(gst::State::Null);
        assert_eq!(
            (
                started.matches('L').count(),
                first_fence.trim_end_matches('L').contains('L'),
                first_fence.ends_with('L'),
                second_fence.as_str()
            ),
            (2, false, true, "L"),
            "started {started:?}, fenced {first_fence:?}, fenced again {second_fence:?}"
        );
    }

    /// A play or a pause after a stop is kept, not sent: GstPlay would
    /// play the retired load's URI again.
    #[test]
    fn a_stopped_load_is_not_played_again() {
        let mut commands = Coordinator::default();
        commands.load();
        commands.retire();
        assert_eq!(
            (commands.play(), commands.pause(), commands.active()),
            (false, false, None)
        );
    }

    /// Asked to play before the next load, the load still opens paused:
    /// the backend's loads open paused until told to play.
    #[test]
    fn a_load_opens_paused_whatever_was_asked_before() {
        let mut commands = Coordinator::default();
        commands.play();
        commands.load();
        assert_eq!(commands.intent(), Intent::Paused);
    }

    /// A seek with no load is not sent; one with a load is, numbered.
    #[test]
    fn a_seek_needs_a_load_that_plays() {
        let mut commands = Coordinator::default();
        let before = commands.seek(Duration::from_secs(1));
        commands.load();
        let during = commands.seek(Duration::from_secs(2));
        commands.retire();
        let after = commands.seek(Duration::from_secs(3));
        assert_eq!(
            (before, during.map(|s| (s.id, s.to)), after),
            (None, Some((1, Duration::from_secs(2))), None)
        );
    }

    /// The landing of a seek sent before a stop does not land the next
    /// load's: a stop drops the seek it waited on.
    #[test]
    fn a_stop_forgets_the_seek_it_waited_on() {
        let mut commands = Coordinator::default();
        commands.load();
        commands.seek(Duration::from_secs(2));
        commands.retire();
        commands.load();
        assert_eq!(commands.seek_done(), None);
    }

    /// Seeks sent close together land as one, the last: its landing
    /// takes the last seek, and no landing waits after it.
    #[test]
    fn seeks_folded_into_one_land_as_the_last() {
        let mut commands = Coordinator::default();
        commands.load();
        commands.seek(Duration::from_secs(1));
        let last = commands.seek(Duration::from_secs(2));
        assert_eq!(
            (commands.seek_done(), commands.pending_seek()),
            (last, None)
        );
    }

    /// The panel's line says what was asked, what was told and the seek
    /// waited on, and that a stopped engine is stopped.
    #[test]
    fn the_commands_are_described_as_asked_and_told() {
        let mut commands = Coordinator::default();
        let stopped = commands.describe();
        let load = commands.load();
        commands.play();
        commands.observed(BackendState::Paused);
        commands.seek(Duration::from_millis(62_500));
        assert_eq!(
            (stopped.as_str(), commands.describe()),
            (
                "stopped",
                format!("load {load:?}: playing asked, paused told · seek 1 to 62.5s waiting")
            )
        );
    }

    /// What a load says is told while it plays; once stopped, only its
    /// stop; once another is loaded, nothing of it. The engine's
    /// settings are told whichever load said them.
    #[test]
    fn a_retired_load_tells_only_its_stop() {
        let mut commands = Coordinator::default();
        let a = commands.load();
        let ended = Native::Ended;
        let stopped = Native::State(gst_play::PlayState::Stopped);
        let volume = Native::Volume(0.5);
        let playing = commands.accepts(a, &ended);
        commands.retire();
        let after_stop = (commands.accepts(a, &ended), commands.accepts(a, &stopped));
        commands.load();
        let after_next = (
            commands.accepts(a, &ended),
            commands.accepts(a, &stopped),
            commands.accepts(a, &volume),
        );
        assert_eq!(
            (playing, after_stop, after_next),
            (true, (false, true), (false, false, true))
        );
    }
}
