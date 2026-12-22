//! Widgets built from the media model, laid out as in the UI mockups. Tiles
//! start as coloured placeholders; artwork replaces them as it loads.

use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gtk::prelude::*;
use spoolframe_linux_core::backend::ArtworkSize;
use spoolframe_linux_core::format;
use spoolframe_types::{
    Album, Artist, Artwork, ArtworkKind, Episode, Item, MediaId, Person, PlaybackState, Season,
    Show, Track,
};

use crate::artwork::{Art, ArtSink, Sink, Wanted};
use crate::show_order;

const LANDSCAPE: (i32, i32) = (300, 169);
pub(crate) const PORTRAIT: (i32, i32) = (140, 210);
/// Albums and artists: square, as their covers are.
const ALBUM: (i32, i32) = (160, 160);

/// What a card does when clicked: open the item's page.
pub type Open = Rc<dyn Fn(Item)>;

/// What every card needs from the app: how to open its item, and where its
/// artwork comes from (none before a session exists).
pub struct Cards {
    pub open: Open,
    pub art: Option<Rc<Art>>,
    /// Marks an item watched (`true`) or clears its progress (`false`),
    /// from a Continue watching card's menu; none before a session exists.
    pub set_watched: Option<Rc<dyn Fn(MediaId, bool)>>,
    /// Takes a card out of its row (P1-22): that card only.
    pub hide: Option<Rc<dyn Fn(Item, Shelf)>>,
    /// Puts a track, an album or an artist's albums in the play queue
    /// (P1-23), from its card's menu.
    pub enqueue: Option<Rc<dyn Fn(Item, Enqueue)>>,
    /// Opens a person's page, their items: from a cast member on an item's
    /// page. None before a session exists.
    pub open_person: Option<Rc<dyn Fn(Person)>>,
    /// "Add to playlist…" for an item (PX-40); none on a server without
    /// playlists, so no menu offers it.
    pub add_to_playlist: Option<AddToPlaylist>,
    /// Hearts on tracks and albums (PX-43); none without Liked.
    pub hearts: Option<Rc<crate::hearts::Hearts>>,
    /// The servers a card names (P8): a paired server's item has its
    /// badge, and its Continue watching card says where it plays.
    pub servers: Rc<crate::federation::Servers>,
    /// The kinds of the shows cards name episodes of (P9-12): a Periodic
    /// show's episode by its date, an anime's in absolute order by its
    /// number.
    pub shows: Rc<crate::show_order::ShowKinds>,
}

/// A card's artwork, asked for later: when the card nears the screen.
pub type LaterArt = Box<dyn FnOnce()>;

/// Opens "Add to playlist" for an item.
pub type AddToPlaylist = Rc<dyn Fn(Item)>;

/// Puts an item in the play queue, where it says ([`Cards::enqueue`]).
type ToQueue = Rc<dyn Fn(Item, Enqueue)>;

/// "Add to playlist…" for `item`, where the cards offer it; a
/// season's says which season.
pub fn add_entry(item: &Item, add: Option<&AddToPlaylist>) -> Option<MenuEntry> {
    let add = add?.clone();
    let label = match item {
        Item::Season(season) => format!("Add {} to a playlist…", season.title),
        _ => "Add to playlist…".to_owned(),
    };
    let item = item.clone();
    Some(MenuEntry::new(label, crate::icons::PLAYLISTS, move || {
        add(item.clone())
    }))
}

/// Where in the play queue (P1-23) items go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueue {
    /// "Play next": the front of the queue.
    Next,
    /// "Add to queue": the end of it.
    Last,
}

impl Cards {
    /// Draws the item's artwork into `sink` (a tile, most often) once it
    /// loads, if the item has one of `kinds`.
    pub fn art(
        &self,
        sink: impl Into<Sink>,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) {
        if let Some(art) = &self.art {
            art.show(sink, artwork, kinds, size);
        }
    }

    /// [`Self::art`] put off: drawn now if it was decoded before and is
    /// kept, else handed back to be asked for when its card nears the
    /// screen ([`LaterArt`]). `None` when there is nothing left to do.
    /// Asked for and drawn only while `wanted` holds: the sink is a reused
    /// card's ([`GridCard`]), which clears it when it shows another item.
    pub fn art_later(
        &self,
        sink: &Sink,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
        wanted: &Wanted,
    ) -> Option<LaterArt> {
        let art = self.art.clone()?;
        if art.kept(sink, artwork, kinds, size) {
            return None;
        }
        let (sink, artwork, kinds) = (sink.clone(), artwork.to_vec(), kinds.to_vec());
        let wanted = wanted.clone();
        Some(Box::new(move || {
            if !wanted.load(Ordering::Relaxed) {
                return;
            }
            art.show_while(sink, &artwork, &kinds, size, wanted);
        }))
    }

    /// [`Self::art`] for a wide hero, cropped to keep its faces (PX-64).
    pub fn backdrop(
        &self,
        tile: &gtk::Overlay,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) {
        if let Some(art) = &self.art {
            art.show_backdrop(tile, artwork, kinds, size);
        }
    }
}

/// The hues a placeholder tile can take; see `.tile-*` in style.css.
pub(crate) const TILE_HUES: [&str; 8] = [
    "tile-teal",
    "tile-purple",
    "tile-yellow",
    "tile-blue",
    "tile-orange",
    "tile-red",
    "tile-green",
    "tile-pink",
];

/// A heading over a horizontally scrolling row of cards, with ‹ › buttons
/// in the heading. The wheel over the row scrolls the row (see
/// [`wheel_scrolls_row`]); elsewhere it scrolls the page.
pub fn row(title: &str, cards: impl IntoIterator<Item = gtk::Widget>) -> gtk::Box {
    row_with(title, None, cards)
}

