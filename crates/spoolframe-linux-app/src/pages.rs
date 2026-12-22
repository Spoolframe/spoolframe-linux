//! The pages a card opens, laid out as in the UI mockups.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use spoolframe_linux_core::backend::{
    ArtworkSize, ChosenTracks, EpisodeOrder, PlaylistRef, Selection, TrackReason,
};
use spoolframe_linux_core::format;
use spoolframe_types::{
    Album, Artist, Artwork, ArtworkKind, CalendarDate, CastMember, Item, MediaId, MediaTracks,
    Person, PersonRole, Season, Show,
};

use crate::show_order::{self, Entry, ShowKind};
use crate::views::{self, Cards, Enqueue, Facts};

const POSTER_LARGE: (i32, i32) = (220, 330);
/// An episode's still in its row.
const THUMB: (i32, i32) = (112, 63);
const SQUARE: (i32, i32) = (300, 300);
/// The hero's height across the page: an inch taller than the first 240,
/// so a wide window crops less of a backdrop and its faces fit (PX-64).
const BACKDROP_HEIGHT: i32 = 336;
/// How far a page's poster reaches up into the backdrop.
const POSTER_OVER_BACKDROP: i32 = 150;
/// A cast member's round portrait.
const PORTRAIT: i32 = 88;
/// How many of the cast an item's page shows.
const CAST_SHOWN: usize = 6;

/// Starts playback of the page's item, from a position or the start, with
/// the tracks picked on the page, or with the server's choice (`None`).
/// Plays from a position, with the tracks and the quality (P6-06) picked;
/// with no pickers, the preferred quality (`None`).
pub type Play =
    Rc<dyn Fn(Option<Duration>, Option<Selection>, Option<spoolframe_client_sdk::PlaybackQuality>)>;

/// Plays a list of tracks from one of them, as the context; shuffled
/// (the queue's own shuffle, so the toggle shows it) when the flag says.
pub type PlayTracks = Rc<dyn Fn(Vec<Item>, usize, bool)>;

/// Puts tracks of the page's album in the play queue (P1-23).
pub type EnqueueTracks = Rc<dyn Fn(Vec<Item>, Enqueue)>;

/// What the details page of a movie or an episode can do.
pub struct PlayableActions {
    pub play: Play,
    /// The quality preferred in Settings: the Quality picker's start.
    pub quality: spoolframe_client_sdk::PlaybackQuality,
    /// Marks the item watched (`true`) or unwatched.
    pub set_watched: Rc<dyn Fn(bool)>,
    /// Remembers tracks for the movie, or for an episode's whole series.
    pub remember: Rc<dyn Fn(Selection)>,
    /// Forgets them: back to the user's preferences.
    pub forget: Rc<dyn Fn()>,
    /// Subtitles from subtitle sites (PX-02); none with no server.
    pub subtitles: Option<SubtitleActions>,
}

/// What the subtitle picker does with subtitle sites (PX-02).
pub struct SubtitleActions {
    /// Opens Search for subtitles, the picker's last row.
    pub find: Rc<dyn Fn()>,
    /// Removes a downloaded track, by its download's id.
    pub remove: Rc<dyn Fn(String)>,
    /// A track just downloaded, shown picked.
    pub picked: Option<u32>,
}

/// The subtitle picker's rows: Off, the tracks, and with subtitle search
/// its last row (board LinuxSubtitleSearch).
pub fn subtitle_names(tracks: &MediaTracks, search: bool) -> Vec<String> {
    std::iter::once("Off".to_owned())
        .chain(tracks.subtitles.iter().map(format::subtitle_track))
        .chain(search.then(|| "Search for subtitles…".to_owned()))
        .collect()
}

/// What goes under a movie's or an episode's details.
pub struct Under<'a> {
    /// "Next episode".
    pub next: Option<&'a Item>,
    /// The playlists holding it (PX-40).
    pub playlists: Option<&'a gtk::Widget>,
    /// Its Download action (PX-38): a button beside Resume, and the
    /// download's state under them. None with no server.
    pub download: Option<&'a crate::downloads::ItemDownload>,
    /// Federation's notes (P8, Item and States): how a paired item plays,
    /// where the place is kept, and its title's Play from list.
    pub notes: Option<&'a gtk::Widget>,
    /// Whether the copy that plays can play now: not while its paired
    /// server is offline (States 1).
    pub playable: bool,
    /// An episode's show's kind (P9-12): a Periodic show's episode is
    /// named by its date, an anime's in absolute order by its number.
    pub show_kind: &'a ShowKind,
}

/// What an album's page does with its tracks.
pub struct AlbumActions {
    pub play: PlayTracks,
    pub enqueue: EnqueueTracks,
}

/// A page with its own header bar: Back, and the trail of the pages under
/// it ([`crate::breadcrumbs`]) for a title.
pub fn page(title: &str, body: &impl IsA<gtk::Widget>) -> adw::NavigationPage {
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::builder()
        .css_classes(["item-header"])
        .build();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(body)
            .vexpand(true)
            .build(),
    ));
    let page = adw::NavigationPage::builder()
        .title(title)
        .child(&toolbar)
        .build();
    // Pushed over the sidebar's choice, and maybe over more pages: the
    // trail of them stands in for the title.
    crate::breadcrumbs::attach(&page, &header);
    page
}

