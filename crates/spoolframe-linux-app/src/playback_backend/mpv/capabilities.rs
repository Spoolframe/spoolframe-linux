//! What mpv plays here, from its own lists: the audio and video decoders
//! its FFmpeg has (`decoder-list`) and the containers it reads
//! (`demuxer-lavf-list`, and its own Matroska demuxer). Read from the
//! libmpv the app runs, so a runtime's FFmpeg without a codec (a
//! Flatpak's without codecs-extra) is never said to play it. Mapped to
//! the shared vocabulary, as the server maps ffprobe's names, which are
//! FFmpeg's too.

use std::collections::BTreeSet;

use spoolframe_types::{AudioCodec, Container, Decoders, Delivery, SubtitleFormat, VideoCodec};

use super::core::{Core, Value};

const VIDEO: &[(&str, VideoCodec)] = &[
    ("h264", VideoCodec::H264),
    ("hevc", VideoCodec::Hevc),
    ("av1", VideoCodec::Av1),
    ("vp9", VideoCodec::Vp9),
    ("vp8", VideoCodec::Vp8),
    ("mpeg2video", VideoCodec::Mpeg2),
    ("mpeg4", VideoCodec::Mpeg4),
    ("vc1", VideoCodec::Vc1),
];

const AUDIO: &[(&str, AudioCodec)] = &[
    ("aac", AudioCodec::Aac),
    ("mp3", AudioCodec::Mp3),
    ("ac3", AudioCodec::Ac3),
    ("eac3", AudioCodec::Eac3),
    ("dts", AudioCodec::Dts),
    ("truehd", AudioCodec::TrueHd),
    ("flac", AudioCodec::Flac),
    ("alac", AudioCodec::Alac),
    ("opus", AudioCodec::Opus),
    ("vorbis", AudioCodec::Vorbis),
];

/// Containers by the name of an FFmpeg demuxer for them (one of the
/// comma-separated names an entry of `demuxer-lavf-list` has).
const CONTAINERS: &[(&str, Container)] = &[
    ("matroska", Container::Matroska),
    ("mp4", Container::Mp4),
    ("mpegts", Container::MpegTs),
    ("avi", Container::Avi),
    ("flac", Container::Flac),
    ("mp3", Container::Mp3),
    ("ogg", Container::Ogg),
];

/// Every subtitle format the server names: mpv lists no subtitle
/// decoders, and needs none it may lack. FFmpeg's decoders for these are
/// its own code, in every build (codecs-extra is for patented audio and
/// video), and mpv draws text ones with libass, which it cannot be built
/// without.
const SUBTITLES: &[SubtitleFormat] = &[
    SubtitleFormat::Srt,
    SubtitleFormat::Ass,
    SubtitleFormat::WebVtt,
    SubtitleFormat::MovText,
    SubtitleFormat::Pgs,
    SubtitleFormat::VobSub,
    SubtitleFormat::DvbSub,
];

fn supported<T: Ord + Copy>(table: &[(&str, T)], names: &BTreeSet<&str>) -> BTreeSet<T> {
    table
        .iter()
        .filter(|(name, _)| names.contains(*name))
        .map(|(_, codec)| *codec)
        .collect()
}

/// What mpv plays, from its `decoder-list` and `demuxer-lavf-list`.
pub fn from_lists(decoders: &Value, demuxers: &Value) -> Decoders {
    let codecs: BTreeSet<&str> = decoders
        .as_array()
        .iter()
        .filter_map(|d| d.get("codec").and_then(Value::as_str))
        .collect();
    let mut containers: BTreeSet<&str> = demuxers
        .as_array()
        .iter()
        .filter_map(Value::as_str)
        .flat_map(|names| names.split(','))
        .collect();
    // mpv's own Matroska demuxer, whatever FFmpeg's has.
    containers.insert("matroska");
    Decoders {
        video: supported(VIDEO, &codecs),
        // mpv cannot say what the GPU decodes before it plays: unknown,
        // not none.
        hardware_video: None,
        audio: supported(AUDIO, &codecs),
        containers: supported(CONTAINERS, &containers),
        subtitles: SUBTITLES.iter().copied().collect(),
        // As SpoolframeGst: the file itself first, a progressive encode
        // when it will not play. mpv reads both through the reader.
        delivery: vec![Delivery::Range, Delivery::Progressive],
        max_audio_channels: None,
        video_codecs: None,
    }
}

/// A core that plays nothing, for its lists.
fn probe() -> anyhow::Result<Core> {
    let core = Core::create()?;
    for (name, value) in [
        ("vo", "null"),
        ("ao", "null"),
        ("config", "no"),
        ("terminal", "no"),
    ] {
        core.set_option(name, value)?;
    }
    core.initialize()?;
    Ok(core)
}

/// What mpv decodes here, for the server to plan by. A libmpv that does
/// not start says so in the log, and nothing is said to play.
pub fn decoders() -> Decoders {
    let lists = probe().map(|core| {
        (
            core.get("decoder-list").unwrap_or(Value::None),
            core.get("demuxer-lavf-list").unwrap_or(Value::None),
        )
    });
    match lists {
        Ok((decoders, demuxers)) => from_lists(&decoders, &demuxers),
        Err(error) => {
            tracing::warn!(%error, "mpv's decoders could not be read");
            from_lists(&Value::None, &Value::None)
        }
    }
}

/// What libmpv says it is, from a core that started: its threads run.
pub fn version() -> anyhow::Result<String> {
    probe()?
        .get("mpv-version")
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| anyhow::anyhow!("mpv says no version"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoder(codec: &str) -> Value {
        Value::Map(vec![
            ("codec".into(), Value::Str(codec.into())),
            ("driver".into(), Value::Str(codec.into())),
        ])
    }

    #[test]
    fn ffmpegs_names_map_to_the_shared_ones() {
        let decoders = Value::Array(
            [
                "h264",
                "libdav1d",
                "av1",
                "aac",
                "subrip",
                "hdmv_pgs_subtitle",
                "rawvideo",
            ]
            .into_iter()
            .map(decoder)
            .collect(),
        );
        let demuxers = Value::Array(vec![
            Value::Str("mov,mp4,m4a,3gp,3g2,mj2".into()),
            Value::Str("mpegts".into()),
        ]);
        let found = from_lists(&decoders, &demuxers);
        assert_eq!(
            (
                found.video,
                found.audio,
                found.containers,
                found.hardware_video
            ),
            (
                [VideoCodec::H264, VideoCodec::Av1].into(),
                [AudioCodec::Aac].into(),
                [Container::Matroska, Container::Mp4, Container::MpegTs].into(),
                None
            )
        );
    }

    /// The libmpv linked decodes what the clips the tests play are in.
    #[test]
    fn the_linked_mpv_plays_h264_in_matroska() {
        let found = decoders();
        assert!(
            found.video.contains(&VideoCodec::H264)
                && found.containers.contains(&Container::Matroska)
                && found.subtitles.contains(&SubtitleFormat::Srt),
            "{found:?}"
        );
    }
}