/// [`row`] with `badge` after its heading: a paired server's (P8, Home).
pub fn row_with(
    title: &str,
    badge: Option<&gtk::Widget>,
    cards: impl IntoIterator<Item = gtk::Widget>,
) -> gtk::Box {
    // Cards keep their own width: a caption's hexpand would otherwise
    // stretch a lone card across the row.
    let cards_box = gtk::Box::builder()
        .spacing(16)
        .halign(gtk::Align::Start)
        .build();
    lift_room(&cards_box);
    for card in cards {
        cards_box.append(&card);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .child(&cards_box)
        .build();
    wheel_scrolls_row(&scroller);

    let (back, forward) = scroll_buttons(&scroller);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    // In line with the cards, which sit inside the row's side room.
    header.set_margin_start(LIFT_SIDE);
    let heading = heading(title);
    if let Some(badge) = badge {
        // The badge sits by the heading; the buttons stay at the end.
        heading.set_hexpand(false);
        badge.set_hexpand(true);
        badge.set_halign(gtk::Align::Start);
        header.append(&heading);
        header.append(badge);
    } else {
        header.append(&heading);
    }
    header.append(&back);
    header.append(&forward);

    // The heading's gap, less the room above the cards.
    let section = gtk::Box::new(gtk::Orientation::Vertical, 14 - LIFT_ABOVE);
    section.append(&header);
    section.append(&scroller);
    section
}

/// How far a card rises on hover, with a margin, and how far its shadow
/// falls: a scrolled row clips its cards to itself, and without the room
/// a lifted card lost its top edge (and its rounded corners) and its
/// shadow.
pub const LIFT_ABOVE: i32 = 8;
pub const LIFT_BELOW: i32 = 20;
/// A lifted card grows 2% about its centre, 3 px a side on the widest:
/// with no room at the row's ends the first card lost its left edge, and
/// with it the first letter of its caption.
pub const LIFT_SIDE: i32 = 4;

/// Room inside a scrolled row for its cards to lift and cast a shadow.
pub fn lift_room(cards: &impl IsA<gtk::Widget>) {
    cards.set_margin_top(LIFT_ABOVE);
    cards.set_margin_bottom(LIFT_BELOW);
    cards.set_margin_start(LIFT_SIDE);
    cards.set_margin_end(LIFT_SIDE);
}

/// ‹ and › for a row that scrolls sideways: shown only while it
/// overflows, each greyed out at its end.
pub fn scroll_buttons(scroller: &gtk::ScrolledWindow) -> (gtk::Button, gtk::Button) {
    let back = row_button(crate::icons::BACK, "Scroll back", scroller, -1.0);
    let forward = row_button(crate::icons::RIGHT, "Scroll forward", scroller, 1.0);
    let adjustment = scroller.hadjustment();
    let update = {
        let (back, forward) = (back.clone(), forward.clone());
        // The adjustment changes while GTK lays the row out, so the
        // buttons keep their space and only fade out: hiding them would
        // change the heading's height in the middle of that layout.
        move |a: &gtk::Adjustment| {
            let overflows = a.upper() - a.lower() > a.page_size() + 0.5;
            for button in [&back, &forward] {
                button.set_opacity(if overflows { 1.0 } else { 0.0 });
                button.set_can_target(overflows);
                button.set_can_focus(overflows);
            }
            back.set_sensitive(a.value() > a.lower() + 0.5);
            forward.set_sensitive(a.value() + a.page_size() < a.upper() - 0.5);
        }
    };
    update(&adjustment);
    adjustment.connect_changed(update.clone());
    adjustment.connect_value_changed(update);

    (back, forward)
}

/// A ‹ or › button that scrolls the row by most of what is visible, so the
/// last card of one view is still in sight as the first of the next.
fn row_button(icon: &str, label: &str, row: &gtk::ScrolledWindow, direction: f64) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(label)
        .valign(gtk::Align::Center)
        .css_classes(["circular", "flat"])
        .build();
    let adjustment = row.hadjustment();
    button.connect_clicked(move |_| {
        let target = adjustment.value() + direction * adjustment.page_size() * 0.8;
        adjustment.set_value(target.clamp(
            adjustment.lower(),
            adjustment.upper() - adjustment.page_size(),
        ));
    });
    button
}

/// The wheel over a row scrolls that row, sideways; anywhere else on the
/// page it scrolls the page, as the user asked. A wheel turns only up and
/// down, so its turns move the row along; sideways scrolling (a touchpad,
/// a tilting wheel) moves it as ever.
pub fn wheel_scrolls_row(row: &gtk::ScrolledWindow) {
    let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let row_widget = row.clone();
    controller.connect_scroll(move |controller, _dx, dy| {
        let adjustment = row_widget.hadjustment();
        // A wheel reports whole notches; GTK scrolls page_size^(2/3) per
        // notch. A touchpad reports pixels.
        let step = match controller.unit() {
            gtk::gdk::ScrollUnit::Wheel => adjustment.page_size().powf(2.0 / 3.0),
            _ => 1.0,
        };
        adjustment.set_value(adjustment.value() + dy * step);
        gtk::glib::Propagation::Stop
    });
    row.add_controller(controller);
}

/// A heading over a wrapping grid of cards.
pub fn grid(title: &str, cards: impl IntoIterator<Item = gtk::Widget>) -> gtk::Box {
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(16)
        .row_spacing(24)
        .halign(gtk::Align::Start)
        .max_children_per_line(12)
        .build();
    for card in cards {
        flow.append(&card);
    }
    titled(title, &flow)
}

fn titled(title: &str, body: &impl IsA<gtk::Widget>) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 14);
    section.append(&heading(title));
    section.append(body);
    section
}

fn heading(title: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["title-2"])
        .build()
}

/// A 16:9 card for "Continue watching": the title on the tile, a progress
/// strip along its bottom edge, and below it what the item is and how much
/// is left.
/// The home rows a watch-state card sits in, which its Remove names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shelf {
    ContinueWatching,
    NextUp,
}

impl Shelf {
    pub fn name(self) -> &'static str {
        match self {
            Shelf::ContinueWatching => "Continue watching",
            Shelf::NextUp => "Next up",
        }
    }
}

pub fn continue_card(item: &Item, cards: &Cards, shelf: Shelf) -> gtk::Widget {
    let facts = Facts::of(item);
    // An episode's tile shows its show; the caption says which episode.
    let on_tile = facts.parent.clone().unwrap_or_else(|| facts.title.clone());
    let tile = tile(item.id(), &on_tile, "landscape", LANDSCAPE);
    cards.art(
        &tile,
        facts.artwork,
        &[
            ArtworkKind::Thumb,
            ArtworkKind::Background,
            ArtworkKind::Poster,
        ],
        ArtworkSize::Small,
    );
    if let (Some(length), Some(position)) = (facts.length, facts.position()) {
        let strip = gtk::ProgressBar::builder()
            .fraction(format::progress(length, position))
            .valign(gtk::Align::End)
            .css_classes(["tile-progress"])
            .build();
        tile.add_overlay(&strip);
    }

    // The show, then which episode: once the artwork is in, the tile's
    // own title is hidden and the still alone does not say which show.
    let below = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let first = caption_label(&facts.caption(), &["card-caption"]);
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let remaining = facts
        .length
        .zip(facts.position())
        .map(|(length, position)| format::remaining(length, position));
    // A paired server's item (Home, States 5): its badge, and a line of its
    // own for where it plays and where the place is kept.
    let server = cards.servers.of(item.id());
    crate::federation_view::badge_tile(&tile, server.as_ref());
    let left = remaining.as_ref().filter(|_| server.is_none()).map(|left| {
        gtk::Label::builder()
            .label(left)
            .css_classes(["dim-label", "small-text"])
            .build()
    });
    // Which episode, as its show names it: "S2 · E4 · Title", or by its
    // date or its number.
    let line_text = facts.episode_line().map(|plain| match item {
        Item::Episode(e) => {
            show_order::card_line(item, &cards.shows.of(&e.show_id)).unwrap_or(plain.to_owned())
        }
        _ => plain.to_owned(),
    });
    match line_text {
        Some(episode) => {
            below.append(&first);
            let episode = caption_label(&episode, &["dim-label", "small-text"]);
            episode.set_hexpand(true);
            line.append(&episode);
        }
        None => {
            first.set_hexpand(true);
            line.append(&first);
        }
    }
    if let Some(left) = &left {
        line.append(left);
    }
    below.append(&line);
    if let Some(server) = &server {
        let home = cards.servers.home();
        let text = crate::federation::continue_line(remaining.as_deref(), &server.name, &home);
        below.append(&caption_label(&text, &["small-text", "server-line"]));
    }
    let card = card(item, &tile, &below, LANDSCAPE.0, &cards.open);
    card.add_css_class("continue-card");
    if let (Some(set_watched), Some(hide)) = (&cards.set_watched, &cards.hide) {
        card_menu(
            &card,
            item,
            shelf,
            set_watched,
            hide,
            &cards.open,
            cards.add_to_playlist.as_ref(),
        );
    }
    card
}