/// A movie or an episode: a backdrop, the poster overlapping it, and the
/// title, facts, summary, track pickers and playback buttons beside the
/// poster. `context` is what the item belongs to, the show's title for an
/// episode. The pickers start at the tracks the server would choose
/// (`chosen`, P1-20); without `tracks` there are no pickers, and the
/// server's choice plays.
pub fn playable(
    item: &Item,
    context: Option<&str>,
    tracks: Option<&MediaTracks>,
    chosen: Option<&ChosenTracks>,
    actions: PlayableActions,
    under: Under<'_>,
    cards: &Cards,
) -> gtk::Widget {
    let Under {
        next,
        playlists,
        download,
        notes,
        playable,
        show_kind,
    } = under;
    let mut facts = Facts::of(item);
    // A Periodic show's episode is named by when it aired, which the
    // facts list anyway; an anime's in absolute order by its number.
    if let Item::Episode(e) = item {
        match show_kind {
            ShowKind::Periodic => facts.detail = e.show_title.clone(),
            ShowKind::Anime { .. } => {
                facts.detail = Some(
                    [
                        e.show_title.clone(),
                        Some(show_order::place(item, show_kind)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
                )
            }
            ShowKind::Regular => {}
        }
    }
    let (title, summary, cast) = match item {
        Item::Movie(m) => (m.title.clone(), m.summary.clone(), m.cast.as_slice()),
        Item::Episode(e) => (e.title.clone(), e.summary.clone(), e.cast.as_slice()),
        _ => (facts.title.clone(), None, &[][..]),
    };

    let info = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(28)
        .margin_start(48 + POSTER_LARGE.0 + 40)
        .margin_end(48)
        .margin_bottom(32)
        .build();
    // An episode's place: the show and the season as links, then which
    // episode; a movie's context, if any, as a line.
    match item {
        Item::Episode(e) => info.append(&breadcrumb(e, context, show_kind, &cards.open)),
        _ => {
            if let Some(context) = context {
                info.append(&label(context, &["dim-label", "heading"]));
            }
        }
    }
    let title = label(&title, &["page-title"]);
    // A long title wraps; unwrapped it made the page wider than the window.
    title.set_wrap(true);
    title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    info.append(&title);

    // An episode says when it aired, or its year where the date is not
    // known; a movie's year is in its facts already.
    let aired = match item {
        Item::Episode(e) => e
            .air_date
            .map(air_date)
            .or_else(|| e.year.map(|y| y.to_string())),
        _ => None,
    };
    let mut meta: Vec<String> = [
        facts.detail.clone(),
        aired,
        facts.length.map(format::length),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Whose each rating is, as the server says (rating sources, 0.17.5).
    meta.extend(item.merge().map(format::ratings).unwrap_or_default());
    // The facts as separate spans, as designed, not joined by dots.
    if !meta.is_empty() {
        let row = gtk::Box::builder()
            .spacing(14)
            .css_classes(["item-meta"])
            .build();
        for fact in &meta {
            row.append(&label(fact, &[]));
        }
        if let Some(rating) = content_rating(item) {
            row.append(&rating_badge(rating));
        }
        info.append(&row);
    }
    // How often it was played, or when it was last viewed (PX-52).
    if let Some(line) = facts
        .playback
        .and_then(|p| crate::history::played_line(p, std::time::SystemTime::now()))
    {
        info.append(&label(&line, &["dim-label"]));
    }
    if let Some(summary) = summary {
        let text = label(&summary, &["item-summary"]);
        text.set_wrap(true);
        text.set_max_width_chars(70);
        info.append(&text);
    }
    let series = matches!(item, Item::Episode(_));
    let pickers = tracks.map(|t| {
        TrackPickers::new(
            t,
            chosen,
            series,
            &actions.forget,
            actions.subtitles.as_ref(),
            actions.quality,
        )
    });
    let buttons = playback_buttons(&facts, &actions, pickers.clone());
    // An offline server's item is browsed, not played (States 1).
    if !playable {
        let mut child = buttons.first_child();
        while let Some(button) = child {
            child = button.next_sibling();
            button.set_sensitive(false);
        }
    }
    if let Some(download) = download {
        buttons.append(&download.button);
    }
    let mut more = Vec::new();
    if let Item::Episode(e) = item {
        more.push(views::go_to_entries(e, &cards.open));
    }
    more.extend(views::add_entry(item, cards.add_to_playlist.as_ref()).map(|e| vec![e]));
    if !more.is_empty() {
        buttons.append(&views::menu_button(&views::menu_popover(more), "More"));
    }
    info.append(&buttons);
    if let Some(download) = download {
        info.append(&download.status);
    }
    if let Some(notes) = notes {
        info.append(notes);
    }
    if let Some(pickers) = &pickers {
        info.append(&pickers.column);
    }
    if let Some(cast) = cast_row(cast, cards) {
        info.append(&cast);
    }
    if let Some(next) = next {
        info.append(&next_card(next, cards));
    }
    // The playlists holding it, under the details (PX-40).
    if let Some(playlists) = playlists {
        info.append(playlists);
    }

    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let backdrop = gtk::Overlay::builder()
        .child(
            &gtk::Box::builder()
                .height_request(BACKDROP_HEIGHT)
                .css_classes(["backdrop"])
                .build(),
        )
        .overflow(gtk::Overflow::Hidden)
        .build();
    // A wide hero: cropped to keep the faces in it (PX-64).
    cards.backdrop(
        &backdrop,
        facts.artwork,
        &[ArtworkKind::Background],
        ArtworkSize::Large,
    );
    column.append(&backdrop);
    column.append(&info);

    // GTK has no negative margins; the poster overlaps the backdrop as an
    // overlay instead.
    let poster = views::tile(item.id(), &facts.title, "poster-large", POSTER_LARGE);
    cards.art(
        &poster,
        facts.artwork,
        &[ArtworkKind::Poster],
        ArtworkSize::Medium,
    );
    // A paired server's item has its badge (P8, Item).
    crate::federation_view::badge_tile(&poster, cards.servers.of(item.id()).as_ref());
    poster.set_halign(gtk::Align::Start);
    poster.set_valign(gtk::Align::Start);
    poster.set_margin_start(48);
    // Over the backdrop's lower edge, framed in the page's colour.
    poster.add_css_class("framed");
    poster.set_margin_top(BACKDROP_HEIGHT - POSTER_OVER_BACKDROP);
    let overlay = gtk::Overlay::builder().child(&column).build();
    overlay.add_overlay(&poster);
    overlay.upcast()
}

/// The years a show ran, from its first year and the day its latest
/// episode aired: "2022" when that was the same year, "2022–" (still
/// running) when it aired in the twelve months up to `today`, otherwise
/// "2022–2025". With no first year, the latest episode's year alone.
pub(crate) fn show_years(
    year: Option<u16>,
    last_aired: Option<CalendarDate>,
    today: CalendarDate,
) -> Option<String> {
    let Some(last) = last_aired else {
        return year.map(|y| y.to_string());
    };
    let Some(first) = year else {
        return Some(last.year().to_string());
    };
    if last.year() <= first {
        return Some(first.to_string());
    }
    // A year back from today, compared field by field: there is no
    // 29 February to land on in most years.
    let year_ago = (today.year() - 1, today.month(), today.day());
    if (last.year(), last.month(), last.day()) >= year_ago {
        Some(format!("{first}\u{2013}"))
    } else {
        Some(format!("{first}\u{2013}{}", last.year()))
    }
}

/// Today's date here, for how recently a show aired.
fn today() -> Option<CalendarDate> {
    let now = gtk::glib::DateTime::now_local().ok()?;
    CalendarDate::new(
        u16::try_from(now.year()).ok()?,
        u8::try_from(now.month()).ok()?,
        u8::try_from(now.day_of_month()).ok()?,
    )
}

/// An air date as the app writes dates: "31 Jan 2025".
pub(crate) fn air_date(date: CalendarDate) -> String {
    gtk::glib::DateTime::from_utc(
        i32::from(date.year()),
        i32::from(date.month()),
        i32::from(date.day()),
        12,
        0,
        0.0,
    )
    .and_then(|d| d.format("%-d %b %Y"))
    .map(|s| s.to_string())
    .unwrap_or_else(|_| date.to_string())
}

/// The cast an item's page shows: its first actors, in billing order.
/// Directors are left out.
pub(crate) fn billed(cast: &[CastMember]) -> impl Iterator<Item = &CastMember> {
    cast.iter()
        .filter(|m| m.role == PersonRole::Actor)
        .take(CAST_SHOWN)
}

/// The part a cast member plays, for the line under their name; none
/// where the catalog does not say.
pub(crate) fn character(member: &CastMember) -> Option<&str> {
    member
        .character
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
}

/// "Cast": the first actors, each a round portrait with their name and
/// part under it, opening their items. None when the item has no actors.
fn cast_row(cast: &[CastMember], cards: &Cards) -> Option<gtk::Box> {
    let people: Vec<gtk::Widget> = billed(cast).map(|m| cast_member(m, cards)).collect();
    // In a scrolled row, so a long cast or a narrow window never widens
    // the page.
    (!people.is_empty()).then(|| views::row("Cast", people))
}

fn cast_member(member: &CastMember, cards: &Cards) -> gtk::Widget {
    let portrait = portrait(member, cards);
    portrait.set_halign(gtk::Align::Center);
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    body.append(&portrait);
    let name = views::caption_label(&member.name, &["heading"]);
    name.set_xalign(0.5);
    name.set_margin_top(6);
    body.append(&name);
    let mut tooltip = member.name.clone();
    if let Some(part) = character(member) {
        let line = views::caption_label(part, &["dim-label", "caption"]);
        line.set_xalign(0.5);
        body.append(&line);
        tooltip = format!("{tooltip} as {part}");
    }
    let button = gtk::Button::builder()
        .child(&body)
        .width_request(PORTRAIT + 24)
        .valign(gtk::Align::Start)
        .tooltip_text(tooltip)
        .css_classes(["card-button", "flat", "lift", "cast-member"])
        .build();
    if let Some(open_person) = cards.open_person.clone() {
        let person = Person {
            id: member.id.clone(),
            name: member.name.clone(),
            role: member.role,
            count: None,
        };
        button.connect_clicked(move |_| open_person(person.clone()));
    }
    button.upcast()
}

/// A round portrait: the photo once it loads, the person's initials on a
/// flat fill until then, or for good when there is none.
fn portrait(member: &CastMember, cards: &Cards) -> gtk::Overlay {
    let fill = gtk::Box::builder()
        .width_request(PORTRAIT)
        .height_request(PORTRAIT)
        .css_classes(["tile", "cast-fill"])
        .build();
    // "tile-title": the photo hides it once it is painted.
    let initials = gtk::Label::builder()
        .label(views::initials(&member.name))
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["tile-title", "cast-initials"])
        .build();
    let tile = gtk::Overlay::builder()
        .child(&fill)
        .css_classes(["circle"])
        .overflow(gtk::Overflow::Hidden)
        .build();
    tile.add_overlay(&initials);
    if let Some(photo) = &member.photo {
        let artwork = [Artwork {
            id: photo.clone(),
            kind: ArtworkKind::Thumb,
        }];
        cards.art(&tile, &artwork, &[ArtworkKind::Thumb], ArtworkSize::Small);
    }
    tile
}

/// "Severance › Season 2 › Episode 4": the show and season open their
/// page, the show's on that season's tab.
fn breadcrumb(
    episode: &spoolframe_types::Episode,
    show: Option<&str>,
    kind: &ShowKind,
    open: &views::Open,
) -> gtk::Box {
    let row = gtk::Box::builder().spacing(6).build();
    let link = |text: &str, item: Item| {
        let button = gtk::Button::builder()
            .label(text)
            .css_classes(["flat", "text-link", "crumb"])
            .build();
        let open = open.clone();
        button.connect_clicked(move |_| open(item.clone()));
        button
    };
    let show_title = episode
        .show_title
        .clone()
        .or_else(|| show.map(str::to_owned))
        .unwrap_or_else(|| "Show".to_owned());
    let mut show_item = views::show_of(episode);
    if let Item::Show(s) = &mut show_item {
        s.title = show_title.clone();
    }
    row.append(&link(&show_title, show_item));
    row.append(&label("›", &["dim-label"]));
    match crumb_text(episode, kind) {
        // A Periodic show's: the day, no season.
        (day, None) => row.append(&label(&day, &["dim-label", "crumb"])),
        (season, Some(last)) => {
            row.append(&link(&season, views::season_of(episode)));
            row.append(&label("›", &["dim-label"]));
            row.append(&label(&last, &["dim-label", "crumb"]));
        }
    }
    row
}

/// The breadcrumb's end after the show: for a Periodic show only the day
/// it aired ("24 Nov 2025"), with no season; otherwise the season, then
/// "Episode 4", or an anime in absolute order's "Episode 29".
pub(crate) fn crumb_text(
    episode: &spoolframe_types::Episode,
    kind: &ShowKind,
) -> (String, Option<String>) {
    let item = Item::Episode(episode.clone());
    match (kind, episode.air_date) {
        (ShowKind::Periodic, Some(date)) => (air_date(date), None),
        (ShowKind::Anime { .. }, _) => (
            views::season_name(episode.season),
            Some(format!("Episode {}", show_order::place(&item, kind))),
        ),
        _ => (
            views::season_name(episode.season),
            Some(format!("Episode {}", episode.episode)),
        ),
    }
}

/// "Next episode": its still, "5. Title", and a chevron; it opens it.
fn next_card(next: &Item, cards: &Cards) -> gtk::Button {
    let thumb = views::tile(next.id(), "", "thumb", THUMB);
    if let Item::Episode(e) = next {
        cards.art(
            &thumb,
            &e.artwork,
            &[ArtworkKind::Thumb, ArtworkKind::Background],
            ArtworkSize::Small,
        );
    }
    let names = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    names.append(&label("Next episode", &["dim-label", "caption"]));
    let title = match next {
        Item::Episode(e) => format!("{}. {}", e.episode, e.title),
        other => Facts::of(other).title,
    };
    names.append(&label(&title, &["heading"]));
    let row = gtk::Box::builder().spacing(14).build();
    row.append(&thumb);
    row.append(&names);
    row.append(&gtk::Image::from_icon_name(crate::icons::RIGHT));
    let button = gtk::Button::builder()
        .child(&row)
        .halign(gtk::Align::Start)
        .css_classes(["next-card"])
        .build();
    let (open, next) = (cards.open.clone(), next.clone());
    button.connect_clicked(move |_| open(next.clone()));
    button
}

/// Audio and subtitle pickers, read when Play is pressed.
#[derive(Clone)]
struct TrackPickers {
    column: gtk::Box,
    audio: Option<gtk::DropDown>,
    subtitles: Option<gtk::DropDown>,
    /// Auto, a bitrate or Original (P6-06): for this playback, so not
    /// remembered with the tracks.
    quality: gtk::DropDown,
    /// What the server would play with no tracks asked for.
    chosen: Option<Selection>,
    remember: gtk::CheckButton,
}

impl TrackPickers {
    fn new(
        tracks: &MediaTracks,
        chosen: Option<&ChosenTracks>,
        series: bool,
        forget: &Rc<dyn Fn()>,
        search: Option<&SubtitleActions>,
        preferred: spoolframe_client_sdk::PlaybackQuality,
    ) -> Self {
        let start = chosen.map(|c| c.selection);
        let row = gtk::Box::builder().spacing(14).homogeneous(true).build();
        // Shown with a single track too, so it says what will play.
        let audio = (!tracks.audio.is_empty()).then(|| {
            let names: Vec<String> = tracks.audio.iter().map(format::audio_track).collect();
            let selected = start
                .and_then(|s| s.audio)
                .map(|i| i as usize)
                .or_else(|| tracks.audio.iter().position(|t| t.default))
                .unwrap_or(0);
            let dropdown = picker(&row, "Audio", &names, selected);
            dropdown.set_sensitive(names.len() > 1);
            dropdown
        });
        // With subtitle search, shown with no tracks too: its last row
        // finds one.
        let subtitles = (!tracks.subtitles.is_empty() || search.is_some()).then(|| {
            let names = subtitle_names(tracks, search.is_some());
            let picked = search.and_then(|s| s.picked);
            let selected = match (picked, start) {
                (Some(track), _) => track as usize + 1,
                (None, Some(s)) => s.subtitle.map_or(0, |i| i as usize + 1),
                (None, None) => tracks
                    .subtitles
                    .iter()
                    .position(|t| t.default)
                    .map_or(0, |i| i + 1),
            };
            picker(&row, "Subtitles", &names, selected.min(names.len() - 1))
        });
        let qualities: Vec<String> = spoolframe_client_sdk::PlaybackQuality::choices()
            .iter()
            .map(|q| crate::quality::label(*q, None))
            .collect();
        let quality = picker(&row, "Quality", &qualities, preferred.choice_index());

        // A movie says what its file is, beside the pickers, as designed.
        if !series && let Some(file) = format::file(tracks.container, tracks.video.as_ref()) {
            let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
            column.append(&label("FILE", &["picker-label"]));
            let text = label(&file, &["file-box"]);
            text.set_ellipsize(gtk::pango::EllipsizeMode::End);
            text.set_max_width_chars(1);
            text.set_tooltip_text(Some(&file));
            column.append(&text);
            row.append(&column);
        }
        let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        column.append(&row);
        if let (Some(dropdown), Some(search)) = (&subtitles, search) {
            column.append(&search_row(dropdown, tracks, search));
        }
        if let Some(chosen) = chosen {
            let why: Vec<String> = [
                format::track_reason(chosen.audio).map(|r| format!("audio from {r}")),
                format::track_reason(chosen.subtitle).map(|r| format!("subtitles: {r}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !why.is_empty() {
                let mut text = why.join(" · ");
                text[..1].make_ascii_uppercase();
                column.append(&label(&text, &["dim-label", "caption"]));
            }
        }
        let remember = gtk::CheckButton::builder()
            .label(if series {
                "Use these tracks for the whole series"
            } else {
                "Use these tracks for this movie"
            })
            .build();
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        footer.append(&remember);
        let overridden = chosen.is_some_and(|c| {
            c.audio == TrackReason::Override || c.subtitle == TrackReason::Override
        });
        if overridden {
            let reset = gtk::Button::builder()
                .label("Reset to my defaults")
                .css_classes(["flat"])
                .build();
            let forget = forget.clone();
            reset.connect_clicked(move |_| forget());
            footer.append(&reset);
        }
        column.append(&footer);
        Self {
            column,
            audio,
            subtitles,
            quality,
            chosen: start,
            remember,
        }
    }

    /// The quality picked for this playback.
    fn quality(&self) -> spoolframe_client_sdk::PlaybackQuality {
        spoolframe_client_sdk::PlaybackQuality::choices()
            .get(self.quality.selected() as usize)
            .copied()
            .unwrap_or_default()
    }

    /// What the pickers say now. Positions in the item's track lists; no
    /// subtitle for "Off".
    fn selection(&self) -> Selection {
        Selection {
            audio: self.audio.as_ref().map(|d| d.selected()),
            subtitle: self
                .subtitles
                .as_ref()
                .and_then(|d| d.selected().checked_sub(1)),
        }
    }

    /// The tracks to ask for: `None` while the pickers still show the
    /// server's own choice, so its reasons (and later changes to the
    /// preferences) stay in charge.
    fn request(&self) -> Option<Selection> {
        let picked = self.selection();
        let unchanged = self.chosen.is_some_and(|c| {
            (self.audio.is_none() || c.audio == picked.audio)
                && (self.subtitles.is_none() || c.subtitle == picked.subtitle)
        });
        (!unchanged).then_some(picked)
    }
}

/// The subtitle picker's last row opens Search for subtitles, and the
/// picker goes back to what it showed; a downloaded track picked says
/// where it came from, with Remove for whoever may (PX-02). The line it
/// returns sits under the pickers.
fn search_row(
    dropdown: &gtk::DropDown,
    tracks: &MediaTracks,
    search: &SubtitleActions,
) -> gtk::Box {
    let line = gtk::Box::builder().spacing(10).build();
    let note = label("", &["dim-label", "caption"]);
    note.set_wrap(true);
    let remove = gtk::Button::builder()
        .label("Remove")
        .css_classes(["flat", "compact"])
        .build();
    line.append(&note);
    line.append(&remove);
    let downloads: Vec<Option<spoolframe_linux_core::backend::SubtitleDownload>> = tracks
        .subtitles
        .iter()
        .map(|t| t.download.clone())
        .collect();
    let picked: Rc<RefCell<Option<String>>> = Rc::default();
    let show = {
        let (line, note, remove, picked) = (
            line.downgrade(),
            note.downgrade(),
            remove.downgrade(),
            picked.clone(),
        );
        move |selected: u32| {
            let (Some(line), Some(note), Some(remove)) =
                (line.upgrade(), note.upgrade(), remove.upgrade())
            else {
                return;
            };
            let download = (selected as usize)
                .checked_sub(1)
                .and_then(|i| downloads.get(i).cloned().flatten());
            line.set_visible(download.is_some());
            if let Some(download) = &download {
                note.set_label(&crate::subtitle_search::download_note(
                    download,
                    std::time::SystemTime::now(),
                ));
                remove.set_visible(download.can_remove);
            }
            picked.replace(download.map(|d| d.id));
        }
    };
    show(dropdown.selected());
    {
        let remove_it = search.remove.clone();
        remove.connect_clicked(move |_| {
            if let Some(id) = picked.borrow().clone() {
                remove_it(id);
            }
        });
    }
    let last = tracks.subtitles.len() as u32 + 1;
    let shown = Rc::new(Cell::new(dropdown.selected()));
    let find = search.find.clone();
    dropdown.connect_selected_notify(move |dropdown| {
        let selected = dropdown.selected();
        if selected == last {
            dropdown.set_selected(shown.get());
            find();
            return;
        }
        shown.set(selected);
        show(selected);
    });
    line
}

fn picker(row: &gtk::Box, title: &str, names: &[String], selected: usize) -> gtk::DropDown {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let dropdown = gtk::DropDown::builder()
        .model(&gtk::StringList::new(&names))
        .selected(selected as u32)
        .css_classes(["picker"])
        .build();
    // Long lists (dozens of subtitle languages) can be searched.
    if names.len() > crate::tracks::SEARCH_FROM {
        dropdown.set_expression(Some(gtk::PropertyExpression::new(
            gtk::StringObject::static_type(),
            None::<gtk::Expression>,
            "string",
        )));
        dropdown.set_enable_search(true);
        dropdown.set_search_match_mode(gtk::StringFilterMatchMode::Substring);
    }
    let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
    column.append(&label(&title.to_uppercase(), &["picker-label"]));
    column.append(&dropdown);
    row.append(&column);
    dropdown
}

fn playback_buttons(
    facts: &Facts,
    actions: &PlayableActions,
    pickers: Option<TrackPickers>,
) -> gtk::Box {
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let position = facts.position();
    let resume = match position {
        Some(position) => format!("Resume from {}", format::timestamp(position)),
        None => "Play".to_owned(),
    };
    buttons.append(&play_button(
        &resume,
        &["action", "suggested-action"],
        position,
        actions,
        &pickers,
    ));
    if position.is_some() {
        buttons.append(&play_button(
            "Play from start",
            &["action", "outlined"],
            None,
            actions,
            &pickers,
        ));
    }
    let watched = facts.playback.is_some_and(|p| p.watched);
    buttons.append(&watched_button(watched, &actions.set_watched));
    if let (Some(length), Some(position)) = (facts.length, facts.position()) {
        buttons.append(
            &gtk::ProgressBar::builder()
                .fraction(format::progress(length, position))
                .width_request(160)
                .valign(gtk::Align::Center)
                .margin_start(8)
                .css_classes(["item-progress"])
                .build(),
        );
    }
    buttons
}

/// Watched or not, as an eye and a word. A watched item's button is filled
/// with the accent colour, so the state reads at a glance; a check mark on
/// a barely tinted circle did not.
fn watched_button(watched: bool, set_watched: &Rc<dyn Fn(bool)>) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .icon_name(crate::icons::WATCHED)
        .build();
    let button = gtk::Button::builder()
        .child(&content)
        .valign(gtk::Align::Center)
        .css_classes(["action", "outlined", "watched-toggle"])
        .build();
    let show = {
        let (button, content) = (button.downgrade(), content.downgrade());
        move |watched: bool| {
            let (Some(button), Some(content)) = (button.upgrade(), content.upgrade()) else {
                return;
            };
            content.set_label(if watched { "Watched" } else { "Mark watched" });
            button.set_tooltip_text(Some(if watched {
                "Watched; click to mark unwatched"
            } else {
                "Mark as watched"
            }));
            if watched {
                button.add_css_class("watched");
            } else {
                button.remove_css_class("watched");
            }
        }
    };
    show(watched);
    let state = Rc::new(Cell::new(watched));
    let set_watched = set_watched.clone();
    button.connect_clicked(move |_| {
        let watched = !state.get();
        state.set(watched);
        show(watched);
        set_watched(watched);
    });
    button
}

fn play_button(
    label: &str,
    classes: &[&str],
    from: Option<Duration>,
    actions: &PlayableActions,
    pickers: &Option<TrackPickers>,
) -> gtk::Button {
    let button = gtk::Button::builder().css_classes(classes).build();
    // The main action carries the play mark, as designed.
    if classes.contains(&"suggested-action") {
        button.set_child(Some(
            &adw::ButtonContent::builder()
                .icon_name(crate::icons::PLAY)
                .label(label)
                .build(),
        ));
    } else {
        button.set_label(label);
    }
    let (play, remember, pickers) = (
        actions.play.clone(),
        actions.remember.clone(),
        pickers.clone(),
    );
    button.connect_clicked(move |_| {
        let Some(pickers) = &pickers else {
            return play(from, None, None);
        };
        if pickers.remember.is_active() {
            remember(pickers.selection());
        }
        play(from, pickers.request(), Some(pickers.quality()));
    });
    button
}

/// The show page's seasons with their episodes, changed as they are marked.
type Seasons = Rc<std::cell::RefCell<Vec<(Season, Vec<Item>)>>>;

/// Names the episode Play or Resume starts as a show's kind does, an
/// anime's as its order is switched.
type PlayLabel = Rc<dyn Fn(&ShowKind)>;

/// Draws a season again; set once the page has made its drawing.
type Redraw = Rc<std::cell::RefCell<Option<Rc<dyn Fn(usize)>>>>;

/// What the show page does: play an episode (from a position, or the
/// start), and mark an item watched or not.
pub struct ShowActions {
    pub play: Rc<dyn Fn(Item, Option<Duration>)>,
    pub set_watched: Rc<dyn Fn(MediaId, bool)>,
    /// An anime's order switched to, kept on the server (P9-12).
    pub set_order: Rc<dyn Fn(EpisodeOrder)>,
}

/// The playlists holding a show's episodes (PX-40), each a tab after its
/// seasons that opens the playlist's own page.
#[derive(Clone)]
pub struct ShowPlaylists {
    /// In the server's order.
    pub refs: Vec<PlaylistRef>,
    /// Opens its own page.
    pub open: Rc<dyn Fn(String)>,
}

/// One of a show page's tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShowTab {
    /// By its place among the seasons.
    Season(usize),
    Playlist(PlaylistRef),
}

/// A show page's tabs, each with its label: the seasons, then the
/// playlists holding its episodes in the server's order.
pub(crate) fn show_tabs(
    seasons: &[(Season, Vec<Item>)],
    playlists: &[PlaylistRef],
) -> Vec<(String, ShowTab)> {
    let seasons = seasons
        .iter()
        .enumerate()
        .map(|(n, (s, _))| (s.title.clone(), ShowTab::Season(n)));
    let playlists = playlists
        .iter()
        .map(|p| (p.name.clone(), ShowTab::Playlist(p.clone())));
    seasons.chain(playlists).collect()
}

/// Where a show page's tabs take the thin divider: before the first
/// playlist, when there is one.
pub(crate) fn divider_before(tabs: &[(String, ShowTab)]) -> Option<usize> {
    tabs.iter()
        .position(|(_, t)| matches!(t, ShowTab::Playlist(_)))
}

/// The tab a show page opens on: the season `open` names, else the season
/// of the episode up next, else the first. Never a playlist, whose tab
/// opens its page; none when it has no seasons.
pub(crate) fn first_tab(seasons: &[(Season, Vec<Item>)], open: Option<&MediaId>) -> Option<usize> {
    if seasons.is_empty() {
        return None;
    }
    let picked = open
        .and_then(|id| seasons.iter().position(|(s, _)| &s.id == id))
        .or_else(|| {
            let next = up_next(seasons)?;
            seasons
                .iter()
                .position(|(_, e)| e.iter().any(|e| e.id() == next.id()))
        });
    Some(picked.unwrap_or(0))
}

/// The episode to watch next: the first one part-way through, else the
/// first not watched.
pub(crate) fn up_next(seasons: &[(Season, Vec<Item>)]) -> Option<&Item> {
    let episodes = || seasons.iter().flat_map(|(_, e)| e.iter());
    let watched = |item: &Item| matches!(item, Item::Episode(e) if e.playback.watched);
    episodes()
        .find(|e| !watched(e) && Facts::of(e).position().is_some())
        .or_else(|| episodes().find(|e| !watched(e)))
}

/// "S2 · E4".
pub(crate) fn episode_code(item: &Item) -> String {
    match item {
        Item::Episode(e) => format!("S{} · E{}", e.season, e.episode),
        _ => String::new(),
    }
}

/// A show, as on the LinuxShow board: its facts and Resume, then its
/// episodes as its type lists them ([`ShowKind`]): by season under tabs,
/// by year (Periodic), or by season or in absolute order (Anime).
pub fn show(
    show: &Show,
    seasons: &[(Season, Vec<Item>)],
    open: Option<&MediaId>,
    actions: ShowActions,
    playlists: Option<ShowPlaylists>,
    cards: &Cards,
    kind: ShowKind,
) -> gtk::Widget {
    // The seasons as this page knows them. Marking something watched
    // changes them here at once, as well as on the server, and the list
    // showing is drawn again: the page does not reload.
    let model: Seasons = Rc::new(std::cell::RefCell::new(seasons.to_vec()));
    let current = Rc::new(Cell::new(0usize));
    let redraw: Redraw = Rc::default();
    let actions = {
        let outer = actions;
        let (model, current, redraw) = (model.clone(), current.clone(), redraw.clone());
        let set_watched = outer.set_watched.clone();
        Rc::new(ShowActions {
            play: outer.play,
            set_watched: Rc::new(move |id: MediaId, watched| {
                set_watched(id.clone(), watched);
                mark_in(&mut model.borrow_mut(), &id, watched);
                let again = redraw.borrow().clone();
                if let Some(again) = again {
                    again(current.get());
                }
            }),
            set_order: outer.set_order,
        })
    };
    let body = content();
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 28);
    let poster = views::tile(&show.id, &show.title, "poster-large", POSTER_LARGE);
    cards.art(
        &poster,
        &show.artwork,
        &[ArtworkKind::Poster],
        ArtworkSize::Medium,
    );
    header.append(&poster);
    let facts = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .valign(gtk::Align::End)
        .build();
    let title = label(&show.title, &["page-title"]);
    title.set_wrap(true);
    facts.append(&title);
    let meta = gtk::Box::builder()
        .spacing(14)
        .css_classes(["item-meta"])
        .build();
    let aired = today().and_then(|today| show_years(show.year, show.last_aired, today));
    if let Some(years) = aired.or_else(|| show.year.map(|y| y.to_string())) {
        meta.append(&label(&years, &[]));
    }
    let real_seasons = seasons.iter().filter(|(s, _)| s.season > 0).count();
    meta.append(&label(&format::seasons(real_seasons as u32), &[]));
    if !show.genres.is_empty() {
        let genres: Vec<&str> = show.genres.iter().take(2).map(String::as_str).collect();
        meta.append(&label(&genres.join(", "), &[]));
    }
    if let Some(rating) = &show.content_rating {
        meta.append(&rating_badge(rating));
    }
    facts.append(&meta);
    if let Some(summary) = &show.summary {
        let text = label(summary, &["item-summary"]);
        text.set_wrap(true);
        text.set_max_width_chars(70);
        facts.append(&text);
    }
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let next = up_next(seasons).or_else(|| seasons.iter().flat_map(|(_, e)| e.first()).next());
    // Play or Resume, and where: "S2 · E4", "24 Nov 2025", "29"; an
    // anime's follows its order as it is switched.
    let mut play_label: Option<PlayLabel> = None;
    if let Some(next) = next {
        let position = Facts::of(next).position();
        let word = if position.is_some() { "Resume" } else { "Play" };
        let content = adw::ButtonContent::builder()
            .icon_name(crate::icons::PLAY)
            .label(format!("{word} {}", show_order::place(next, &kind)))
            .build();
        let play = gtk::Button::builder()
            .child(&content)
            .css_classes(["action", "suggested-action"])
            .build();
        {
            let (actions, next) = (actions.clone(), next.clone());
            play.connect_clicked(move |_| (actions.play)(next.clone(), position));
        }
        buttons.append(&play);
        let next = next.clone();
        play_label = Some(Rc::new(move |kind: &ShowKind| {
            content.set_label(&format!("{word} {}", show_order::place(&next, kind)));
        }));
    }
    let all_watched = up_next(seasons).is_none();
    let mark = gtk::Button::builder()
        .icon_name(crate::icons::WATCHED)
        .tooltip_text(if all_watched {
            "Mark show as unwatched"
        } else {
            "Mark show as watched"
        })
        .css_classes(["action", "outlined", "square-action"])
        .build();
    {
        let (actions, id) = (actions.clone(), show.id.clone());
        mark.connect_clicked(move |_| (actions.set_watched)(id.clone(), !all_watched));
    }
    buttons.append(&mark);
    if let Some(add) = views::add_entry(&Item::Show(show.clone()), cards.add_to_playlist.as_ref()) {
        buttons.append(&views::menu_button(
            &views::menu_popover(vec![vec![add]]),
            "More",
        ));
    }
    facts.append(&buttons);
    header.append(&facts);
    body.append(&header);
    if let Some(cast) = cast_row(&show.cast, cards) {
        body.append(&cast);
    }

    let lists = Lists {
        model,
        current,
        redraw,
        actions,
        open: cards.open.clone(),
        art: cards.art.clone(),
        add: cards.add_to_playlist.clone(),
    };
    match kind {
        ShowKind::Regular => body.append(&season_part(&lists, open, playlists)),
        ShowKind::Periodic => body.append(&year_part(&lists, playlists)),
        ShowKind::Anime { order, numbers } => body.append(&anime_part(
            &lists,
            open.cloned(),
            playlists,
            order,
            numbers,
            play_label,
        )),
    }
    body.upcast()
}

/// What each way of listing a show's episodes draws from and acts with.
#[derive(Clone)]
struct Lists {
    model: Seasons,
    /// The tab showing, for a redraw.
    current: Rc<Cell<usize>>,
    /// Set by the part showing: it draws its list again.
    redraw: Redraw,
    actions: Rc<ShowActions>,
    open: views::Open,
    art: Option<Rc<crate::artwork::Art>>,
    add: Option<views::AddToPlaylist>,
}

impl Lists {
    fn list(&self, entries: &[Entry]) -> gtk::ListBox {
        entry_list(
            entries,
            &self.actions,
            &self.open,
            self.art.as_ref(),
            self.add.as_ref(),
        )
    }
}

/// A row of tabs that scrolls, with its ‹ ›: the box the tabs go in, and
/// the line it sits in.
fn tab_row() -> (gtk::Box, gtk::Box) {
    let tabs = gtk::Box::builder()
        .spacing(2)
        .halign(gtk::Align::Start)
        .css_classes(["season-tabs"])
        .build();
    let tab_scroller = gtk::ScrolledWindow::builder()
        .child(&tabs)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(true)
        .hexpand(true)
        .build();
    // The tabs get the page's width and the row's ‹ ›, so it shows there
    // are more than fit.
    crate::views::wheel_scrolls_row(&tab_scroller);
    let (back, forward) = crate::views::scroll_buttons(&tab_scroller);
    let tab_line = gtk::Box::builder().spacing(6).build();
    tab_line.append(&tab_scroller);
    tab_line.append(&back);
    tab_line.append(&forward);
    (tabs, tab_line)
}

/// A tab of a row, one on at a time in the row `first` leads.
fn tab(first: &mut Option<gtk::ToggleButton>, title: &str) -> gtk::ToggleButton {
    let tab = gtk::ToggleButton::builder()
        .label(title)
        .css_classes(["season-tab"])
        .build();
    match first {
        Some(first) => tab.set_group(Some(first)),
        None => *first = Some(tab.clone()),
    }
    tab
}

fn part_box() -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .build()
}

