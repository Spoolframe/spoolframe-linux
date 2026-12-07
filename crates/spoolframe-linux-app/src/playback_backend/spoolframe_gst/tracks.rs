//! Picking the audio and subtitle streams GstPlay plays, by their place in
//! a list the backend told the controller.
//!
//! GstPlay refuses to select the stream already selected ("stream
//! selection did not change") and reports it as a failure. GstPlay selects
//! the first subtitle stream by default with subtitles turned off, so
//! choosing that subtitle failed, and the subtitles were never turned on.
//! A stream already selected is therefore not selected again. Streams are
//! chosen by stream ID; the index calls are deprecated since 1.26.
//!
//! A pick is resolved to a stream ([`resolve_audio`], [`resolve_subtitle`])
//! where it is asked for, and carried out ([`apply_audio`],
//! [`apply_subtitle`]) where GstPlay is commanded: the backend does that
//! off the GTK main thread (see `commands`). A subtitle pick is a
//! transaction: refused by GstPlay, it leaves the subtitles as they were.

use gst::glib;
use gst_play::prelude::*;

use crate::playback_backend::gst_common::external_subtitle::ExternalSubtitle;
use crate::playback_backend::{MediaInfo, TrackId, resolve_track};

/// The ids of `streams`, as the neutral media info names them.
fn ids_of<T: IsA<gst_play::PlayStreamInfo>>(streams: &[T]) -> Vec<TrackId> {
    streams
        .iter()
        .map(|s| TrackId(PlayStreamInfoExt::stream_id(s).to_string()))
        .collect()
}

/// The stream GstPlay has now that the `position`th of `picked_from` is.
/// A pick is a position, and the position is looked up in what GstPlay
/// plays now, else in `picked_from`: every load is a new URI to GstPlay,
/// so new stream ids, and a list kept from before (the menu's, the first
/// media info's) names streams that are gone, which GstPlay refuses
/// ("Failed to set subtitle track", Vigil S2E05). See [`resolve_track`].
fn pick(picked_from: &[TrackId], now: Option<Vec<TrackId>>, position: usize) -> Option<TrackId> {
    let now = now.unwrap_or_else(|| picked_from.to_vec());
    resolve_track(picked_from, &now, position).map(|n| now[n].clone())
}

/// The stream GstPlay has that the `position`th audio stream of `from` is.
pub fn resolve_audio(
    play: &gst_play::Play,
    from: &MediaInfo,
    position: usize,
) -> Result<String, glib::BoolError> {
    let picked_from: Vec<TrackId> = from.audio.iter().map(|t| t.id.clone()).collect();
    let now = play.media_info().map(|i| ids_of(&i.audio_streams()));
    let TrackId(id) = pick(&picked_from, now, position)
        .ok_or_else(|| glib::bool_error!("no audio stream {position}"))?;
    Ok(id)
}

/// Plays audio stream `id`.
pub fn apply_audio(play: &gst_play::Play, id: &str) -> Result<(), glib::BoolError> {
    if current_audio(play).is_some_and(|TrackId(now)| now == id) {
        return Ok(());
    }
    tracing::debug!(stream = id, "audio picked");
    play.set_audio_track_id(Some(id))
}

/// Whether playsink's text flag is on.
pub fn text_enabled(play: &gst_play::Play) -> bool {
    let flags = play.pipeline().property_value("flags");
    glib::FlagsClass::with_type(flags.type_())
        .is_some_and(|class| class.is_set_by_nick(&flags, "text"))
}

/// Turns GstPlay's subtitles on or off, and playsink's text with them.
///
/// Off in GstPlay alone, a start now and then never showed its first
/// picture, with no error. GstPlay then leaves the text stream out of its
/// selection, so decodebin3 never gives it a pad; but playbin3 guesses a
/// selection of its own from each stream collection, the first text
/// stream included, and asks playsink for a text pad on that guess. Only
/// decodebin3's streams-selected takes the guess back, and none follows a
/// collection that leaves the selection as it was: an external subtitle's
/// collection, come after the video's was answered. Built with that pad,
/// playsink's stream synchronizer has a text stream that never starts,
/// and holds the video's first segment for it (the decoder's thread in
/// `gst_stream_synchronizer_wait`). With its text flag off playsink
/// builds no text chain for the pad, whatever playbin3 guessed.
pub fn enable_subtitles(play: &gst_play::Play, on: bool) {
    let playbin = play.pipeline();
    let flags = playbin.property_value("flags");
    let changed = glib::FlagsClass::with_type(flags.type_()).and_then(|class| {
        let builder = class.builder_with_value(flags)?;
        if on {
            builder.set_by_nick("text").build()
        } else {
            builder.unset_by_nick("text").build()
        }
    });
    tracing::debug!(on, "subtitles turned {}", if on { "on" } else { "off" });
    match changed {
        // On before GstPlay selects the stream, off before it lets it go.
        Some(flags) => playbin.set_property_from_value("flags", &flags),
        None => tracing::warn!(
            "playbin3 has no text flag to turn {}",
            if on { "on" } else { "off" }
        ),
    }
    play.set_subtitle_track_enabled(on);
}