/// "SW" for Sigourney Weaver: the first letters of the first two words,
/// for a person with no picture.
pub fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

/// A poster card: the title on the tile, a badge when watched, a paired
/// server's item badged, and the title and year below. 2:3 for films and
/// shows, square for albums and artists.
pub fn poster_card(item: &Item, cards: &Cards) -> gtk::Widget {
    let facts = Facts::of(item);
    let music = is_music(item);
    let (shape, size) = shape_of(item);
    let tile = tile(item.id(), &facts.title, shape, size);
    cards.art(
        &tile,
        facts.artwork,
        &[ArtworkKind::Poster],
        ArtworkSize::Small,
    );
    if facts.playback.is_some_and(|p| p.watched) {
        tile.add_overlay(&watched_badge());
    }
    // A paired server's badge wherever its item shows among others (States
    // 3).
    crate::federation_view::badge_tile(&tile, cards.servers.of(item.id()).as_ref());

    let caption = gtk::Box::new(gtk::Orientation::Vertical, 2);
    caption.append(&caption_label(&facts.title, &["heading"]));
    if let Some(detail) = &facts.detail {
        caption.append(&caption_label(detail, &["dim-label", "caption"]));
    }
    let card = card(item, &tile, &caption, size.0, &cards.open);
    // The menu is made when first opened: a grid builds a few hundred
    // cards, and a popover each was a good part of building them.
    let enqueue = if music { cards.enqueue.clone() } else { None };
    let add = cards.add_to_playlist.clone();
    if enqueue.is_some() || add.is_some() {
        let item = item.clone();
        lazy_context_menu(&card, move || {
            menu_popover(poster_menu(&item, enqueue.as_ref(), add.as_ref()))
        });
    }
    card
}

/// Albums, artists and tracks: square cards, and offered to the queue.
fn is_music(item: &Item) -> bool {
    matches!(item, Item::Album(_) | Item::Artist(_) | Item::Track(_))
}

/// A poster card's shape class and tile size: 2:3 for films and shows,
/// square for albums and artists.
fn shape_of(item: &Item) -> (&'static str, (i32, i32)) {
    if is_music(item) {
        ("album", ALBUM)
    } else {
        ("portrait", PORTRAIT)
    }
}

/// The check in a watched item's tile corner.
fn watched_badge() -> gtk::Image {
    gtk::Image::builder()
        .icon_name(crate::icons::CHECK)
        .pixel_size(12)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(8)
        .margin_end(8)
        .css_classes(["watched-badge"])
        .tooltip_text("Watched")
        .build()
}

/// A poster card's menu: to the queue (an album, an artist or a track,
/// given `enqueue`) and to a playlist. Empty when it offers neither.
fn poster_menu(
    item: &Item,
    enqueue: Option<&ToQueue>,
    add: Option<&AddToPlaylist>,
) -> Vec<Vec<MenuEntry>> {
    let mut groups = Vec::new();
    if let Some(enqueue) = enqueue {
        let (item, enqueue) = (item.clone(), enqueue.clone());
        groups.push(enqueue_entries(move |at| enqueue(item.clone(), at)));
    }
    groups.extend(add_entry(item, add).map(|e| vec![e]));
    groups
}

/// A placeholder tile's hue, picked from the item's ID, so an item keeps
/// its colour from one screen to the next.
fn hue_of(id: &MediaId) -> &'static str {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    TILE_HUES[(hasher.finish() % TILE_HUES.len() as u64) as usize]
}

/// A library grid's card, as a poster card with only the title below, as
/// LinuxHomeVideo has it: made once for a place in the grid, and filled
/// with each item GTK binds there ([`Self::fill`]). Made again for each
/// item, a grid's cards were most of its main-thread time, in styling the
/// new widgets and disposing of the old.
pub struct GridCard {
    /// What the grid holds: the blank or the card, one shown.
    root: gtk::Box,
    /// The blank shown for an item whose page has not loaded.
    blank: gtk::Widget,
    /// The card: a button over the tile and caption.
    button: gtk::Button,
    tile: gtk::Overlay,
    /// The tile's coloured placeholder, under the picture.
    background: gtk::Box,
    /// The artwork, drawn in by its [`CardArt`]; hidden until then.
    picture: gtk::Picture,
    title: gtk::Label,
    /// Where the card's artwork is drawn: its own picture.
    art: Sink,
    caption: gtk::Label,
    watched: gtk::Image,
    /// A paired server's badge, and the server it names.
    server: RefCell<Option<(spoolframe_linux_core::backend::LibraryServer, gtk::Box)>>,
    /// The shape and hue classes the tile has now.
    look: std::cell::Cell<(&'static str, &'static str)>,
    filled: Rc<Filled>,
}

/// What a [`GridCard`]'s click and menu act on: the item it shows now.
#[derive(Default)]
struct Filled {
    item: RefCell<Option<Item>>,
    open: RefCell<Option<Open>>,
    enqueue: RefCell<Option<ToQueue>>,
    add: RefCell<Option<AddToPlaylist>>,
    /// The menu, made when first opened for the item shown.
    menu: RefCell<Option<gtk::Popover>>,
    /// Whether the artwork asked for is still the item's: cleared as the
    /// card is filled again, so a late one is not drawn on the next item.
    wanted: RefCell<Wanted>,
}

impl Filled {
    /// The item shown no more: its menu and its artwork's wait go.
    fn forget(&self) {
        self.item.replace(None);
        self.wanted.borrow().store(false, Ordering::Relaxed);
        if let Some(menu) = self.menu.take() {
            menu.popdown();
            menu.unparent();
        }
    }

    /// The menu for the item shown, made now if it was not; none when it
    /// offers nothing.
    fn menu(&self, widget: &gtk::Widget) -> Option<gtk::Popover> {
        if let Some(menu) = self.menu.borrow().as_ref() {
            return Some(menu.clone());
        }
        let item = self.item.borrow().clone()?;
        let enqueue = self.enqueue.borrow().clone().filter(|_| is_music(&item));
        let groups = poster_menu(&item, enqueue.as_ref(), self.add.borrow().as_ref());
        if groups.is_empty() {
            return None;
        }
        let menu = menu_popover(groups);
        menu.set_parent(widget);
        mark_menu_open(widget, &menu);
        self.menu.replace(Some(menu.clone()));
        Some(menu)
    }
}

/// A [`GridCard`]'s artwork sink: paints into the card's own picture and
/// hides its own title, which [`GridCard::clear`] shows again. Named, not
/// looked up by class, so a class renamed cannot stop the picture being
/// reused. Weak: a load keeps it while the poster comes.
struct CardArt {
    tile: gtk::glib::WeakRef<gtk::Overlay>,
    picture: gtk::glib::WeakRef<gtk::Picture>,
    title: gtk::glib::WeakRef<gtk::Label>,
}

impl ArtSink for CardArt {
    fn paint(&self, texture: &gtk::gdk::Texture) -> bool {
        let (Some(tile), Some(picture), Some(title)) = (
            self.tile.upgrade(),
            self.picture.upgrade(),
            self.title.upgrade(),
        ) else {
            return false;
        };
        picture.set_paintable(Some(&crate::artwork::Unsized::new(texture)));
        picture.set_visible(true);
        // On the overlay, the placeholder's parent: `.tile-painted > .tile`
        // clears its colour at the corners round the picture.
        tile.add_css_class(crate::artwork::PAINTED);
        title.set_visible(false);
        true
    }
}

