//! What the GStreamer engines read for the diagnostics panel: from the
//! video sink, and which of a pipeline's decoders decode what plays.
//!
//! What cannot be told is `None`, never a guess: counters the sink does
//! not keep are not zero, a colorimetry with no known transfer is not
//! SDR, and a decoder whose stream is not known to be selected is not
//! shown as running. Hardware is what the decoder's factory says of
//! itself, as capability discovery reads it; it says nothing of whether
//! frames then reach GTK without a copy (the video path does).

use gst::prelude::*;

use super::VideoSink;
use crate::playback_backend::{
    Decoder, DecoderKind, DynamicRange, FrameCounts, PlaybackDiagnostics,
};

/// The memory frames arrive in at the sink and at GTK (DMABuf and
/// GLMemory stay on the GPU; plain memory was copied out), the frames
/// shown and dropped since the sink last started, and the range the
/// caps' colorimetry says.
pub(crate) fn video_diagnostics(video: &VideoSink) -> PlaybackDiagnostics {
    let memory = |element: &gst::Element| {
        let caps = element.static_pad("sink")?.current_caps()?;
        let features = caps.features(0)?;
        Some(
            ["memory:DMABuf", "memory:GLMemory", "memory:VAMemory"]
                .into_iter()
                .find(|f| features.contains(*f))
                .map_or("system memory", |f| f.trim_start_matches("memory:"))
                .to_owned(),
        )
    };
    let video_path = match (memory(&video.outer), memory(&video.gtk)) {
        (Some(input), Some(shown)) if video.outer != video.gtk => {
            Some(format!("{input} → GL → {shown}"))
        }
        (_, Some(shown)) => Some(shown),
        _ => None,
    };
    let colorimetry = video
        .outer
        .static_pad("sink")
        .and_then(|pad| pad.current_caps())
        .and_then(|caps| {
            caps.structure(0)
                .and_then(|s| s.get::<String>("colorimetry").ok())
        });
    PlaybackDiagnostics {
        video_path,
        frames: frame_counts(video),
        range: colorimetry.as_deref().and_then(range_of),
        // The engine using this sink names itself and its state.
        engine: None,
        state: None,
    }
}

/// The frames the sink has shown and dropped since it last started;
/// `None` where it does not count them.
pub(crate) fn frame_counts(video: &VideoSink) -> Option<FrameCounts> {
    let stats = video.gtk.property::<gst::Structure>("stats");
    Some(FrameCounts {
        shown: stats.get::<u64>("rendered").ok()?,
        dropped: stats.get::<u64>("dropped").ok()?,
    })
}

/// The video decoder `factory` makes, hardware as it says of itself
/// ([`hardware`]): for an engine that names the decoder it runs.
#[cfg_attr(not(feature = "clapper"), allow(dead_code))] // only Clapper calls it
pub(crate) fn video_decoder(factory: &gst::ElementFactory) -> Decoder {
    Decoder {
        name: factory.name().to_string(),
        kind: DecoderKind::Video,
        hardware: hardware(factory),
    }
}

/// Whether a factory's class says it is hardware ("…/Hardware").
pub(crate) fn klass_is_hardware(klass: &str) -> bool {
    klass.split('/').any(|part| part == "Hardware")
}

/// Whether `factory` decodes in hardware, as it says of itself; `None`
/// where it says nothing of its class.
pub(crate) fn hardware(factory: &gst::ElementFactory) -> Option<bool> {
    factory
        .metadata(gst::ELEMENT_METADATA_KLASS)
        .map(klass_is_hardware)
}

/// An HDR transfer in a caps colorimetry: GStreamer's name for the whole
/// set ("bt2100-pq"), or "range:matrix:transfer:primaries" where it has
/// none, the transfer 14 for SMPTE 2084 (PQ) and 15 for ARIB STD-B67
/// (HLG). `None` for any other.
pub(crate) fn hdr_of(colorimetry: &str) -> Option<DynamicRange> {
    match colorimetry {
        "bt2100-pq" => return Some(DynamicRange::Pq),
        "bt2100-hlg" => return Some(DynamicRange::Hlg),
        _ => {}
    }
    match colorimetry.split(':').nth(2)?.parse::<u32>().ok()? {
        14 => Some(DynamicRange::Pq),
        15 => Some(DynamicRange::Hlg),
        _ => None,
    }
}