/// The stream GstPlay has that the `position`th subtitle stream of
/// `from` is; `None` for none.
pub fn resolve_subtitle(
    play: &gst_play::Play,
    from: &MediaInfo,
    position: Option<usize>,
) -> Result<Option<String>, glib::BoolError> {
    let Some(position) = position else {
        return Ok(None);
    };
    let picked_from: Vec<TrackId> = from.subtitles.iter().map(|t| t.id.clone()).collect();
    let now = play.media_info().map(|i| ids_of(&i.subtitle_streams()));
    let TrackId(id) = pick(&picked_from, now, position)
        .ok_or_else(|| glib::bool_error!("no subtitle stream {position}"))?;
    Ok(Some(id))
}

/// Shows subtitle stream `id`, or none. Refused by GstPlay, nothing is
/// left changed: the external subtitle passing and unsilenced if it
/// showed, the text flag as it was. `seekable` stands for the media where
/// GstPlay has none.
pub fn apply_subtitle(
    play: &gst_play::Play,
    id: Option<&str>,
    seekable: bool,
    external: &ExternalSubtitle,
) -> Result<(), glib::BoolError> {
    let Some(id) = id else {
        if !external.picking(None) {
            enable_subtitles(play, false);
        }
        return Ok(());
    };
    let pick = external.begin_pick(Some(id));
    let was_on = text_enabled(play);
    let refused = |error: glib::BoolError| {
        tracing::warn!(stream = id, %error, "GstPlay refused the subtitle; nothing changed");
        external.undo(pick);
        if !was_on {
            enable_subtitles(play, false);
        }
        error
    };
    // On before the track is set: with subtitles off, as after an encode
    // that had none, GstPlay refuses the track ("Failed to set subtitle
    // track"), and a subtitle chosen mid-play did not show.
    enable_subtitles(play, true);
    let selected = || current_subtitle(play).map(|TrackId(now)| now);
    if selected().as_deref() != Some(id) {
        play.set_subtitle_track_id(Some(id)).map_err(refused)?;
    }
    // GstPlay's own record, where it has one, is what it selected; only
    // then is the pick taken for done.
    if let Some(other) = selected().filter(|now| now != id) {
        return Err(refused(glib::bool_error!(
            "GstPlay kept subtitle {other} in place of {id}"
        )));
    }
    tracing::debug!(stream = id, "subtitle picked");
    // Its cues were dropped while it was not shown: they are read again
    // from where playback is.
    let seekable = play.media_info().map_or(seekable, |i| i.is_seekable());
    if external.picked(Some(id))
        && seekable
        && let Some(at) = play.position()
    {
        play.seek(at);
    }
    Ok(())
}

/// The video stream playing.
pub fn current_video(play: &gst_play::Play) -> Option<TrackId> {
    let track = play.current_video_track()?;
    Some(TrackId(PlayStreamInfoExt::stream_id(&track).to_string()))
}

/// The audio stream playing.
pub fn current_audio(play: &gst_play::Play) -> Option<TrackId> {
    let track = play.current_audio_track()?;
    Some(TrackId(PlayStreamInfoExt::stream_id(&track).to_string()))
}

/// The subtitle stream selected.
pub fn current_subtitle(play: &gst_play::Play) -> Option<TrackId> {
    let track = play.current_subtitle_track()?;
    Some(TrackId(PlayStreamInfoExt::stream_id(&track).to_string()))
}

#[cfg(test)]
mod tests {
    use spoolframe_linux_core::testing::TestDir;
    use std::path::Path;
    use std::time::Duration;

    use super::*;
    use crate::playback_backend::LoadId;
    use crate::playback_backend::gst_common::tests::clip;

    /// Plays the `position`th audio stream of `from`, as the backend
    /// does: resolved, then applied.
    fn select_audio(
        play: &gst_play::Play,
        from: &MediaInfo,
        position: usize,
    ) -> Result<(), glib::BoolError> {
        apply_audio(play, &resolve_audio(play, from, position)?)
    }