impl Default for GridCard {
    fn default() -> Self {
        Self::new()
    }
}

impl GridCard {
    /// A card showing the blank, until filled.
    pub fn new() -> Self {
        let (shape, size) = ("portrait", PORTRAIT);
        let hue = TILE_HUES[0];
        let tile = tile_parts(shape, hue, size);
        let picture = crate::artwork::tile_picture(size.0, size.1);
        picture.set_visible(false);
        // Under the title and the badges, as the picture that replaced the
        // placeholder was.
        tile.overlay.add_overlay(&picture);
        tile.overlay.add_overlay(&tile.title);
        let watched = watched_badge();
        watched.set_visible(false);
        tile.overlay.add_overlay(&watched);
        let caption = caption_label("", &["card-caption"]);
        let caption_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        caption_box.append(&caption);
        // Held by the button's handlers too: the card works on without its
        // `GridCard`. The menu it holds keeps no hold on the button. Its
        // first item's artwork is wanted, as each one's is after `clear`.
        let filled = Rc::new(Filled::default());
        filled.wanted.replace(Arc::new(AtomicBool::new(true)));
        let button = card_button(&tile.overlay, &caption_box, size.0);
        {
            let filled = filled.clone();
            button.connect_clicked(move |_| {
                // Taken out first: opening may fill this card again.
                let item = filled.item.borrow().clone();
                let open = filled.open.borrow().clone();
                if let (Some(item), Some(open)) = (item, open) {
                    open(item);
                }
            });
        }
        {
            let filled = filled.clone();
            menu_gestures(button.upcast_ref(), move |widget| filled.menu(widget));
        }
        // The menu is the card's child, and goes when the card does.
        {
            let filled = filled.clone();
            button.connect_destroy(move |_| filled.forget());
        }
        button.set_visible(false);
        let blank = blank_card();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&blank);
        root.append(&button);
        let art = Sink::new(CardArt {
            tile: tile.overlay.downgrade(),
            picture: picture.downgrade(),
            title: tile.title.downgrade(),
        });
        Self {
            root,
            blank,
            button,
            tile: tile.overlay,
            background: tile.background,
            picture,
            title: tile.title,
            art,
            caption,
            watched,
            server: RefCell::default(),
            look: std::cell::Cell::new((shape, hue)),
            filled,
        }
    }

    /// What the grid holds.
    pub fn widget(&self) -> &gtk::Widget {
        self.root.upcast_ref()
    }

    /// The card itself, while it shows an item: what nears the screen.
    pub fn card(&self) -> &gtk::Widget {
        self.button.upcast_ref()
    }

    /// Shows `item`, or the blank for an item not loaded (`None`), in
    /// place of what the card showed. A paired server's badge only with
    /// `servers`: a meta library's grid in Federated or All mixes servers,
    /// any other is one server's, and its page says which.
    /// GTK builds a grid's cards some 30 rows deep, most of them off the
    /// screen: the artwork is handed back, to ask for once the card nears
    /// it, unless it was decoded before.
    pub fn fill(&self, item: Option<&Item>, cards: &Cards, servers: bool) -> Option<LaterArt> {
        // Filled again in place (a page came, another list) without an
        // unbind between: the item before goes first.
        self.clear();
        let Some(item) = item else {
            crate::perf::count(|c| c.placeholders += 1);
            self.button.set_visible(false);
            self.blank.set_visible(true);
            return None;
        };
        crate::perf::count(|c| c.cards += 1);
        let facts = Facts::of(item);
        let (shape, size) = shape_of(item);
        self.set_look(shape, hue_of(item.id()), size);
        self.title.set_label(&facts.title);
        self.caption.set_label(&facts.title);
        self.watched
            .set_visible(facts.playback.is_some_and(|p| p.watched));
        let server = servers.then(|| cards.servers.of(item.id())).flatten();
        self.set_server(server);
        self.filled.item.replace(Some(item.clone()));
        self.filled.open.replace(Some(cards.open.clone()));
        self.filled.enqueue.replace(cards.enqueue.clone());
        self.filled.add.replace(cards.add_to_playlist.clone());
        self.blank.set_visible(false);
        self.button.set_visible(true);
        if crate::perf::experiments().no_art {
            return None;
        }
        cards.art_later(
            &self.art,
            facts.artwork,
            &[ArtworkKind::Poster],
            ArtworkSize::Small,
            &self.filled.wanted.borrow(),
        )
    }

    /// The item shown no more (GTK unbound it, or another fills the card):
    /// its click, its menu and its artwork go, and artwork still on its way
    /// is not drawn. Nothing to do for a card that shows no item, cleared
    /// already or the blank: only an item's fill hands artwork out.
    pub fn clear(&self) {
        if self.filled.item.borrow().is_none() {
            return;
        }
        self.filled.forget();
        self.filled.wanted.replace(Arc::new(AtomicBool::new(true)));
        // What `CardArt::paint` did, undone on the same widgets.
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.picture.set_visible(false);
        self.tile.remove_css_class(crate::artwork::PAINTED);
        self.title.set_visible(true);
    }

    /// The tile's shape, hue and size, changed only where they differ:
    /// each class changed restyles the tile.
    fn set_look(&self, shape: &'static str, hue: &'static str, (width, height): (i32, i32)) {
        let (was_shape, was_hue) = self.look.replace((shape, hue));
        if was_shape != shape {
            for widget in [
                self.tile.upcast_ref::<gtk::Widget>(),
                self.background.upcast_ref(),
            ] {
                widget.remove_css_class(was_shape);
                widget.add_css_class(shape);
            }
            for widget in [
                self.background.upcast_ref::<gtk::Widget>(),
                self.picture.upcast_ref(),
            ] {
                widget.set_size_request(width, height);
            }
            self.button.set_width_request(width);
        }
        if was_hue != hue {
            self.background.remove_css_class(was_hue);
            self.background.add_css_class(hue);
        }
    }

    /// The badge for `server`'s item, or none.
    fn set_server(&self, server: Option<spoolframe_linux_core::backend::LibraryServer>) {
        let mut shown = self.server.borrow_mut();
        if shown.as_ref().map(|(s, _)| s) == server.as_ref() {
            return;
        }
        if let Some((_, badge)) = shown.take() {
            self.tile.remove_overlay(&badge);
        }
        if let Some(server) = server {
            let badge = crate::federation_view::badge(&server, true);
            self.tile.add_overlay(&badge);
            *shown = Some((server, badge));
        }
    }
}

/// A line under a tile, cut short to the tile's width: a label asks for
/// its whole text's width otherwise, and a long title widened the card
/// and stretched its picture.
pub fn caption_label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(1)
        .css_classes(classes)
        .build()
}

/// How many blank tiles a loading row shows: more than fit, so its end
/// is not seen.
const LOADING_TILES: usize = 10;

/// A page's rows while it loads: each heading over blank tiles that
/// pulse, so the page is seen to be coming rather than empty. Their
/// accessible label says so. Replaced whole by the loaded rows.
pub fn loading_rows(titles: &[&str]) -> Vec<gtk::Box> {
    titles
        .iter()
        .map(|title| {
            let row = row(title, (0..LOADING_TILES).map(|_| placeholder_card()));
            row.add_css_class("loading-row");
            row.update_property(&[gtk::accessible::Property::Label(&format!(
                "{title}, loading"
            ))]);
            row
        })
        .collect()
}

