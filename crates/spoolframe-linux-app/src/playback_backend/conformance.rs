//! What every backend must do, told from outside: through the seam's
//! calls and the events it tells, never through an engine's own objects.
//! Each case takes a backend and a clip the engine's own tests write: two
//! seconds of video with two audio tracks and one subtitle track, in
//! Matroska. An engine's native checks (GstPlay's pads, its overlay) stay
//! in its own tests; these are the shared ones each later engine runs too.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;

use super::{
    BackendEvent, BackendState, LoadId, LoadRequest, MediaInfo, MediaKind, MediaSource,
    PlaybackBackend,
};

/// What a backend told, in order.
pub struct Heard(Rc<RefCell<Vec<BackendEvent>>>);

impl Heard {
    pub fn on(backend: &dyn PlaybackBackend) -> Self {
        let heard = Rc::new(RefCell::new(Vec::new()));
        let kept = heard.clone();
        backend.subscribe(Box::new(move |event| {
            kept.borrow_mut().push(event.clone());
            true
        }));
        Self(heard)
    }

    /// Runs the main loop until `found` finds something in what was
    /// told, at most `limit`.
    pub fn wait<T>(
        &self,
        limit: Duration,
        found: impl Fn(&[BackendEvent]) -> Option<T>,
    ) -> Option<T> {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + limit;
        loop {
            if let Some(found) = found(&self.0.borrow()) {
                return Some(found);
            }
            if Instant::now() > deadline {
                return None;
            }
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything told so far.
    pub fn events(&self) -> Vec<BackendEvent> {
        self.0.borrow().clone()
    }

    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }
}

const WAIT: Duration = Duration::from_secs(20);

fn open(backend: &dyn PlaybackBackend, clip: &Path) -> LoadId {
    let uri = gtk::gio::prelude::FileExt::uri(&gtk::gio::File::for_path(clip));
    backend.load(LoadRequest {
        source: MediaSource::File(uri.to_string()),
        kind: MediaKind::Video,
        external_subtitle: None,
        start: None,
    })
}

/// The load's streams, once all of the clip's are listed.
fn streams(heard: &Heard, load: LoadId) -> MediaInfo {
    heard
        .wait(WAIT, |events| {
            events.iter().rev().find_map(|e| match e {
                BackendEvent::MediaInfo(info)
                    if info.load == load && info.audio.len() == 2 && info.subtitles.len() == 1 =>
                {
                    Some(info.clone())
                }
                _ => None,
            })
        })
        .expect("the backend never listed the clip's two audio tracks and its subtitle")
}

fn reached(heard: &Heard, state: BackendState) -> bool {
    heard
        .wait(WAIT, |events| {
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::State(_, s) if *s == state))
                .then_some(())
        })
        .is_some()
}

/// A local file opens paused, lists its streams, says its length and
/// shows its first picture, all as the load it was given.
pub fn a_file_opens_paused_with_its_streams(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    let load = open(backend, clip);
    backend.pause();
    let info = streams(&heard, load);
    assert!(reached(&heard, BackendState::Paused), "it never paused");
    let frame = heard.wait(WAIT, |events| {
        events
            .iter()
            .find_map(|e| matches!(e, BackendEvent::FirstFrame(l) if *l == load).then_some(()))
    });
    assert!(frame.is_some(), "no first picture for the load");
    assert_eq!((info.video.len(), backend.current_load()), (1, load));
    assert!(
        backend
            .duration()
            .is_some_and(|d| d > Duration::from_secs(1)),
        "length {:?}",
        backend.duration()
    );
}

/// Playing moves the position on; a seek lands where it was sent, in
/// media time; pausing stops.
pub fn it_plays_seeks_and_pauses(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    open(backend, clip);
    backend.play();
    assert!(reached(&heard, BackendState::Playing), "it never played");
    let moved = heard.wait(WAIT, |events| {
        events.iter().find_map(|e| match e {
            BackendEvent::Position(_, at) if *at > Duration::from_millis(200) => Some(*at),
            _ => None,
        })
    });
    assert!(moved.is_some(), "the position never moved on");
    backend.pause();
    assert!(reached(&heard, BackendState::Paused), "it never paused");
    heard.clear();
    backend.seek(Duration::from_secs(1));
    let landed = heard.wait(WAIT, |events| {
        events.iter().find_map(|e| match e {
            BackendEvent::SeekDone(_, at) => Some(*at),
            _ => None,
        })
    });
    let landed = landed.expect("the seek never landed");
    assert!(
        landed.abs_diff(Duration::from_secs(1)) < Duration::from_millis(300),
        "landed at {landed:?}"
    );
}

