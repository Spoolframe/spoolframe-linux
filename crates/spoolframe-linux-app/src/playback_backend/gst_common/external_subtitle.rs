//! An external subtitle beside the media: playbin3's suburi, and the one
//! guard it needs.
//!
//! playbin3 reads a suburi through a urisourcebin of its own, whose only
//! stream is the subtitle. decodebin3 answers a stream it has not
//! selected with not-linked, and the subtitle's parser has no other
//! stream to carry on with: the typefind in front of it stops with
//! "streaming stopped, reason not-linked" and the engine fails the whole
//! playback. And the subtitle is not selected when it arrives: on each
//! new stream collection the engine keeps the subtitle stream it had, or
//! takes the first text stream, and a file with its own subtitles has
//! one of those first. gst-launch's playbin3 does the same with a
//! suburi beside a file with subtitles in it.
//!
//! So the subtitle's buffers are held at its urisourcebin until it is
//! the stream the engine shows: the engine picks it once it lists
//! it ([`ExternalSubtitle::showable`]), then lets them through. Turned
//! off from the menu, it stays selected and the overlay is silenced.
//! Picked away from for another subtitle, its buffers are dropped from
//! then on, not refused; one already waiting in decodebin3's queue can
//! still meet the not-linked, which the player then recovers from (see
//! [`ExternalSubtitle::caused`]).
//!
//! # Attachments
//!
//! Each subtitle given ([`ExternalSubtitle::attach`]), the same file again
//! too, is an attachment with a number of its own. Every probe on a
//! source's pad is the attachment's it was put there for: one of an
//! attachment since replaced removes itself when it next sees data, and
//! its late stream-start or buffers change nothing of the new one. The
//! holds are the attachment's: let go when it is shown, replaced or taken
//! away (a stop, a new load, the backend going), and a hold put on a pad
//! just as its attachment was replaced is taken off at once. Nothing
//! native is called with the lock held: a pad's probes and an overlay's
//! properties take locks of their own, which a streaming thread may hold
//! while it waits for this one.
//!
//! A pick lets the buffers through only if nothing since made it stale:
//! the epoch moves on with each attachment, each new pipeline reading it
//! (GstPlay restarts for a subtitle) and each pick of another stream. So
//! a pick made for one attachment ([`ExternalSubtitle::pick_and_pass`])
//! lets through only that attachment's buffers, and one an engine carries
//! out later ([`ExternalSubtitle::show_later`], [`Shown`]: Clapper's, on its
//! playsink thread) none of a pipeline or a pick that came meanwhile. A
//! pick of another stream that fails ([`ExternalSubtitle::begin_pick`],
//! [`ExternalSubtitle::undo`]) leaves the subtitle as it was: shown, not
//! dropped or silenced.

use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use gst::glib;
use gst::prelude::*;

use crate::playback_backend::MediaInfo;

/// How long a reread waits for the subtitle to be drawn (SpoolframeGst's
/// `external_playing`): playsink rebuilds in some milliseconds; a media
/// with no video has no overlay to draw it, and seeks after this.
pub(crate) const DRAWN_WAIT: Duration = Duration::from_secs(2);

/// The external subtitle given to the engine, and what holds its buffers.
/// Cheap to clone: every clone is the same subtitle.
#[derive(Clone, Default)]
pub struct ExternalSubtitle(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    /// The attachment: one more for each subtitle given. Its probes and
    /// holds are this attachment's.
    generation: u64,
    /// Moved on whenever a pick made before no longer lets the buffers
    /// through: a new attachment, a new pipeline reading it, or another
    /// subtitle picked.
    epoch: u64,
    /// The subtitle's URI, as given to the engine.
    uri: Option<String>,
    /// Its stream, from the stream-start its urisourcebin sends.
    stream: Option<String>,
    /// The urisourcebins read it, by path: an error from inside one is
    /// the subtitle's.
    sources: Vec<String>,
    held: Vec<(gst::Pad, gst::PadProbeId)>,
    flow: Flow,
    /// Turned off from the menu while it showed.
    hidden: bool,
    /// Given mid-play: read from where playback is once shown.
    mid_play: bool,
    /// Shown mid-play: read again from where playback is once the engine
    /// plays ([`ExternalSubtitle::take_reread`]).
    reread: bool,
    /// Its segment reached an overlay since the pipeline reading it
    /// started: playsink has rebuilt itself for it, and a seek no longer
    /// meets that rebuild ([`ExternalSubtitle::wait_drawn`]).
    drawn: bool,
    /// Told when `drawn` is, or the attachment changes.
    drawn_changed: Arc<Condvar>,
    /// The overlays that draw subtitles, to silence while it is hidden.
    overlays: Vec<glib::WeakRef<gst::Element>>,
}

