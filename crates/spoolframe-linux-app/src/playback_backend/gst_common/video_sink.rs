//! The video sink every GStreamer engine renders into: one
//! gtk4paintablesink, in a glsinkbin where GTK has GL, with the gap guard
//! and the stream offset on its pad.

use gst::prelude::*;

use super::StreamOffset;

/// gtk4paintablesink itself, and what GstPlay renders into (the same, or a
/// glsinkbin around it); the diagnostics read both.
#[derive(Clone)]
pub struct VideoSink {
    pub gtk: gst::Element,
    pub outer: gst::Element,
    /// The sink's picture, which every view draws.
    pub paintable: gtk::gdk::Paintable,
    /// How far the positions of the stream it shows are behind the film.
    pub offset: StreamOffset,
}

impl VideoSink {
    /// gtk4paintablesink, in a glsinkbin when it has a GL context, as
    /// gst-plugin-gtk4's own example does. Frames then stay on the GPU:
    /// dmabufs from the decoder go to GTK directly or through GL, and a
    /// 10-bit frame is converted on the GPU. Without it every frame is
    /// copied out and converted on the CPU, which 4K outruns.
    pub(crate) fn new() -> anyhow::Result<Self> {
        let gtk = gst::ElementFactory::make("gtk4paintablesink").build()?;
        // The sink finds its GL context on going to Ready. Safe here: the
        // sink is in no pipeline yet, so no streaming thread can hold it.
        gtk.set_state(gst::State::Ready)?;
        let paintable = gtk.property::<gtk::gdk::Paintable>("paintable");
        let gl = paintable
            .property::<Option<gtk::gdk::GLContext>>("gl-context")
            .is_some();
        let outer = match gl {
            true => gst::ElementFactory::make("glsinkbin")
                .property("sink", &gtk)
                .build()?,
            false => gtk.clone(),
        };
        let pad = outer.static_pad("sink").expect("a sink has a sink pad");
        drop_gaps_before_segment(&pad);
        let offset = StreamOffset::default();
        offset.follow(&pad);
        Ok(Self {
            gtk,
            outer,
            paintable,
            offset,
        })
    }
}

/// Drops a gap that reaches `pad` before its stream's segment. A converted
/// encode that starts late in the film (-copyts, a resume or a seek) has
/// its audio ahead of its first video block: matroskademux fills the video
/// with gaps from 0, and the decoder, with no frame yet, passes them on
/// with default caps playsink's converter cannot take, so the caps and
/// segment stop there and the gap goes on alone. The sink then syncs it
/// against no segment and holds the video until the clock reaches it.
fn drop_gaps_before_segment(pad: &gst::Pad) {
    let segment = std::sync::atomic::AtomicBool::new(false);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        match event.view() {
            gst::EventView::StreamStart(_) => segment.store(false, Relaxed),
            gst::EventView::Segment(_) => segment.store(true, Relaxed),
            gst::EventView::Gap(_) if !segment.load(Relaxed) => return gst::PadProbeReturn::Drop,
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// The events that pass the gap guard on a sink's pad, by type.
    fn passed_on_a_guarded_sink(events: Vec<gst::Event>) -> Vec<gst::EventType> {
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        sink.set_state(gst::State::Playing).unwrap();
        let pad = sink.static_pad("sink").unwrap();
        drop_gaps_before_segment(&pad);
        let passed = Arc::new(Mutex::new(Vec::new()));
        let seen = passed.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data {
                seen.lock().unwrap().push(event.type_());
            }
            gst::PadProbeReturn::Ok
        });
        let src = gst::Pad::builder(gst::PadDirection::Src).build();
        src.set_active(true).unwrap();
        src.link(&pad).unwrap();
        for event in events {
            src.push_event(event);
        }
        sink.set_state(gst::State::Null).unwrap();
        passed.lock().unwrap().clone()
    }

    fn stream_start(id: &str) -> gst::Event {
        gst::init().unwrap();
        gst::event::StreamStart::new(id)
    }

    fn gap_at(seconds: u64) -> gst::Event {
        gst::event::Gap::new(
            gst::ClockTime::from_seconds(seconds),
            gst::ClockTime::from_mseconds(32),
        )
    }

    fn time_segment() -> gst::Event {
        gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new())
    }

    /// matroskademux fills a stream with no block yet with gaps from 0,
    /// and a decoder with no frame yet passes them on with caps nothing
    /// downstream takes: the gap comes ahead of the segment, and the sink
    /// waits for the clock to reach it, minutes on a stream that starts
    /// late in the film (-copyts).
    #[test]
    fn a_gap_before_its_streams_segment_does_not_reach_the_sink() {
        let passed = passed_on_a_guarded_sink(vec![stream_start("video"), gap_at(95)]);
        assert_eq!(passed, [gst::EventType::StreamStart]);
    }

    #[test]
    fn a_gap_after_its_streams_segment_reaches_the_sink() {
        let passed =
            passed_on_a_guarded_sink(vec![stream_start("video"), time_segment(), gap_at(95)]);
        assert_eq!(
            passed,
            [
                gst::EventType::StreamStart,
                gst::EventType::Segment,
                gst::EventType::Gap
            ]
        );
    }

    /// A new stream (the next encode's reader) waits for its own segment.
    #[test]
    fn a_new_stream_waits_for_its_own_segment() {
        let passed = passed_on_a_guarded_sink(vec![
            stream_start("video"),
            time_segment(),
            stream_start("video-again"),
            gap_at(95),
        ]);
        assert_eq!(
            passed,
            [
                gst::EventType::StreamStart,
                gst::EventType::Segment,
                gst::EventType::StreamStart
            ]
        );
    }
}
