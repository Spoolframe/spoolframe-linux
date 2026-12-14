//! The full player page, a window onto a [`Playback`]: the video under a
//! top bar (back, the title) and the controls (seek bar,
//! transport, tracks, diagnostics, fullscreen), as in the design. The bars
//! fade out while the video plays and come back on a mouse move. Music
//! has its own page, Now Playing.
//!
//! Going back (the button, Esc, the window's back gesture) leaves the page
//! and keeps playing in the bar along the bottom of the window; the bar's
//! stop ends playback. The page holds its widgets and the playback only
//! through the page itself, so leaving frees the page.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use spoolframe_client_sdk::{MarkerOffer, UNDO_WINDOW};
use spoolframe_linux_core::backend::PlaybackPlan;
use spoolframe_linux_core::format;
use spoolframe_linux_core::reader;
use spoolframe_protocol::{AudioAction, ConvertedAudio, ConvertedVideo, SubtitleAction};
use spoolframe_types::Item;

use crate::playback::{Change, Playback};
use crate::playback_backend::{
    Decoder, DecoderKind, DynamicRange, MediaInfo, PlaybackDiagnostics, TrackId,
};

use crate::transport;
use crate::volume::Volume;

/// What the page asks of the app.
pub struct Actions {
    /// Leave the page and keep playing in the bar.
    pub minimize: Rc<dyn Fn()>,
}

/// How long the controls stay after the mouse last moved, while playing.
const CONTROLS_LINGER: Duration = Duration::from_secs(3);

/// Over the video while the item is being started.
const STARTING: &str = "Starting playback…";

/// Over the video while the item waits for its subtitle.
const WAITING_FOR_SUBTITLES: &str =
    "Waiting for subtitles…\nThe server is reading them from the video. This can take a minute.";

/// How long the item waits for its subtitle before the holdup offers to
/// play without it. Reading a bitmap track as text can take the server a
/// minute, so the offer does not come at once, but a viewer should not
/// sit on a spinner with no way on for long either: a film sat on it for
/// two minutes. The playback gives up by itself later
/// (`playback::SUBTITLE_GIVE_UP`).
const OFFER_TO_SKIP_SUBTITLES_AFTER: Duration = Duration::from_secs(20);

/// The holdup's way on from a wait for subtitles.
const PLAY_WITHOUT_SUBTITLES: &str = "Play without subtitles";

/// The player page for `playback`.
pub fn page(playback: &Rc<Playback>, actions: Actions) -> adw::NavigationPage {
    // The backend's picture under the app's own overlays: the HUD, the
    // holdup and the diagnostics are the page's, never the engine's.
    let picture = gtk::Picture::builder()
        .paintable(&playback.paintable())
        .content_fit(gtk::ContentFit::Contain)
        .hexpand(true)
        .vexpand(true)
        .build();
    let video = gtk::Overlay::builder()
        .child(&picture)
        .css_classes(["player"])
        .build();

    let holdup = Rc::new(Holdup::new(OFFER_TO_SKIP_SUBTITLES_AFTER, {
        let weak = Rc::downgrade(playback);
        move || {
            if let Some(playback) = weak.upgrade() {
                playback.play_without_subtitles();
            }
        }
    }));
    video.add_overlay(&holdup.panel);
    let error = ErrorPanel::new(playback);
    video.add_overlay(&error.page);

    let top = TopBar::new();
    let top_revealer = fade(&top.bar, gtk::Align::Start);
    video.add_overlay(&top_revealer);

    let controls = Controls::new(playback);
    let bottom_revealer = fade(&controls.bar, gtk::Align::End);
    // The offer and the undo of a skip sit just above the controls, at
    // the right.
    let offer = offer_button(playback);
    let undo = UndoSkip::new(playback);
    let offers = gtk::Box::builder()
        .halign(gtk::Align::End)
        .margin_end(24)
        .build();
    offers.append(&offer);
    offers.append(&undo.revealer);
    let bottom = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::End)
        .spacing(16)
        .build();
    bottom.append(&offers);
    bottom.append(&bottom_revealer);
    video.add_overlay(&bottom);

    let diagnostics = Diagnostics::new();
    video.add_overlay(&diagnostics.panel);
    // Open as Settings › Playback says; the button toggles them after.
    controls
        .diagnostics
        .set_active(crate::settings::Settings::load().show_diagnostics());
    controls
        .diagnostics
        .bind_property("active", &diagnostics.panel, "visible")
        .sync_create()
        .build();
    {
        let (panel, weak) = (diagnostics.clone(), Rc::downgrade(playback));
        controls.diagnostics.connect_toggled(move |button| {
            if let Some(playback) = weak.upgrade()
                && button.is_active()
            {
                panel.show_decoders(&playback.decoders());
            }
        });
    }

    let page = adw::NavigationPage::builder()
        .title("Player")
        .child(&video)
        .css_classes(["player-page"])
        .build();
    follow_fullscreen(&page, &video, &controls.fullscreen, &actions);
    hide_when_idle(
        &video,
        &[top_revealer.clone(), bottom_revealer.clone()],
        playback,
        &[
            controls.tracks.upcast_ref(),
            controls.diagnostics.upcast_ref(),
        ],
    );

    // What the playback says, onto the widgets, for as long as the page
    // lives.
    let view = Rc::new(View {
        page: page.downgrade(),
        top,
        controls,
        diagnostics,
        holdup: holdup.clone(),
        error,
        offer,
        undo,
        tracks_built: RefCell::new(None),
    });
    {
        let view = Rc::downgrade(&view);
        let weak_playback = Rc::downgrade(playback);
        playback.subscribe(move |change| {
            let (Some(view), Some(playback)) = (view.upgrade(), weak_playback.upgrade()) else {
                return false;
            };
            view.update(&playback, change);
            true
        });
    }

    // The diagnostics follow the read-ahead and the sink while open.
    {
        let view = Rc::downgrade(&view);
        let weak_playback = Rc::downgrade(playback);
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let (Some(view), Some(playback)) = (view.upgrade(), weak_playback.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            // A download plays with no link to show. A paired server's
            // item says where it plays from (P8-04, States 6), and, through
            // this server, why.
            let session = playback.session();
            let remote = playback.remote_path();
            let line = match (&remote, &session) {
                (Some((mode, server, home)), Some(s)) => {
                    let path = crate::federation::path_line(*mode, server, home);
                    Some(match s.link_rate() {
                        Some(rate) => format!("{path} · {}", format::bitrate(rate)),
                        None => path,
                    })
                }
                _ => session.as_ref().and_then(|s| {
                    format::link_line(s.connection_path(), playback.wan(), s.link_rate())
                }),
            };
            view.controls.show_link(line);
            view.controls.link.set_tooltip_text(
                remote
                    .as_ref()
                    .filter(|(mode, ..)| {
                        *mode == spoolframe_linux_core::backend::RemoteMode::Proxied
                    })
                    .map(|(_, server, home)| crate::federation::proxied_note(server, home))
                    .as_deref(),
            );
            if let Some(status) = playback.reader_status() {
                view.controls.show_buffered(status.ready);
                if view.diagnostics.panel.is_visible() {
                    view.diagnostics.show_reader(&status);
                }
            }
            if view.diagnostics.panel.is_visible() {
                view.diagnostics.show_subtitles(&playback);
                view.diagnostics
                    .show_engine(&playback.diagnostics(), playback.plan().as_ref());
                let connection = match (&remote, &session) {
                    (Some((mode, server, home)), _) => {
                        crate::federation::path_detail(*mode, server, home)
                    }
                    (None, Some(s)) => format::connection_path(s.connection_path()),
                    (None, None) => "This computer".to_owned(),
                };
                view.diagnostics.set("connection", &connection);
            }
            glib::ControlFlow::Continue
        });
    }

    // Leaving the page keeps playing, in the bar.
    // The player's keys (Space, the arrows, f, Esc) reach it only when
    // something in it has the focus; nothing did until the first click.
    video.set_focusable(true);
    page.connect_shown(glib::clone!(
        #[weak]
        video,
        move |_| {
            video.grab_focus();
        }
    ));
    page.connect_hidden(move |page| {
        // The page owns its view.
        let _ = &view;
        if let Some(window) = page.root().and_downcast::<gtk::Window>() {
            window.unfullscreen();
        }
    });
    page
}