/// Played to its end, it says so.
pub fn it_tells_its_end(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    open(backend, clip);
    backend.play();
    let ended = heard.wait(WAIT, |events| {
        events
            .iter()
            .find_map(|e| matches!(e, BackendEvent::Ended(_)).then_some(()))
    });
    assert!(ended.is_some(), "the end was never told");
}

/// Volume and mute are set, read back and told.
pub fn volume_and_mute_are_kept_and_told(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    open(backend, clip);
    backend.pause();
    backend.set_volume(0.25);
    backend.set_muted(true);
    let told = heard.wait(WAIT, |events| {
        let volume = events
            .iter()
            .any(|e| matches!(e, BackendEvent::Volume(v) if (v - 0.25).abs() < 0.01));
        let muted = events
            .iter()
            .any(|e| matches!(e, BackendEvent::Muted(true)));
        (volume && muted).then_some(())
    });
    assert!(told.is_some(), "the volume and the mute were not told");
    assert!((backend.volume() - 0.25).abs() < 0.01 && backend.is_muted());
}

/// The second audio track and the subtitle track are picked by their
/// place in the list the backend told, and what it plays says so.
pub fn tracks_are_picked_by_their_place(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    let load = open(backend, clip);
    backend.pause();
    let info = streams(&heard, load);
    backend.select_audio(&info, 1).expect("the second audio");
    backend
        .select_subtitle(&info, Some(0))
        .expect("the subtitle");
    // What plays says so once the engine has carried the picks out: an
    // engine may command its player off the main thread.
    let wanted = (
        Some(info.audio[1].id.clone()),
        Some(info.subtitles[0].id.clone()),
    );
    let picked = heard.wait(WAIT, |_| {
        ((backend.current_audio(), backend.current_subtitle()) == wanted).then_some(())
    });
    assert!(
        picked.is_some(),
        "playing {:?}, picked {wanted:?}",
        (backend.current_audio(), backend.current_subtitle())
    );
    backend.select_subtitle(&info, None).expect("subtitles off");
}

/// Runs the main loop for `limit`, whatever is told.
fn idle(heard: &Heard, limit: Duration) {
    heard.wait(limit, |_| None::<()>);
}

/// A retired load says nothing more. Once the next load is given, nothing
/// of the one before is told, though it was playing; once stopped, only
/// the stop's own [`BackendState::Stopped`].
pub fn a_retired_load_tells_nothing_more(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    let first = open(backend, clip);
    backend.play();
    assert!(
        reached(&heard, BackendState::Playing),
        "the first load played"
    );
    // Playing a while, so its positions are under way as it is retired.
    idle(&heard, Duration::from_millis(500));
    let given = heard.events().len();
    let second = open(backend, clip);
    backend.play();
    heard
        .wait(WAIT, |events| {
            events[given..]
                .iter()
                .any(|e| matches!(e, BackendEvent::State(l, BackendState::Playing) if *l == second))
                .then_some(())
        })
        .expect("the second load played");
    idle(&heard, Duration::from_millis(500));
    let stopped = heard.events().len();
    backend.stop();
    idle(&heard, Duration::from_secs(1));
    let events = heard.events();
    let of_first: Vec<_> = events[given..]
        .iter()
        .filter(|e| e.load() == Some(first))
        .collect();
    assert!(
        of_first.is_empty(),
        "told of the first load after the second was given: {of_first:?}"
    );
    let after_stop: Vec<_> = events[stopped..]
        .iter()
        .filter(|e| {
            e.load().is_some() && !matches!(e, BackendEvent::State(_, BackendState::Stopped))
        })
        .collect();
    assert!(
        after_stop.is_empty(),
        "told of the stopped load: {after_stop:?}"
    );
}