/// One season at a time under tabs, opening on `open` or the season of
/// the episode up next. The playlists holding its episodes are tabs after
/// the seasons, past a divider, each opening the playlist's own page
/// (PX-40).
fn season_part(
    lists: &Lists,
    open: Option<&MediaId>,
    playlists: Option<ShowPlaylists>,
) -> gtk::Box {
    let part = part_box();
    // The tabs, one per season and one per playlist, and the picked
    // season under them. A playlist's tab is never picked: it opens the
    // playlist's page and leaves the season tab as it was.
    let (picked, tab_list) = {
        let seasons = lists.model.borrow();
        let picked = first_tab(&seasons, open);
        let tab_list = show_tabs(
            &seasons,
            playlists.as_ref().map_or(&[][..], |p| p.refs.as_slice()),
        );
        (picked, tab_list)
    };
    let (tabs, tab_line) = tab_row();
    let watched_count = label("", &["dim-label", "small-text"]);
    let mark_season = gtk::Button::builder()
        .css_classes(["row-button"])
        .valign(gtk::Align::Center)
        .build();
    let season_line = gtk::Box::builder().spacing(12).build();
    watched_count.set_hexpand(true);
    season_line.append(&watched_count);
    season_line.append(&mark_season);
    // The season's own More: "Add Season N to a playlist…", for the one
    // picked.
    let season_more = lists.add.as_ref().map(|_| {
        let button = gtk::MenuButton::builder()
            .icon_name(crate::icons::MORE)
            .tooltip_text("More")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        season_line.append(&button);
        button
    });
    part.append(&tab_line);
    part.append(&season_line);
    let list_slot = adw::Bin::builder().hexpand(true).build();
    part.append(&list_slot);

    let open_season: Rc<dyn Fn(usize)> = {
        let lists = lists.clone();
        let (watched_count, mark_season, list_slot) = (
            watched_count.clone(),
            mark_season.clone(),
            list_slot.clone(),
        );
        let mark_handler: Rc<std::cell::RefCell<Option<gtk::glib::SignalHandlerId>>> =
            Rc::default();
        Rc::new(move |index| {
            lists.current.set(index);
            let seasons = lists.model.borrow();
            let Some((season, episodes)) = seasons.get(index) else {
                return;
            };
            let all = episodes
                .iter()
                .all(|e| matches!(e, Item::Episode(e) if e.playback.watched));
            watched_count.set_label(&show_order::watched_line(
                &episodes.iter().collect::<Vec<_>>(),
            ));
            mark_season.set_label(if all {
                "Mark season as unwatched"
            } else {
                "Mark season as watched"
            });
            if let Some(old) = mark_handler.borrow_mut().take() {
                mark_season.disconnect(old);
            }
            let (actions_, id) = (lists.actions.clone(), season.id.clone());
            mark_handler.replace(Some(
                mark_season.connect_clicked(move |_| (actions_.set_watched)(id.clone(), !all)),
            ));
            if let Some(more) = &season_more
                && let Some(entry) =
                    views::add_entry(&Item::Season(season.clone()), lists.add.as_ref())
            {
                let popover = views::menu_popover(vec![vec![entry]]);
                popover.set_halign(gtk::Align::Fill);
                more.set_popover(Some(&popover));
            }
            list_slot.set_child(Some(&lists.list(&show_order::season_entries(episodes))));
        })
    };
    lists.redraw.replace(Some(open_season.clone()));
    let open_playlist = playlists.map(|p| p.open);
    let divider = divider_before(&tab_list);
    let mut first: Option<gtk::ToggleButton> = None;
    for (index, (title, tab_of)) in tab_list.iter().enumerate() {
        if divider == Some(index) {
            tabs.append(&tab_divider());
        }
        match tab_of {
            ShowTab::Season(n) => {
                let tab = tab(&mut first, title);
                tab.set_active(Some(*n) == picked);
                let (open_season, n) = (open_season.clone(), *n);
                tab.connect_toggled(move |tab| {
                    if tab.is_active() {
                        open_season(n);
                    }
                });
                tabs.append(&tab);
            }
            ShowTab::Playlist(playlist) => {
                tabs.append(&playlist_tab(
                    playlist,
                    lists.art.as_ref(),
                    open_playlist.as_ref(),
                ));
            }
        }
    }
    if let Some(picked) = picked {
        open_season(picked);
    }
    part
}