/// What the player says of a failure: a sentence for the viewer, and the
/// engine's own words, if that is what it was, kept under Details.
#[derive(Debug, PartialEq, Eq)]
struct FailureText {
    description: String,
    details: Option<String>,
}

/// The longest message said as it is: past that it is a log line.
const PLAIN_FAILURE: usize = 160;

/// [`FailureText`] for `error`. The app's own failures ("this profile is
/// locked; enter its PIN") are sentences already. An engine's are not:
/// GStreamer's name the element path, the source file and line, and the
/// server's id, which said nothing to a viewer and buried the one thing
/// they can do, try again.
fn failure_text(error: &str) -> FailureText {
    let technical = error.starts_with("Error from element ")
        || error.contains('\n')
        || error.len() > PLAIN_FAILURE;
    match technical {
        true => FailureText {
            description: "Playback stopped with an error.".to_owned(),
            details: Some(error.trim().to_owned()),
        },
        false => FailureText {
            description: crate::app::sentence(error),
            details: None,
        },
    }
}

/// Over the video once the item fails: what went wrong, Try again, and
/// the engine's words folded away.
struct ErrorPanel {
    page: adw::StatusPage,
    details: gtk::Expander,
    details_text: gtk::Label,
}

impl ErrorPanel {
    fn new(playback: &Rc<Playback>) -> Self {
        let retry = gtk::Button::builder()
            .label("Try Again")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let weak = Rc::downgrade(playback);
        retry.connect_clicked(move |_| {
            if let Some(playback) = weak.upgrade() {
                playback.retry();
            }
        });
        let details_text = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .css_classes(["monospace", "caption", "dim-label"])
            .build();
        let details = gtk::Expander::builder()
            .label("Details")
            .child(&details_text)
            .halign(gtk::Align::Center)
            .build();
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .halign(gtk::Align::Center)
            .width_request(360)
            .build();
        body.append(&retry);
        body.append(&details);
        let page = adw::StatusPage::builder()
            .icon_name(crate::icons::ERROR)
            .title("Cannot play")
            .child(&body)
            .visible(false)
            .css_classes(["osd"])
            .build();
        Self {
            page,
            details,
            details_text,
        }
    }

    fn show(&self, text: &FailureText) {
        // The description is markup; the error's text is not.
        self.page
            .set_description(Some(&crate::markup::plain(&text.description)));
        let details = text.details.as_deref().unwrap_or_default();
        self.details_text.set_label(details);
        self.details.set_expanded(false);
        self.details.set_visible(text.details.is_some());
        self.page.set_visible(true);
    }

    fn hide(&self) {
        self.page.set_visible(false);
    }
}

/// The widgets the playback's changes reach.
struct View {
    page: glib::WeakRef<adw::NavigationPage>,
    top: TopBar,
    controls: Controls,
    diagnostics: Diagnostics,
    holdup: Rc<Holdup>,
    error: ErrorPanel,
    /// Skip Intro, Skip Credits or Next Episode (P2-10).
    offer: gtk::Button,
    undo: UndoSkip,
    /// The streams the menu was built for ([`MediaInfo::stream_ids`]).
    tracks_built: RefCell<Option<Vec<TrackId>>>,
}

impl View {
    fn update(&self, playback: &Playback, change: &Change) {
        match change {
            Change::Item(item) => {
                self.undo.hide();
                self.item(playback, item);
            }
            Change::Starting => {
                self.error.hide();
                self.holdup.show(Wait::Start, STARTING);
            }
            // Said plainly: a minute of a spinner looks like a hang.
            Change::WaitingForSubtitles => {
                self.error.hide();
                self.holdup.show(Wait::Subtitles, WAITING_FOR_SUBTITLES);
            }
            Change::Playing(playing) => {
                self.controls.show_playing(*playing);
                // A walk of the whole pipeline: only for an open panel
                // (opening it walks it too).
                if *playing && self.diagnostics.panel.is_visible() {
                    self.diagnostics.show_decoders(&playback.decoders());
                }
            }
            Change::Position { at, length } => self.controls.show_position(*at, *length),
            Change::MediaInfo(info) => self.media_info(playback, info),
            Change::AudioPicked => {
                if let Some(info) = playback.media_info() {
                    self.diagnostics
                        .show_media(&info, playback.current_audio().as_ref());
                }
            }
            // "Starting playback…" stays until a picture arrives: from
            // opening, or a resume seek, the screen is black until then.
            Change::FirstFrame => self.holdup.frame(),
            // A failed read's last word: the reader said 0% as it waited
            // for the server, and that showed through the error.
            Change::Buffering(_) if self.error.page.is_visible() => {}
            Change::Buffering(percent) => {
                // The picture freezes or stays black meanwhile: say why.
                if *percent < 100 {
                    self.holdup
                        .show(Wait::Buffering, &format!("Buffering… {percent}%"));
                } else {
                    self.holdup.hide();
                }
            }
            Change::Failed(error) => {
                self.holdup.hide();
                self.error.show(&failure_text(error));
            }
            Change::Volume(_) | Change::Muted(_) => self.controls.volume.show(change),
            Change::Offer(offer) => self.show_offer(playback, *offer),
            Change::IntroSkipped => self.undo.show(),
            // The app closes the player on Stopped.
            Change::Modes { .. }
            | Change::Queue
            | Change::Skipped(_)
            | Change::TrackFailed(_)
            | Change::Stopped
            | Change::SignedOut
            | Change::PlaylistFinished(_)
            | Change::VisualizerStopped => {}
        }
    }

    fn show_offer(&self, playback: &Playback, offer: Option<MarkerOffer>) {
        let label = match offer {
            Some(MarkerOffer::SkipIntro { .. }) => "Skip Intro".to_owned(),
            Some(MarkerOffer::SkipCredits { .. }) => "Skip Credits".to_owned(),
            Some(MarkerOffer::Next) => next_label(playback.playing_from().as_ref()),
            None => return self.offer.set_visible(false),
        };
        self.offer.set_label(&label);
        self.offer.set_visible(true);
    }

    fn item(&self, playback: &Playback, item: &Item) {
        self.controls.preview.frames().for_item(item.id());
        let facts = crate::views::Facts::of(item);
        if let Some(page) = self.page.upgrade() {
            page.set_title(&facts.title);
        }
        self.top.title.set_label(&facts.title);
        // "Playing from the Heists" after what the item is (PX-40).
        let detail = with_playlist(facts.detail.clone(), playback.source_label());
        self.top
            .detail
            .set_label(detail.as_deref().unwrap_or_default());
        self.top.detail.set_visible(detail.is_some());
        // The last item's menu goes with it: its picks name another
        // file's tracks. The next is built once this one's are listed.
        self.tracks_built.replace(None);
        self.controls.tracks.set_popover(None::<&gtk::Popover>);
    }