/// A load retires the one before: events of the new one name it, and
/// the backend stops and lets go without blocking the main loop.
pub fn a_reload_is_a_new_load_and_it_tears_down(backend: &dyn PlaybackBackend, clip: &Path) {
    let heard = Heard::on(backend);
    let first = open(backend, clip);
    backend.pause();
    streams(&heard, first);
    let second = open(backend, clip);
    assert_ne!(first, second);
    backend.pause();
    let info = streams(&heard, second);
    assert_eq!(info.load, second);
    let started = Instant::now();
    let waited = backend.stop_and_wait();
    let dismantled = backend.dismantle();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "stopping blocked the main loop"
    );
    glib::MainContext::default().block_on(async move {
        waited.await.expect("the stop was carried out");
        if let Some(dismantled) = dismantled {
            let _ = dismantled.await;
        }
    });
}

/// Whether each of `points` (on a 640-wide frame) is white
/// (`Some(true)`), dark (`Some(false)`) or neither (`None`) in the picture
/// `paintable` shows now, drawn at its own size. All `None` while it has
/// no picture.
fn picture_at(paintable: &gtk::gdk::Paintable, points: &[(usize, usize)]) -> Vec<Option<bool>> {
    use gtk::prelude::*;
    let (width, height) = (paintable.intrinsic_width(), paintable.intrinsic_height());
    if width <= 0 || height <= 0 {
        return vec![None; points.len()];
    }
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
    let Some(node) = snapshot.to_node() else {
        return vec![None; points.len()];
    };
    let renderer = gtk::gsk::CairoRenderer::new();
    renderer
        .realize(None::<&gtk::gdk::Surface>)
        .expect("a software renderer");
    let texture = renderer.render_texture(&node, None);
    renderer.unrealize();
    let (width, height) = (texture.width() as usize, texture.height() as usize);
    let mut pixels = vec![0u8; width * height * 4];
    texture.download(&mut pixels, width * 4);
    points
        .iter()
        .map(|(x, y)| {
            let (x, y) = (x * width / 640, y * width / 640);
            let p = (y.min(height - 1) * width + x.min(width - 1)) * 4;
            let rgb = &pixels[p..p + 3];
            if rgb.iter().all(|c| *c > 200) {
                Some(true)
            } else if rgb.iter().all(|c| *c < 40) {
                Some(false)
            } else {
                None
            }
        })
        .collect()
}

/// A picture subtitle (PGS) in the file is drawn into the picture once
/// picked. Since SDK 0.20 the server sends PGS in the stream, not read as
/// text, to a device that says it plays PGS (`Decoders.subtitles`), as
/// every engine here does. The clip ([`super::gst_common::tests::pgs_clip`],
/// written beside `clip`) is black, with a white box over (320, 280) from
/// 1 s to 2.5 s.
pub fn a_pgs_subtitle_is_drawn(backend: &dyn PlaybackBackend, clip: &Path) {
    let pgs = clip.with_file_name("pgs.mkv");
    super::gst_common::tests::pgs_clip(&pgs);
    let heard = Heard::on(backend);
    let load = open(backend, &pgs);
    backend.pause();
    let info = heard
        .wait(WAIT, |events| {
            events.iter().rev().find_map(|e| match e {
                BackendEvent::MediaInfo(info)
                    if info.load == load && !info.subtitles.is_empty() =>
                {
                    Some(info.clone())
                }
                _ => None,
            })
        })
        .expect("the PGS track was never listed");
    backend
        .select_subtitle(&info, Some(0))
        .expect("the PGS track");
    backend.play();
    let paintable = backend.paintable();
    // (a picture was seen, the box was white, outside it was ever white)
    let seen = std::cell::Cell::new((false, false, false));
    heard.wait(WAIT, |events| {
        let at = picture_at(&paintable, &[(320, 280), (320, 100)]);
        let (mut any, mut boxed, mut lit) = seen.get();
        any |= at[1].is_some();
        boxed |= at[0] == Some(true);
        lit |= at[1] == Some(true);
        seen.set((any, boxed, lit));
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::Ended(l) if *l == load))
            .then_some(())
    });
    assert_eq!(
        seen.get(),
        (true, true, false),
        "(a picture was seen, the PGS box was drawn, anything was drawn outside it)"
    );
}