/// How many years a Periodic show has tabs for; older ones are under
/// "Earlier…".
const SHOWN_YEARS: usize = 4;

/// The thin divider before a show's playlist tabs.
fn tab_divider() -> gtk::Separator {
    gtk::Separator::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .css_classes(["tab-divider"])
        .build()
}

/// A playlist's tab after a show's seasons or years: its cover where the
/// server sends one (PX-53), else a small list-music icon, then its
/// name; it opens the playlist's own page.
fn playlist_tab(
    playlist: &PlaylistRef,
    art: Option<&Rc<crate::artwork::Art>>,
    open: Option<&Rc<dyn Fn(String)>>,
) -> gtk::Button {
    let content = gtk::Box::builder().spacing(6).build();
    match (&playlist.artwork, art) {
        (Some(_), Some(art)) => content.append(&crate::playlists::picture(
            playlist.id.as_str(),
            playlist.builtin,
            playlist.artwork.as_ref(),
            Some(art),
            18,
        )),
        _ => content.append(&gtk::Image::from_icon_name(crate::icons::PLAYLISTS)),
    }
    content.append(&gtk::Label::new(Some(&playlist.name)));
    let tab = gtk::Button::builder()
        .child(&content)
        .tooltip_text("Playlist · opens the whole playlist")
        .css_classes(["season-tab", "playlist-tab"])
        .build();
    if let Some(open) = open {
        let (open, id) = (open.clone(), playlist.id.to_string());
        tab.connect_clicked(move |_| open(id.clone()));
    }
    tab
}