    fn media_info(&self, playback: &Playback, info: &MediaInfo) {
        self.diagnostics.show_plan(playback.plan().as_ref());
        self.diagnostics
            .show_media(info, playback.current_audio().as_ref());
        // The engine updates the media info as streams turn up; the menu is
        // built again whenever the streams change, not only their number:
        // a subtitle file joining is a new collection of as many streams.
        let ids = info.stream_ids();
        if ids.is_empty() || self.tracks_built.borrow().as_ref() == Some(&ids) {
            return;
        }
        self.tracks_built.replace(Some(ids));
        self.controls
            .tracks
            .set_popover(Some(&playback.track_menu(info)));
    }
}

/// The button over the video for what the markers offer where playback
/// is (P2-10). It stays while the controls fade: it is what the viewer
/// reaches for in the intro.
fn offer_button(playback: &Rc<Playback>) -> gtk::Button {
    let button = gtk::Button::builder()
        .visible(false)
        .css_classes(["pill", "suggested-action", "player-offer"])
        .build();
    let weak = Rc::downgrade(playback);
    button.connect_clicked(move |_| {
        if let Some(playback) = weak.upgrade() {
            playback.take_offer();
        }
    });
    button
}

/// "Intro skipped · Undo" for a few seconds after an automatic skip.
struct UndoSkip {
    revealer: gtk::Revealer,
    /// Bumped on each showing, so an older one's timer does not hide it.
    shown: Rc<Cell<u32>>,
}

impl UndoSkip {
    fn new(playback: &Rc<Playback>) -> Self {
        let label = gtk::Label::new(Some("Intro skipped"));
        let undo = gtk::Button::builder()
            .label("Undo")
            .css_classes(["flat", "player-undo"])
            .build();
        let row = gtk::Box::builder()
            .spacing(12)
            .css_classes(["player-skipped"])
            .build();
        row.append(&label);
        row.append(&undo);
        let revealer = gtk::Revealer::builder()
            .child(&row)
            // Sliding, not crossfading: a hidden crossfade keeps its
            // width, and pushed the offer off the right edge.
            .transition_type(gtk::RevealerTransitionType::SlideLeft)
            .reveal_child(false)
            .build();
        let weak = Rc::downgrade(playback);
        undo.connect_clicked(glib::clone!(
            #[weak]
            revealer,
            move |_| {
                revealer.set_reveal_child(false);
                if let Some(playback) = weak.upgrade() {
                    playback.undo_intro_skip();
                }
            }
        ));
        Self {
            revealer,
            shown: Rc::new(Cell::new(0)),
        }
    }

    fn hide(&self) {
        self.shown.set(self.shown.get() + 1);
        self.revealer.set_reveal_child(false);
    }

    fn show(&self) {
        let shown = self.shown.get() + 1;
        self.shown.set(shown);
        self.revealer.set_reveal_child(true);
        let (revealer, count) = (self.revealer.downgrade(), self.shown.clone());
        glib::timeout_add_local_once(UNDO_WINDOW, move || {
            if let Some(revealer) = revealer.upgrade()
                && count.get() == shown
            {
                revealer.set_reveal_child(false);
            }
        });
    }
}

/// Fades `bar` in and out over the video, at the top or the bottom.
fn fade(bar: &gtk::Box, valign: gtk::Align) -> gtk::Revealer {
    gtk::Revealer::builder()
        .child(bar)
        .valign(valign)
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .reveal_child(true)
        .build()
}

/// Hides the bars and the pointer a few seconds after the mouse last moved,
/// while playing; a move, a click or a key brings them back. Not while a
/// menu or the diagnostics are open.
fn hide_when_idle(
    video: &gtk::Overlay,
    bars: &[gtk::Revealer],
    playback: &Rc<Playback>,
    keep: &[&gtk::Widget],
) {
    let bars: Vec<_> = bars.iter().map(|b| b.downgrade()).collect();
    let keep: Vec<_> = keep.iter().map(|w| w.downgrade()).collect();
    let weak_playback = Rc::downgrade(playback);
    let weak_video = video.downgrade();
    let timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let show = Rc::new(move || {
        for bar in bars.iter().filter_map(|b| b.upgrade()) {
            bar.set_reveal_child(true);
        }
        if let Some(video) = weak_video.upgrade() {
            video.set_cursor(None);
        }
        if let Some(id) = timer.take() {
            id.remove();
        }
        let (bars, keep, weak_playback, weak_video, timer_slot) = (
            bars.clone(),
            keep.clone(),
            weak_playback.clone(),
            weak_video.clone(),
            timer.clone(),
        );
        let id = glib::timeout_add_local_once(CONTROLS_LINGER, move || {
            timer_slot.take();
            let playing = weak_playback.upgrade().is_some_and(|p| p.is_playing());
            let busy = keep.iter().filter_map(|w| w.upgrade()).any(|w| {
                w.downcast_ref::<gtk::MenuButton>()
                    .is_some_and(|m| m.is_active())
                    || w.downcast_ref::<gtk::ToggleButton>()
                        .is_some_and(|t| t.is_active())
            });
            if !playing || busy {
                return;
            }
            for bar in bars.iter().filter_map(|b| b.upgrade()) {
                bar.set_reveal_child(false);
            }
            if let Some(video) = weak_video.upgrade() {
                video.set_cursor_from_name(Some("none"));
            }
        });
        timer.replace(Some(id));
    });
    let motion = gtk::EventControllerMotion::new();
    let last = Rc::new(Cell::new((f64::NAN, f64::NAN)));
    {
        let show = show.clone();
        motion.connect_motion(move |_, x, y| {
            // GTK repeats the pointer's position, give or take a fraction,
            // when widgets change under a still pointer (the bars fading);
            // only a move of a pixel or more counts.
            let (lx, ly) = last.get();
            if lx.is_nan() || (x - lx).abs() >= 1.0 || (y - ly).abs() >= 1.0 {
                last.set((x, y));
                show();
            }
        });
    }
    video.add_controller(motion);
    let click = gtk::GestureClick::new();
    {
        let show = show.clone();
        click.connect_pressed(move |_, _, _, _| show());
    }
    video.add_controller(click);
    // The first countdown runs out before playback has started, finding
    // nothing playing; start it again each time playback starts.
    {
        let (show, page_video) = (show.clone(), video.downgrade());
        playback.subscribe(move |change| {
            if let Change::Playing(true) = change {
                show();
            }
            // Ends with the page.
            page_video.upgrade().is_some()
        });
    }
    show();
}

/// Along the top: back (keeps playing in the bar) and the title.
struct TopBar {
    bar: gtk::Box,
    title: gtk::Label,
    detail: gtk::Label,
}

impl TopBar {
    fn new() -> Self {
        let back = gtk::Button::builder()
            .icon_name(crate::icons::BACK)
            .tooltip_text("Back (Esc) · keeps playing in the bar")
            .valign(gtk::Align::Center)
            .css_classes(["circular", "flat", "player-back"])
            .build();
        back.connect_clicked(|button| {
            button.activate_action("navigation.pop", None).ok();
        });
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["player-title"])
            .build();
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        let titles = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        titles.append(&title);
        titles.append(&detail);
        let bar = gtk::Box::builder()
            .spacing(14)
            .css_classes(["player-top"])
            .build();
        bar.append(&back);
        bar.append(&titles);
        Self { bar, title, detail }
    }
}