/// What happens to the subtitle's buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Flow {
    /// Held until it is shown: not yet selected.
    #[default]
    Held,
    Passing,
    /// Picked away from: dropped, so its source does not fail.
    Dropping,
}

/// An attachment's subtitle, known to the engine and ready to be shown
/// ([`ExternalSubtitle::showable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Showable {
    epoch: u64,
    /// Its stream, to pick.
    pub stream: String,
    /// Whether the media can seek: a subtitle given mid-play is read again
    /// from where playback is only then.
    seekable: bool,
}

/// What a pick of another stream changed, to undo if the engine refuses
/// it ([`ExternalSubtitle::begin_pick`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    generation: u64,
    flow: Flow,
    /// The epoch before the pick, and after it: given back by an undo if
    /// nothing moved it since.
    epochs: (u64, u64),
    hidden: bool,
    /// The pick turned subtitles off while the subtitle showed: it is
    /// hidden instead, and the engine is left as it is.
    pub hiding: bool,
}

impl ExternalSubtitle {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        lock(&self.0)
    }

    /// Watches `playbin` for the urisourcebins that read the subtitle.
    pub fn watch(&self, playbin: &gst::Element) {
        let Some(bin) = playbin.downcast_ref::<gst::Bin>() else {
            return;
        };
        let weak = Arc::downgrade(&self.0);
        bin.connect_deep_element_added(move |_, _, element| {
            let factory = element.factory().map(|f| f.name());
            if factory.as_deref() == Some("subtitleoverlay") {
                if let Some(inner) = weak.upgrade() {
                    let hidden = {
                        let mut inner = lock(&inner);
                        inner.overlays.push(element.downgrade());
                        inner.hidden
                    };
                    element.set_property("silent", hidden);
                }
                if let Some(pad) = element.static_pad("subtitle_sink") {
                    follow_overlay_input(&weak, &pad);
                }
                return;
            }
            if factory.as_deref() != Some("urisourcebin") {
                return;
            }
            // Known by its URI, which may come after it is added. One
            // that cannot read the file fails before it has a pad.
            if let Some(inner) = weak.upgrade() {
                ExternalSubtitle(inner).source_bin(element);
            }
            let bin_weak = weak.clone();
            element.connect_notify(Some("uri"), move |element, _| {
                if let Some(inner) = bin_weak.upgrade() {
                    ExternalSubtitle(inner).source_bin(element);
                }
            });
            let weak = weak.clone();
            element.connect_pad_added(move |element, pad| {
                if let Some(inner) = weak.upgrade() {
                    ExternalSubtitle(inner).source_pad(element, pad);
                }
            });
        });
    }

    /// A urisourcebin, kept by its path if it reads the subtitle: an
    /// error from inside it is the subtitle's.
    fn source_bin(&self, element: &gst::Element) {
        let uri = element.property::<Option<String>>("uri");
        let path = element.path_string().to_string();
        let mut inner = self.lock();
        if inner.uri.is_none() || uri != inner.uri {
            return;
        }
        if !inner.sources.contains(&path) {
            inner.sources.push(path);
        }
    }

    /// The subtitle the engine is given now, by URI; `None` for none: a new
    /// attachment. Its buffers are held again until it is shown, and
    /// the last attachment's holds go. `mid_play` when it joins media
    /// already playing, rather than opening with it.
    pub fn attach(&self, uri: Option<String>, mid_play: bool) {
        let (held, generation) = {
            let mut inner = self.lock();
            inner.generation += 1;
            inner.epoch += 1;
            inner.uri = uri.clone();
            inner.mid_play = mid_play;
            inner.reread = false;
            inner.drawn = false;
            inner.drawn_changed.notify_all();
            inner.stream = None;
            inner.sources.clear();
            inner.flow = Flow::Held;
            (std::mem::take(&mut inner.held), inner.generation)
        };
        tracing::debug!(
            generation,
            ?uri,
            mid_play,
            released = held.len(),
            "the external subtitle is attached"
        );
        release(held);
        self.hide(false);
    }

    /// The attachment now.
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// A urisourcebin's pad: held, if it reads the subtitle. On a
    /// streaming thread.
    fn source_pad(&self, element: &gst::Element, pad: &gst::Pad) {
        let uri = element.property::<Option<String>>("uri");
        let started = pad
            .sticky_event::<gst::event::StreamStart>(0)
            .map(|start| start.stream_id().to_owned());
        let generation = {
            let mut inner = self.lock();
            if inner.uri.is_none() || uri != inner.uri {
                return;
            }
            // A new urisourcebin is a new pipeline (GstPlay restarts for
            // a subtitle, the same file's too): nothing is selected in it
            // yet, and no pick before it stands.
            inner.flow = Flow::Held;
            inner.epoch += 1;
            // Not drawn from this pipeline yet: playsink rebuilds once it
            // is picked.
            inner.drawn = false;
            if started.is_some() {
                inner.stream = started.clone();
            }
            inner.generation
        };
        let weak = Arc::downgrade(&self.0);
        pad.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST,
            move |_, info| on_data(&weak, generation, info),
        );
        let weak = Arc::downgrade(&self.0);
        let hold = pad.add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, _| match current(&weak, generation) {
                // Held until shown; an attachment since replaced lets go.
                true => gst::PadProbeReturn::Ok,
                false => gst::PadProbeReturn::Remove,
            },
        );
        let Some(hold) = hold else { return };
        let stale = {
            let mut inner = self.lock();
            if inner.generation == generation && inner.flow == Flow::Held {
                inner.held.push((pad.clone(), hold));
                None
            } else {
                Some(hold)
            }
        };
        tracing::debug!(
            generation,
            stream = ?started,
            pad = %pad.name(),
            kept = stale.is_none(),
            "the external subtitle's source is held"
        );
        if let Some(hold) = stale {
            // Shown, or replaced, while the hold went on.
            pad.remove_probe(hold);
        }
    }

    /// How many of its source's pads are held now.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.lock().held.len()
    }

    /// Whether `uri` is the subtitle's: an error from its source names it.
    #[cfg_attr(not(feature = "clapper"), allow(dead_code))] // only Clapper calls it
    pub fn is_uri(&self, uri: &str) -> bool {
        self.lock().uri.as_deref() == Some(uri)
    }

    /// The subtitle's stream, once its source has started.
    pub fn stream(&self) -> Option<String> {
        self.lock().stream.clone()
    }

    /// Where the subtitle is, in a few words for the diagnostics panel;
    /// `None` with no subtitle given.
    pub fn describe(&self) -> Option<String> {
        let inner = self.lock();
        inner.uri.as_ref()?;
        let flow = match (inner.flow, inner.hidden, inner.stream.is_some()) {
            (_, true, _) => "hidden",
            (Flow::Held, _, false) => "opening",
            (Flow::Held, _, true) => "held for its pick",
            (Flow::Passing, _, _) => "shown",
            (Flow::Dropping, _, _) => "picked away from",
        };
        Some(format!(
            "external subtitle {}: {flow}, {} held",
            inner.generation,
            inner.held.len()
        ))
    }

    /// Whether `stream` is this attachment's subtitle stream.
    pub fn is_current_stream(&self, stream: &str) -> bool {
        let inner = self.lock();
        inner.uri.is_some() && inner.stream.as_deref() == Some(stream)
    }

    /// The subtitle, if `info` lists it and it waits to be shown: for an
    /// engine that picks it later, elsewhere (SpoolframeGst's `show_external`).
    pub fn showable(&self, info: &MediaInfo) -> Option<Showable> {
        let inner = self.lock();
        if inner.flow != Flow::Held {
            return None;
        }
        let stream = inner.stream.clone()?;
        if !info.subtitles.iter().any(|s| s.id.0 == stream) {
            return None;
        }
        Some(Showable {
            epoch: inner.epoch,
            stream,
            seekable: info.seekable,
        })
    }

    /// Shows the subtitle if `info` lists it, for any engine on playbin3:
    /// `pick` makes the engine show stream `id`, and says whether it does
    /// now. Clapper shows later ([`Self::show_later`]); GstPlay through
    /// SpoolframeGst's `show_external`.
    #[cfg(test)]
    pub fn show_by(&self, info: &MediaInfo, pick: impl FnOnce(&str) -> bool) -> bool {
        self.showable(info)
            .is_some_and(|showable| self.pick_and_pass(&showable, pick))
    }

    /// `pick`s `showable`'s stream, then lets its buffers through, unless
    /// its attachment was replaced meanwhile: an old pick never lets a new
    /// attachment's buffers go.
    pub(crate) fn pick_and_pass(
        &self,
        showable: &Showable,
        pick: impl FnOnce(&str) -> bool,
    ) -> bool {
        pick(&showable.stream) && self.pass(showable.epoch, Some(showable.seekable)).is_some()
    }

    /// [`Self::show_by`] for an engine that shows the pick later: `pick`
    /// asks it to show stream `id`, and says whether it will. The buffers
    /// are let through at [`Shown::done`], once it does.
    #[cfg_attr(not(feature = "clapper"), allow(dead_code))] // only Clapper calls it
    pub fn show_later(&self, info: &MediaInfo, pick: impl FnOnce(&str) -> bool) -> Option<Shown> {
        let showable = self.showable(info)?;
        if !pick(&showable.stream) {
            return None;
        }
        Some(Shown {
            subtitle: self.clone(),
            epoch: showable.epoch,
            reread: Some(showable.seekable),
        })
    }

    /// Lets the buffers through for a pick made at `epoch`, unless that is
    /// stale; the flow before, if it did. `reread` for a show (the media's
    /// seekable): only a held subtitle is shown, and one given mid-play is
    /// read again from where playback is; `None` for a pick from the menu.
    fn pass(&self, epoch: u64, reread: Option<bool>) -> Option<Flow> {
        let (flow, held) = {
            let mut inner = self.lock();
            let shows_held = reread.is_none() || inner.flow == Flow::Held;
            if inner.epoch != epoch || !shows_held {
                tracing::debug!(
                    epoch,
                    now = inner.epoch,
                    "a stale pick of the external subtitle"
                );
                return None;
            }
            if let Some(seekable) = reread {
                inner.reread = std::mem::take(&mut inner.mid_play) && seekable;
            }
            let flow = std::mem::replace(&mut inner.flow, Flow::Passing);
            (flow, std::mem::take(&mut inner.held))
        };
        tracing::debug!(
            epoch,
            released = held.len(),
            "the external subtitle's buffers go through"
        );
        release(held);
        Some(flow)
    }

    /// Waits up to `limit` for the subtitle's segment to reach an overlay;
    /// whether it did. A new attachment meanwhile ends the wait.
    pub(crate) fn wait_drawn(&self, limit: Duration) -> bool {
        let inner = self.lock();
        let generation = inner.generation;
        let changed = inner.drawn_changed.clone();
        let (inner, _) = changed
            .wait_timeout_while(inner, limit, |inner| {
                !inner.drawn && inner.generation == generation
            })
            .unwrap_or_else(|e| e.into_inner());
        inner.drawn && inner.generation == generation
    }

    /// Whether the subtitle, shown mid-play, is to be read again from
    /// where playback is now that the engine plays (SpoolframeGst's
    /// `external_playing`); true once.
    pub fn take_reread(&self) -> bool {
        std::mem::take(&mut self.lock().reread)
    }

    /// Before the engine is told to show `stream` (`None`: none). Turned
    /// off while it shows, it is hidden instead, and true says the engine is
    /// to be left as it is. Picked away from, its buffers are dropped
    /// from now on.
    pub fn picking(&self, stream: Option<&str>) -> bool {
        self.begin_pick(stream).hiding
    }

    /// [`Self::picking`], with what it changed, for [`Self::undo`] if the
    /// engine then refuses the pick.
    pub fn begin_pick(&self, stream: Option<&str>) -> Pick {
        let pick = {
            let mut inner = self.lock();
            // Passing only while the engine shows it.
            let showing = inner.uri.is_some() && inner.flow == Flow::Passing;
            let before = inner.epoch;
            if stream.is_some() && inner.stream.as_deref() != stream {
                inner.epoch += 1;
            }
            let pick = Pick {
                generation: inner.generation,
                flow: inner.flow,
                epochs: (before, inner.epoch),
                hidden: inner.hidden,
                hiding: showing && stream.is_none(),
            };
            if showing && stream.is_some() && inner.stream.as_deref() != stream {
                inner.flow = Flow::Dropping;
            }
            pick
        };
        self.hide(pick.hiding);
        pick
    }

    /// The engine refused `pick`: the subtitle is as it was before it,
    /// unless it was replaced since.
    pub fn undo(&self, pick: Pick) {
        let undone = {
            let mut inner = self.lock();
            let undone = inner.generation == pick.generation;
            if undone {
                inner.flow = pick.flow;
                if inner.epoch == pick.epochs.1 {
                    inner.epoch = pick.epochs.0;
                }
            }
            undone
        };
        tracing::debug!(
            generation = pick.generation,
            undone,
            "a refused pick is undone"
        );
        if undone {
            self.hide(pick.hidden);
        }
    }

    fn hide(&self, hidden: bool) {
        let overlays: Vec<_> = {
            let mut inner = self.lock();
            inner.hidden = hidden;
            inner.overlays.retain(|o| o.upgrade().is_some());
            inner.overlays.iter().filter_map(|o| o.upgrade()).collect()
        };
        for overlay in overlays {
            overlay.set_property("silent", hidden);
        }
    }

    /// After the engine was told to show `stream`. Whether it is the
    /// subtitle coming back after its buffers were dropped: then only a
    /// seek reads them again.
    pub fn picked(&self, stream: Option<&str>) -> bool {
        self.picked_later(stream).is_some_and(Shown::done)
    }

    /// [`Self::picked`] for an engine that shows the pick later: `None`
    /// if `stream` is not the subtitle, else what lets its buffers
    /// through once the engine shows it.
    pub fn picked_later(&self, stream: Option<&str>) -> Option<Shown> {
        let inner = self.lock();
        if stream.is_none() || inner.stream.as_deref() != stream {
            return None;
        }
        Some(Shown {
            subtitle: self.clone(),
            epoch: inner.epoch,
            reread: None,
        })
    }

    /// Whether `message`, an engine's error in GstPlay's words, comes
    /// from inside the subtitle's source rather than the media's.
    pub fn caused(&self, message: &str) -> bool {
        let inner = self.lock();
        inner.sources.iter().any(|path| from_element(message, path))
    }
}