/// A Periodic show (LinuxShowTypes, left): a tab per year it aired, the
/// newest four, then "Earlier…" with the older ones; each year lists its
/// episodes newest first by the day they aired, their title (often the
/// guest) under it, and can be marked watched as a whole. The playlists
/// holding its episodes are tabs after the years, past a divider.
fn year_part(lists: &Lists, playlists: Option<ShowPlaylists>) -> gtk::Box {
    let part = part_box();
    let (tabs, tab_line) = tab_row();
    let watched_count = label("", &["dim-label", "small-text"]);
    watched_count.set_hexpand(true);
    let mark_year = gtk::Button::builder()
        .css_classes(["row-button"])
        .valign(gtk::Align::Center)
        .build();
    let line = gtk::Box::builder().spacing(12).build();
    line.append(&watched_count);
    line.append(&label("Newest first", &["dim-label", "small-text"]));
    line.append(&mark_year);
    let list_slot = adw::Bin::builder().hexpand(true).build();
    part.append(&tab_line);
    part.append(&line);
    part.append(&list_slot);
    let open_year: Rc<dyn Fn(usize)> = {
        let (lists, watched_count, list_slot, mark_year) = (
            lists.clone(),
            watched_count.clone(),
            list_slot.clone(),
            mark_year.clone(),
        );
        let mark_handler: Rc<std::cell::RefCell<Option<gtk::glib::SignalHandlerId>>> =
            Rc::default();
        Rc::new(move |index| {
            lists.current.set(index);
            let years = show_order::years(&lists.model.borrow());
            let Some((_, episodes)) = years.get(index) else {
                return;
            };
            let all = episodes
                .iter()
                .all(|e| matches!(e, Item::Episode(e) if e.playback.watched));
            watched_count.set_label(&show_order::watched_line(
                &episodes.iter().collect::<Vec<_>>(),
            ));
            mark_year.set_label(if all {
                "Mark year as unwatched"
            } else {
                "Mark year as watched"
            });
            if let Some(old) = mark_handler.borrow_mut().take() {
                mark_year.disconnect(old);
            }
            let ids: Vec<MediaId> = episodes.iter().map(|e| e.id().clone()).collect();
            let lists_ = lists.clone();
            mark_handler.replace(Some(mark_year.connect_clicked(move |_| {
                // Each episode is marked; the list is drawn again once.
                let again = lists_.redraw.take();
                for id in &ids {
                    (lists_.actions.set_watched)(id.clone(), !all);
                }
                lists_.redraw.replace(again.clone());
                if let Some(again) = again {
                    again(lists_.current.get());
                }
            })));
            list_slot.set_child(Some(&lists.list(&show_order::dated_entries(episodes))));
        })
    };
    lists.redraw.replace(Some(open_year.clone()));
    let mut first: Option<gtk::ToggleButton> = None;
    let years = show_order::years(&lists.model.borrow());
    let mut shown_tabs: Vec<gtk::ToggleButton> = Vec::new();
    for (index, (year, _)) in years.iter().enumerate().take(SHOWN_YEARS) {
        let tab = tab(&mut first, year);
        tab.set_active(index == 0);
        let open_year = open_year.clone();
        tab.connect_toggled(move |tab| {
            if tab.is_active() {
                open_year(index);
            }
        });
        tabs.append(&tab);
        shown_tabs.push(tab);
    }
    if years.len() > SHOWN_YEARS {
        tabs.append(&earlier_tab(
            &mut first,
            &years[SHOWN_YEARS..]
                .iter()
                .map(|(y, _)| y.clone())
                .collect::<Vec<_>>(),
            &open_year,
            &shown_tabs,
            &lists.current,
        ));
    }
    if let Some(playlists) = playlists.filter(|p| !p.refs.is_empty()) {
        tabs.append(&tab_divider());
        for playlist in &playlists.refs {
            tabs.append(&playlist_tab(
                playlist,
                lists.art.as_ref(),
                Some(&playlists.open),
            ));
        }
    }
    if !years.is_empty() {
        open_year(0);
    }
    part
}

/// "Earlier…": a tab with the years past the first four in a menu. One
/// picked shows and names the tab ("2014 ▾"); the menu closed with none
/// picked goes back to the year showing.
fn earlier_tab(
    first: &mut Option<gtk::ToggleButton>,
    older: &[String],
    open_year: &Rc<dyn Fn(usize)>,
    shown_tabs: &[gtk::ToggleButton],
    current: &Rc<Cell<usize>>,
) -> gtk::ToggleButton {
    let earlier = tab(first, "Earlier…");
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    let popover = gtk::Popover::builder()
        .child(&column)
        .css_classes(["menu"])
        .build();
    popover.set_parent(&earlier);
    for (n, year) in older.iter().enumerate() {
        let button = gtk::Button::builder()
            .label(year)
            .css_classes(["flat"])
            .build();
        let index = SHOWN_YEARS + n;
        let (open_year, popover, earlier, year) = (
            open_year.clone(),
            popover.clone(),
            earlier.clone(),
            year.clone(),
        );
        button.connect_clicked(move |_| {
            open_year(index);
            earlier.set_label(&format!("{year} ▾"));
            popover.popdown();
        });
        column.append(&button);
    }
    // Clicked, not toggled: a tab already on is not toggled again.
    {
        let popover = popover.clone();
        earlier.connect_clicked(move |_| popover.popup());
    }
    // The menu goes with the tab.
    {
        let popover = popover.clone();
        earlier.connect_destroy(move |_| popover.unparent());
    }
    {
        let (shown_tabs, current, earlier) =
            (shown_tabs.to_vec(), current.clone(), earlier.clone());
        popover.connect_closed(move |_| {
            if let Some(tab) = shown_tabs.get(current.get()) {
                tab.set_active(true);
                earlier.set_label("Earlier…");
            }
        });
    }
    earlier
}

/// An anime in absolute order: one list numbered across the regular
/// seasons, a divider where each season starts, how many are watched.
fn absolute_part(lists: &Lists, numbers: &Rc<HashMap<MediaId, u32>>) -> gtk::Box {
    let part = part_box();
    let watched_count = label("", &["dim-label", "small-text"]);
    watched_count.set_halign(gtk::Align::Start);
    let list_slot = adw::Bin::builder().hexpand(true).build();
    part.append(&watched_count);
    part.append(&list_slot);
    let draw: Rc<dyn Fn(usize)> = {
        let (lists, numbers) = (lists.clone(), numbers.clone());
        let (watched_count, list_slot) = (watched_count.clone(), list_slot.clone());
        Rc::new(move |_| {
            let entries = show_order::absolute_entries(&lists.model.borrow(), &numbers);
            let episodes: Vec<&Item> = entries
                .iter()
                .filter_map(|e| match e {
                    Entry::Episode { item, .. } => Some(&**item),
                    Entry::Divider(_) => None,
                })
                .collect();
            watched_count.set_label(&show_order::watched_line(&episodes));
            list_slot.set_child(Some(&lists.list(&entries)));
        })
    };
    lists.redraw.replace(Some(draw.clone()));
    draw(0);
    part
}

/// An anime (LinuxShowTypes, right): Seasons | Absolute order, opening
/// in the order the user reads it in; a switch is kept on the server, and
/// Play or Resume names the episode as the order does.
fn anime_part(
    lists: &Lists,
    open: Option<MediaId>,
    playlists: Option<ShowPlaylists>,
    order: EpisodeOrder,
    numbers: HashMap<MediaId, u32>,
    play_label: Option<PlayLabel>,
) -> gtk::Box {
    let part = part_box();
    let switch = gtk::Box::builder()
        .css_classes(["linked", "episode-order"])
        .halign(gtk::Align::Start)
        .build();
    switch.update_property(&[gtk::accessible::Property::Label("Episode order")]);
    let slot = adw::Bin::builder().hexpand(true).build();
    part.append(&switch);
    part.append(&slot);
    let numbers = Rc::new(numbers);
    let draw: Rc<dyn Fn(EpisodeOrder)> = {
        let (lists, slot, numbers) = (lists.clone(), slot.clone(), numbers.clone());
        Rc::new(move |order| {
            let shown = match order {
                EpisodeOrder::Absolute => absolute_part(&lists, &numbers),
                _ => season_part(&lists, open.as_ref(), playlists.clone()),
            };
            slot.set_child(Some(&shown));
        })
    };
    let mut first: Option<gtk::ToggleButton> = None;
    for (choice, title) in [
        (EpisodeOrder::Seasons, "Seasons"),
        (EpisodeOrder::Absolute, "Absolute order"),
    ] {
        let toggle = tab(&mut first, title);
        toggle.set_active(choice == order);
        let (draw, set_order, numbers, play_label) = (
            draw.clone(),
            lists.actions.set_order.clone(),
            numbers.clone(),
            play_label.clone(),
        );
        toggle.connect_toggled(move |toggle| {
            if !toggle.is_active() {
                return;
            }
            draw(choice);
            set_order(choice);
            if let Some(play_label) = &play_label {
                play_label(&ShowKind::Anime {
                    order: choice,
                    numbers: (*numbers).clone(),
                });
            }
        });
        switch.append(&toggle);
    }
    draw(order);
    part
}