/// Fullscreen shows the video alone; the window's `fullscreened` property
/// drives the button, so the button, `f`, a double-click, F11 and the
/// window manager agree. Esc leaves fullscreen, and otherwise minimizes:
/// a stray Esc never stops the film. Space plays and pauses, the arrows
/// jump.
///
/// Nothing here may move the page in the widget tree: the window is
/// followed between map and unmap, and moving the page (as an earlier
/// version did, collapsing the split view) remapped it and looped forever.
fn follow_fullscreen(
    page: &adw::NavigationPage,
    video: &gtk::Overlay,
    button: &gtk::ToggleButton,
    actions: &Actions,
) {
    let apply = {
        let button = button.downgrade();
        move |on: bool| {
            if let Some(button) = button.upgrade() {
                button.set_active(on);
                button.set_icon_name(if on {
                    crate::icons::LEAVE_FULLSCREEN
                } else {
                    crate::icons::FULLSCREEN
                });
            }
        }
    };
    let watch: Rc<RefCell<Option<(gtk::Window, glib::SignalHandlerId)>>> = Rc::default();
    {
        let watch = watch.clone();
        let apply = apply.clone();
        page.connect_map(move |page| {
            let Some(window) = page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            apply(window.is_fullscreen());
            let apply = apply.clone();
            let id = window.connect_fullscreened_notify(move |w| apply(w.is_fullscreen()));
            watch.replace(Some((window, id)));
        });
    }
    page.connect_unmap(move |_| {
        if let Some((window, id)) = watch.take() {
            window.disconnect(id);
        }
        apply(false);
    });

    let toggle = |widget: &gtk::Widget| {
        if let Some(window) = widget.root().and_downcast::<gtk::Window>() {
            if window.is_fullscreen() {
                window.unfullscreen();
            } else {
                window.fullscreen();
            }
        }
    };
    // Capture phase: keys reach the navigation view (Esc would go back)
    // only after the player had its say.
    let keys = gtk::EventControllerKey::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let minimize = actions.minimize.clone();
    let play_pause = button.clone();
    keys.connect_key_pressed(move |keys, key, _, modifiers| {
        let Some(widget) = keys.widget() else {
            return glib::Propagation::Proceed;
        };
        let fullscreen = widget
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|w| w.is_fullscreen());
        if !plain(modifiers) {
            return glib::Propagation::Proceed;
        }
        let action = |name: &str| {
            play_pause.activate_action(name, None).ok();
        };
        match key {
            gtk::gdk::Key::f => toggle(&widget),
            gtk::gdk::Key::Escape if fullscreen => toggle(&widget),
            gtk::gdk::Key::Escape => minimize(),
            gtk::gdk::Key::space => action("player.toggle"),
            gtk::gdk::Key::Left => action("player.back"),
            gtk::gdk::Key::Right => action("player.forward"),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    page.add_controller(keys);

    let clicks = gtk::GestureClick::new();
    clicks.connect_pressed(move |gesture, presses, _, _| {
        if presses == 2
            && let Some(widget) = gesture.widget()
        {
            toggle(&widget);
        }
    });
    video.add_controller(clicks);
}

/// Along the bottom: the seek bar between the times, the transport on the
/// left, and tracks, diagnostics and fullscreen on the right.
struct Controls {
    bar: gtk::Box,
    scale: gtk::Scale,
    position: gtk::Label,
    left: gtk::Label,
    toggle: gtk::Button,
    tracks: gtk::MenuButton,
    diagnostics: gtk::ToggleButton,
    fullscreen: gtk::ToggleButton,
    /// The path to the server and the link's rate (P6-06).
    link: gtk::Label,
    volume: Volume,
    /// The frame over the seek bar while scrubbing (P3-13).
    preview: Rc<crate::scrub::Preview>,
}

impl Controls {
    fn new(playback: &Rc<Playback>) -> Self {
        let scale = seek_scale(playback);
        let preview =
            crate::scrub::Preview::new(&scale, crate::scrub::Frames::new(playback.session()));
        {
            // Dragging the bar (or its keys) shows the frame there.
            let preview = Rc::downgrade(&preview);
            scale.connect_change_value(move |_, _, value| {
                if let Some(preview) = preview.upgrade() {
                    preview.flash(Duration::from_secs_f64(value.max(0.0)));
                }
                glib::Propagation::Proceed
            });
        }
        let position = mono("0:00");
        let left = mono("");
        left.add_css_class("dim-label");
        let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        seek_row.append(&position);
        seek_row.append(&scale);
        seek_row.append(&left);

        let back = round_button("Back 10 seconds", crate::icons::BACK_10, &["flat"]);
        back.set_action_name(Some("player.back"));
        let toggle = round_button("Pause", crate::icons::PAUSE, &["player-play"]);
        toggle.set_action_name(Some("player.toggle"));
        let forward = round_button("Forward 30 seconds", crate::icons::FORWARD_30, &["flat"]);
        forward.set_action_name(Some("player.forward"));
        let transport = gtk::Box::builder().spacing(8).build();
        transport.append(&back);
        transport.append(&toggle);
        transport.append(&forward);

        // The bar is at the bottom of the video: the menu opens upwards,
        // over the picture, never down off the controls.
        let tracks = gtk::MenuButton::builder()
            .direction(gtk::ArrowType::Up)
            .icon_name(crate::icons::TRACKS)
            .tooltip_text("Audio and subtitles")
            .css_classes(["player-square"])
            .build();
        let diagnostics = gtk::ToggleButton::builder()
            .icon_name(crate::icons::DIAGNOSTICS)
            .tooltip_text("Playback diagnostics")
            .css_classes(["player-square"])
            .build();
        let fullscreen = gtk::ToggleButton::builder()
            .icon_name(crate::icons::FULLSCREEN)
            .tooltip_text("Fullscreen")
            .css_classes(["player-square", "flat"])
            .build();
        // The window's state drives the button, not the other way round:
        // see `follow_fullscreen`.
        fullscreen.connect_toggled(|button| {
            let Some(window) = button.root().and_downcast::<gtk::Window>() else {
                return;
            };
            match (button.is_active(), window.is_fullscreen()) {
                (true, false) => window.fullscreen(),
                (false, true) => window.unfullscreen(),
                _ => {}
            }
        });
        let volume = Volume::of(playback, 120);
        let link = gtk::Label::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            .margin_end(6)
            .css_classes(["caption", "dim-label", "player-link"])
            .build();
        let extras = gtk::Box::builder().spacing(8).build();
        extras.append(&link);
        extras.append(&tracks);
        extras.append(&diagnostics);
        extras.append(&fullscreen);

        // As designed: volume at the left, the transport in the middle,
        // tracks, diagnostics and fullscreen at the right.
        extras.set_halign(gtk::Align::End);
        let button_row = gtk::CenterBox::builder()
            .start_widget(&volume.row)
            .center_widget(&transport)
            .end_widget(&extras)
            .build();

        let bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .css_classes(["player-bottom"])
            .build();
        bar.append(&seek_row);
        bar.append(&button_row);
        bar.insert_action_group("player", Some(&transport_actions(playback, &preview)));

        Self {
            bar,
            scale,
            position,
            left,
            toggle,
            tracks,
            diagnostics,
            fullscreen,
            link,
            volume,
            preview,
        }
    }

    /// "Direct · LAN · 48 Mbit/s", "Relayed · 6.2 Mbit/s"; nothing while
    /// not connected.
    fn show_link(&self, line: Option<String>) {
        self.link.set_visible(line.is_some());
        if let Some(line) = line {
            self.link.set_label(&line);
        }
    }

    fn show_playing(&self, playing: bool) {
        transport::show_playing(&self.toggle, playing);
    }

    /// Shades what is buffered ahead of the playhead, when the read-ahead
    /// can say it in time.
    fn show_buffered(&self, ready: Option<Duration>) {
        let Some(ready) = ready else { return };
        self.scale
            .set_fill_level(self.scale.value() + ready.as_secs_f64());
    }

    fn show_position(&self, at: Duration, length: Duration) {
        transport::show_position(&self.scale, at, length);
        self.position.set_label(&format::timestamp(at));
        self.left.set_label(&format!(
            "−{}",
            format::timestamp(length.saturating_sub(at))
        ));
    }
}

/// `player.toggle`, `player.back` (10 s) and `player.forward` (30 s),
/// shared by the buttons and the keys.
fn transport_actions(
    playback: &Rc<Playback>,
    preview: &Rc<crate::scrub::Preview>,
) -> gtk::gio::SimpleActionGroup {
    let group = gtk::gio::SimpleActionGroup::new();
    // A jump shows the frame it lands on, for a moment.
    let add = |name: &str, run: fn(&Rc<Playback>), flash: bool| {
        let action = gtk::gio::SimpleAction::new(name, None);
        let (weak, preview) = (Rc::downgrade(playback), Rc::downgrade(preview));
        action.connect_activate(move |_, _| {
            if let Some(playback) = weak.upgrade() {
                run(&playback);
                if flash && let Some(preview) = preview.upgrade() {
                    preview.flash(playback.position());
                }
            }
        });
        group.add_action(&action);
    };
    add("toggle", |p| p.toggle(), false);
    add("back", |p| p.jump(-10.0), true);
    add("forward", |p| p.jump(30.0), true);
    group
}

/// A seek bar for `playback`; moving it seeks, playback moves it.
/// The shared seek bar, shading what is buffered ahead.
fn seek_scale(playback: &Rc<Playback>) -> gtk::Scale {
    let weak = Rc::downgrade(playback);
    let scale = transport::seek_scale(move |to| {
        if let Some(playback) = weak.upgrade() {
            playback.seek(to);
        }
    });
    scale.set_show_fill_level(true);
    scale.set_restrict_to_fill_level(false);
    scale.set_fill_level(0.0);
    scale
}

pub fn round_button(tooltip: &str, icon: &str, classes: &[&str]) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .build();
    button.add_css_class("circular");
    for class in classes {
        button.add_css_class(class);
    }
    button
}

/// What the player is doing, for debugging playback: the path, which
/// decoders run and whether in hardware, the read-ahead and the frames.
#[derive(Clone)]
struct Diagnostics {
    panel: gtk::Box,
    badge: gtk::Label,
    rows: Rc<RefCell<Vec<(&'static str, gtk::Label)>>>,
    /// The key labels, to hide a row with its value.
    keys: Rc<RefCell<Vec<(&'static str, gtk::Label)>>>,
}

impl Diagnostics {
    const ROWS: [&'static str; 16] = [
        "engine",
        "engine state",
        "connection",
        "path",
        "conversion",
        "why",
        "video",
        "range",
        "decoder",
        "audio",
        "subtitles",
        "buffer",
        "reads",
        "throughput",
        "frames",
        "video path",
    ];

    fn new() -> Self {
        let grid = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(12)
            .build();
        let (mut rows, mut keys) = (Vec::new(), Vec::new());
        for (i, name) in Self::ROWS.into_iter().enumerate() {
            let key = mono(name);
            key.add_css_class("dim-label");
            let value = mono("—");
            value.set_wrap(true);
            value.set_xalign(0.0);
            grid.attach(&key, 0, i as i32, 1, 1);
            grid.attach(&value, 1, i as i32, 1, 1);
            rows.push((name, value));
            keys.push((name, key));
        }
        let heading = gtk::Label::builder()
            .label("DIAGNOSTICS")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["caption-heading", "dim-label"])
            .build();
        let badge = gtk::Label::builder()
            .label("Direct")
            .css_classes(["caption-heading", "success"])
            .build();
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.append(&heading);
        header.append(&badge);
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .width_request(330)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(80)
            .margin_end(20)
            .visible(false)
            .css_classes(["diagnostics"])
            .build();
        panel.append(&header);
        panel.append(&grid);
        Self {
            panel,
            badge,
            rows: Rc::new(RefCell::new(rows)),
            keys: Rc::new(RefCell::new(keys)),
        }
    }

    /// Shows or hides a row, its name with its value.
    fn show_row(&self, name: &str, visible: bool) {
        for list in [&self.rows, &self.keys] {
            if let Some((_, label)) = list.borrow().iter().find(|(n, _)| *n == name) {
                label.set_visible(visible);
            }
        }
    }

    /// Which subtitle shows and how it got here.
    fn show_subtitles(&self, playback: &Playback) {
        let (on, from_file) = playback.subtitle_shown();
        self.set(
            "subtitles",
            &subtitle_summary(playback.plan().as_ref(), on, from_file),
        );
    }

    /// What row `name` says now.
    #[cfg(test)]
    fn says(&self, name: &str) -> Option<String> {
        self.rows
            .borrow()
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, label)| label.label().to_string())
    }

    fn set(&self, name: &str, value: &str) {
        if let Some((_, label)) = self.rows.borrow().iter().find(|(n, _)| *n == name) {
            label.set_label(value);
        }
    }

    /// Seconds ready ahead against the target, fetches in flight and the
    /// measured throughput.
    fn show_reader(&self, status: &reader::Status) {
        let ahead = match (status.ready, status.target) {
            (Some(ready), Some(target)) => {
                format!("{:.1} s of {} s", ready.as_secs_f64(), target.as_secs())
            }
            _ => format!("{} MiB", status.ready_bytes / (1024 * 1024)),
        };
        self.set("buffer", &ahead);
        self.set("reads", &format!("{} in flight", status.in_flight));
        let throughput = status.throughput.map_or("—".to_owned(), |rate| {
            format::bitrate((rate * 8.0) as u64)
        });
        self.set("throughput", &throughput);
    }

    /// What the engine says of its picture: how frames reach GTK, the
    /// frames shown and dropped so far, and whether the picture is HDR as
    /// decoded and whether anyone mapped it to SDR: the server, or nobody
    /// (the client has no tone mapping).
    fn show_engine(&self, engine: &PlaybackDiagnostics, plan: Option<&PlaybackPlan>) {
        self.set("engine", engine.engine.unwrap_or("—"));
        self.set("engine state", engine.state.as_deref().unwrap_or("—"));
        self.set("video path", engine.video_path.as_deref().unwrap_or("—"));
        let frames = engine.frames.map_or("—".to_owned(), |f| {
            format!("{} shown · {} dropped", f.shown, f.dropped)
        });
        self.set("frames", &frames);
        let tone_mapped = matches!(
            plan,
            Some(PlaybackPlan::Converted {
                video: Some(ConvertedVideo::Encode { tone_map: true, .. }),
                ..
            })
        );
        self.set("range", &dynamic_range(engine.range, tone_mapped));
    }

    /// How the server plays the item (P2-06): directly, or what it copies
    /// and encodes, and why.
    fn show_plan(&self, plan: Option<&PlaybackPlan>) {
        let shown = plan.map(PlanSummary::of).unwrap_or_default();
        self.badge.set_label(shown.badge);
        for class in ["success", "warning"] {
            self.badge.remove_css_class(class);
        }
        self.badge.add_css_class(if shown.badge == "Direct" {
            "success"
        } else {
            "warning"
        });
        self.set("path", &shown.path);
        self.set("conversion", &shown.conversion);
        self.set("why", &shown.why);
        // Only a converted playback has a conversion, and a reason for it.
        let converted = matches!(plan, Some(PlaybackPlan::Converted { .. }));
        self.show_row("conversion", converted);
        self.show_row("why", converted && shown.why != "—");
    }

    /// The video, and the audio `playing` (by its stream), else the
    /// first: the row named the first audio whatever played (DTS, on an
    /// episode switched to its second English track).
    fn show_media(&self, info: &MediaInfo, playing: Option<&TrackId>) {
        if let Some(video) = info.video.first() {
            let codec = video.codec.clone().unwrap_or_default();
            self.set(
                "video",
                &format!(
                    "{codec} · {}×{}",
                    video.width.unwrap_or(0),
                    video.height.unwrap_or(0)
                ),
            );
        }
        let audio = playing
            .and_then(|id| info.audio.iter().find(|a| a.id == *id))
            .or(info.audio.first());
        if let Some(audio) = audio {
            let codec = audio.codec.clone().unwrap_or_default();
            self.set(
                "audio",
                &format!(
                    "{codec} · {}",
                    format::channels(audio.channels.unwrap_or(0))
                ),
            );
        }
    }

    /// The decoders the engine runs, video first, each video one with
    /// whether it runs in hardware.
    fn show_decoders(&self, decoders: &[Decoder]) {
        let named: Vec<String> = decoders
            .iter()
            .map(|d| match (d.kind, d.hardware) {
                (DecoderKind::Video, Some(hardware)) => format!(
                    "{} · {}",
                    d.name,
                    if hardware { "hardware" } else { "software" }
                ),
                _ => d.name.clone(),
            })
            .collect();
        if !named.is_empty() {
            self.set("decoder", &named.join(", "));
        }
    }
}