/// The range a caps colorimetry says: HDR for PQ and HLG, SDR for any
/// other transfer GStreamer knows (its names, or transfers 1 to 16), and
/// `None` where the transfer is unknown (0) or not read.
pub(crate) fn range_of(colorimetry: &str) -> Option<DynamicRange> {
    if let Some(hdr) = hdr_of(colorimetry) {
        return Some(hdr);
    }
    if matches!(
        colorimetry,
        "bt601" | "bt709" | "smpte240m" | "sRGB" | "bt2020" | "bt2020-10"
    ) {
        return Some(DynamicRange::Sdr);
    }
    let transfer = colorimetry.split(':').nth(2)?.parse::<u32>().ok()?;
    (1..=16).contains(&transfer).then_some(DynamicRange::Sdr)
}

/// A decoder found in a pipeline, with the stream it decodes as its
/// output says (`None` before it has output any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Running {
    pub name: String,
    pub kind: DecoderKind,
    pub stream: Option<String>,
    pub hardware: Option<bool>,
}

/// The decoders in `pipeline`, with their streams.
pub(crate) fn running_decoders(pipeline: &gst::Element) -> Vec<Running> {
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return Vec::new();
    };
    let mut running = Vec::new();
    for element in bin.iterate_recurse().into_iter().flatten() {
        let Some(factory) = element.factory() else {
            continue;
        };
        let klass = factory
            .metadata(gst::ELEMENT_METADATA_KLASS)
            .unwrap_or_default();
        if !klass.contains("Decoder") {
            continue;
        }
        let kind = if klass.contains("Video") {
            DecoderKind::Video
        } else if klass.contains("Audio") {
            DecoderKind::Audio
        } else {
            continue;
        };
        let stream = element
            .static_pad("src")
            .and_then(|pad| pad.sticky_event::<gst::event::StreamStart>(0))
            .map(|start| start.stream_id().to_owned());
        running.push(Running {
            name: factory.name().to_string(),
            kind,
            stream,
            hardware: hardware(&factory),
        });
    }
    running
}

