//! mpv's `track-list`, as the seam's tracks.

use std::path::Path;

use super::core::Value;
use crate::playback_backend::{AudioTrack, SubtitleTrack, TrackId, VideoTrack};

/// One entry of `track-list`.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// mpv's id, within its kind ("aid", "vid", "sid").
    pub id: i64,
    pub kind: Kind,
    pub language: Option<String>,
    pub codec: Option<String>,
    /// The decoder running for it, if it is decoded now.
    pub decoder: Option<String>,
    pub selected: bool,
    pub external_file: Option<String>,
    /// A cover in a music file, not a picture to play.
    pub album_art: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
    Sub,
}

impl Kind {
    fn of(name: &str) -> Option<Self> {
        match name {
            "video" => Some(Self::Video),
            "audio" => Some(Self::Audio),
            "sub" => Some(Self::Sub),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Sub => "sub",
        }
    }
}

impl Track {
    /// Its identity on the seam: its kind and mpv's id, which mpv keeps
    /// for the file's life.
    pub fn track_id(&self) -> TrackId {
        TrackId(format!("{}:{}", self.kind.name(), self.id))
    }

    /// Whether it is the subtitle file at `path`.
    pub fn is_file(&self, path: &Path) -> bool {
        self.kind == Kind::Sub
            && self
                .external_file
                .as_deref()
                .is_some_and(|f| Path::new(f) == path)
    }
}

/// The entries of a `track-list` value; what is not a track is skipped.
pub fn parse(list: &Value) -> Vec<Track> {
    list.as_array()
        .iter()
        .filter_map(|entry| {
            let text = |key: &str| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            let number = |key: &str| {
                entry
                    .get(key)
                    .and_then(Value::as_i64)
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0)
            };
            let flag = |key: &str| entry.get(key).and_then(Value::as_bool).unwrap_or(false);
            Some(Track {
                id: entry.get("id")?.as_i64()?,
                kind: Kind::of(entry.get("type")?.as_str()?)?,
                language: text("lang"),
                codec: text("codec"),
                decoder: text("decoder"),
                selected: flag("selected"),
                external_file: text("external-filename").filter(|_| flag("external")),
                album_art: flag("albumart"),
                width: number("demux-w"),
                height: number("demux-h"),
                channels: number("demux-channel-count"),
                sample_rate: number("demux-samplerate"),
            })
        })
        .collect()
}

/// The seam's lists of `tracks`: video (not a cover), audio, subtitles.
pub fn lists(tracks: &[Track]) -> (Vec<VideoTrack>, Vec<AudioTrack>, Vec<SubtitleTrack>) {
    let (mut video, mut audio, mut subtitles) = (Vec::new(), Vec::new(), Vec::new());
    for track in tracks {
        match track.kind {
            Kind::Video if !track.album_art => video.push(VideoTrack {
                id: track.track_id(),
                codec: track.codec.clone(),
                width: track.width,
                height: track.height,
            }),
            Kind::Video => {}
            Kind::Audio => audio.push(AudioTrack {
                id: track.track_id(),
                language: track.language.clone(),
                codec: track.codec.clone(),
                channels: track.channels,
                sample_rate: track.sample_rate,
            }),
            Kind::Sub => subtitles.push(SubtitleTrack {
                id: track.track_id(),
                language: track.language.clone(),
                codec: track.codec.clone(),
            }),
        }
    }
    (video, audio, subtitles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(fields: &[(&str, Value)]) -> Value {
        Value::Map(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
    }

    fn sample() -> Value {
        Value::Array(vec![
            entry(&[
                ("id", Value::Int(1)),
                ("type", Value::Str("video".into())),
                ("codec", Value::Str("h264".into())),
                ("demux-w", Value::Int(320)),
                ("demux-h", Value::Int(240)),
                ("selected", Value::Flag(true)),
                ("decoder", Value::Str("h264".into())),
            ]),
            entry(&[
                ("id", Value::Int(1)),
                ("type", Value::Str("audio".into())),
                ("lang", Value::Str("eng".into())),
                ("demux-channel-count", Value::Int(2)),
                ("demux-samplerate", Value::Int(48000)),
            ]),
            entry(&[
                ("id", Value::Int(2)),
                ("type", Value::Str("audio".into())),
                ("lang", Value::Str("fre".into())),
            ]),
            entry(&[
                ("id", Value::Int(1)),
                ("type", Value::Str("sub".into())),
                ("external", Value::Flag(true)),
                ("external-filename", Value::Str("/tmp/film.srt".into())),
            ]),
            entry(&[
                ("id", Value::Int(2)),
                ("type", Value::Str("video".into())),
                ("albumart", Value::Flag(true)),
            ]),
            entry(&[("type", Value::Str("audio".into()))]),
        ])
    }

    #[test]
    fn every_kind_is_listed_and_a_cover_is_no_video() {
        let (video, audio, subtitles) = lists(&parse(&sample()));
        assert_eq!(
            (
                video.iter().map(|t| t.id.0.as_str()).collect::<Vec<_>>(),
                audio.iter().map(|t| t.id.0.as_str()).collect::<Vec<_>>(),
                subtitles
                    .iter()
                    .map(|t| t.id.0.as_str())
                    .collect::<Vec<_>>(),
            ),
            (vec!["video:1"], vec!["audio:1", "audio:2"], vec!["sub:1"])
        );
    }

    #[test]
    fn a_track_keeps_what_the_container_says_of_it() {
        let (video, audio, _) = lists(&parse(&sample()));
        assert_eq!(
            (
                video[0].width,
                video[0].height,
                audio[0].channels,
                audio[0].sample_rate,
                audio[1].language.as_deref()
            ),
            (Some(320), Some(240), Some(2), Some(48000), Some("fre"))
        );
    }

    #[test]
    fn the_subtitle_file_is_found_by_its_path() {
        let tracks = parse(&sample());
        let found: Vec<_> = tracks
            .iter()
            .filter(|t| t.is_file(Path::new("/tmp/film.srt")))
            .map(Track::track_id)
            .collect();
        assert_eq!(found, [TrackId("sub:1".into())]);
    }
}
