//! What the engines on GStreamer share, beside their own playback policy:
//! the process's GStreamer setup and the spoolframe:// source, what the
//! registry says the app plays, the video sink and its diagnostics, the
//! stream offset, subtitle styling, the external subtitle's gate on
//! playbin3, and the music's analysis and effects. SpoolframeGst and
//! Clapper both build on it; none of it knows either. mpv plays without
//! GStreamer, but reads the controller's readers through the same
//! published table ([`source`]), set up here. What starts a playback or
//! picks its tracks stays with each engine.

pub mod capabilities;
pub mod denylist;
pub mod diagnostics;
pub mod external_subtitle;
pub mod source;
pub mod stream_offset;
pub mod subtitle_style;
pub mod video_sink;
pub mod visualization;

use std::path::Path;

pub use self::stream_offset::StreamOffset;
pub use self::video_sink::VideoSink;

/// Takes the demuxers and decoders the app never needs out of the
/// registry, and registers the linked-in gtk4paintablesink and the
/// spoolframe:// source. Call once, after GTK is up, before any pipeline
/// is built or the capabilities are read.
pub fn init() -> anyhow::Result<()> {
    gst::init()?;
    denylist::apply();
    // A gst-plugin-gtk4 among the system's plugins (GNOME's Flatpak
    // runtime has one) is used instead: the sink's GLib type can be
    // registered once, and a scan in the process (as confined) already
    // did. That one is built for the system's GTK, which is then the
    // app's.
    if gst::ElementFactory::find("gtk4paintablesink").is_none() {
        gstgtk4::plugin_register_static()?;
    }
    source::register()?;
    Ok(())
}

/// The path of the element GstPlay's error `message` ("Error from element
/// <path>: …") is from; `None` for an error that names none.
pub fn error_element_path(message: &str) -> Option<&str> {
    message
        .strip_prefix("Error from element ")?
        .split_once(": ")
        .map(|(path, _)| path)
        .filter(|path| !path.is_empty())
}

pub fn file_uri(path: &Path) -> String {
    gtk::prelude::FileExt::uri(&gtk::gio::File::for_path(path)).to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use gst::prelude::*;

    use super::*;

    #[test]
    fn an_errors_element_path_is_what_comes_before_its_text() {
        let path = "/GstPlayBin3:playbin3/GstPlaySink:playsink/GstBin:visbin";
        assert_eq!(
            [
                error_element_path(&format!("Error from element {path}: Not negotiated: -4")),
                error_element_path("Error from element : nothing"),
                error_element_path("the server went away"),
            ],
            [Some(path), None, None]
        );
    }

    /// Two seconds of H.264 with two FLAC tracks and an SRT subtitle, in
    /// Matroska, as many real files carry several of each.
    pub(crate) fn clip(path: &Path) {
        let srt = path.with_extension("srt");
        std::fs::write(
            &srt,
            "1\n00:00:00,000 --> 00:00:01,500\nHello\n\n2\n00:00:01,500 --> 00:00:02,000\nAgain\n",
        )
        .unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=60 ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! videoconvert ! x264enc ! h264parse ! matroskamux name=m ! filesink location={} \
             audiotestsrc num-buffers=90 ! audioconvert ! flacenc ! flacparse ! m. \
             audiotestsrc num-buffers=90 freq=880 ! audioconvert ! flacenc ! flacparse ! m. \
             filesrc location={} ! subparse ! m.",
            path.display(),
            srt.display()
        ))
        .unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(30),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("the clip is written in time");
        pipeline.set_state(gst::State::Null).unwrap();
        if let gst::MessageView::Error(e) = message.view() {
            panic!("{} ({:?})", e.error(), e.debug());
        }
    }

    pub(crate) fn wait_for_eos(pipeline: &impl IsA<gst::Element>) {
        let bus = pipeline.bus().unwrap();
        let mut failed = None;
        for message in bus.iter_timed(gst::ClockTime::from_seconds(20)) {
            match message.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => {
                    failed = Some(format!("{e:?}"));
                    break;
                }
                _ => {}
            }
        }
        // Down to NULL before any panic: a pipeline dropped while running
        // takes the test process down with it.
        pipeline.set_state(gst::State::Null).unwrap();
        if let Some(failed) = failed {
            panic!("{failed}");
        }
    }
}