/// The range row, `None` while the engine does not know the picture's
/// (shown as unknown, not as SDR). An HDR picture's frames carry their colour state to
/// GTK, which hands them on to the compositor as HDR (or converts them for
/// an SDR window); the server tone-maps only when HDR is off.
fn dynamic_range(range: Option<DynamicRange>, tone_mapped: bool) -> String {
    match (range, tone_mapped) {
        (_, true) => "SDR · tone-mapped from HDR by the server".to_owned(),
        (Some(DynamicRange::Pq), false) => "HDR10 (PQ) · to the compositor as HDR".to_owned(),
        (Some(DynamicRange::Hlg), false) => "HLG · to the compositor as HDR".to_owned(),
        (Some(DynamicRange::Sdr), false) => "SDR".to_owned(),
        (None, false) => "—".to_owned(),
    }
}

/// The subtitles row: off, burned into the picture by the server, a text
/// file the server sent (an external one, or one it read as text), or a
/// stream in the file or the converted output.
fn subtitle_summary(plan: Option<&PlaybackPlan>, on: bool, from_file: bool) -> String {
    let converted = match plan {
        Some(PlaybackPlan::Converted { subtitle, .. }) => subtitle.map(|s| s.action),
        _ => None,
    };
    if let Some(SubtitleAction::BurnIn { format }) = converted {
        return format!("{format} burned into the video");
    }
    if !on {
        return "off".to_owned();
    }
    let direct = match plan {
        Some(PlaybackPlan::Direct { subtitle, .. }) => subtitle.as_ref(),
        _ => None,
    };
    match (from_file, converted, direct) {
        (true, Some(SubtitleAction::Ocr { from, .. }), _) => {
            format!("{from} read as text · file from server")
        }
        (true, _, Some(planned)) => format!("{} · file from server", planned.format),
        (true, _, None) => "file from server".to_owned(),
        (false, Some(SubtitleAction::Copy { format }), _) => {
            format!("{format} · in the converted stream")
        }
        (false, Some(SubtitleAction::Convert { from, to }), _) => {
            format!("{from} → {to} · in the converted stream")
        }
        (false, _, Some(planned)) => format!("{} · in the file", planned.format),
        (false, _, None) => "in the file".to_owned(),
    }
}