/// A poster-sized blank for an item whose page has not loaded yet.
pub fn placeholder_card() -> gtk::Widget {
    crate::perf::count(|c| c.placeholders += 1);
    blank_card()
}

/// [`placeholder_card`], not counted: a [`GridCard`] makes its one blank
/// once and counts each time it shows it.
fn blank_card() -> gtk::Widget {
    let tile = gtk::Box::builder()
        .width_request(PORTRAIT.0)
        .height_request(PORTRAIT.1)
        .css_classes(["tile", "tile-placeholder"])
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.append(&tile);
    // The caption's height, so rows do not jump when the page arrives.
    body.append(&gtk::Box::builder().height_request(38).build());
    body.upcast()
}

/// A clickable card: a tile over a caption.
pub(crate) fn card(
    item: &Item,
    tile: &gtk::Overlay,
    caption: &gtk::Box,
    width: i32,
    open: &Open,
) -> gtk::Widget {
    let button = card_button(tile, caption, width);
    let (item, open) = (item.clone(), open.clone());
    button.connect_clicked(move |_| open(item.clone()));
    button.upcast()
}

/// A card's button, over a tile and a caption, that does nothing yet.
fn card_button(tile: &gtk::Overlay, caption: &gtk::Box, width: i32) -> gtk::Button {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.append(tile);
    body.append(caption);
    gtk::Button::builder()
        .child(&body)
        .width_request(width)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Start)
        // Every card lifts on hover: Continue watching, posters in rows
        // and in library grids alike.
        .css_classes(["card-button", "flat", "lift"])
        .build()
}

/// A Continue watching card's menu: mark watched, or reset the progress;
/// below a rule, in red, out of Continue watching (progress kept).
fn card_menu(
    card: &gtk::Widget,
    item: &Item,
    shelf: Shelf,
    set_watched: &Rc<dyn Fn(MediaId, bool)>,
    hide: &Rc<dyn Fn(Item, Shelf)>,
    open: &Open,
    add: Option<&AddToPlaylist>,
) {
    let watch = |label, icon, watched| {
        let (id, set_watched) = (item.id().clone(), set_watched.clone());
        MenuEntry::new(label, icon, move || set_watched(id.clone(), watched))
    };
    let remove = {
        let (item, hide) = (item.clone(), hide.clone());
        MenuEntry {
            destructive: true,
            ..MenuEntry::new(
                format!("Remove from {}", shelf.name()),
                crate::icons::REMOVE,
                move || hide(item.clone(), shelf),
            )
        }
    };
    let mut groups = vec![vec![
        watch("Mark as watched", crate::icons::WATCHED, true),
        watch("Reset watch progress", crate::icons::BACK_10, false),
    ]];
    if let Item::Episode(episode) = item {
        groups.push(go_to_entries(episode, open));
    }
    groups.extend(add_entry(item, add).map(|e| vec![e]));
    groups.push(vec![remove]);
    let popover = menu_popover(groups);
    context_menu(card, &popover);
}

/// One row of a menu built by [`menu_popover`].
pub struct MenuEntry {
    pub label: String,
    pub icon: &'static str,
    /// Drawn in red.
    pub destructive: bool,
    pub run: Rc<dyn Fn()>,
}

impl MenuEntry {
    pub fn new(label: impl Into<String>, icon: &'static str, run: impl Fn() + 'static) -> Self {
        Self {
            label: label.into(),
            icon,
            destructive: false,
            run: Rc::new(run),
        }
    }
}

/// An episode's show, as an item to open: its page loads the rest.
pub fn show_of(episode: &Episode) -> Item {
    Item::Show(Show {
        id: episode.show_id.clone(),
        title: episode.show_title.clone().unwrap_or_default(),
        year: None,
        summary: None,
        artwork: Vec::new(),
        content_rating: None,
        genres: Vec::new(),
        season_count: None,
        cast: Vec::new(),
        last_aired: None,
        merge: Default::default(),
    })
}

/// An episode's season, as an item to open: the show's page, on its tab.
pub fn season_of(episode: &Episode) -> Item {
    Item::Season(Season {
        id: episode.season_id.clone(),
        show_id: episode.show_id.clone(),
        show_title: episode.show_title.clone(),
        season: episode.season,
        title: season_name(episode.season),
        artwork: Vec::new(),
    })
}

/// "Season 2", or "Specials" for season 0.
pub fn season_name(season: u32) -> String {
    match season {
        0 => "Specials".to_owned(),
        n => format!("Season {n}"),
    }
}

/// "Go to show" and "Go to Season N", for an episode's menu anywhere but
/// its own show's page.
pub fn go_to_entries(episode: &Episode, open: &Open) -> Vec<MenuEntry> {
    let (show, season) = (show_of(episode), season_of(episode));
    let (open_show, open_season) = (open.clone(), open.clone());
    vec![
        MenuEntry::new("Go to show", crate::icons::SHOWS, move || {
            open_show(show.clone())
        }),
        MenuEntry::new(
            format!("Go to {}", season_name(episode.season)),
            crate::icons::SEASON,
            move || open_season(season.clone()),
        ),
    ]
}

/// A track's artist, as an item to open: their page loads the rest.
pub fn artist_of(track: &Track) -> Item {
    Item::Artist(Artist {
        id: track.artist_id.clone(),
        name: String::new(),
        summary: None,
        artwork: Vec::new(),
        merge: Default::default(),
    })
}

/// A track's album, as an item to open: its page loads the rest.
pub fn album_of(track: &Track) -> Item {
    Item::Album(Album {
        id: track.album_id.clone(),
        artist_id: track.artist_id.clone(),
        artist_name: None,
        title: String::new(),
        year: None,
        artwork: Vec::new(),
        track_count: None,
        merge: Default::default(),
    })
}

/// "Go to artist", and "Go to album" unless on the album's own page.
pub fn track_go_to_entries(track: &Track, open: &Open, with_album: bool) -> Vec<MenuEntry> {
    let artist = artist_of(track);
    let open_artist = open.clone();
    let mut entries = vec![MenuEntry::new(
        "Go to artist",
        crate::icons::ARTIST,
        move || open_artist(artist.clone()),
    )];
    if with_album {
        let (album, open_album) = (album_of(track), open.clone());
        entries.push(MenuEntry::new(
            "Go to album",
            crate::icons::ALBUM,
            move || open_album(album.clone()),
        ));
    }
    entries
}

/// Shared track actions for album and playlist rows.
pub fn track_menu_entries(
    track: &Track,
    open: &Open,
    with_album: bool,
    enqueue: Option<Rc<dyn Fn(Enqueue)>>,
    add: Option<&AddToPlaylist>,
) -> Vec<Vec<MenuEntry>> {
    let mut groups = Vec::new();
    if let Some(enqueue) = enqueue {
        groups.push(enqueue_entries(move |at| enqueue(at)));
    }
    groups.push(track_go_to_entries(track, open, with_album));
    groups.extend(add_entry(&Item::Track(track.clone()), add).map(|entry| vec![entry]));
    groups
}

/// "Play next" and "Add to queue", calling `run` with where.
pub fn enqueue_entries(run: impl Fn(Enqueue) + 'static) -> Vec<MenuEntry> {
    let run = Rc::new(run);
    let entry = |label, icon, at| {
        let run = run.clone();
        MenuEntry::new(label, icon, move || run(at))
    };
    vec![
        entry("Play next", crate::icons::PLAY_NEXT, Enqueue::Next),
        entry("Add to queue", crate::icons::ADD_TO_QUEUE, Enqueue::Last),
    ]
}

