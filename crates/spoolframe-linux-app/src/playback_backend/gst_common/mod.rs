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

    /// PGS as a `.sup` stream: one white `w`×`h` box at (`x`, `y`) on a
    /// 640×360 frame, shown from `from` to `to` (90 kHz ticks). The
    /// smallest display sets the format allows: PCS, WDS, PDS, ODS, END.
    pub(crate) fn pgs_box(x: u16, y: u16, w: u16, h: u16, from: u32, to: u32) -> Vec<u8> {
        fn segment(out: &mut Vec<u8>, pts: u32, kind: u8, data: &[u8]) {
            out.extend_from_slice(b"PG");
            out.extend_from_slice(&pts.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes());
            out.push(kind);
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(data);
        }
        let be = |v: u16| v.to_be_bytes();
        let window = [&[1u8, 0][..], &be(x), &be(y), &be(w), &be(h)].concat();
        let mut out = Vec::new();
        // Shown: an epoch start with one object.
        let pcs = [
            &be(640)[..],
            &be(360),
            &[0x10],
            &be(0),
            &[0x80, 0, 0, 1],
            &be(0),
            &[0, 0],
            &be(x),
            &be(y),
        ]
        .concat();
        segment(&mut out, from, 0x16, &pcs);
        segment(&mut out, from, 0x17, &window);
        // Palette entry 1: white (Y, Cr, Cb, alpha).
        segment(&mut out, from, 0x14, &[0, 0, 1, 235, 128, 128, 255]);
        let mut rle = Vec::new();
        for _ in 0..h {
            // A run of colour 1, then the end of the line.
            rle.extend_from_slice(&[0x00, 0xC0 | (w >> 8) as u8, (w & 0xff) as u8, 0x01, 0, 0]);
        }
        let length = (rle.len() + 4) as u32;
        let ods = [
            &be(0)[..],
            &[0, 0xC0],
            &length.to_be_bytes()[1..],
            &be(w),
            &be(h),
            &rle,
        ]
        .concat();
        segment(&mut out, from, 0x15, &ods);
        segment(&mut out, from, 0x80, &[]);
        // Cleared: no objects.
        let clear = [&be(640)[..], &be(360), &[0x10], &be(1), &[0, 0, 0, 0]].concat();
        segment(&mut out, to, 0x16, &clear);
        segment(&mut out, to, 0x17, &window);
        segment(&mut out, to, 0x80, &[]);
        out
    }

    /// Three seconds of black 640×360 H.264 in Matroska with one PGS
    /// track: a white 240×40 box at (200, 260) from 1 s to 2.5 s, so
    /// (320, 280) is white then and (320, 100) always dark. Muxed by
    /// ffmpeg, as GStreamer's matroskamux takes no PGS.
    pub(crate) fn pgs_clip(path: &Path) {
        let (video, sup) = (path.with_extension("video.mkv"), path.with_extension("sup"));
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc pattern=black num-buffers=90 ! video/x-raw,width=640,height=360,framerate=30/1 \
             ! videoconvert ! video/x-raw,format=I420 ! x264enc ! h264parse ! matroskamux ! filesink location={}",
            video.display()
        ))
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        wait_for_eos(&pipeline);
        std::fs::write(&sup, pgs_box(200, 260, 240, 40, 90_000, 225_000)).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-copyts", "-i"])
            .arg(&video)
            .arg("-i")
            .arg(&sup)
            .args(["-map", "0", "-map", "1", "-c", "copy"])
            .arg(path)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg muxed the PGS clip");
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