/// A plan in the diagnostics' words.
#[derive(Debug, PartialEq)]
struct PlanSummary {
    badge: &'static str,
    path: String,
    conversion: String,
    why: String,
}

impl Default for PlanSummary {
    fn default() -> Self {
        Self {
            badge: "Direct",
            path: "—".into(),
            conversion: "—".into(),
            why: "—".into(),
        }
    }
}

impl PlanSummary {
    fn of(plan: &PlaybackPlan) -> Self {
        match plan {
            PlaybackPlan::Direct { .. } => Self {
                path: "direct · range reads".into(),
                ..Self::default()
            },
            PlaybackPlan::Converted {
                delivery,
                container,
                video,
                audio,
                subtitle,
                reasons,
                ..
            } => {
                let encodes = matches!(video, Some(ConvertedVideo::Encode { .. }))
                    || matches!(
                        audio,
                        Some(ConvertedAudio {
                            action: AudioAction::Encode { .. },
                            ..
                        })
                    );
                let mut parts = Vec::new();
                match video {
                    Some(ConvertedVideo::Copy { codec, .. }) => {
                        parts.push(format!("video copied ({codec})"))
                    }
                    Some(ConvertedVideo::Encode {
                        codec,
                        height,
                        max_bitrate,
                        tone_map,
                    }) => {
                        let mut part = format!("video → {codec} {height}p");
                        if let Some(rate) = max_bitrate {
                            part.push_str(&format!(" ≤{}", format::bitrate(*rate)));
                        }
                        if *tone_map {
                            part.push_str(", tone-mapped");
                        }
                        parts.push(part);
                    }
                    Some(ConvertedVideo::Unknown) => parts.push("video: ?".into()),
                    Some(other) => {
                        tracing::debug!(video = ?other, "a converted video this build does not know");
                        parts.push("video: ?".into())
                    }
                    None => {}
                }
                match audio.map(|a| a.action) {
                    Some(AudioAction::Copy { codec }) => {
                        parts.push(format!("audio copied ({codec})"))
                    }
                    Some(AudioAction::Encode {
                        codec,
                        channels,
                        bitrate,
                    }) => parts.push(format!(
                        "audio → {codec} {channels} ch {} kbit/s",
                        bitrate / 1000
                    )),
                    Some(AudioAction::Unknown) => parts.push("audio: ?".into()),
                    Some(other) => {
                        tracing::debug!(audio = ?other, "an audio action this build does not know");
                        parts.push("audio: ?".into())
                    }
                    None => {}
                }
                match subtitle.map(|s| s.action) {
                    Some(SubtitleAction::Copy { format }) => {
                        parts.push(format!("subtitle copied ({format})"))
                    }
                    Some(SubtitleAction::Convert { from, to }) => {
                        parts.push(format!("subtitle {from} → {to}"))
                    }
                    Some(SubtitleAction::BurnIn { format }) => {
                        parts.push(format!("subtitle ({format}) burned in"))
                    }
                    Some(SubtitleAction::Ocr { from, .. }) => {
                        parts.push(format!("subtitle ({from}) read as text"))
                    }
                    Some(SubtitleAction::Unknown) => parts.push("subtitle: ?".into()),
                    Some(other) => {
                        tracing::debug!(subtitle = ?other, "a subtitle action this build does not know");
                        parts.push("subtitle: ?".into())
                    }
                    None => {}
                }
                Self {
                    badge: if encodes { "Transcode" } else { "Remux" },
                    path: format!(
                        "converted · {} {container}",
                        format!("{delivery:?}").to_lowercase()
                    ),
                    conversion: parts.join(" · "),
                    why: if reasons.is_empty() {
                        "—".into()
                    } else {
                        reasons.join("; ")
                    },
                }
            }
            PlaybackPlan::Unsupported { reasons } => Self {
                badge: "Unsupported",
                why: reasons.join("; "),
                ..Self::default()
            },
            PlaybackPlan::Unknown => Self::default(),
            other => {
                tracing::debug!(plan = ?other, "a playback plan this build does not know");
                Self::default()
            }
        }
    }
}

/// No modifier that changes a key's meaning is held. Caps Lock and Num
/// Lock do not count: with `is_empty`, Caps Lock on turned off Space,
/// the arrows, f and Esc.
pub fn plain(modifiers: gtk::gdk::ModifierType) -> bool {
    use gtk::gdk::ModifierType as M;
    !modifiers
        .intersects(M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK)
}

pub fn mono(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(["monospace", "numeric"])
        .build()
}