/// A menu of icon-and-label rows, in groups with a rule between them, as
/// designed: GTK's own menu drops the icon of any item that has a label.
/// A row closes the menu, then runs.
pub fn menu_popover(groups: Vec<Vec<MenuEntry>>) -> gtk::Popover {
    let rows = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    let popover = gtk::Popover::builder()
        .child(&rows)
        .has_arrow(false)
        .halign(gtk::Align::Start)
        .css_classes(["card-menu"])
        .build();
    for (n, group) in groups.into_iter().enumerate() {
        if n > 0 {
            rows.append(
                &gtk::Separator::builder()
                    .margin_top(4)
                    .margin_bottom(4)
                    .build(),
            );
        }
        for entry in group {
            let row = gtk::Button::builder()
                .child(
                    &adw::ButtonContent::builder()
                        .icon_name(entry.icon)
                        .label(&entry.label)
                        .halign(gtk::Align::Start)
                        .build(),
                )
                .css_classes(["flat", "card-menu-item"])
                .build();
            if entry.destructive {
                row.add_css_class("destructive");
            }
            let (run, popover) = (entry.run, popover.downgrade());
            row.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
                run();
            });
            rows.append(&row);
        }
    }
    popover
}

/// A "⋯" button that opens `popover`.
pub fn menu_button(popover: &gtk::Popover, tooltip: &str) -> gtk::MenuButton {
    popover.set_halign(gtk::Align::Fill);
    gtk::MenuButton::builder()
        .icon_name(crate::icons::MORE)
        .tooltip_text(tooltip)
        .popover(popover)
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build()
}

/// Opens `popover` at the pointer on a right-click or a long press on
/// `widget`. While it shows, the widget keeps its hover look (a card stays
/// lifted).
pub fn context_menu(widget: &gtk::Widget, popover: &gtk::Popover) {
    attach_menu(widget, popover);
    let popover = popover.clone();
    menu_gestures(widget, move |_| Some(popover.clone()));
}

/// [`context_menu`] with the popover built by `build` when it is first
/// opened: each row of a long list need not make one it may never show.
pub fn lazy_context_menu(widget: &gtk::Widget, build: impl Fn() -> gtk::Popover + 'static) {
    let built: RefCell<Option<gtk::Popover>> = RefCell::default();
    menu_gestures(widget, move |widget| {
        let mut built = built.borrow_mut();
        let popover = built.get_or_insert_with(|| {
            let popover = build();
            attach_menu(widget, &popover);
            popover
        });
        Some(popover.clone())
    });
}

/// `popover` as `widget`'s menu: its child, marking it while open.
fn attach_menu(widget: &gtk::Widget, popover: &gtk::Popover) {
    popover.set_parent(widget);
    mark_menu_open(widget, popover);
    // The popover is the widget's child, and goes when the widget does.
    {
        let popover = popover.clone();
        widget.connect_destroy(move |_| popover.unparent());
    }
}

/// Marks `widget` while its menu `popover` shows: a card stays lifted.
fn mark_menu_open(widget: &gtk::Widget, popover: &gtk::Popover) {
    let widget = widget.downgrade();
    popover.connect_visible_notify(move |popover| {
        if let Some(widget) = widget.upgrade() {
            if popover.is_visible() {
                widget.add_css_class("menu-open");
            } else {
                widget.remove_css_class("menu-open");
            }
        }
    });
}

/// Opens the popover `menu` gives for `widget` where it is right-clicked
/// or long-pressed. A right-click with no menu to open is left to others.
fn menu_gestures(
    widget: &gtk::Widget,
    menu: impl Fn(&gtk::Widget) -> Option<gtk::Popover> + 'static,
) {
    let open_at = {
        let (widget, menu) = (widget.downgrade(), Rc::new(menu));
        move |x: f64, y: f64| -> bool {
            let Some(popover) = widget.upgrade().and_then(|widget| menu(&widget)) else {
                return false;
            };
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            popover.popup();
            true
        }
    };
    let right_click = gtk::GestureClick::builder().button(3).build();
    {
        let open_at = open_at.clone();
        right_click.connect_pressed(move |gesture, _, x, y| {
            if open_at(x, y) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
    }
    widget.add_controller(right_click);
    let long_press = gtk::GestureLongPress::builder().touch_only(true).build();
    long_press.connect_pressed(move |_, x, y| {
        open_at(x, y);
    });
    widget.add_controller(long_press);
}

/// A placeholder tile in a hue picked from the item's ID, so an item keeps
/// its colour from one screen to the next.
pub fn tile(id: &MediaId, title: &str, shape: &str, size: (i32, i32)) -> gtk::Overlay {
    let parts = tile_parts(shape, hue_of(id), size);
    parts.title.set_label(title);
    parts.overlay.add_overlay(&parts.title);
    parts.overlay
}

/// A [`tile`]'s widgets, its title not yet laid over it.
struct TileParts {
    overlay: gtk::Overlay,
    background: gtk::Box,
    title: gtk::Label,
}

/// A tile's placeholder in `hue` under an untitled title label: what
/// [`tile`] makes, and a [`GridCard`] makes once and fills again.
fn tile_parts(shape: &str, hue: &str, (width, height): (i32, i32)) -> TileParts {
    let background = gtk::Box::builder()
        .width_request(width)
        .height_request(height)
        .css_classes(["tile", shape, hue])
        .build();
    let label = gtk::Label::builder()
        .wrap(true)
        .xalign(0.0)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::End)
        .css_classes(["tile-title"])
        .build();
    // The title's inset: 14 px on wide tiles, 12 on posters and squares.
    let inset = if shape == "landscape" { 14 } else { 12 };
    label.set_margin_start(inset);
    label.set_margin_end(inset);
    label.set_margin_bottom(inset);
    let overlay = gtk::Overlay::builder()
        .child(&background)
        .css_classes([shape])
        .overflow(gtk::Overflow::Hidden)
        .build();
    TileParts {
        overlay,
        background,
        title: label,
    }
}

/// What a card shows of an item.
pub struct Facts<'a> {
    pub title: String,
    /// The year, or "S2 · E4" for an episode.
    pub detail: Option<String>,
    pub playback: Option<&'a PlaybackState>,
    pub length: Option<std::time::Duration>,
    pub artwork: &'a [Artwork],
    /// For an episode, its show-relative label for captions.
    episode: Option<String>,
    /// The show an episode or season belongs to, the artist of an album.
    pub parent: Option<String>,
}