/// The subtitle picked, its buffers held until the engine shows it
/// ([`ExternalSubtitle::show_later`], [`ExternalSubtitle::picked_later`]).
/// Let through earlier, they meet decodebin3 with the stream not yet
/// selected, and its not-linked fails the subtitle.
#[must_use = "the subtitle's buffers stay held until done"]
pub struct Shown {
    subtitle: ExternalSubtitle,
    epoch: u64,
    /// For a show (not a pick from the menu): whether the media can seek,
    /// so a subtitle given mid-play is read again from where it is.
    reread: Option<bool>,
}

impl Shown {
    /// The engine shows the subtitle: its buffers go through, unless it
    /// was given again, another pipeline reads it or another subtitle was
    /// picked since. Whether it is the subtitle coming back after its
    /// buffers were dropped: then only a seek reads them again.
    pub fn done(self) -> bool {
        self.subtitle.pass(self.epoch, self.reread) == Some(Flow::Dropping)
    }
}

fn lock<T>(inner: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic on a streaming thread leaves the state as it was.
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks the subtitle drawn once its segment reaches `pad`, an overlay's
/// subtitle input: that gets through only once playsink has rebuilt
/// itself for it. Another stream's (the file's own subtitles) says nothing
/// of it.
fn follow_overlay_input(inner: &Weak<Mutex<Inner>>, pad: &gst::Pad) {
    let inner = inner.clone();
    // The stream on the overlay's input now.
    let stream = Mutex::new(None::<String>);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        match event.view() {
            gst::EventView::StreamStart(start) => {
                *lock(&stream) = Some(start.stream_id().to_owned());
            }
            gst::EventView::Segment(_) => {
                let Some(inner) = inner.upgrade() else {
                    return gst::PadProbeReturn::Remove;
                };
                let stream = lock(&stream).clone();
                let mut inner = lock(&inner);
                if inner.uri.is_some() && stream.is_some() && inner.stream == stream {
                    inner.drawn = true;
                    inner.drawn_changed.notify_all();
                }
            }
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
}

/// Whether `generation` is the attachment now.
fn current(inner: &Weak<Mutex<Inner>>, generation: u64) -> bool {
    inner
        .upgrade()
        .is_some_and(|inner| lock(&inner).generation == generation)
}

fn release(held: Vec<(gst::Pad, gst::PadProbeId)>) {
    for (pad, probe) in held {
        pad.remove_probe(probe);
    }
}

/// The subtitle's stream id as it starts, and its buffers dropped once it
/// is picked away from; for attachment `generation`, which a replaced one
/// removes.
fn on_data(
    inner: &Weak<Mutex<Inner>>,
    generation: u64,
    info: &mut gst::PadProbeInfo,
) -> gst::PadProbeReturn {
    let Some(inner) = inner.upgrade() else {
        return gst::PadProbeReturn::Remove;
    };
    let mut inner = lock(&inner);
    if inner.generation != generation {
        drop(inner);
        tracing::debug!(generation, "a replaced external subtitle's probe goes");
        return gst::PadProbeReturn::Remove;
    }
    match &info.data {
        Some(gst::PadProbeData::Event(event)) => {
            if let gst::EventView::StreamStart(start) = event.view() {
                inner.stream = Some(start.stream_id().to_owned());
            }
            gst::PadProbeReturn::Ok
        }
        _ if inner.flow == Flow::Dropping => gst::PadProbeReturn::Drop,
        _ => gst::PadProbeReturn::Ok,
    }
}

/// Whether `message` is GstPlay's "Error from element <path>: …" for the
/// element at `path` or one inside it.
fn from_element(message: &str, path: &str) -> bool {
    crate::playback_backend::gst_common::error_element_path(message)
        .and_then(|element| element.strip_prefix(path))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::playback_backend::{LoadId, SubtitleTrack, TrackId};

    const SOURCE: &str =
        "/GstPlayBin3:playbin3/GstURIDecodeBin3:uridecodebin3/GstURISourceBin:urisourcebin2";

    #[test]
    fn an_error_is_the_subtitles_when_it_is_from_its_source_or_inside_it() {
        let media = "Error from element /GstPlayBin3:playbin3/GstPlaySink:playsink: \
                     The stream is in the wrong format.";
        // (label, message, is the subtitles)
        let cases = [
            (
                "inside the source",
                format!(
                    "Error from element {SOURCE}/GstParseBin:parsebin2/GstTypeFindElement:typefind: \
                     GStreamer encountered a general stream error."
                ),
                true,
            ),
            (
                "from the source itself",
                format!("Error from element {SOURCE}: Resource not found."),
                true,
            ),
            (
                "from a source with a longer name",
                format!("Error from element {SOURCE}0/GstParseBin:parsebin0: Failed."),
                false,
            ),
            ("from the media", media.to_owned(), false),
        ];
        for (label, message, want) in cases {
            assert_eq!(from_element(&message, SOURCE), want, "{label}");
        }
    }

    /// A urisourcebin reading `uri`, and a pad of its, linked to a sink
    /// that takes anything: as playbin3 gives the subtitle's source.
    struct Source {
        bin: gst::Element,
        pad: gst::Pad,
        sink: gst::Element,
    }

    impl Source {
        fn new(uri: &str) -> Self {
            gst::init().unwrap();
            let bin = gst::ElementFactory::make("urisourcebin")
                .property("uri", uri)
                .build()
                .unwrap();
            let sink = gst::ElementFactory::make("fakesink")
                .property("async", false)
                .build()
                .unwrap();
            sink.set_state(gst::State::Playing).unwrap();
            let pad = gst::Pad::builder(gst::PadDirection::Src).build();
            pad.set_active(true).unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
            Self { bin, pad, sink }
        }

        /// The subtitle's watcher learns of the pad, as when urisourcebin
        /// adds it.
        fn added_to(&self, subtitle: &ExternalSubtitle) {
            subtitle.source_pad(&self.bin, &self.pad);
        }

        fn start(&self, stream: &str) {
            self.pad.push_event(gst::event::StreamStart::new(stream));
            self.pad.push_event(gst::event::Caps::new(
                &gst::Caps::builder("text/x-raw")
                    .field("format", "utf8")
                    .build(),
            ));
            self.pad
                .push_event(gst::event::Segment::new(&gst::FormattedSegment::<
                    gst::ClockTime,
                >::new()));
        }

        /// Pushes a buffer from a thread of its own: whether it got
        /// through within a second, or was held.
        fn pushes_through(&self) -> std::thread::JoinHandle<()> {
            let pad = self.pad.clone();
            std::thread::spawn(move || {
                let _ = pad.push(gst::Buffer::from_slice(b"cue".to_vec()));
            })
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            let _ = self.sink.set_state(gst::State::Null);
        }
    }

    /// Whether `thread` ends within `limit`.
    fn ends_within(thread: &std::thread::JoinHandle<()>, limit: Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if thread.is_finished() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        thread.is_finished()
    }

    fn listing(stream: &str) -> MediaInfo {
        MediaInfo {
            load: LoadId::default().next(),
            seekable: true,
            duration: None,
            video: Vec::new(),
            audio: Vec::new(),
            subtitles: vec![SubtitleTrack {
                id: TrackId(stream.to_owned()),
                language: None,
                codec: None,
            }],
        }
    }

    /// A subtitle given again (a retimed file, the same one after a
    /// reload) while the last one's source starts late: the late source's
    /// stream is not taken for the new attachment's.
    #[test]
    fn a_replaced_subtitles_late_stream_start_is_not_the_new_ones() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///old.srt".into()), false);
        let old = Source::new("file:///old.srt");
        old.added_to(&subtitle);
        subtitle.attach(Some("file:///new.srt".into()), true);
        old.start("old-stream");
        assert_eq!(subtitle.stream(), None);
    }

    /// A subtitle replaced while its source is held lets that source go:
    /// its buffers no longer wait for a pick that will not come.
    #[test]
    fn a_subtitle_replaced_while_held_lets_its_source_go() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///old.srt".into()), false);
        let old = Source::new("file:///old.srt");
        old.added_to(&subtitle);
        old.start("old-stream");
        let pushed = old.pushes_through();
        let held = !ends_within(&pushed, Duration::from_millis(300));
        subtitle.attach(Some("file:///new.srt".into()), false);
        let let_go = ends_within(&pushed, Duration::from_secs(2));
        assert_eq!((held, let_go), (true, true), "(held, let go once replaced)");
    }

    /// A pick that lasts past its subtitle's replacement (the pick is
    /// slow, the user gives a retimed file meanwhile) lets none of the
    /// new subtitle's buffers through: the new one waits for its own pick.
    #[test]
    fn a_pick_of_a_replaced_subtitle_does_not_let_the_new_one_through() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///old.srt".into()), false);
        let old = Source::new("file:///old.srt");
        old.added_to(&subtitle);
        old.start("old-stream");
        let new = Source::new("file:///new.srt");
        let shown = subtitle.show_by(&listing("old-stream"), |_| {
            subtitle.attach(Some("file:///new.srt".into()), false);
            new.added_to(&subtitle);
            true
        });
        new.start("new-stream");
        let pushed = new.pushes_through();
        let held = !ends_within(&pushed, Duration::from_millis(300));
        // Let it go, so the thread ends.
        subtitle.attach(None, false);
        assert_eq!(
            (shown, held),
            (false, true),
            "(the old pick shown, the new subtitle still held)"
        );
    }

    /// A show an engine carries out later (Clapper's, from its playsink
    /// thread), made before GstPlay's restart for the subtitle, lets none
    /// of the new pipeline's buffers through: that one waits for its own
    /// pick.
    #[test]
    fn a_later_show_from_before_a_new_pipeline_lets_none_of_its_buffers_through() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///shown.srt".into()), false);
        let first = Source::new("file:///shown.srt");
        first.added_to(&subtitle);
        first.start("shown-stream");
        let shown = subtitle
            .show_later(&listing("shown-stream"), |_| true)
            .expect("listed and held");
        let second = Source::new("file:///shown.srt");
        second.added_to(&subtitle);
        second.start("shown-stream");
        let pushed = second.pushes_through();
        let _ = shown.done();
        let held = !ends_within(&pushed, Duration::from_millis(300));
        // Let it go, so the thread ends.
        subtitle.attach(None, false);
        assert!(held, "the old show let the new pipeline's buffers through");
    }

    /// The subtitle is drawn once its own segment reaches an overlay, not
    /// the file's own subtitle's: only then has playsink rebuilt itself for
    /// it, and a reread's seek may go.
    #[test]
    fn the_subtitle_is_drawn_once_its_own_segment_reaches_an_overlay() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///shown.srt".into()), true);
        let source = Source::new("file:///shown.srt");
        source.added_to(&subtitle);
        source.start("shown-stream");
        // The overlay's subtitle input, fed as playsink feeds it.
        let overlay = Source::new("file:///unrelated");
        follow_overlay_input(&Arc::downgrade(&subtitle.0), &overlay.pad);
        overlay.start("the-files-own-stream");
        let by_another = subtitle.wait_drawn(Duration::from_millis(100));
        let pad = overlay.pad.clone();
        let fed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            pad.push_event(gst::event::StreamStart::new("shown-stream"));
            pad.push_event(gst::event::Caps::new(
                &gst::Caps::builder("text/x-raw")
                    .field("format", "utf8")
                    .build(),
            ));
            pad.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
                gst::ClockTime,
            >::new()));
        });
        let by_its_own = subtitle.wait_drawn(Duration::from_secs(2));
        fed.join().unwrap();
        assert_eq!(
            (by_another, by_its_own),
            (false, true),
            "(drawn by another stream's segment, by its own)"
        );
    }

    /// A pick of another subtitle that the engine refuses changes nothing
    /// of a show still to be carried out: once it is, the external
    /// subtitle's buffers go through.
    #[test]
    fn a_refused_pick_leaves_a_later_show_standing() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///shown.srt".into()), false);
        let source = Source::new("file:///shown.srt");
        source.added_to(&subtitle);
        source.start("shown-stream");
        let shown = subtitle
            .show_later(&listing("shown-stream"), |_| true)
            .expect("listed and held");
        let pick = subtitle.begin_pick(Some("embedded-stream"));
        subtitle.undo(pick);
        let pushed = source.pushes_through();
        let _ = shown.done();
        let through = ends_within(&pushed, Duration::from_secs(2));
        // Let it go, if it was not, so the thread ends.
        subtitle.attach(None, false);
        assert!(through, "the show was lost to the refused pick");
    }

    /// A pick of another subtitle that GstPlay refuses leaves the
    /// external subtitle shown: its buffers pass, not dropped, and it is
    /// not silenced. GstPlay here has no media, so it refuses any stream.
    #[test]
    fn a_refused_pick_of_another_subtitle_leaves_the_external_one_shown() {
        let subtitle = ExternalSubtitle::default();
        subtitle.attach(Some("file:///shown.srt".into()), false);
        let source = Source::new("file:///shown.srt");
        source.added_to(&subtitle);
        source.start("shown-stream");
        assert!(subtitle.show_by(&listing("shown-stream"), |_| true));
        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        use crate::playback_backend::spoolframe_gst::tracks;
        let listed = listing("embedded-stream");
        let refused = tracks::resolve_subtitle(&play, &listed, Some(0)).and_then(|id| {
            tracks::apply_subtitle(&play, id.as_deref(), listed.seekable, &subtitle)
        });
        let (flow, hidden) = {
            let inner = subtitle.lock();
            (inner.flow, inner.hidden)
        };
        assert_eq!(
            (refused.is_err(), flow, hidden),
            (true, Flow::Passing, false),
            "(refused, the external subtitle's buffers, silenced)"
        );
    }
}