/// The credits' button: on into the playlist's next entry, or the show's.
fn next_label(playing: Option<&spoolframe_linux_core::playlists::Playing>) -> String {
    match playing {
        Some(playing) => format!("Next in {}", playing.name),
        None => "Next Episode".to_owned(),
    }
}

/// Why the picture is not moving yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    Start,
    Subtitles,
    Buffering,
}

/// The spinner, with what it waits for under it, over the video; waiting
/// for subtitles, after a while, a button to play without them.
struct Holdup {
    panel: gtk::Box,
    label: gtk::Label,
    /// Play without subtitles.
    skip: gtk::Button,
    /// How long a wait for subtitles goes before [`Self::skip`] shows.
    offer_after: Duration,
    wait: Cell<Option<Wait>>,
    /// Counts the waits shown: an offer due for one that has ended since
    /// is not made.
    shown: Rc<Cell<u64>>,
}

impl Holdup {
    /// `skip` is called when the viewer chooses to play without the
    /// subtitles, offered `offer_after` into a wait for them.
    fn new(offer_after: Duration, skip: impl Fn() + 'static) -> Self {
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(48)
            .height_request(48)
            .build();
        let label = gtk::Label::builder()
            .justify(gtk::Justification::Center)
            .wrap(true)
            .max_width_chars(40)
            .css_classes(["osd", "buffering", "title-3"])
            .build();
        // One overlay, the spinner above its words: two centred overlays
        // drew one on the other.
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let button = gtk::Button::builder()
            .label(PLAY_WITHOUT_SUBTITLES)
            .halign(gtk::Align::Center)
            .visible(false)
            .css_classes(["pill"])
            .build();
        button.connect_clicked(move |_| skip());
        panel.append(&spinner);
        panel.append(&label);
        panel.append(&button);
        Self {
            panel,
            label,
            skip: button,
            offer_after,
            wait: Cell::new(None),
            shown: Rc::new(Cell::new(0)),
        }
    }

    fn show(&self, wait: Wait, text: &str) {
        self.label.set_label(text);
        self.panel.set_visible(true);
        self.wait.set(Some(wait));
        let shown = self.shown.get() + 1;
        self.shown.set(shown);
        self.skip.set_visible(false);
        if wait == Wait::Subtitles {
            let (count, button) = (self.shown.clone(), self.skip.downgrade());
            glib::timeout_add_local_once(self.offer_after, move || {
                if let Some(button) = button.upgrade()
                    && count.get() == shown
                {
                    button.set_visible(true);
                }
            });
        }
    }

    fn hide(&self) {
        self.panel.set_visible(false);
        self.skip.set_visible(false);
        self.wait.set(None);
        self.shown.set(self.shown.get() + 1);
    }

    /// A picture reached the screen. That ends a start, which nothing
    /// else ends when no buffering is reported (a local or cached file).
    /// It ends no wait for subtitles, under which the last picture may
    /// still draw, and no buffering, which reports its own end.
    fn frame(&self) {
        if self.wait.get() == Some(Wait::Start) {
            self.hide();
        }
    }

    #[cfg(test)]
    fn says(&self) -> Option<String> {
        self.panel
            .is_visible()
            .then(|| self.label.label().to_string())
    }
}