impl<'a> Facts<'a> {
    pub fn of(item: &'a Item) -> Self {
        let year = |y: Option<u16>| y.map(|y| y.to_string());
        let plain = |title: &str, detail, artwork| Facts {
            title: title.to_owned(),
            detail,
            playback: None,
            length: None,
            artwork,
            episode: None,
            parent: None,
        };
        match item {
            Item::Movie(m) => Facts {
                playback: Some(&m.playback),
                length: m.duration,
                ..plain(&m.title, year(m.year), &m.artwork)
            },
            Item::Episode(e) => Facts {
                playback: Some(&e.playback),
                length: e.duration,
                episode: Some(format!("S{} · E{} · {}", e.season, e.episode, e.title)),
                parent: e.show_title.clone(),
                ..plain(
                    &e.title,
                    Some(joined(&[
                        e.show_title.clone(),
                        Some(format!("S{} · E{}", e.season, e.episode)),
                    ])),
                    &e.artwork,
                )
            },
            Item::Show(s) => plain(&s.title, year(s.year), &s.artwork),
            Item::Season(s) => Facts {
                parent: s.show_title.clone(),
                ..plain(&s.title, s.show_title.clone(), &s.artwork)
            },
            Item::Artist(a) => plain(&a.name, None, &a.artwork),
            Item::Album(a) => Facts {
                parent: a.artist_name.clone(),
                ..plain(
                    &a.title,
                    Some(joined(&[a.artist_name.clone(), year(a.year)])).filter(|d| !d.is_empty()),
                    &a.artwork,
                )
            },
            // Whose it is, "Adele · 25", as the search board has it; the
            // number only where the server says neither.
            Item::Track(t) => Facts {
                parent: t.artist_name.clone(),
                ..plain(
                    &t.title,
                    Some(joined(&[t.artist_name.clone(), t.album_title.clone()]))
                        .filter(|d| !d.is_empty())
                        .or_else(|| t.track.map(|n| format!("Track {n}"))),
                    &t.artwork,
                )
            },
        }
    }

    /// Where playback stopped, for an item started and not finished.
    pub fn position(&self) -> Option<std::time::Duration> {
        self.playback
            .filter(|p| !p.watched)
            .and_then(|p| p.position)
    }

    /// Which episode, "S2 · E4 · Woe's Hollow", for the line under an
    /// episode's show; `None` when the caption already says it (no show
    /// name) or the item is no episode.
    pub fn episode_line(&self) -> Option<&str> {
        self.parent.as_ref().and(self.episode.as_deref())
    }

    /// What a landscape card says first: the show for an episode (its
    /// episode label goes under it), otherwise the title.
    pub fn caption(&self) -> String {
        if let Some(parent) = self.parent.as_ref().filter(|_| self.episode.is_some()) {
            return parent.clone();
        }
        self.episode.clone().unwrap_or_else(|| self.title.clone())
    }
}

/// The parts that are there, joined with " · ".
fn joined(parts: &[Option<String>]) -> String {
    parts
        .iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// A track's artist: its own, else its album's (P1-23's queue can mix
/// albums, and a track played from search has no album with it).
pub fn track_artist(item: &Item, album: Option<&Album>) -> Option<String> {
    match item {
        Item::Track(t) => t
            .artist_name
            .clone()
            .or_else(|| album.and_then(|a| a.artist_name.clone())),
        _ => None,
    }
}

/// A track's album title: its own, else the album's played from.
pub fn track_album(item: &Item, album: Option<&Album>) -> Option<String> {
    match item {
        Item::Track(t) => t
            .album_title
            .clone()
            .or_else(|| album.map(|a| a.title.clone())),
        _ => None,
    }
}

/// The cover for what plays, and the id it is kept under: its album's,
/// else a track's own (the album cover the server gives with it).
pub fn cover_of<'a>(item: &'a Item, album: Option<&'a Album>) -> (MediaId, &'a [Artwork]) {
    let own: &[Artwork] = match item {
        Item::Track(t) => &t.artwork,
        _ => &[],
    };
    let id = match (album, item) {
        (Some(album), _) => album.id.clone(),
        (None, Item::Track(t)) => t.album_id.clone(),
        (None, other) => other.id().clone(),
    };
    let artwork = album
        .map(|a| a.artwork.as_slice())
        .filter(|a| !a.is_empty())
        .unwrap_or(own);
    (id, artwork)
}

/// A page under `header`, with `above` (a banner, a heading, tabs) between
/// the two. Only the header is a top bar: libadwaita shrinks a header that
/// shares the top bar and pads it by 3 px, which this sheet's own header
/// colour shows as a dark band above it.
pub fn toolbar(
    header: &adw::HeaderBar,
    above: &[&gtk::Widget],
    content: &impl IsA<gtk::Widget>,
) -> adw::ToolbarView {
    let view = adw::ToolbarView::new();
    view.add_top_bar(header);
    if above.is_empty() {
        view.set_content(Some(content));
    } else {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for widget in above {
            column.append(*widget);
        }
        column.append(content);
        view.set_content(Some(&column));
    }
    view
}

#[cfg(test)]
mod tests {
    use spoolframe_types::{Episode, MediaId, MediaKind, Namespace, PlaybackState};

    use super::*;

    fn id(kind: MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    fn episode(show_title: Option<&str>) -> Item {
        Item::Episode(Episode {
            id: id(MediaKind::Episode, "3"),
            show_id: id(MediaKind::Show, "1"),
            show_title: show_title.map(Into::into),
            season_id: id(MediaKind::Season, "2"),
            season: 1,
            episode: 4,
            title: "Seven".into(),
            summary: None,
            duration: None,
            artwork: Vec::new(),
            playback: PlaybackState::default(),
            content_rating: None,
            year: None,
            air_date: None,
            cast: Vec::new(),
            merge: Default::default(),
        })
    }

    fn has_class(widget: &gtk::Widget, class: &str) -> bool {
        crate::ui_test::find(widget, |w| w.has_css_class(class)).is_some()
    }

    fn has_popover(widget: &gtk::Widget) -> bool {
        crate::ui_test::find(widget, |w| w.is::<gtk::Popover>()).is_some()
    }

    /// A library grid's card filled with `item`.
    fn grid_card(item: &Item, cards: &Cards, servers: bool) -> gtk::Widget {
        let card = GridCard::new();
        card.fill(Some(item), cards, servers);
        card.widget().clone()
    }

    /// A page loading shows its rows' shape, blank tiles that pulse, not
    /// an empty page.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_loading_page_shows_rows_of_blank_tiles() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let rows = loading_rows(&["Continue watching", "Recently added"]);
        assert!(
            rows.len() == 2
                && rows.iter().all(|r| r.has_css_class("loading-row")
                    && has_class(r.upcast_ref(), "tile-placeholder"))
        );
    }

