//! Subtitles in the app's face, SRT's tags drawn as styling, and the
//! plain readiness heuristic over playsink's subtitleoverlay.

use gst::prelude::*;

use crate::playback_backend::SubtitleReadiness;

/// The face text subtitles are drawn in: the app's own, not whatever
/// fontconfig falls back to (a serif, here). The overlay scales the size
/// with the picture.
const SUBTITLE_FONT: &str = "Figtree SemiBold 18";

/// Text subtitles in the app's face, and SRT's tags in the file's own
/// text streams drawn as styling, not as letters (see [`srt_markup`]).
///
/// [`srt_markup`]: crate::srt_markup
pub(crate) fn style_subtitles(pipeline: &gst::Element) {
    pipeline.set_property("subtitle-font-desc", SUBTITLE_FONT);
    on_subtitle_overlay(pipeline, mark_up_srt);
}

/// Calls `found` with the subtitle input of each subtitleoverlay
/// `pipeline` makes: playsink makes one when a text stream is linked.
pub(crate) fn on_subtitle_overlay(
    pipeline: &gst::Element,
    found: impl Fn(&gst::Pad) + Send + Sync + 'static,
) {
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return;
    };
    bin.connect_deep_element_added(move |_, _, element| {
        let overlay = element
            .factory()
            .is_some_and(|f| f.name() == "subtitleoverlay");
        if overlay && let Some(pad) = element.static_pad("subtitle_sink") {
            found(&pad);
        }
    });
}

/// What `event`, on an overlay's subtitle input, says of its readiness
/// (see [`follow_overlay`]); `None` for an event that says nothing.
pub(crate) fn readiness_of(event: &gst::EventRef) -> Option<SubtitleReadiness> {
    match event.type_() {
        gst::EventType::Caps => Some(SubtitleReadiness::Pending),
        gst::EventType::Segment => Some(SubtitleReadiness::Rendering),
        _ => None,
    }
}

/// Follows the subtitleoverlays `pipeline` makes into `state`: where
/// playsink's subtitleoverlay is with a subtitle stream, as
/// [`SubtitleReadiness`] says it.
///
/// Given a subtitle's format, the overlay blocks its subtitle input and
/// rebuilds itself with a renderer the next time video reaches it
/// ([`SubtitleReadiness::Pending`]). Paused after the preroll, no video
/// comes: the rebuild waits for the next video to flow, a seek's among it.
/// On nimble (Banshee S04E04 resumed, VA-API or not) the resume's flushing
/// seek met that rebuild, its flush was lost ("vqueue: Failed to push
/// event"), and GstPlay stayed paused for good. Rebuilt, it draws the
/// subtitle ([`SubtitleReadiness::Rendering`]): the segment after the
/// format gets through only once its pads are unblocked.
#[cfg_attr(not(feature = "clapper"), allow(dead_code))] // only Clapper calls it
pub(crate) fn follow_overlay(
    pipeline: &gst::Element,
    state: &std::sync::Arc<tokio::sync::watch::Sender<SubtitleReadiness>>,
) {
    let state = std::sync::Arc::downgrade(state);
    on_subtitle_overlay(pipeline, move |pad| {
        let state = state.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(now) = readiness_of(event) else {
                return gst::PadProbeReturn::Ok;
            };
            if let Some(state) = state.upgrade() {
                state.send_replace(now);
            }
            gst::PadProbeReturn::Ok
        });
    });
}

