//! How far a converted encode's stream time is behind the film's.

use std::sync::Arc;
use std::time::Duration;

use gst::prelude::*;

/// How far GstPlay's positions are behind the film: the last segment's
/// start less its stream time. A converted encode keeps the film's
/// timestamps (the server's -copyts), but matroskademux, reading it as a
/// stream, starts its stream time at 0 from the first, so a resume or a
/// seek's encode reports positions from 0. A file's is 0.
#[derive(Clone, Default)]
pub struct StreamOffset(Arc<std::sync::atomic::AtomicU64>);

impl StreamOffset {
    pub fn get(&self) -> Duration {
        Duration::from_nanos(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Sets the offset, until the next segment.
    #[cfg_attr(not(feature = "clapper"), allow(dead_code))] // only Clapper calls it
    pub fn set(&self, offset: Duration) {
        self.0.store(
            u64::try_from(offset.as_nanos()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Follows the segments on `pad`. The last one's stands until the next
    /// stream's comes: a restart's positions are the controller's until
    /// then, and dropping to 0 would read as a move back.
    pub(crate) fn follow(&self, pad: &gst::Pad) {
        let offset = self.0.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else {
                return gst::PadProbeReturn::Ok;
            };
            if let gst::EventView::Segment(segment) = event.view()
                && let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
            {
                let start = segment.start().map_or(0, |t| t.nseconds());
                let time = segment.time().map_or(0, |t| t.nseconds());
                offset.store(
                    start.saturating_sub(time),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            gst::PadProbeReturn::Ok
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_start(id: &str) -> gst::Event {
        gst::init().unwrap();
        gst::event::StreamStart::new(id)
    }

    /// The offset a sink's pad follows after `events`.
    fn offset_after(events: Vec<gst::Event>) -> Duration {
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        sink.set_state(gst::State::Playing).unwrap();
        let pad = sink.static_pad("sink").unwrap();
        let offset = StreamOffset::default();
        offset.follow(&pad);
        let src = gst::Pad::builder(gst::PadDirection::Src).build();
        src.set_active(true).unwrap();
        src.link(&pad).unwrap();
        for event in events {
            src.push_event(event);
        }
        sink.set_state(gst::State::Null).unwrap();
        offset.get()
    }

    fn segment_from(start: u64, time: u64) -> gst::Event {
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(gst::ClockTime::from_seconds(start));
        segment.set_time(gst::ClockTime::from_seconds(time));
        gst::event::Segment::new(&segment)
    }

    /// The server's encode keeps the film's timestamps (-copyts), and
    /// matroskademux starts its stream time at 0 from the first: GstPlay's
    /// positions are behind the film by where the encode starts.
    #[test]
    fn a_converted_encode_is_behind_the_film_by_where_it_starts() {
        let offset = offset_after(vec![stream_start("video"), segment_from(110, 0)]);
        assert_eq!(offset, Duration::from_secs(110));
    }

    /// A file's seek keeps its stream time at its start: no offset.
    #[test]
    fn a_files_segment_is_not_behind() {
        let offset = offset_after(vec![stream_start("video"), segment_from(110, 110)]);
        assert_eq!(offset, Duration::ZERO);
    }

    /// A restart's new encode is behind by its own start.
    #[test]
    fn the_next_encode_sets_its_own_offset() {
        let offset = offset_after(vec![
            stream_start("video"),
            segment_from(110, 0),
            stream_start("video-again"),
            segment_from(40, 0),
        ]);
        assert_eq!(offset, Duration::from_secs(40));
    }
}