    /// A grid builds a few hundred cards: a card's menu is made only when
    /// it is first opened, not with the card.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_card_has_no_menu_made_until_it_is_opened() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let cards = Cards {
            open: std::rc::Rc::new(|_| {}),
            art: None,
            set_watched: None,
            hide: None,
            enqueue: None,
            open_person: None,
            add_to_playlist: Some(std::rc::Rc::new(|_| {})),
            hearts: None,
            servers: Default::default(),
            shows: Default::default(),
        };
        let film = spoolframe_linux_core::mock::movie("12", "Fargo");
        assert!(!has_popover(&grid_card(&film, &cards, false)));
    }

    /// A grid card paints its poster into the picture it holds, found by
    /// name, not by class: with the class gone it is still the one drawn,
    /// and `clear` hides it again.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_grid_card_paints_its_own_picture_whatever_its_class() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let session = spoolframe_linux_core::mock::playback::MockPlayback::new(None, []);
        let cards = Cards {
            open: std::rc::Rc::new(|_| {}),
            art: Some(crate::artwork::Art::new(
                Arc::new(session),
                spoolframe_linux_core::backend::ServerKey("own-picture".into()),
                None,
            )),
            set_watched: None,
            hide: None,
            enqueue: None,
            open_person: None,
            add_to_playlist: None,
            hearts: None,
            servers: Default::default(),
            shows: Default::default(),
        };
        let Item::Movie(mut film) = spoolframe_linux_core::mock::movie("12", "Fargo") else {
            unreachable!("a movie");
        };
        film.artwork = vec![Artwork {
            id: spoolframe_types::ArtworkId::new(Namespace::Preview, "own-picture").unwrap(),
            kind: ArtworkKind::Poster,
        }];
        let card = GridCard::new();
        card.picture.remove_css_class("tile-image");
        let before = crate::perf::counts();
        let later = card.fill(Some(&Item::Movie(film)), &cards, false);
        if let Some(later) = later {
            later();
        }
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || {
            crate::perf::counts().since(before).art_painted > 0
        });
        let painted = card.picture.is_visible()
            && card.picture.paintable().is_some()
            && !card.title.is_visible()
            && card.tile.has_css_class(crate::artwork::PAINTED);
        card.clear();
        let cleared = !card.picture.is_visible()
            && card.picture.paintable().is_none()
            && card.title.is_visible()
            && !card.tile.has_css_class(crate::artwork::PAINTED);
        assert_eq!((painted, cleared), (true, true));
    }

    /// A meta library's grid past Home mixes servers: a paired server's
    /// item is badged there, and not in any other grid.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_grid_card_badges_a_paired_item_only_when_servers_mix() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let cards = Cards {
            open: std::rc::Rc::new(|_| {}),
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
        let plex = spoolframe_types::LibraryId::new(Namespace::Plex, "1").unwrap();
        let bob = spoolframe_types::ServerId::parse("bobbobbobbobbobb").unwrap();
        cards.servers.learn(&[spoolframe_types::Library {
            id: spoolframe_types::LibraryId::federated(&bob, &plex),
            title: "Movies".into(),
            kind: spoolframe_types::LibraryKind::Movies,
            server: Some(spoolframe_linux_core::backend::LibraryServer {
                server_id: bob.clone(),
                name: "Bob's Media".into(),
                online: true,
            }),
            sources: Vec::new(),
        }]);
        let Item::Movie(mut film) = spoolframe_linux_core::mock::movie("12", "Fargo") else {
            unreachable!("a movie");
        };
        film.id = MediaId::federated(&bob, &id(MediaKind::Movie, "12"));
        let item = Item::Movie(film);
        assert!(has_class(&grid_card(&item, &cards, true), "server-badge"));
        assert!(!has_class(&grid_card(&item, &cards, false), "server-badge"));
    }

    #[test]
    fn an_episode_card_leads_with_its_show() {
        let item = episode(Some("12 Monkeys"));
        assert_eq!(Facts::of(&item).caption(), "12 Monkeys");
    }

    #[test]
    fn under_its_show_an_episode_says_which_one_it_is() {
        let item = episode(Some("12 Monkeys"));
        assert_eq!(Facts::of(&item).episode_line(), Some("S1 · E4 · Seven"));
    }

    #[test]
    fn an_episode_without_a_show_name_says_it_once() {
        let item = episode(None);
        assert_eq!(Facts::of(&item).episode_line(), None);
    }

    #[test]
    fn an_episode_without_a_show_name_leads_with_its_label() {
        let item = episode(None);
        assert_eq!(Facts::of(&item).caption(), "S1 · E4 · Seven");
    }

    fn track(artist: Option<&str>, album: Option<&str>) -> Item {
        Item::Track(Track {
            id: id(MediaKind::Track, "7"),
            album_id: id(MediaKind::Album, "5"),
            artist_id: id(MediaKind::Artist, "4"),
            title: "Can I Get It".into(),
            track: Some(6),
            disc: None,
            duration: None,
            playback: PlaybackState::default(),
            codec: None,
            bit_depth: None,
            sample_rate: None,
            album_track_count: None,
            artist_name: artist.map(Into::into),
            album_title: album.map(Into::into),
            artwork: Vec::new(),
            merge: Default::default(),
        })
    }

    #[test]
    fn a_track_says_whose_it_is() {
        assert_eq!(
            Facts::of(&track(Some("Adele"), Some("30")))
                .detail
                .as_deref(),
            Some("Adele · 30")
        );
    }

    #[test]
    fn a_track_the_server_says_nothing_about_shows_its_number() {
        assert_eq!(
            Facts::of(&track(None, None)).detail.as_deref(),
            Some("Track 6")
        );
    }

    #[test]
    fn a_tracks_own_artist_wins_over_the_album_played_from() {
        assert_eq!(
            track_artist(&track(Some("Adele"), None), None).as_deref(),
            Some("Adele")
        );
    }

    #[test]
    fn an_episodes_detail_names_its_show() {
        let item = episode(Some("12 Monkeys"));
        assert_eq!(
            Facts::of(&item).detail.as_deref(),
            Some("12 Monkeys · S1 · E4")
        );
    }

    /// A banner and a heading over the page leave the header its full
    /// height at the top edge, with no band above it.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_header_with_bars_under_it_keeps_the_top_edge() {
        gtk::init().unwrap();
        adw::init().unwrap();
        let header = adw::HeaderBar::new();
        let banner = adw::Banner::new("Reconnecting");
        banner.set_use_markup(false);
        banner.set_revealed(true);
        let heading = gtk::Label::new(Some("Music"));
        let view = toolbar(
            &header,
            &[banner.upcast_ref(), heading.upcast_ref()],
            &gtk::ScrolledWindow::new(),
        );
        let window = gtk::Window::builder()
            .child(&view)
            .default_width(800)
            .default_height(600)
            .build();
        window.present();
        let context = gtk::glib::MainContext::default();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while std::time::Instant::now() < until {
            context.iteration(false);
        }
        let bounds = header.compute_bounds(&view).unwrap();
        window.close();
        assert_eq!(bounds.y(), 0.0);
    }

    #[test]
    fn without_playlists_no_menu_offers_to_add_to_one() {
        assert!(add_entry(&episode(Some("Andor")), None).is_none());
    }

    #[test]
    fn with_playlists_an_episode_and_its_season_offer_to_add_themselves() {
        let asked = Rc::new(std::cell::RefCell::new(Vec::new()));
        let add: AddToPlaylist = {
            let asked = asked.clone();
            Rc::new(move |item: Item| asked.borrow_mut().push(item.id().clone()))
        };
        let episode = episode(Some("Andor"));
        let Item::Episode(e) = &episode else {
            unreachable!()
        };
        let season = season_of(e);
        let labels: Vec<String> = [&episode, &season]
            .into_iter()
            .map(|item| {
                let entry = add_entry(item, Some(&add)).unwrap();
                (entry.run)();
                entry.label
            })
            .collect();
        assert_eq!(
            (labels, asked.borrow().clone()),
            (
                vec![
                    "Add to playlist…".to_owned(),
                    "Add Season 1 to a playlist…".to_owned()
                ],
                vec![episode.id().clone(), season.id().clone()]
            )
        );
    }

    #[test]
    fn initials_are_the_capital_first_letters_of_the_first_two_words() {
        let cases = [
            (
                "the first letters of the first two words",
                "Ellen Louise Ripley",
                "EL",
            ),
            ("capitals", "bong joon-ho", "BJ"),
            ("a single name has one initial", "Zendaya", "Z"),
        ];
        for (label, name, expected) in cases {
            assert_eq!(initials(name), expected, "{label}");
        }
    }
}