/// `detail`, with the playlist it plays from after it (`line`, from
/// [`crate::playback::Playback::source_label`]).
pub fn with_playlist(detail: Option<String>, line: Option<String>) -> Option<String> {
    match (detail, line) {
        (Some(detail), Some(line)) => Some(format!("{detail} · {line}")),
        (detail, line) => detail.or(line),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Diagnostics, FailureText, Holdup, STARTING, WAITING_FOR_SUBTITLES, Wait, failure_text,
    };
    use crate::playback_backend::{AudioTrack, LoadId, MediaInfo, PlaybackDiagnostics, TrackId};

    /// GStreamer's error as the player showed it in a server's restart
    /// (2026-12-14): element paths, a source line and the server's id.
    const GSTREAMER_FAILURE: &str = "Error from element /GstPlayBin3:playbin3-3/\
        GstURIDecodeBin3:uridecodebin3/GstURISourceBin:urisourcebin3/SpoolframeSrc:spoolframesrc4: \
        Could not read from resource.\ncrates/spoolframe-linux-app/src/playback_backend/\
        gst_common/source.rs(359): fill (): 9e80325910d054d2: not back within 10s cannot be reached";

    #[test]
    fn an_engine_s_error_is_said_plainly_with_its_words_under_details() {
        assert_eq!(
            failure_text(GSTREAMER_FAILURE),
            FailureText {
                description: "Playback stopped with an error.".into(),
                details: Some(GSTREAMER_FAILURE.into()),
            }
        );
    }

    #[test]
    fn the_app_s_own_failure_is_said_as_it_is() {
        assert_eq!(
            failure_text("this profile is locked; enter its PIN"),
            FailureText {
                description: "This profile is locked; enter its PIN.".into(),
                details: None,
            }
        );
    }

    /// The panel names the engine that plays, as Settings shows it.
    #[test]
    #[ignore = "needs a display for gtk"]
    fn the_diagnostics_name_the_engine() {
        gtk::init().unwrap();
        let diagnostics = Diagnostics::new();
        let engine = PlaybackDiagnostics {
            engine: Some("Clapper"),
            ..PlaybackDiagnostics::default()
        };
        diagnostics.show_engine(&engine, None);
        assert_eq!(diagnostics.says("engine").as_deref(), Some("Clapper"));
    }

    /// The audio row names the audio that plays, not the first: it said
    /// DTS on an episode switched to its second track.
    #[test]
    #[ignore = "needs a display for gtk"]
    fn the_audio_row_names_the_audio_that_plays() {
        gtk::init().unwrap();
        let diagnostics = Diagnostics::new();
        let track = |id: &str, codec: &str| AudioTrack {
            id: TrackId(id.to_owned()),
            language: Some("English".to_owned()),
            codec: Some(codec.to_owned()),
            channels: Some(6),
            sample_rate: Some(48_000),
        };
        let info = MediaInfo {
            load: LoadId::default(),
            seekable: true,
            duration: None,
            video: Vec::new(),
            audio: vec![track("dts", "DTS"), track("ac3", "AC-3")],
            subtitles: Vec::new(),
        };
        diagnostics.show_media(&info, Some(&TrackId("ac3".to_owned())));
        let playing = diagnostics.says("audio");
        diagnostics.show_media(&info, None);
        assert_eq!(
            (playing, diagnostics.says("audio")),
            (Some("AC-3 · 5.1".to_owned()), Some("DTS · 5.1".to_owned()))
        );
    }

    // A next episode that plays from a fast source reports no buffering:
    // its first picture is all that ends "Starting playback…".
    #[test]
    #[ignore = "needs a display for gtk"]
    fn the_first_picture_ends_the_start() {
        gtk::init().unwrap();
        let holdup = Holdup::new(Duration::ZERO, || {});
        holdup.show(Wait::Start, STARTING);
        holdup.frame();
        assert_eq!(holdup.says(), None);
    }

    #[test]
    #[ignore = "needs a display for gtk"]
    fn a_picture_ends_no_wait_for_subtitles_nor_a_buffering() {
        gtk::init().unwrap();
        let holdup = Holdup::new(Duration::ZERO, || {});
        holdup.show(Wait::Subtitles, WAITING_FOR_SUBTITLES);
        holdup.frame();
        let subtitles = holdup.says();
        holdup.show(Wait::Buffering, "Buffering… 40%");
        holdup.frame();
        assert_eq!(
            (subtitles, holdup.says()),
            (
                Some(WAITING_FOR_SUBTITLES.to_owned()),
                Some("Buffering… 40%".to_owned())
            )
        );
    }

    /// Spins the default main loop for `long`.
    fn run_for(long: Duration) {
        let until = std::time::Instant::now() + long;
        while std::time::Instant::now() < until {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A wait for subtitles offers to play without them, but only after
    /// a while: reading them can take the server a minute.
    #[test]
    #[ignore = "needs a display for gtk"]
    fn a_wait_for_subtitles_offers_to_play_without_them_after_a_while() {
        gtk::init().unwrap();
        let holdup = Holdup::new(Duration::from_millis(300), || {});
        holdup.show(Wait::Subtitles, WAITING_FOR_SUBTITLES);
        run_for(Duration::from_millis(100));
        let at_first = holdup.skip.is_visible();
        run_for(Duration::from_millis(500));
        assert_eq!(
            (at_first, holdup.skip.is_visible()),
            (false, true),
            "(offered at first, after the delay)"
        );
    }

    /// The offer is the wait for subtitles' alone: not over a start, nor
    /// over a wait for subtitles that has ended.
    #[test]
    #[ignore = "needs a display for gtk"]
    fn only_a_wait_for_subtitles_still_on_offers_to_play_without_them() {
        gtk::init().unwrap();
        let holdup = Holdup::new(Duration::from_millis(100), || {});
        holdup.show(Wait::Start, STARTING);
        run_for(Duration::from_millis(300));
        let starting = holdup.skip.is_visible();
        holdup.show(Wait::Subtitles, WAITING_FOR_SUBTITLES);
        holdup.show(Wait::Start, STARTING);
        run_for(Duration::from_millis(300));
        assert_eq!(
            (starting, holdup.skip.is_visible()),
            (false, false),
            "(offered over a start, after the subtitles came)"
        );
    }

    /// The offer, taken, plays without the subtitles.
    #[test]
    #[ignore = "needs a display for gtk"]
    fn taking_the_offer_plays_without_subtitles() {
        gtk::init().unwrap();
        let taken = std::rc::Rc::new(std::cell::Cell::new(false));
        let holdup = Holdup::new(Duration::ZERO, {
            let taken = taken.clone();
            move || taken.set(true)
        });
        holdup.show(Wait::Subtitles, WAITING_FOR_SUBTITLES);
        run_for(Duration::from_millis(100));
        holdup.skip.emit_clicked();
        assert!(taken.get());
    }

    #[test]
    fn dynamic_range_says_where_the_picture_goes_or_how_it_was_mapped() {
        // An HDR picture goes to the compositor as HDR; a server tone-map is named.
        assert_eq!(
            [
                super::dynamic_range(Some(DynamicRange::Pq), false),
                super::dynamic_range(None, true),
            ],
            [
                "HDR10 (PQ) · to the compositor as HDR",
                "SDR · tone-mapped from HDR by the server",
            ]
        );
    }

    use spoolframe_protocol::{ConvertedSubtitle, PlannedAudio};
    use spoolframe_types::{AudioCodec, Container, Delivery, SubtitleFormat, VideoCodec};

    use super::*;

    #[test]
    fn a_playlist_names_itself_under_what_plays_and_on_the_credits() {
        let playing = spoolframe_linux_core::playlists::Playing {
            id: "1".into(),
            name: "the Heists".into(),
            entry: 4,
        };
        assert_eq!(
            (
                with_playlist(Some("Andor · S1 · E3".into()), Some(playing.line())),
                with_playlist(None, Some(playing.line())),
                with_playlist(Some("1979".into()), None),
                next_label(Some(&playing)),
                next_label(None),
            ),
            (
                Some("Andor · S1 · E3 · Playing from the Heists".into()),
                Some("Playing from the Heists".into()),
                Some("1979".into()),
                "Next in the Heists".to_owned(),
                "Next Episode".to_owned(),
            )
        );
    }

    fn transcode() -> PlaybackPlan {
        PlaybackPlan::Converted {
            delivery: Delivery::Progressive,
            container: Container::Matroska,
            video: Some(ConvertedVideo::Encode {
                codec: VideoCodec::H264,
                height: 1080,
                max_bitrate: Some(8_000_000),
                tone_map: true,
            }),
            audio: Some(ConvertedAudio {
                index: 0,
                action: AudioAction::Copy {
                    codec: AudioCodec::Aac,
                },
            }),
            subtitle: Some(ConvertedSubtitle {
                index: 2,
                action: SubtitleAction::BurnIn {
                    format: SubtitleFormat::Pgs,
                },
            }),
            reasons: vec!["video 0: hevc is not supported".into()],
            ladder: Vec::new(),
            source_codec: None,
        }
    }

    #[test]
    fn a_transcode_says_why() {
        assert_eq!(
            PlanSummary::of(&transcode()).why,
            "video 0: hevc is not supported"
        );
    }

    #[test]
    fn a_transcode_lists_each_stream() {
        let summary = PlanSummary::of(&transcode());
        assert_eq!(
            summary.conversion,
            format!(
                "video → {} 1080p ≤8 Mbit/s, tone-mapped · audio copied ({}) · subtitle ({}) burned in",
                VideoCodec::H264,
                AudioCodec::Aac,
                SubtitleFormat::Pgs
            )
        );
    }

    #[test]
    fn a_plan_has_the_badge_of_what_it_does() {
        let remux = PlaybackPlan::Converted {
            delivery: Delivery::Progressive,
            container: Container::Matroska,
            video: Some(ConvertedVideo::Copy {
                codec: VideoCodec::Hevc,
                dolby_vision: false,
            }),
            audio: None,
            subtitle: None,
            reasons: Vec::new(),
            ladder: Vec::new(),
            source_codec: None,
        };
        let direct = PlaybackPlan::Direct {
            container: Container::Matroska,
            video: Some(VideoCodec::H264),
            audio: Some(PlannedAudio {
                index: 0,
                codec: AudioCodec::Aac,
            }),
            subtitle: None,
            source_codec: None,
        };
        // A plan that copies every stream is a remux.
        assert_eq!(
            [
                PlanSummary::of(&transcode()).badge,
                PlanSummary::of(&remux).badge,
                PlanSummary::of(&direct).badge,
            ],
            ["Transcode", "Remux", "Direct"]
        );
    }

    fn direct_with(delivery: spoolframe_protocol::SubtitleDelivery) -> PlaybackPlan {
        PlaybackPlan::Direct {
            container: Container::Matroska,
            video: Some(VideoCodec::H264),
            audio: None,
            subtitle: Some(spoolframe_protocol::PlannedSubtitle {
                index: 0,
                format: SubtitleFormat::Srt,
                delivery,
            }),
            source_codec: None,
        }
    }

    #[test]
    fn the_subtitle_summary_says_how_the_subtitle_comes() {
        use spoolframe_protocol::SubtitleDelivery::{Embedded, External};
        let srt = SubtitleFormat::Srt;
        // (label, plan, subtitles on, external picked, want)
        let cases = [
            (
                "burned in, whatever the switch",
                transcode(),
                false,
                false,
                format!("{} burned into the video", SubtitleFormat::Pgs),
            ),
            (
                "turned off",
                direct_with(Embedded),
                false,
                false,
                "off".to_owned(),
            ),
            (
                "external",
                direct_with(External),
                true,
                true,
                format!("{srt} · file from server"),
            ),
            (
                "embedded",
                direct_with(Embedded),
                true,
                false,
                format!("{srt} · in the file"),
            ),
        ];
        for (label, plan, on, external, want) in cases {
            assert_eq!(subtitle_summary(Some(&plan), on, external), want, "{label}");
        }
    }

    #[test]
    fn caps_lock_leaves_a_key_plain() {
        use gtk::gdk::ModifierType as M;
        assert!(plain(M::LOCK_MASK) && !plain(M::CONTROL_MASK));
    }
}