/// Marks `id` watched or not in the page's copy: the whole show when it is
/// neither a season nor an episode of it, else that season or episode.
/// Watched or not, the episode's position is cleared, as the server does.
fn mark_in(seasons: &mut [(Season, Vec<Item>)], id: &MediaId, watched: bool) {
    let whole = !seasons
        .iter()
        .any(|(s, e)| &s.id == id || e.iter().any(|i| i.id() == id));
    for (season, episodes) in seasons.iter_mut() {
        let all = whole || &season.id == id;
        for item in episodes.iter_mut() {
            if let Item::Episode(e) = item
                && (all || &e.id == id)
            {
                e.playback.watched = watched;
                e.playback.position = None;
            }
        }
    }
}

/// An episode list: each row a thumbnail with its progress, its title
/// ("4. Title", "Wed 26 Nov 2025", "29. Title"), what leads its line
/// under before how far along, a check when watched; right-click to play
/// or mark it. A divider row names where a season starts.
fn entry_list(
    entries: &[Entry],
    actions: &Rc<ShowActions>,
    open: &views::Open,
    art: Option<&Rc<crate::artwork::Art>>,
    add: Option<&views::AddToPlaylist>,
) -> gtk::ListBox {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list", "episode-list"])
        .build();
    for entry in entries {
        let (episode, title, lead) = match entry {
            Entry::Divider(name) => {
                let row = gtk::ListBoxRow::builder()
                    .activatable(false)
                    .selectable(false)
                    .css_classes(["episode-divider"])
                    .build();
                row.set_child(Some(
                    &gtk::Label::builder()
                        .label(name)
                        .xalign(0.0)
                        .css_classes(["heading", "dim-label"])
                        .build(),
                ));
                list.append(&row);
                continue;
            }
            Entry::Episode { item, title, lead } => (&**item, title, lead),
        };
        let Item::Episode(e) = episode else { continue };
        let facts = Facts::of(episode);
        let position = facts.position();
        let status = match (facts.length, position, e.playback.watched) {
            (_, _, true) => "Watched".to_owned(),
            (Some(length), Some(position), _) => format::remaining(length, position),
            (Some(length), None, _) => format::length(length),
            (None, _, _) => String::new(),
        };
        let subtitle = match lead {
            Some(lead) if status.is_empty() => lead.clone(),
            Some(lead) => format!("{lead} · {status}"),
            None => status,
        };
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .activatable(true)
            .build();
        row.set_title(title);
        row.set_subtitle(&subtitle);
        if position.is_some() && !e.playback.watched {
            row.add_css_class("in-progress");
        }
        let thumb = views::tile(&e.id, "", "thumb", THUMB);
        if let Some(art) = art {
            art.show(
                &thumb,
                &e.artwork,
                &[ArtworkKind::Thumb, ArtworkKind::Background],
                ArtworkSize::Small,
            );
        }
        if let (Some(length), Some(position)) = (facts.length, position) {
            thumb.add_overlay(
                &gtk::ProgressBar::builder()
                    .fraction(format::progress(length, position))
                    .valign(gtk::Align::End)
                    .css_classes(["tile-progress"])
                    .build(),
            );
        }
        thumb.set_valign(gtk::Align::Center);
        thumb.set_margin_top(6);
        thumb.set_margin_bottom(6);
        row.add_prefix(&thumb);
        if e.playback.watched {
            row.add_suffix(
                &gtk::Image::builder()
                    .icon_name(crate::icons::CHECK)
                    .css_classes(["accent"])
                    .build(),
            );
        }
        row.add_suffix(&gtk::Image::from_icon_name(crate::icons::RIGHT));
        // Right-click: play it, from where it was or the start, or mark it.
        let play = |label: String, from: Option<Duration>| {
            let (actions, item) = (actions.clone(), episode.clone());
            views::MenuEntry::new(label, crate::icons::PLAY, move || {
                (actions.play)(item.clone(), from)
            })
        };
        let mut first = vec![match position {
            Some(at) => play(format!("Resume from {}", format::timestamp(at)), Some(at)),
            None => play("Play".to_owned(), None),
        }];
        if position.is_some() {
            first.push(views::MenuEntry::new(
                "Play from beginning",
                crate::icons::BACK_10,
                {
                    let (actions, item) = (actions.clone(), episode.clone());
                    move || (actions.play)(item.clone(), None)
                },
            ));
        }
        let watched = e.playback.watched;
        let mark = {
            let (actions, id) = (actions.clone(), e.id.clone());
            views::MenuEntry::new(
                if watched {
                    "Mark as unwatched"
                } else {
                    "Mark as watched"
                },
                crate::icons::WATCHED,
                move || (actions.set_watched)(id.clone(), !watched),
            )
        };
        let mut groups = vec![first, vec![mark]];
        groups.extend(views::add_entry(episode, add).map(|e| vec![e]));
        let menu = views::menu_popover(groups);
        views::context_menu(row.upcast_ref(), &menu);
        let (episode, open) = (episode.clone(), open.clone());
        row.connect_activated(move |_| open(episode.clone()));
        list.append(&row);
    }
    list
}

/// An artist: their albums as a grid.
pub fn artist(
    artist: &Artist,
    albums: &[Item],
    playlists: Option<&gtk::Widget>,
    cards: &Cards,
) -> gtk::Widget {
    let body = content();
    let heading = gtk::Box::builder().spacing(12).build();
    let name = label(&artist.name, &["title-1"]);
    name.set_hexpand(true);
    heading.append(&name);
    let item = Item::Artist(artist.clone());
    if let Some(add) = views::add_entry(&item, cards.add_to_playlist.as_ref()) {
        heading.append(&views::menu_button(
            &views::menu_popover(vec![vec![add]]),
            "More",
        ));
    }
    body.append(&heading);
    if let Some(playlists) = playlists {
        playlists.set_halign(gtk::Align::Start);
        playlists.set_width_request(360);
        body.append(playlists);
    }
    body.append(&views::grid(
        "Albums",
        albums.iter().map(|a| views::poster_card(a, cards)),
    ));
    body.upcast()
}

/// An album: the cover and facts on the left, the tracks on the right.
/// Play and Shuffle play the whole album; a track plays the album from
/// it. "⋯" on the album or a track puts it in the play queue. An album of
/// several discs has each under its heading; `tracks` come in that order
/// ([`spoolframe_linux_core::discs`]), so what plays follows the page.
pub fn album(
    album: &Album,
    artist: &str,
    tracks: &[Item],
    actions: AlbumActions,
    playing: tokio::sync::watch::Receiver<Option<MediaId>>,
    playlists: Option<&gtk::Widget>,
    cards: &Cards,
) -> gtk::Widget {
    let AlbumActions { play, enqueue } = actions;
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(40)
        .margin_top(36)
        .margin_bottom(36)
        .margin_start(48)
        .margin_end(48)
        .build();

    let side = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .width_request(SQUARE.0)
        .build();
    let cover = views::tile(&album.id, &album.title, "square", SQUARE);
    // A square, whatever the column does.
    cover.set_halign(gtk::Align::Start);
    cards.art(
        &cover,
        &album.artwork,
        &[ArtworkKind::Poster],
        ArtworkSize::Medium,
    );
    side.append(&cover);
    // The title, artist and facts close together.
    let names = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    // Wraps at the column's width: asking for its whole width on one line,
    // it widened the column and the cover stretched with it.
    let title = label(&album.title, &["album-title"]);
    title.set_wrap(true);
    title.set_max_width_chars(1);
    names.append(&title);
    let length: Duration = tracks
        .iter()
        .filter_map(|t| match t {
            Item::Track(t) => t.duration,
            _ => None,
        })
        .sum();
    // The album's own count: the tracks listed can be fewer.
    let count = album.track_count.unwrap_or(tracks.len() as u32);
    let sound = tracks.iter().find_map(|t| match t {
        Item::Track(t) => format::audio_format(t.codec, t.bit_depth, t.sample_rate),
        _ => None,
    });
    let meta: Vec<String> = [
        album.year.map(|y| y.to_string()),
        Some(match count {
            1 => "1 track".to_owned(),
            n => format!("{n} tracks"),
        }),
        Some(format::length(length)),
        sound,
    ]
    .into_iter()
    .flatten()
    .collect();
    // The artist is a link to their page.
    let artist_name = label(artist, &[]);
    artist_name.set_wrap(true);
    artist_name.set_max_width_chars(1);
    let artist_link = gtk::Button::builder()
        .child(&artist_name)
        .halign(gtk::Align::Start)
        .css_classes(["flat", "text-link", "album-artist"])
        .tooltip_text("Go to artist")
        .build();
    {
        let (open, item) = (
            cards.open.clone(),
            Item::Artist(Artist {
                id: album.artist_id.clone(),
                name: artist.to_owned(),
                summary: None,
                artwork: Vec::new(),
                merge: Default::default(),
            }),
        );
        artist_link.connect_clicked(move |_| open(item.clone()));
    }
    names.append(&artist_link);
    let facts_line = label(&meta.join(" · "), &["dim-label", "small-text"]);
    facts_line.set_wrap(true);
    facts_line.set_max_width_chars(1);
    names.append(&facts_line);
    side.append(&names);
    let buttons = gtk::Box::builder().spacing(10).homogeneous(true).build();
    let play_all = gtk::Button::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name(crate::icons::PLAY)
                .label("Play")
                .build(),
        )
        .css_classes(["action", "suggested-action"])
        .build();
    {
        let (play, tracks) = (play.clone(), tracks.to_vec());
        play_all.connect_clicked(move |_| play(tracks.clone(), 0, false));
    }
    let shuffle = gtk::Button::builder()
        .label("Shuffle")
        .css_classes(["action", "outlined"])
        .build();
    {
        let (play, tracks) = (play.clone(), tracks.to_vec());
        // From a random track, the rest shuffled by the queue.
        shuffle.connect_clicked(move |_| {
            let start = gtk::glib::random_int_range(0, tracks.len().max(1) as i32) as usize;
            play(tracks.clone(), start, true)
        });
    }
    buttons.append(&play_all);
    buttons.append(&shuffle);
    buttons.set_hexpand(true);
    // The album's heart (PX-43): full, half or empty by its tracks.
    let buttons = match &cards.hearts {
        Some(hearts) => {
            let ids = tracks.iter().map(|t| t.id().clone()).collect();
            let row = gtk::Box::builder().spacing(10).build();
            row.append(&buttons);
            row.append(&hearts.album(&album.id, ids));
            row
        }
        None => buttons,
    };
    let item = Item::Album(album.clone());
    let buttons = match views::add_entry(&item, cards.add_to_playlist.as_ref()) {
        Some(add) => {
            let row = gtk::Box::builder().spacing(10).build();
            row.append(&buttons);
            row.append(&views::menu_button(
                &views::menu_popover(vec![vec![add]]),
                "More",
            ));
            row
        }
        None => buttons,
    };
    let actions = buttons;
    side.append(&actions);
    if let Some(playlists) = playlists {
        side.append(playlists);
    }
    body.append(&side);

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .hexpand(true)
        .valign(gtk::Align::Start)
        .css_classes(["track-list"])
        .build();
    let discs = spoolframe_linux_core::discs::headings(tracks);
    // The rows a disc begins at, with its heading.
    let mut begins: Vec<(adw::ActionRow, String)> = Vec::new();
    // Each track's row and number, to mark the one playing.
    let mut marked: Vec<(MediaId, adw::ActionRow, gtk::Label, String)> = Vec::new();
    let now = std::time::SystemTime::now();
    for (index, track) in tracks.iter().enumerate() {
        let Item::Track(t) = track else { continue };
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .activatable(true)
            .build();
        row.set_title(&t.title);
        let shown = t.track.map(|n| n.to_string()).unwrap_or_default();
        let number = label(&shown, &["dim-label", "numeric", "small-text"]);
        number.set_width_chars(2);
        row.add_prefix(&number);
        marked.push((t.id.clone(), row.clone(), number, shown));
        // Its plays (PX-52) where the row has no room to say them.
        if let Some(line) = crate::history::played_line(&t.playback, now) {
            row.set_tooltip_text(Some(&line));
        }
        if let Some(hearts) = &cards.hearts {
            row.add_suffix(&hearts.track(&t.id));
        }
        if let Some(length) = t.duration {
            row.add_suffix(&label(
                &format::timestamp(length),
                &["dim-label", "numeric", "small-text"],
            ));
        }
        // Right-click (or a long press) for the track's menu, as designed:
        // no button on every row.
        let menu = {
            let (enqueue, track) = (enqueue.clone(), track.clone());
            views::menu_popover(views::track_menu_entries(
                t,
                &cards.open,
                false,
                Some(Rc::new(move |at| enqueue(vec![track.clone()], at))),
                cards.add_to_playlist.as_ref(),
            ))
        };
        views::context_menu(row.upcast_ref(), &menu);
        let (play, tracks) = (play.clone(), tracks.to_vec());
        row.connect_activated(move |_| play(tracks.clone(), index, false));
        list.append(&row);
        if let Some((_, heading)) = discs.iter().find(|(first, _)| *first == index) {
            begins.push((row, heading.clone()));
        }
    }
    // Headers, not rows: nothing to activate or to focus between tracks.
    list.set_header_func(move |row, _| {
        let heading = begins.iter().find(|(first, _)| first == row);
        let header = heading.map(|(_, text)| label(text, &["disc-heading"]));
        row.set_header(header.as_ref());
    });
    // The track playing is on the surface, its title in the accent and ▶
    // for its number, as it changes, for as long as the page is open.
    let weak = list.downgrade();
    let mut playing = playing;
    gtk::glib::spawn_future_local(async move {
        loop {
            if weak.upgrade().is_none() {
                break;
            }
            let now = playing.borrow_and_update().clone();
            for (id, row, number, shown) in &marked {
                if now.as_ref() == Some(id) {
                    row.add_css_class("playing");
                    number.set_label("▶");
                } else {
                    row.remove_css_class("playing");
                    number.set_label(shown);
                }
            }
            if playing.changed().await.is_err() {
                break;
            }
        }
    });
    body.append(&list);
    body.upcast()
}