/// The decoders of the streams `selected`, video first: one whose
/// stream is not selected (left from before a switch, or decoding
/// ahead) or not known is not shown, and with nothing selected known,
/// none is.
pub(crate) fn active(running: Vec<Running>, selected: &[String]) -> Vec<Decoder> {
    let mut active: Vec<Decoder> = running
        .into_iter()
        .filter(|decoder| {
            let shown = decoder
                .stream
                .as_ref()
                .is_some_and(|stream| selected.contains(stream));
            if !shown {
                tracing::debug!(?decoder, ?selected, "a decoder not of a selected stream");
            }
            shown
        })
        .map(|decoder| Decoder {
            name: decoder.name,
            kind: decoder.kind,
            hardware: decoder.hardware,
        })
        .collect();
    active.sort_by_key(|decoder| decoder.kind != DecoderKind::Video);
    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_is_found_by_name_or_by_its_transfer() {
        assert_eq!(
            (hdr_of("bt2100-pq"), hdr_of("2:9:14:9"), hdr_of("bt709")),
            (Some(DynamicRange::Pq), Some(DynamicRange::Pq), None)
        );
    }

    /// A colorimetry says SDR only by a transfer known not to be HDR: an
    /// unknown one is not taken for SDR.
    #[test]
    fn a_range_is_known_only_by_a_known_transfer() {
        assert_eq!(
            [
                range_of("bt709"),
                range_of("1:3:5:1"),
                range_of("2:9:16:9"),
                range_of("2:9:15:9"),
                range_of("1:3:0:1"),
                range_of("nonsense"),
            ],
            [
                Some(DynamicRange::Sdr),
                Some(DynamicRange::Sdr),
                Some(DynamicRange::Sdr),
                Some(DynamicRange::Hlg),
                None,
                None
            ]
        );
    }

    /// A test decoder that says it is hardware, by a name no prefix list
    /// knows.
    mod test_decoder {
        use std::sync::LazyLock;

        use gst::glib;
        use gst::subclass::prelude::*;

        glib::wrapper! {
            pub struct HardwareDecoder(ObjectSubclass<Imp>)
                @extends gst::Element, gst::Object;
        }

        #[derive(Default)]
        pub struct Imp;

        #[glib::object_subclass]
        impl ObjectSubclass for Imp {
            const NAME: &'static str = "SpoolframeTestHardwareDecoder";
            type Type = HardwareDecoder;
            type ParentType = gst::Element;
        }

        impl ObjectImpl for Imp {}
        impl GstObjectImpl for Imp {}
        impl ElementImpl for Imp {
            fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
                static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                    gst::subclass::ElementMetadata::new(
                        "Test hardware decoder",
                        "Codec/Decoder/Video/Hardware",
                        "Says it decodes in hardware",
                        "Spoolframe",
                    )
                });
                Some(&METADATA)
            }
        }
    }

    /// A decoder is hardware as its factory says, whatever its name: one
    /// named like no VA-API, NVIDIA or V4L2 decoder is hardware when its
    /// class says so, and one named like VA-API's is not when it does not.
    #[test]
    fn a_decoder_is_hardware_as_its_factory_says_whatever_its_name() {
        gst::init().unwrap();
        gst::Element::register(
            None,
            "spoolframetesthwdec",
            gst::Rank::NONE,
            test_decoder::HardwareDecoder::static_type(),
        )
        .unwrap();
        let said = gst::ElementFactory::find("spoolframetesthwdec").unwrap();
        // Not hardware by its class ("Filter"), though named "va…" as
        // VA-API's decoders are.
        let plain = gst::ElementFactory::find("valve").unwrap();
        assert_eq!(
            (
                video_decoder(&said).hardware,
                video_decoder(&plain).hardware
            ),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn hardware_is_what_the_class_says() {
        assert_eq!(
            [
                klass_is_hardware("Codec/Decoder/Video/Hardware"),
                klass_is_hardware("Codec/Decoder/Video"),
                klass_is_hardware("Codec/Decoder/Video/Hardwareish"),
            ],
            [true, false, false]
        );
    }

    fn running(name: &str, kind: DecoderKind, stream: Option<&str>) -> Running {
        Running {
            name: name.to_owned(),
            kind,
            stream: stream.map(str::to_owned),
            hardware: Some(false),
        }
    }

    /// After a switch to the second audio track, the first's decoder can
    /// linger: only the selected streams' decoders are shown, the video's
    /// first, and one with no stream yet is not.
    #[test]
    fn only_the_selected_streams_decoders_are_shown() {
        let decoders = active(
            vec![
                running("flacdec", DecoderKind::Audio, Some("audio-1")),
                running("flacdec", DecoderKind::Audio, Some("audio-2")),
                running("avdec_h264", DecoderKind::Video, Some("video")),
                running("vorbisdec", DecoderKind::Audio, None),
            ],
            &["video".to_owned(), "audio-2".to_owned()],
        );
        assert_eq!(
            decoders
                .iter()
                .map(|d| (d.name.as_str(), d.kind))
                .collect::<Vec<_>>(),
            [
                ("avdec_h264", DecoderKind::Video),
                ("flacdec", DecoderKind::Audio)
            ]
        );
    }

    /// With no stream known to be selected, no decoder is shown as
    /// running.
    #[test]
    fn with_nothing_selected_known_no_decoder_is_shown() {
        let decoders = active(
            vec![running("avdec_h264", DecoderKind::Video, Some("video"))],
            &[],
        );
        assert_eq!(decoders, Vec::new());
    }
}