    /// Shows the `position`th subtitle stream of `from`, or none, as the
    /// backend does: resolved, then applied.
    fn select_subtitle(
        play: &gst_play::Play,
        from: &MediaInfo,
        position: Option<usize>,
        external: &ExternalSubtitle,
    ) -> Result<(), glib::BoolError> {
        let id = resolve_subtitle(play, from, position)?;
        apply_subtitle(play, id.as_deref(), from.seekable, external)
    }

    /// What the backend tells of `info`.
    fn told(info: &gst_play::PlayMediaInfo) -> MediaInfo {
        super::super::media_info(LoadId::default(), info)
    }

    /// GstPlay on `path` with fakesinks, paused once its streams are known.
    fn play(path: &Path) -> (gst_play::Play, gst_play::PlayMediaInfo) {
        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        let pipeline = play.pipeline();
        for sink in ["video-sink", "audio-sink"] {
            pipeline.set_property(sink, gst::ElementFactory::make("fakesink").build().unwrap());
        }
        play_on(play, path)
    }

    /// `play` opened on `path`, paused once its streams are known.
    fn play_on(play: gst_play::Play, path: &Path) -> (gst_play::Play, gst_play::PlayMediaInfo) {
        let uri = gst::glib::filename_to_uri(path, None).unwrap();
        play.set_uri(Some(&uri));
        play.pause();
        let bus = play.message_bus();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            if let Ok(gst_play::PlayMessage::MediaInfoUpdated(m)) =
                gst_play::PlayMessage::parse(&message)
            {
                let info = m.media_info().clone();
                if info.uri() == uri
                    && info.audio_streams().len() == 2
                    && info.subtitle_streams().len() == 1
                {
                    return (play, info);
                }
            }
        }
        panic!("GstPlay never listed two audio streams and a subtitle");
    }

    /// Where a clip goes, in a directory of the test's own.
    fn clip_path(name: &str) -> (TestDir, std::path::PathBuf) {
        let dir = TestDir::new_blocking(&format!("spoolframe-tracks-{name}"));
        let path = dir.join("clip.mkv");
        (dir, path)
    }

    /// One clip on one Play, each pick made after the one before.
    #[test]
    fn the_streams_of_a_clip_can_be_chosen() {
        gst::init().unwrap();
        let (_dir, path) = clip_path("streams");
        clip(&path);
        let (play, info) = play(&path);
        let audio = || {
            play.current_audio_track()
                .map(|t| PlayStreamInfoExt::stream_id(&t))
        };
        let subtitle = || {
            play.current_subtitle_track()
                .map(|t| PlayStreamInfoExt::stream_id(&t))
        };
        // The audio already playing.
        let told = told(&info);
        let same = select_audio(&play, &told, 0);
        // The second audio stream.
        let second = select_audio(&play, &told, 1);
        let playing_audio = audio();
        // GstPlay selects the first subtitle by default, with subtitles off.
        let shown = select_subtitle(&play, &told, Some(0), &Default::default());
        let showing = subtitle();
        play.stop();
        assert!(same.is_ok(), "the audio already playing: {same:?}");
        assert!(second.is_ok(), "the second audio: {second:?}");
        assert_eq!(
            playing_audio,
            Some(PlayStreamInfoExt::stream_id(&info.audio_streams()[1])),
            "the second audio plays"
        );
        assert!(shown.is_ok(), "the subtitle: {shown:?}");
        assert_eq!(
            showing,
            Some(PlayStreamInfoExt::stream_id(&info.subtitle_streams()[0])),
            "the subtitle shows"
        );
    }

    /// Each load is a new URI to GstPlay, so new stream ids: the app gives
    /// every playback its own spoolframe:// URI. A pick made with what the
    /// last load listed still lands (Vigil S2E05's subtitles did not).
    #[test]
    fn a_pick_made_with_an_earlier_loads_list_still_lands() {
        gst::init().unwrap();
        let (_dir, path) = clip_path("reloaded");
        clip(&path);
        let (play, earlier) = play(&path);
        play.stop();
        let again = path.with_file_name("again.mkv");
        std::fs::copy(&path, &again).unwrap();
        let (play, now) = play_on(play, &again);
        let picked = (
            select_audio(&play, &told(&earlier), 1),
            select_subtitle(&play, &told(&earlier), Some(0), &Default::default()),
        );
        let playing = (
            play.current_audio_track()
                .map(|t| PlayStreamInfoExt::stream_id(&t)),
            play.current_subtitle_track()
                .map(|t| PlayStreamInfoExt::stream_id(&t)),
        );
        play.stop();
        assert!(picked.0.is_ok() && picked.1.is_ok(), "{picked:?}");
        assert_eq!(
            playing,
            (
                Some(PlayStreamInfoExt::stream_id(&now.audio_streams()[1])),
                Some(PlayStreamInfoExt::stream_id(&now.subtitle_streams()[0]))
            )
        );
    }

    /// A PGS track picked as playback starts, once GstPlay lists it (as
    /// the controller picks the plan's track), is drawn with VA-API
    /// decoding into GL, and nothing fails. The case e2869ab met with an
    /// external subtitle: subtitleoverlay put between a VA-API decoder
    /// and a GL sink mid-start, the decoder refused it
    /// ("DMABuf caps negotiated without the mandatory support of
    /// VideoMeta"). Since SDK 0.20 the server sends PGS in the stream to
    /// this client. GL without a window: run with
    /// GST_GL_WINDOW=surfaceless GST_GL_PLATFORM=egl.
    #[test]
    #[ignore = "needs a VA-API device, EGL and ffmpeg"]
    fn a_pgs_track_picked_as_it_starts_is_drawn_from_va_api_into_gl() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        crate::playback_backend::gst_common::init().unwrap();
        let dir = TestDir::new_blocking("spoolframe-pgs-gl");
        let path = dir.join("pgs.mkv");
        crate::playback_backend::gst_common::tests::pgs_clip(&path);
        let play = gst_play::Play::new(None::<gst_play::PlayVideoRenderer>);
        let sink = gst::parse::bin_from_description(
            "glupload name=up ! glcolorconvert ! gldownload ! videoconvert \
             ! video/x-raw,format=RGBA ! fakesink name=out sync=true signal-handoffs=true",
            true,
        )
        .unwrap();
        let (picked, boxed, frames) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        {
            let (picked, boxed, frames) = (picked.clone(), boxed.clone(), frames.clone());
            sink.by_name("out")
                .unwrap()
                .connect("handoff", false, move |values| {
                    if picked.load(Ordering::SeqCst) {
                        let buffer = values[1].get::<gst::Buffer>().unwrap();
                        let map = buffer.map_readable().unwrap();
                        let p = (280 * 640 + 320) * 4;
                        if map[p..p + 3].iter().all(|c| *c > 200) {
                            boxed.store(true, Ordering::SeqCst);
                        }
                        frames.fetch_add(1, Ordering::SeqCst);
                    }
                    None
                });
        }
        let caps = Arc::new(Mutex::new(Vec::new()));
        {
            let caps = caps.clone();
            sink.by_name("up")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .connect_notify(Some("caps"), move |pad, _| {
                    if let Some(c) = pad.current_caps() {
                        caps.lock().unwrap().push(c.to_string());
                    }
                });
        }
        let pipeline = play.pipeline();
        pipeline.set_property("video-sink", &sink);
        pipeline.set_property(
            "audio-sink",
            gst::ElementFactory::make("fakesink").build().unwrap(),
        );
        enable_subtitles(&play, false);
        play.set_uri(Some(&gst::glib::filename_to_uri(&path, None).unwrap()));
        play.play();
        let bus = play.message_bus();
        let (mut errors, mut ended) = (Vec::new(), false);
        let started = std::time::Instant::now();
        while !ended && started.elapsed() < Duration::from_secs(15) {
            if !picked.load(Ordering::SeqCst)
                && let Some(id) = play.media_info().and_then(|i| {
                    i.subtitle_streams()
                        .first()
                        .map(|s| PlayStreamInfoExt::stream_id(s).to_string())
                })
            {
                enable_subtitles(&play, true);
                play.set_subtitle_track_id(Some(&id)).unwrap();
                picked.store(true, Ordering::SeqCst);
            }
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) else {
                continue;
            };
            match gst_play::PlayMessage::parse(&message) {
                Ok(gst_play::PlayMessage::Error(e)) => errors.push(format!("{:?}", e.error())),
                Ok(gst_play::PlayMessage::EndOfStream(_)) => ended = true,
                _ => {}
            }
        }
        play.stop();
        eprintln!("caps into GL upload: {:#?}", caps.lock().unwrap());
        assert_eq!(
            (
                errors,
                ended,
                frames.load(Ordering::SeqCst) > 0,
                boxed.load(Ordering::SeqCst)
            ),
            (Vec::<String>::new(), true, true, true),
            "(errors, played to the end, frames after the pick, the PGS box drawn)"
        );
    }
}