fn content() -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(28)
        .margin_top(36)
        .margin_bottom(36)
        .margin_start(48)
        .margin_end(48)
        .build()
}

/// A movie's or an episode's rating, "R", "TV-MA".
fn content_rating(item: &Item) -> Option<&str> {
    match item {
        Item::Movie(m) => m.content_rating.as_deref(),
        Item::Episode(e) => e.content_rating.as_deref(),
        _ => None,
    }
}

/// A rating in a thin box, as the boards draw it.
fn rating_badge(rating: &str) -> gtk::Label {
    let badge = label(rating, &["rating-badge"]);
    badge.set_valign(gtk::Align::Center);
    badge
}

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(classes)
        .build()
}

#[cfg(test)]
mod tests {
    use spoolframe_types::{Episode, MediaKind, Namespace, PlaybackState};

    use super::*;

    fn id(kind: MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    /// A film's tracks with English and French subtitles.
    fn alien_tracks() -> MediaTracks {
        let subtitle = |language: &str| spoolframe_types::SubtitleTrack {
            language: Some(language.into()),
            title: None,
            forced: false,
            default: false,
            external: false,
            role: spoolframe_types::SubtitleRole::default(),
            timing: None,
            download: None,
        };
        MediaTracks {
            subtitles: vec![subtitle("eng"), subtitle("fre")],
            ..MediaTracks::default()
        }
    }

    #[test]
    fn with_subtitle_search_the_pickers_last_row_searches() {
        let names = subtitle_names(&alien_tracks(), true);
        assert_eq!(
            (
                names.first().map(String::as_str),
                names.last().map(String::as_str)
            ),
            (Some("Off"), Some("Search for subtitles…"))
        );
    }

    #[test]
    fn without_subtitle_search_the_picker_lists_only_tracks() {
        let tracks = alien_tracks();
        assert_eq!(
            subtitle_names(&tracks, false).len(),
            tracks.subtitles.len() + 1
        );
    }

    fn season(n: u32) -> Season {
        Season {
            id: id(MediaKind::Season, &format!("s{n}")),
            show_id: id(MediaKind::Show, "show"),
            show_title: None,
            season: n,
            title: format!("Season {n}"),
            artwork: Vec::new(),
        }
    }

    fn episode(season: u32, n: u32, position: Option<u64>, watched: bool) -> Item {
        Item::Episode(Episode {
            id: id(MediaKind::Episode, &format!("s{season}e{n}")),
            show_id: id(MediaKind::Show, "show"),
            show_title: None,
            season_id: id(MediaKind::Season, &format!("s{season}")),
            season,
            episode: n,
            title: format!("Episode {n}"),
            summary: None,
            duration: Some(Duration::from_secs(3000)),
            artwork: Vec::new(),
            playback: PlaybackState {
                position: position.map(Duration::from_secs),
                watched,
                ..PlaybackState::default()
            },
            content_rating: None,
            year: None,
            air_date: None,
            cast: Vec::new(),
            merge: Default::default(),
        })
    }

    fn date(y: u16, m: u8, d: u8) -> CalendarDate {
        CalendarDate::new(y, m, d).unwrap()
    }

    fn member(name: &str, role: PersonRole, character: Option<&str>) -> CastMember {
        CastMember {
            id: spoolframe_types::PersonId::new(Namespace::Plex, name).unwrap(),
            name: name.into(),
            role,
            character: character.map(Into::into),
            photo: None,
        }
    }

    const TODAY: (u16, u8, u8) = (2026, 10, 14);

    fn years(year: Option<u16>, last_aired: Option<CalendarDate>) -> Option<String> {
        let (y, m, d) = TODAY;
        show_years(year, last_aired, date(y, m, d))
    }

    #[test]
    fn a_show_with_no_air_date_shows_its_first_year() {
        assert_eq!(years(Some(2022), None), Some("2022".into()));
    }

    #[test]
    fn a_show_last_aired_in_its_first_year_shows_that_year() {
        assert_eq!(
            years(Some(2022), Some(date(2022, 12, 1))),
            Some("2022".into())
        );
    }

    #[test]
    fn a_show_aired_in_the_last_twelve_months_is_an_open_range() {
        assert_eq!(
            years(Some(2022), Some(date(2025, 10, 14))),
            Some("2022\u{2013}".into())
        );
    }

    #[test]
    fn a_show_last_aired_over_a_year_ago_shows_both_years() {
        assert_eq!(
            years(Some(2022), Some(date(2025, 10, 13))),
            Some("2022\u{2013}2025".into())
        );
    }

    #[test]
    fn a_show_with_no_first_year_shows_when_it_last_aired() {
        assert_eq!(years(None, Some(date(2019, 3, 2))), Some("2019".into()));
    }

    #[test]
    fn an_air_date_reads_day_month_year() {
        assert_eq!(air_date(date(2025, 1, 31)), "31 Jan 2025");
    }

    #[test]
    fn the_page_shows_the_first_six_actors_in_billing_order() {
        let names = ["A", "B", "C", "D", "E", "F", "G"];
        let cast: Vec<CastMember> = names
            .iter()
            .map(|n| member(n, PersonRole::Actor, None))
            .collect();
        let shown: Vec<&str> = billed(&cast).map(|m| m.name.as_str()).collect();
        assert_eq!(shown, names[..6]);
    }

    #[test]
    fn directors_are_left_out_of_the_cast_row() {
        let cast = vec![
            member("Sigourney Weaver", PersonRole::Actor, Some("Ripley")),
            member("Ridley Scott", PersonRole::Director, None),
        ];
        let shown: Vec<&str> = billed(&cast).map(|m| m.name.as_str()).collect();
        assert_eq!(shown, ["Sigourney Weaver"]);
    }

    #[test]
    fn an_actor_shows_the_part_they_play() {
        let ripley = member("Sigourney Weaver", PersonRole::Actor, Some("Ellen Ripley"));
        assert_eq!(character(&ripley), Some("Ellen Ripley"));
    }

    #[test]
    fn a_part_that_is_blank_has_no_line() {
        let unnamed = member("Tom Skerritt", PersonRole::Actor, Some("  "));
        assert_eq!(character(&unnamed), None);
    }

    #[test]
    fn up_next_is_the_episode_part_way_through() {
        let seasons = vec![
            (
                season(1),
                vec![episode(1, 1, None, true), episode(1, 2, None, false)],
            ),
            (season(2), vec![episode(2, 1, Some(600), false)]),
        ];
        assert_eq!(up_next(&seasons).map(episode_code), Some("S2 · E1".into()));
    }

    #[test]
    fn without_one_part_way_up_next_is_the_first_not_watched() {
        let seasons = vec![(
            season(1),
            vec![episode(1, 1, None, true), episode(1, 2, None, false)],
        )];
        assert_eq!(up_next(&seasons).map(episode_code), Some("S1 · E2".into()));
    }

    #[test]
    fn marking_a_season_marks_its_episodes_only() {
        let mut seasons = vec![
            (season(1), vec![episode(1, 1, None, false)]),
            (
                season(2),
                vec![episode(2, 1, Some(60), false), episode(2, 2, None, false)],
            ),
        ];
        let id = seasons[1].0.id.clone();
        mark_in(&mut seasons, &id, true);
        let watched: Vec<bool> = seasons
            .iter()
            .flat_map(|(_, e)| e.iter())
            .map(|i| matches!(i, Item::Episode(e) if e.playback.watched))
            .collect();
        assert_eq!(watched, [false, true, true]);
    }

    #[test]
    fn marking_the_show_marks_every_episode() {
        let mut seasons = vec![
            (season(1), vec![episode(1, 1, None, false)]),
            (season(2), vec![episode(2, 1, None, false)]),
        ];
        mark_in(&mut seasons, &id(MediaKind::Show, "show"), true);
        assert_eq!(up_next(&seasons), None);
    }

    #[test]
    fn a_show_all_watched_has_nothing_up_next() {
        let seasons = vec![(season(1), vec![episode(1, 1, None, true)])];
        assert_eq!(up_next(&seasons), None);
    }

    fn playlist(id: &str, name: &str) -> PlaylistRef {
        PlaylistRef {
            id: id.into(),
            name: name.into(),
            owner_kind: spoolframe_linux_core::backend::PlaylistOwnerKind::Mine,
            builtin: None,
            owner_name: None,
            artwork: None,
        }
    }

    #[test]
    fn a_shows_playlists_are_tabs_after_its_seasons_in_the_servers_order() {
        let seasons = vec![
            (season(1), vec![episode(1, 1, None, false)]),
            (season(2), vec![episode(2, 1, None, false)]),
        ];
        let heists = playlist("p2", "Andor: the heists");
        let night = playlist("p1", "Movie night");
        let tabs = show_tabs(&seasons, &[heists.clone(), night.clone()]);
        assert_eq!(
            tabs,
            [
                ("Season 1".to_owned(), ShowTab::Season(0)),
                ("Season 2".to_owned(), ShowTab::Season(1)),
                ("Andor: the heists".to_owned(), ShowTab::Playlist(heists)),
                ("Movie night".to_owned(), ShowTab::Playlist(night)),
            ]
        );
    }

    #[test]
    fn a_show_in_no_playlist_has_only_its_seasons_as_tabs() {
        let seasons = vec![(season(1), vec![episode(1, 1, None, false)])];
        assert_eq!(
            show_tabs(&seasons, &[]),
            [("Season 1".to_owned(), ShowTab::Season(0))]
        );
    }

    #[test]
    fn the_divider_goes_between_the_last_season_and_the_first_playlist() {
        let seasons = vec![
            (season(1), vec![episode(1, 1, None, false)]),
            (season(2), vec![episode(2, 1, None, false)]),
        ];
        let tabs = show_tabs(
            &seasons,
            &[playlist("p1", "Movie night"), playlist("p2", "Road trip")],
        );
        assert_eq!(divider_before(&tabs), Some(2));
    }

    #[test]
    fn a_show_in_no_playlist_has_no_divider() {
        let seasons = vec![(season(1), vec![episode(1, 1, None, false)])];
        assert_eq!(divider_before(&show_tabs(&seasons, &[])), None);
    }

    #[test]
    fn the_page_opens_on_the_season_asked_for() {
        let seasons = vec![
            (season(1), vec![episode(1, 1, None, false)]),
            (season(2), vec![episode(2, 1, None, false)]),
        ];
        let asked = seasons[1].0.id.clone();
        assert_eq!(first_tab(&seasons, Some(&asked)), Some(1));
    }

    #[test]
    fn the_page_opens_on_the_season_up_next() {
        let seasons = vec![
            (season(1), vec![episode(1, 1, None, true)]),
            (season(2), vec![episode(2, 1, None, false)]),
        ];
        assert_eq!(first_tab(&seasons, None), Some(1));
    }

    /// An episode page's breadcrumb: a Periodic show's day with no
    /// season, an anime's number in absolute order, else its number.
    #[test]
    fn the_breadcrumb_names_the_episode_as_its_show_s_kind_does() {
        let Item::Episode(mut e) = episode(2, 1, None, false) else {
            unreachable!("an episode");
        };
        e.air_date = CalendarDate::new(2018, 11, 11);
        let numbers = [(e.id.clone(), 26)].into_iter().collect();
        let absolute = ShowKind::Anime {
            order: EpisodeOrder::Absolute,
            numbers,
        };
        assert_eq!(
            [
                crumb_text(&e, &ShowKind::Periodic),
                crumb_text(&e, &absolute),
                crumb_text(&e, &ShowKind::Regular),
            ],
            [
                ("11 Nov 2018".to_owned(), None),
                ("Season 2".to_owned(), Some("Episode 26".to_owned())),
                ("Season 2".to_owned(), Some("Episode 1".to_owned())),
            ]
        );
    }

    #[test]
    fn a_show_without_seasons_opens_no_tab_not_a_playlist() {
        assert_eq!(first_tab(&[], None), None);
    }

    /// Every widget under `root` of type `W`.
    fn all<W: IsA<gtk::Widget>>(root: &gtk::Widget) -> Vec<W> {
        let mut found = Vec::new();
        if let Some(w) = root.downcast_ref::<W>() {
            found.push(w.clone());
        }
        let mut child = root.first_child();
        while let Some(c) = child {
            found.extend(all::<W>(&c));
            child = c.next_sibling();
        }
        found
    }

    fn test_show(title: &str) -> Show {
        Show {
            id: id(MediaKind::Show, "show"),
            title: title.into(),
            year: None,
            summary: None,
            artwork: Vec::new(),
            content_rating: None,
            genres: Vec::new(),
            season_count: None,
            cast: Vec::new(),
            last_aired: None,
            merge: Default::default(),
        }
    }

    fn test_cards() -> Cards {
        Cards {
            open: Rc::new(|_| {}),
            art: None,
            set_watched: None,
            hide: None,
            enqueue: None,
            open_person: None,
            add_to_playlist: None,
            hearts: None,
            servers: Default::default(),
            shows: Default::default(),
        }
    }

    /// A Periodic show of six years: the newest four are tabs, then
    /// "Earlier…"; its playlist is a tab after them; marking the year
    /// shown marks each of its episodes.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_periodic_show_tabs_four_years_then_earlier_and_marks_a_year() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let aired = |season: u32, n: u32, year: u16| {
            let Item::Episode(mut e) = episode(season, n, None, false) else {
                unreachable!("an episode");
            };
            e.air_date = CalendarDate::new(year, 6, n as u8);
            Item::Episode(e)
        };
        let seasons = vec![(
            season(1),
            (2013..=2018)
                .enumerate()
                .flat_map(|(i, year)| {
                    [
                        aired(1, 2 * i as u32 + 1, year),
                        aired(1, 2 * i as u32 + 2, year),
                    ]
                })
                .collect(),
        )];
        let marked: Rc<RefCell<Vec<MediaId>>> = Rc::default();
        let actions = ShowActions {
            play: Rc::new(|_, _| {}),
            set_watched: {
                let marked = marked.clone();
                Rc::new(move |id, _| marked.borrow_mut().push(id))
            },
            set_order: Rc::new(|_| {}),
        };
        let playlists = ShowPlaylists {
            refs: vec![PlaylistRef {
                id: "week".into(),
                name: "Week by week".into(),
                owner_kind: spoolframe_linux_core::backend::PlaylistOwnerKind::Mine,
                builtin: None,
                owner_name: None,
                artwork: None,
            }],
            open: Rc::new(|_| {}),
        };
        let page = super::show(
            &test_show("The Great War"),
            &seasons,
            None,
            actions,
            Some(playlists),
            &test_cards(),
            ShowKind::Periodic,
        );
        let tabs: Vec<String> = all::<gtk::ToggleButton>(&page)
            .iter()
            .filter_map(|t| t.label().map(|l| l.to_string()))
            .collect();
        assert_eq!(tabs, ["2018", "2017", "2016", "2015", "Earlier…"]);
        assert!(
            all::<gtk::Button>(&page)
                .iter()
                .any(|b| b.has_css_class("playlist-tab"))
        );
        let mark = all::<gtk::Button>(&page)
            .into_iter()
            .find(|b| b.label().as_deref() == Some("Mark year as watched"))
            .unwrap();
        mark.emit_clicked();
        assert_eq!(marked.borrow().len(), 2);
    }

    /// An anime opens in Seasons; switching to Absolute order keeps the
    /// choice on the server, lists the episodes by their numbers, and
    /// Resume names the episode by its number.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn switching_an_anime_to_absolute_order_keeps_it_and_renumbers_resume() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let show = Show {
            id: id(MediaKind::Show, "show"),
            title: "Re:ZERO".into(),
            year: None,
            summary: None,
            artwork: Vec::new(),
            content_rating: None,
            genres: Vec::new(),
            season_count: None,
            cast: Vec::new(),
            last_aired: None,
            merge: Default::default(),
        };
        let seasons = vec![
            (season(1), vec![episode(1, 1, None, true)]),
            (season(2), vec![episode(2, 1, Some(60), false)]),
        ];
        let numbers: HashMap<MediaId, u32> = [("s1e1", 1), ("s2e1", 2)]
            .into_iter()
            .map(|(key, n)| (id(MediaKind::Episode, key), n))
            .collect();
        let orders: Rc<RefCell<Vec<EpisodeOrder>>> = Rc::default();
        let actions = ShowActions {
            play: Rc::new(|_, _| {}),
            set_watched: Rc::new(|_, _| {}),
            set_order: {
                let orders = orders.clone();
                Rc::new(move |o| orders.borrow_mut().push(o))
            },
        };
        let cards = Cards {
            open: Rc::new(|_| {}),
            art: None,
            set_watched: None,
            hide: None,
            enqueue: None,
            open_person: None,
            add_to_playlist: None,
            hearts: None,
            servers: Default::default(),
            shows: Default::default(),
        };
        let kind = ShowKind::Anime {
            order: EpisodeOrder::Seasons,
            numbers,
        };
        let page = super::show(&show, &seasons, None, actions, None, &cards, kind);
        let resume = || {
            all::<adw::ButtonContent>(&page)
                .first()
                .map(|c| c.label().to_string())
        };
        assert_eq!(resume().as_deref(), Some("Resume S2 · E1"));
        let absolute = all::<gtk::ToggleButton>(&page)
            .into_iter()
            .find(|t| t.label().as_deref() == Some("Absolute order"))
            .unwrap();
        absolute.set_active(true);
        assert_eq!(*orders.borrow(), [EpisodeOrder::Absolute]);
        assert_eq!(resume().as_deref(), Some("Resume 2"));
        let titles: Vec<String> = all::<adw::ActionRow>(&page)
            .iter()
            .map(|r| r.title().to_string())
            .collect();
        assert_eq!(titles, ["1. Episode 1", "2. Episode 1"]);
    }

    /// Two discs numbered from 1 each: the page puts a heading over each,
    /// and a track of the second plays the album from its place in it.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn an_album_of_two_discs_heads_each_and_plays_in_that_order() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let tracks: Vec<Item> = [(1, 1), (1, 2), (2, 1), (2, 2)]
            .into_iter()
            .map(|(disc, number)| {
                let title = format!("Song {disc}-{number}");
                let mut item = spoolframe_linux_core::mock::track(&title, &title);
                if let Item::Track(t) = &mut item {
                    (t.disc, t.track) = (Some(disc), Some(number));
                    t.duration = Some(Duration::from_secs(200));
                }
                item
            })
            .collect();
        let Item::Track(first) = &tracks[0] else {
            unreachable!("a track");
        };
        let Item::Album(shown) = views::album_of(first) else {
            unreachable!("an album");
        };
        let played: Rc<RefCell<Vec<(MediaId, usize)>>> = Rc::default();
        let actions = AlbumActions {
            play: {
                let played = played.clone();
                Rc::new(move |items, index, _| {
                    played.borrow_mut().push((items[index].id().clone(), index));
                })
            },
            enqueue: Rc::new(|_, _| {}),
        };
        let (_playing, now) = tokio::sync::watch::channel(Some(tracks[2].id().clone()));
        let body = album(&shown, "Artist", &tracks, actions, now, None, &test_cards());
        let window = gtk::Window::builder()
            .child(&body)
            .default_width(900)
            .default_height(500)
            .build();
        let css = gtk::CssProvider::new();
        css.load_from_string(include_str!("style.css"));
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        window.present();
        let until = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < until {
            gtk::glib::MainContext::default().iteration(false);
        }
        let list = body
            .last_child()
            .and_downcast::<gtk::ListBox>()
            .expect("the track list");
        let headings: Vec<Option<String>> = (0..4)
            .map(|at| {
                let header = list.row_at_index(at)?.header()?;
                Some(header.downcast::<gtk::Label>().ok()?.label().into())
            })
            .collect();
        list.row_at_index(2)
            .unwrap()
            .emit_by_name::<()>("activate", &[]);
        assert_eq!(
            (headings, played.take()),
            (
                vec![Some("Disc 1".into()), None, Some("Disc 2".into()), None],
                vec![(tracks[2].id().clone(), 2)],
            )
        );
    }
}