/// Text into the overlay with SRT's tags in it, as styling: plain `utf8`
/// becomes Pango markup (its caps say so, and each cue is converted), and
/// markup with escaped SRT tags in it is converted back (see
/// [`crate::srt_markup`]). Other markup, an external SRT's through
/// subparse among it, passes as it is.
fn mark_up_srt(pad: &gst::Pad) {
    use std::sync::atomic::{AtomicU8, Ordering};
    const OTHER: u8 = 0;
    const PLAIN: u8 = 1;
    const MARKUP: u8 = 2;
    let text = AtomicU8::new(OTHER);
    pad.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
        move |_, info| {
            match &mut info.data {
                Some(gst::PadProbeData::Event(event)) => {
                    let gst::EventView::Caps(caps) = event.view() else {
                        return gst::PadProbeReturn::Ok;
                    };
                    let format = caps
                        .caps()
                        .structure(0)
                        .filter(|s| s.name() == "text/x-raw")
                        .and_then(|s| s.get::<String>("format").ok());
                    let kind = match format.as_deref() {
                        Some("utf8") => PLAIN,
                        Some("pango-markup") => MARKUP,
                        _ => OTHER,
                    };
                    text.store(kind, Ordering::Relaxed);
                    if kind == PLAIN {
                        let mut markup = caps.caps_owned();
                        markup.make_mut().set("format", "pango-markup");
                        *event = gst::event::Caps::new(&markup);
                    }
                }
                Some(gst::PadProbeData::Buffer(buffer)) => {
                    let kind = text.load(Ordering::Relaxed);
                    if kind == OTHER {
                        return gst::PadProbeReturn::Ok;
                    }
                    let Ok(map) = buffer.map_readable() else {
                        return gst::PadProbeReturn::Ok;
                    };
                    let cue = String::from_utf8_lossy(&map);
                    let marked = match kind {
                        PLAIN => Some(crate::srt_markup::to_pango(&cue)),
                        _ => crate::srt_markup::repair_escaped(&cue),
                    };
                    drop(map);
                    if let Some(marked) = marked {
                        let mut out = gst::Buffer::from_mut_slice(marked.into_bytes());
                        {
                            let out = out.get_mut().expect("a new buffer is writable");
                            out.set_pts(buffer.pts());
                            out.set_dts(buffer.dts());
                            out.set_duration(buffer.duration());
                        }
                        *buffer = out;
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::playback_backend::gst_common::tests::wait_for_eos;

    /// A second of tiny raw video with one SRT cue muxed in as Matroska's
    /// S_TEXT/UTF8, as a ripped file carries it.
    fn file_with_a_tagged_cue(path: &Path) {
        let mux = gst::parse::launch(&format!(
            "videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48,framerate=10/1 \
             ! matroskamux name=mux ! filesink location={} \
             appsrc name=text format=time caps=text/x-raw,format=utf8 ! mux.subtitle_%u",
            path.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        // appsrc by its action signals: no gstreamer-app crate for a test.
        let text = mux.by_name("text").unwrap();
        mux.set_state(gst::State::Playing).unwrap();
        let mut cue =
            gst::Buffer::from_slice(b"<font color=\"white\">PB&J under the bridge</font>".to_vec());
        {
            let cue = cue.get_mut().unwrap();
            cue.set_pts(gst::ClockTime::ZERO);
            cue.set_duration(gst::ClockTime::from_mseconds(800));
        }
        let _ = text.emit_by_name::<gst::FlowReturn>("push-buffer", &[&cue]);
        let _ = text.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        wait_for_eos(&mux);
    }

    #[test]
    #[ignore = "needs GStreamer's base and good plugins; run on its own"]
    fn a_cue_in_the_file_reaches_the_overlay_as_styling() {
        gst::init().unwrap();
        let dir = tempfile_dir();
        let path = dir.join("cue.mkv");
        file_with_a_tagged_cue(&path);
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", format!("file://{}", path.display()))
            .property(
                "video-sink",
                gst::ElementFactory::make("fakesink")
                    .property("sync", false)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap();
        style_subtitles(&playbin);
        // What the overlay's text renderer is given.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ = seen.clone();
        playbin
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .connect_deep_element_added(move |_, _, element| {
                let renderer = element.factory().is_some_and(|f| f.name() == "textoverlay");
                if let (true, Some(pad)) = (renderer, element.static_pad("text_sink")) {
                    let seen = seen_.clone();
                    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                        if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                            let map = buffer.map_readable().unwrap();
                            seen.lock()
                                .unwrap()
                                .push(String::from_utf8_lossy(&map).into_owned());
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
            });
        playbin.set_state(gst::State::Playing).unwrap();
        wait_for_eos(&playbin);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            seen.lock().unwrap().first().map(String::as_str),
            Some("<span foreground=\"white\">PB&amp;J under the bridge</span>")
        );
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spoolframe-srt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
