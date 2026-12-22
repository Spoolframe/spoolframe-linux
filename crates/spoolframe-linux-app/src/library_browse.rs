//! What a library page's Sort menu and Filters pane say and ask, apart
//! from their widgets: the user's choice for a library, the request it
//! makes, the labels, the chips of an active filter, the badge and the
//! count, the toast on a choice that came back, and what a refused
//! request falls back to.
//!
//! The library says what it can be sorted and filtered by
//! ([`ItemFilterValues`]); what it does not say, or says in a value this
//! build does not know (`Unknown`), is never offered.

use spoolframe_linux_core::backend::{
    BackendError, Counted, DynamicRange, FilterPart, ItemFilter, ItemFilterValues, ItemSort,
    LibraryPage, MetaScope, Resolution, Session, SortKey, WatchedState,
};
use spoolframe_types::{LibraryId, LibraryKind, LibrarySource};

/// Said when the server refuses a sort or filter the library listed: it
/// changed since, and the page shows it all again.
pub const FELL_BACK: &str = "This library's sort and filters changed; showing everything again";

/// What the user chose for one library: its order and what it keeps.
/// Saved per profile ([`crate::saved_choices`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Choice {
    pub sort: ItemSort,
    pub filter: ItemFilter,
    /// A meta library's Spoolframe servers picked past Home. The filter
    /// has no server part: they are this app's, kept beside it and asked
    /// as their sources ([`Choice::request_in`]). Left out of the saved
    /// choice when none is picked, so it reads as it did before.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "servers_known"
    )]
    pub servers: Vec<Server>,
}

/// The servers saved, each this build can read: one saved some other way
/// (by its name, as a build before this one did) is dropped, not the
/// library's whole choice with it.
fn servers_known<'de, D: serde::Deserializer<'de>>(saved: D) -> Result<Vec<Server>, D::Error> {
    let saved: Vec<serde_json::Value> = serde::Deserialize::deserialize(saved)?;
    Ok(saved
        .into_iter()
        .filter_map(|s| serde_json::from_value(s).ok())
        .collect())
}

/// A Spoolframe server a meta library's sources are on: this one, or a
/// paired one by its server id. Not the Plex server a source names
/// (`LibrarySource::server`): this server's own sources can be on several.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Server {
    Home,
    Paired(String),
}

impl Server {
    /// The server `source` is on: a paired one's id is `fed:<origin>:…`,
    /// any other is this server's own.
    pub fn of(source: &LibraryId) -> Self {
        source
            .origin()
            .map_or(Server::Home, |origin| Server::Paired(origin.into()))
    }
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            sort: ItemSort::DEFAULT,
            filter: ItemFilter::default(),
            servers: Vec::new(),
        }
    }
}

/// A sorted or filtered request, in `items_sorted`'s terms: the default
/// order and an empty filter are left out, as the server's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub sort: Option<ItemSort>,
    pub filter: Option<ItemFilter>,
}

impl Choice {
    /// The request it makes, with the library's `values` (its list of
    /// sources); `None` for the library as `items` gives it, which keeps
    /// its pages cached. Servers picked with no source are asked as every
    /// source `values` lists on them, so without `values` there is no
    /// request for them; sources picked are already on the servers picked
    /// ([`Choice::keep_listed`]) and are asked as they are.
    pub fn request_in(&self, values: Option<&ItemFilterValues>) -> Option<Request> {
        let sort = (self.sort != ItemSort::DEFAULT).then_some(self.sort);
        let mut filter = self.filter.clone();
        if !self.servers.is_empty() && filter.sources.is_empty() {
            filter.sources = values?
                .sources
                .iter()
                .filter(|s| self.servers.contains(&Server::of(&s.id)))
                .map(|s| s.id.clone())
                .collect();
        }
        let filter = (!filter.is_empty()).then_some(filter);
        (sort.is_some() || filter.is_some()).then_some(Request { sort, filter })
    }

    /// [`Choice::request_in`] before the library's values come: what a
    /// first page can be asked for early.
    pub fn request(&self) -> Option<Request> {
        self.request_in(None)
    }

    /// A meta library's scope: Home when none is set.
    pub fn scope(&self) -> MetaScope {
        self.filter.scope.unwrap_or_default()
    }

    /// In `scope`. Home is kept as no scope at all, so a library in Home
    /// with nothing else chosen asks as a plain one does. Home has no
    /// Server section, so no server stays picked there.
    pub fn set_scope(&mut self, scope: MetaScope) {
        self.filter.scope = (scope != MetaScope::Home).then_some(scope);
        if scope == MetaScope::Home {
            self.servers.clear();
        }
    }

    /// Whether it keeps fewer than every item; a sort alone does not.
    pub fn filters(&self) -> bool {
        !self.filter.is_empty() || !self.servers.is_empty()
    }

    /// Clear all: every part and server off, back in Home; the sort stays.
    pub fn clear_filters(&mut self) {
        self.filter = ItemFilter::default();
        self.servers.clear();
    }

    /// Whether it keeps items with `value`.
    pub fn has(&self, value: &Value) -> bool {
        let named =
            |names: &[String], name: &str| names.iter().any(|n| n.eq_ignore_ascii_case(name));
        match value {
            Value::Watched(state) => self.filter.watched.contains(state),
            Value::Genre(name) => named(&self.filter.genres, name),
            Value::ContentRating(name) => named(&self.filter.content_ratings, name),
            Value::Resolution(r) => self.filter.resolutions.contains(r),
            Value::DynamicRange(r) => self.filter.dynamic_ranges.contains(r),
            Value::Source(id) => self.filter.sources.contains(id),
            Value::Server(server) => self.servers.contains(server),
        }
    }

    /// Keeps items with `value` too, or no longer.
    pub fn set(&mut self, value: &Value, on: bool) {
        fn toggle<T: PartialEq + Clone>(
            list: &mut Vec<T>,
            value: &T,
            on: bool,
            same: impl Fn(&T, &T) -> bool,
        ) {
            list.retain(|v| !same(v, value));
            if on {
                list.push(value.clone());
            }
        }
        let names = |a: &String, b: &String| a.eq_ignore_ascii_case(b);
        let filter = &mut self.filter;
        match value {
            Value::Watched(s) => toggle(&mut filter.watched, s, on, PartialEq::eq),
            Value::Genre(name) => toggle(&mut filter.genres, name, on, names),
            Value::ContentRating(name) => toggle(&mut filter.content_ratings, name, on, names),
            Value::Resolution(r) => toggle(&mut filter.resolutions, r, on, PartialEq::eq),
            Value::DynamicRange(r) => toggle(&mut filter.dynamic_ranges, r, on, PartialEq::eq),
            Value::Source(id) => toggle(&mut filter.sources, id, on, PartialEq::eq),
            Value::Server(server) => toggle(&mut self.servers, server, on, PartialEq::eq),
        }
    }

    /// Without what `chip` stands for: a source alone, or a whole part.
    pub fn remove(&mut self, chip: &Remove) {
        match chip {
            Remove::Part(part) => self.reset(*part),
            Remove::Value(value) => self.set(value, false),
        }
    }

    /// Without what `values` (the scope's) no longer lists: a source no
    /// longer shared with the person, or gone from the library, would keep
    /// nothing, and so would a server none of its sources is on. Home
    /// has no servers to pick. With servers picked, a source on another
    /// is dropped too: its row is not shown, and it would still filter.
    pub fn keep_listed(&mut self, values: &ItemFilterValues) {
        match self.scope() {
            MetaScope::Home => self.servers.clear(),
            // Federated is the paired servers' alone.
            MetaScope::Federated => self.servers.retain(|s| *s != Server::Home),
            MetaScope::All | MetaScope::Unknown => {}
        }
        self.servers
            .retain(|server| values.sources.iter().any(|s| Server::of(&s.id) == *server));
        let servers = &self.servers;
        self.filter.sources.retain(|id| {
            values
                .sources
                .iter()
                .any(|s| s.id == *id && (servers.is_empty() || servers.contains(&Server::of(id))))
        });
    }

    /// After an edit from `before`, in the scope `values` are of: the
    /// sources picked on a server unpicked go with it, and the rest is
    /// kept to what is listed ([`Choice::keep_listed`]).
    pub fn settle(&mut self, before: &Choice, values: &ItemFilterValues) {
        let unpicked: Vec<&Server> = before
            .servers
            .iter()
            .filter(|s| !self.servers.contains(s))
            .collect();
        self.filter.sources.retain(|id| {
            !values
                .sources
                .iter()
                .any(|s| s.id == *id && unpicked.contains(&&Server::of(id)))
        });
        self.keep_listed(values);
    }

    /// From `from` on, or from any year. A To before it moves up to it, so
    /// the range is never back to front.
    pub fn set_year_from(&mut self, from: Option<u16>) {
        self.filter.year_from = from;
        if let (Some(from), Some(to)) = (from, self.filter.year_to)
            && to < from
        {
            self.filter.year_to = Some(from);
        }
    }

    /// Up to `to`, or to any year. A From after it moves back to it.
    pub fn set_year_to(&mut self, to: Option<u16>) {
        self.filter.year_to = to;
        if let (Some(from), Some(to)) = (self.filter.year_from, to)
            && from > to
        {
            self.filter.year_from = Some(to);
        }
    }

    /// Without `part`: its Reset, and its chip's remove button. The other
    /// parts and the sort stay.
    pub fn reset(&mut self, part: FilterPart) {
        let filter = &mut self.filter;
        match part {
            FilterPart::Watched => filter.watched.clear(),
            FilterPart::Genres => filter.genres.clear(),
            FilterPart::Years => {
                filter.year_from = None;
                filter.year_to = None;
            }
            FilterPart::ContentRatings => filter.content_ratings.clear(),
            FilterPart::Resolutions => filter.resolutions.clear(),
            FilterPart::DynamicRanges => filter.dynamic_ranges.clear(),
            FilterPart::Sources => filter.sources.clear(),
            FilterPart::Scope => filter.scope = None,
            FilterPart::Unknown => {}
        }
    }

    /// Whether the pane's `part` is in use: what shows its Reset.
    pub fn uses(&self, part: Part) -> bool {
        match part {
            Part::Servers => !self.servers.is_empty(),
            Part::Filter(part) => in_use(&self.filter, part),
        }
    }

    /// Without the pane's `part`: its Reset. Unpicking the servers takes
    /// their sources too, once settled ([`Choice::settle`]).
    pub fn clear(&mut self, part: Part) {
        match part {
            Part::Servers => self.servers.clear(),
            Part::Filter(part) => self.reset(part),
        }
    }

    /// The Filters button's badge: [`parts_in_use`], and each server
    /// picked apart, as each has its own chip, as a source does.
    pub fn badge(&self) -> usize {
        parts_in_use(&self.filter) + self.servers.len()
    }

    /// Whether `source`'s row shows in the pane: with servers picked, only
    /// those on them do.
    pub fn shows_source(&self, source: &LibrarySource) -> bool {
        self.servers.is_empty() || self.servers.contains(&Server::of(&source.id))
    }

    /// Whether the Source section shows, of the scope's `sources`: with two
    /// rows or more to pick from, or while a source is picked, as on
    /// Android; one row alone is no choice.
    pub fn shows_sources(&self, sources: &[LibrarySource]) -> bool {
        !self.filter.sources.is_empty()
            || sources.iter().filter(|s| self.shows_source(s)).count() >= 2
    }
}

/// The parts of a filter in the order the pane, the chips and the badge
/// take them: a meta library's Source first.
const PARTS: [FilterPart; 7] = [
    FilterPart::Sources,
    FilterPart::Watched,
    FilterPart::Genres,
    FilterPart::Years,
    FilterPart::ContentRatings,
    FilterPart::Resolutions,
    FilterPart::DynamicRanges,
];

/// Whether `filter` keeps items by `part`: what shows its Reset.
pub fn in_use(filter: &ItemFilter, part: FilterPart) -> bool {
    match part {
        FilterPart::Watched => !filter.watched.is_empty(),
        FilterPart::Genres => !filter.genres.is_empty(),
        FilterPart::Years => filter.year_from.is_some() || filter.year_to.is_some(),
        FilterPart::ContentRatings => !filter.content_ratings.is_empty(),
        FilterPart::Resolutions => !filter.resolutions.is_empty(),
        FilterPart::DynamicRanges => !filter.dynamic_ranges.is_empty(),
        FilterPart::Sources => !filter.sources.is_empty(),
        // Home is where a library opens, so it is no filter.
        FilterPart::Scope => filter.scope.is_some_and(|s| s != MetaScope::Home),
        FilterPart::Unknown => false,
    }
}

/// The Filters button's badge: how many parts are in use, not how many
/// values ("Sci-Fi or Thriller" is one), but each source chosen apart, as
/// each has its own chip.
pub fn parts_in_use(filter: &ItemFilter) -> usize {
    let parts = PARTS
        .iter()
        .filter(|&&part| part != FilterPart::Sources && in_use(filter, part))
        .count();
    parts + filter.sources.len()
}

/// The badge's name for a screen reader: "5 filters in use".
pub fn badge_label(parts: usize) -> String {
    match parts {
        1 => "1 filter in use".to_owned(),
        n => format!("{n} filters in use"),
    }
}

/// What to show for a choice in a library that lists `values`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The library as `items` gives it: nothing chosen, or nothing known of
    /// what the library offers (its values did not load, so it shows no
    /// controls to undo a choice with).
    Plain,
    Sorted(Request),
    /// The library no longer offers it: back to everything.
    Refused(String),
}

pub fn plan(choice: &Choice, values: Option<&ItemFilterValues>) -> Plan {
    let Some(values) = values else {
        return Plan::Plain;
    };
    let Some(request) = choice.request_in(Some(values)) else {
        return Plan::Plain;
    };
    match values.refuses(request.sort.as_ref(), request.filter.as_ref()) {
        Some(why) => Plan::Refused(why),
        None => Plan::Sorted(request),
    }
}

/// A page of `library`, plainly or as `request` orders and keeps it.
pub async fn page(
    session: &dyn Session,
    library: &LibraryId,
    request: Option<&Request>,
    offset: u32,
    limit: u32,
) -> Result<LibraryPage, BackendError> {
    match request {
        None => session.items(library, offset, limit).await,
        Some(request) => {
            session
                .items_sorted(
                    library,
                    offset,
                    limit,
                    request.sort,
                    request.filter.as_ref(),
                )
                .await
        }
    }
}

/// A sorted or filtered library's first page, as the page shows it.
#[derive(Debug)]
pub enum First {
    Items(LibraryPage),
    /// The filter keeps nothing: the empty state, not an empty grid; with
    /// a meta library's sources left out, which may be why.
    Nothing(Vec<LibrarySource>),
    /// The server refused it although the library listed it: it changed.
    Refused,
    Failed(BackendError),
}

/// Fetches the first page of `library` as `request` asks.
pub async fn first(
    session: &dyn Session,
    library: &LibraryId,
    request: &Request,
    limit: u32,
) -> First {
    match page(session, library, Some(request), 0, limit).await {
        Ok(page) if page.total == 0 && request.filter.is_some() => {
            First::Nothing(page.unavailable_sources)
        }
        Ok(page) => First::Items(page),
        Err(e) => answer_to(e),
    }
}

/// What a sorted request's error means: refused, or failed like any call.
pub fn answer_to(error: BackendError) -> First {
    match error {
        BackendError::InvalidInput(_) => First::Refused,
        e => First::Failed(e),
    }
}

/// The notice under the header bar while a meta library's sources are
/// out of reach: "Kids (Cabin) is offline. Some items are missing."; `None`
/// with every source there.
pub fn offline_text(sources: &[LibrarySource]) -> Option<String> {
    let names: Vec<String> = sources
        .iter()
        .map(|s| format!("{} ({})", s.title, s.server))
        .collect();
    let (last, rest) = names.split_last()?;
    let (who, verb) = match rest {
        [] => (last.clone(), "is"),
        rest => (format!("{} and {last}", rest.join(", ")), "are"),
    };
    Some(format!("{who} {verb} offline. Some items are missing."))
}

/// The scope control's three, in its order, with their names.
pub const SCOPES: [(MetaScope, &str); 3] = [
    (MetaScope::Home, "Home"),
    (MetaScope::Federated, "Federated"),
    (MetaScope::All, "All"),
];

/// Whether the library shows the scope control: only a meta library a
/// paired server has a match for offers the part.
pub fn offers_scope(values: Option<&ItemFilterValues>) -> bool {
    values.is_some_and(|v| v.filters.contains(&FilterPart::Scope))
}

/// What the count says the items are in, after "412 films": " on Home
/// Media", " on your other servers", " from all your servers".
pub fn scope_words(scope: MetaScope, home: &str) -> String {
    match scope {
        MetaScope::Federated => " on your other servers".to_owned(),
        MetaScope::All => " from all your servers".to_owned(),
        MetaScope::Home | MetaScope::Unknown => format!(" on {home}"),
    }
}

/// The count of a library with a scope control, the number apart:
/// ("160", " of 412 films on Home Media") filtered in Home, or ("648", "
/// films from all your servers") past it. `all` is Home's own count, so
/// past Home the count is the scope's alone.
pub fn scoped_count_parts(
    kept: Option<u32>,
    all: u32,
    noun: Noun,
    scope: MetaScope,
    home: &str,
) -> (String, String) {
    let (number, rest) = match (scope, kept) {
        (MetaScope::Home | MetaScope::Unknown, _) => count_parts(kept, all, noun),
        (_, Some(kept)) => count_parts(None, kept, noun),
        (_, None) => count_parts(None, all, noun),
    };
    (number, rest + &scope_words(scope, home))
}

/// What a library's items are called, one and many: "37 of 412 films".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Noun {
    pub one: &'static str,
    pub many: &'static str,
}

impl Noun {
    /// The word for `n` of them.
    pub fn of(self, n: u32) -> &'static str {
        if n == 1 { self.one } else { self.many }
    }
}

/// What a library of `kind` lists. A music library lists its artists (the
/// boards say albums; the server's top-level items are artists).
pub fn noun(kind: LibraryKind) -> Noun {
    match kind {
        LibraryKind::Movies => Noun {
            one: "film",
            many: "films",
        },
        LibraryKind::Shows => Noun {
            one: "show",
            many: "shows",
        },
        LibraryKind::Music => Noun {
            one: "artist",
            many: "artists",
        },
    }
}

/// A sort key's name; `None` for one this build does not know.
pub fn key_label(key: SortKey) -> Option<&'static str> {
    Some(match key {
        SortKey::Title => "Title",
        SortKey::Released => "Released",
        SortKey::Added => "Added",
        SortKey::LastPlayed => "Last played",
        SortKey::Rating => "Rating",
        SortKey::AudienceRating => "Audience rating",
        SortKey::Duration => "Duration",
        SortKey::Size => "Size",
        SortKey::Unknown => return None,
    })
}

/// The two directions of `key`, ascending first, worded for it.
pub fn directions(key: SortKey) -> [&'static str; 2] {
    match key {
        SortKey::Title => ["A to Z", "Z to A"],
        SortKey::Released | SortKey::Added => ["Oldest", "Newest"],
        SortKey::LastPlayed => ["Longest ago", "Recently"],
        SortKey::Rating | SortKey::AudienceRating => ["Lowest", "Highest"],
        SortKey::Duration => ["Shortest", "Longest"],
        SortKey::Size => ["Smallest", "Largest"],
        SortKey::Unknown => ["Ascending", "Descending"],
    }
}

/// The Sort menu's two direction rows, top first, as whether each is
/// descending: A to Z leads for a title, the newest or largest for the
/// rest.
pub fn menu_directions(key: SortKey) -> [bool; 2] {
    match key {
        SortKey::Title | SortKey::Unknown => [false, true],
        _ => [true, false],
    }
}

/// The Sort button's label: "Released · Newest".
pub fn sort_label(sort: ItemSort) -> String {
    let key = key_label(sort.key).unwrap_or("Title");
    let direction = directions(sort.key)[usize::from(sort.descending)];
    format!("{key} · {direction}")
}

/// The line under the Sort menu: where items without the key's value go,
/// or, for a key every item has, what the library cannot be sorted by.
/// `offered` is the menu's keys.
pub fn sort_note(key: SortKey, noun: Noun, offered: &[SortKey]) -> Option<String> {
    let many = capitalized(noun.many);
    let missing = match key {
        SortKey::Released => Some("without a release date"),
        SortKey::LastPlayed => Some("never played"),
        SortKey::Rating | SortKey::AudienceRating => Some("without a rating"),
        _ => None,
    };
    if let Some(missing) = missing {
        return Some(format!("{many} {missing} come last, either way."));
    }
    let lacks = |keys: &[SortKey]| !keys.iter().any(|k| offered.contains(k));
    let absent: Vec<&str> = [
        (lacks(&[SortKey::Duration]), "duration"),
        (lacks(&[SortKey::Size]), "size"),
        (
            lacks(&[SortKey::Rating, SortKey::AudienceRating]),
            "ratings",
        ),
    ]
    .into_iter()
    .filter_map(|(absent, name)| absent.then_some(name))
    .collect();
    let (last, rest) = absent.split_last()?;
    let names = match rest {
        [] => (*last).to_owned(),
        rest => format!("{} or {last}", rest.join(", ")),
    };
    Some(format!("This library has no {names} to sort by."))
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The keys the Sort menu lists: the library's, in its order.
pub fn sort_keys(values: &ItemFilterValues) -> Vec<SortKey> {
    let mut keys: Vec<SortKey> = Vec::new();
    for key in &values.sorts {
        if key_label(*key).is_some() && !keys.contains(key) {
            keys.push(*key);
        }
    }
    keys
}

/// A value a filter keeps items by, as a check row and a chip name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Watched(WatchedState),
    Genre(String),
    ContentRating(String),
    Resolution(Resolution),
    DynamicRange(DynamicRange),
    /// A meta library's source, by its id; named from the library's list
    /// of them ([`source_name`]).
    Source(LibraryId),
    /// A Spoolframe server a meta library's sources are on, past Home;
    /// named as the app names its servers ([`server_name`]).
    Server(Server),
}

/// A source as its chip names it: "Home Videos · Tower".
pub fn source_name(source: &LibrarySource) -> String {
    format!("{} · {}", source.title, source.server)
}

impl Value {
    /// Its name; `None` for one this build does not know, and for a
    /// source, which only the library's list names.
    pub fn label(&self) -> Option<String> {
        let name = match self {
            Value::Watched(WatchedState::Unwatched) => "Unwatched",
            Value::Watched(WatchedState::InProgress) => "In progress",
            Value::Watched(WatchedState::Watched) => "Watched",
            Value::Resolution(Resolution::Uhd) => "4K",
            Value::Resolution(Resolution::FullHd) => "1080p",
            Value::Resolution(Resolution::Hd) => "720p",
            Value::Resolution(Resolution::Sd) => "SD",
            Value::DynamicRange(DynamicRange::Sdr) => "SDR",
            // The server keeps Dolby Vision under HDR too.
            Value::DynamicRange(DynamicRange::Hdr) => "HDR (includes Dolby Vision)",
            Value::DynamicRange(DynamicRange::DolbyVision) => "Dolby Vision",
            Value::Watched(WatchedState::Unknown)
            | Value::Resolution(Resolution::Unknown)
            | Value::DynamicRange(DynamicRange::Unknown)
            | Value::Source(_) => return None,
            Value::Server(_) => return None,
            Value::Genre(name) | Value::ContentRating(name) => return Some(name.clone()),
        };
        Some(name.to_owned())
    }
}

/// One check row of the Filters pane (or, for Watched, one toggle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub value: Value,
    pub label: String,
    /// How many items have it; `None` when the server did not say, and
    /// the row shows no count.
    pub count: Option<u32>,
    /// A source's server, dim at the row's end where a count goes.
    pub server: Option<String>,
}

/// What a section of the Filters pane holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Checks(Vec<Check>),
    /// The years to pick a From and a To of, newest first, as the
    /// dropdowns list them, each with its count when the server says.
    Years(Vec<Counted<u16>>),
}

/// A section of the Filters pane: a part of the filter the server keeps
/// items by, or the servers, which the app keeps beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Servers,
    Filter(FilterPart),
}

/// One section of the Filters pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub part: Part,
    pub title: &'static str,
    pub body: Body,
}

/// How many check rows a section shows before its "Show all".
pub const SHOWN_CHECKS: usize = 6;

/// Which rows of a long section show unticked, of those `offered` (a
/// source off the servers picked is not), and how many "Show all" counts
/// while some are folded: the first [`SHOWN_CHECKS`] offered, or all once
/// "Show all" was `pressed`.
pub fn fold(offered: &[bool], pressed: bool) -> (Vec<bool>, Option<usize>) {
    let mut seen = 0;
    let unfolded = offered
        .iter()
        .map(|&offered| {
            let first = seen < SHOWN_CHECKS;
            seen += usize::from(offered);
            pressed || (offered && first)
        })
        .collect();
    let folded = (!pressed && seen > SHOWN_CHECKS).then_some(seen);
    (unfolded, folded)
}

/// The button under a long section: "Show all 23 genres".
pub fn show_all_label(part: Part, n: usize) -> String {
    let Part::Filter(part) = part else {
        return format!("Show all {n} servers");
    };
    let what = match part {
        FilterPart::Genres => "genres",
        FilterPart::ContentRatings => "content ratings",
        FilterPart::Resolutions => "resolutions",
        FilterPart::DynamicRanges => "dynamic ranges",
        FilterPart::Sources => "sources",
        FilterPart::Watched | FilterPart::Years | FilterPart::Scope | FilterPart::Unknown => {
            "values"
        }
    };
    format!("Show all {n} {what}")
}

/// How many columns a section's `n` check rows take, as the boards lay
/// them: short names (ratings, resolutions) side by side, three across
/// from five of them; long ones (genres, ranges) one under another.
pub fn columns(part: Part, n: usize) -> u32 {
    match part {
        Part::Filter(FilterPart::ContentRatings | FilterPart::Resolutions) if n > 4 => 3,
        Part::Filter(FilterPart::ContentRatings | FilterPart::Resolutions) => 2,
        _ => 1,
    }
}

/// The Filters pane's sections: each part the library offers, in its
/// order, with the values it lists (`values`, the scope's). A part with
/// nothing to pick is left out. Past Home a meta library's sources are on
/// more than one server: Server comes first, then Source. It lists the
/// Spoolframe servers they are on ([`servers_in`]), in the app's order
/// and called as the app calls them (`known`).
pub fn sections(
    values: &ItemFilterValues,
    scope: MetaScope,
    known: &[(Server, String)],
) -> Vec<Section> {
    fn checks<T: Clone>(list: &[Counted<T>], value: impl Fn(T) -> Value) -> Body {
        Body::Checks(
            list.iter()
                .filter_map(|c| {
                    let value = value(c.value.clone());
                    let label = value.label()?;
                    Some(Check {
                        value,
                        label,
                        count: c.count,
                        server: None,
                    })
                })
                .collect(),
        )
    }
    let mut sections: Vec<Section> = Vec::new();
    for &part in &values.filters {
        if sections.iter().any(|s| s.part == Part::Filter(part)) {
            continue;
        }
        let servers = match part {
            FilterPart::Sources => servers_in(&values.sources, scope, known),
            _ => Vec::new(),
        };
        if !servers.is_empty() {
            let checks = servers
                .into_iter()
                .map(|server| Check {
                    label: server_name(known, &server),
                    value: Value::Server(server),
                    count: None,
                    server: None,
                })
                .collect();
            sections.push(Section {
                part: Part::Servers,
                title: "Server",
                body: Body::Checks(checks),
            });
        }
        let (title, body) = match part {
            FilterPart::Watched => (
                "Watched",
                Body::Checks(
                    [
                        WatchedState::Unwatched,
                        WatchedState::InProgress,
                        WatchedState::Watched,
                    ]
                    .into_iter()
                    .map(|state| {
                        let value = Value::Watched(state);
                        let label = value.label().unwrap_or_default();
                        Check {
                            value,
                            label,
                            count: None,
                            server: None,
                        }
                    })
                    .collect(),
                ),
            ),
            FilterPart::Genres => ("Genres", checks(&values.genres, Value::Genre)),
            FilterPart::Years => {
                let mut years = values.years.clone();
                years.sort_by_key(|c| std::cmp::Reverse(c.value));
                years.dedup_by_key(|c| c.value);
                ("Years", Body::Years(years))
            }
            FilterPart::ContentRatings => (
                "Content rating",
                checks(&values.content_ratings, Value::ContentRating),
            ),
            FilterPart::Resolutions => {
                ("Resolution", checks(&values.resolutions, Value::Resolution))
            }
            FilterPart::DynamicRanges => (
                "Dynamic range",
                checks(&values.dynamic_ranges, Value::DynamicRange),
            ),
            FilterPart::Sources => (
                "Source",
                Body::Checks(
                    values
                        .sources
                        .iter()
                        .map(|s| Check {
                            value: Value::Source(s.id.clone()),
                            label: s.title.clone(),
                            count: None,
                            server: Some(s.server.clone()),
                        })
                        .collect(),
                ),
            ),
            // The header bar's, not the pane's.
            FilterPart::Scope | FilterPart::Unknown => continue,
        };
        let empty = match &body {
            Body::Checks(checks) => checks.is_empty(),
            Body::Years(years) => years.is_empty(),
        };
        if !empty {
            sections.push(Section {
                part: Part::Filter(part),
                title,
                body,
            });
        }
    }
    // Server and Source lead the pane wherever the server lists sources:
    // they say where the items come from before what they are.
    sections.sort_by_key(|s| match s.part {
        Part::Servers => 0,
        Part::Filter(FilterPart::Sources) => 1,
        Part::Filter(_) => 2,
    });
    sections
}

/// What a chip's remove button takes off: a whole part, or one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remove {
    Part(FilterPart),
    Value(Value),
}

/// A chip over the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub text: String,
    pub remove: Remove,
}

/// The servers the Server section lists for `sources` in `scope`, each
/// once: none in Home; in Federated the paired ones; in All this one
/// first, then the paired ones. They come in `known`'s order, the app's
/// (as the sidebar groups them); one it does not know yet comes after,
/// as its sources are listed.
pub fn servers_in(
    sources: &[LibrarySource],
    scope: MetaScope,
    known: &[(Server, String)],
) -> Vec<Server> {
    let home = match scope {
        MetaScope::All => true,
        MetaScope::Federated => false,
        MetaScope::Home | MetaScope::Unknown => return Vec::new(),
    };
    let listed = sources.iter().map(|s| Server::of(&s.id));
    let mut servers: Vec<Server> = Vec::new();
    for server in known.iter().map(|(s, _)| s.clone()).chain(listed) {
        let shown = home || server != Server::Home;
        let on = sources.iter().any(|s| Server::of(&s.id) == server);
        if shown && on && !servers.contains(&server) {
            servers.push(server);
        }
    }
    // This one leads, known or not.
    servers.sort_by_key(|s| *s != Server::Home);
    servers
}

/// What the app calls `server` (`known`); a server it does not know yet
/// is "your server" or "a paired server", never its id.
pub fn server_name(known: &[(Server, String)], server: &Server) -> String {
    known.iter().find(|(s, _)| s == server).map_or_else(
        || match server {
            Server::Home => "your server".to_owned(),
            Server::Paired(_) => "a paired server".to_owned(),
        },
        |(_, name)| name.clone(),
    )
}

/// A server picked as its chip names it: "Server: Bob's Media", apart
/// from a source's "Kids · Cabin".
pub fn server_chip_text(server: &str) -> String {
    format!("Server: {server}")
}

/// The chips over the grid, as the pane orders the parts: one per server
/// picked ("Server: Bob's Media", called as `known` calls it), one per
/// source chosen ("Home Videos · Tower", named from `sources`, the
/// library's list), then one per other
/// part in use, its values joined by "or" ("Sci-Fi or Thriller").
/// Removing a server's or a source's takes that one off (a server's
/// sources with it, once settled); any other resets its part
/// ([`Choice::reset`]). Values this build cannot name are left out, and
/// a part with none it can name has no chip.
pub fn chips(choice: &Choice, sources: &[LibrarySource], known: &[(Server, String)]) -> Vec<Chip> {
    fn named(values: impl Iterator<Item = Value>) -> Option<String> {
        let names: Vec<String> = values.filter_map(|v| v.label()).collect();
        (!names.is_empty()).then(|| names.join(" or "))
    }
    let filter = &choice.filter;
    let mut chips: Vec<Chip> = choice
        .servers
        .iter()
        .map(|server| Chip {
            text: server_chip_text(&server_name(known, server)),
            remove: Remove::Value(Value::Server(server.clone())),
        })
        .collect();
    let picked = filter.sources.iter().filter_map(|id| {
        let source = sources.iter().find(|s| s.id == *id)?;
        Some(Chip {
            text: source_name(source),
            remove: Remove::Value(Value::Source(id.clone())),
        })
    });
    chips.extend(picked);
    let parts = PARTS.into_iter().filter_map(|part| {
        let text = match part {
            FilterPart::Watched => named(filter.watched.iter().map(|s| Value::Watched(*s))),
            FilterPart::Genres => named(filter.genres.iter().cloned().map(Value::Genre)),
            FilterPart::Years => years_text(filter.year_from, filter.year_to),
            FilterPart::ContentRatings => named(
                filter
                    .content_ratings
                    .iter()
                    .cloned()
                    .map(Value::ContentRating),
            ),
            FilterPart::Resolutions => {
                named(filter.resolutions.iter().map(|r| Value::Resolution(*r)))
            }
            FilterPart::DynamicRanges => named(
                filter
                    .dynamic_ranges
                    .iter()
                    .map(|r| Value::DynamicRange(*r)),
            ),
            // Sources have a chip each, above; the scope shows in
            // the header bar.
            FilterPart::Sources | FilterPart::Scope | FilterPart::Unknown => None,
        };
        Some(Chip {
            text: text?,
            remove: Remove::Part(part),
        })
    });
    chips.extend(parts);
    chips
}

/// The start of the chips row: the choice is saved for this library.
pub fn kept_for(library: &str) -> String {
    format!("Kept for {library}")
}

/// Told on opening a library whose saved sort and filters came back.
pub fn restored_text(library: &str) -> String {
    format!("Your sort and filters for {library} are back.")
}

/// Whether opening a library tells the user its choice came back: only
/// the first time it opens in the session (`first`), only for a choice
/// other than the default, and only when that choice is shown (`plan`),
/// not refused or left out for want of the library's values.
pub fn greets(choice: &Choice, plan: &Plan, first: bool) -> bool {
    first && *choice != Choice::default() && matches!(plan, Plan::Sorted(_))
}

/// The empty state's line, under "No items match these filters".
pub fn nothing_matches_text(noun: Noun, library: &str) -> String {
    format!(
        "Remove a filter above, or clear them all to see every {} in {library}.",
        noun.one
    )
}

/// The year chip's text: "1990–1999", "From 2010", "Until 1985", or one
/// year; `None` without a range.
pub fn years_text(from: Option<u16>, to: Option<u16>) -> Option<String> {
    match (from, to) {
        (Some(from), Some(to)) if from == to => Some(from.to_string()),
        (Some(from), Some(to)) => Some(format!("{from}–{to}")),
        (Some(from), None) => Some(format!("From {from}")),
        (None, Some(to)) => Some(format!("Until {to}")),
        (None, None) => None,
    }
}

/// How many a filter keeps of the library, the number apart so it can
/// stand out: ("37", " of 412 films"). Without a filter, the library's
/// own count: ("412", " films").
pub fn count_parts(kept: Option<u32>, all: u32, noun: Noun) -> (String, String) {
    match kept {
        Some(kept) => (kept.to_string(), format!(" of {all} {}", noun.of(all))),
        None => (all.to_string(), format!(" {}", noun.of(all))),
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_linux_core::mock::movie;
    use spoolframe_linux_core::mock::shell::{self, MockCatalog};
    use spoolframe_linux_core::testing::ready;
    use spoolframe_types::{Item, Library};

    use super::*;

    /// [`count_parts`] as one line: "37 of 412 films".
    fn count_text(kept: Option<u32>, all: u32, noun: Noun) -> String {
        let (number, rest) = count_parts(kept, all, noun);
        number + &rest
    }

    fn movies() -> Library {
        shell::library("1", LibraryKind::Movies, "Movies")
    }

    fn eight_films() -> Vec<Item> {
        (1..=8)
            .map(|n| movie(&n.to_string(), &format!("Film {n}")))
            .collect()
    }

    /// A session with a library of eight films, whose sorted and
    /// filtered reads `sorted` answers.
    fn session(
        sorted: impl Fn(
            &LibraryId,
            Option<ItemSort>,
            Option<&ItemFilter>,
        ) -> Result<Vec<Item>, BackendError>
        + Send
        + Sync
        + 'static,
    ) -> MockCatalog {
        MockCatalog::new()
            .with_library(movies(), eight_films(), ItemFilterValues::default())
            .with_sorted(sorted)
    }

    fn titles(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Item::Movie(m) => m.title.clone(),
                Item::Show(s) => s.title.clone(),
                Item::Artist(a) => a.name.clone(),
                other => other.id().to_string(),
            })
            .collect()
    }

    fn sorted(key: SortKey, descending: bool) -> Choice {
        Choice {
            sort: ItemSort { key, descending },
            ..Choice::default()
        }
    }

    fn genre(name: &str) -> Choice {
        let mut choice = Choice::default();
        choice.set(&Value::Genre(name.into()), true);
        choice
    }

    #[test]
    fn nothing_chosen_asks_the_plain_cached_listing() {
        assert_eq!(Choice::default().request(), None);
    }

    #[test]
    fn a_sort_alone_asks_for_that_order_and_no_filter() {
        assert_eq!(
            sorted(SortKey::Added, true).request(),
            Some(Request {
                sort: Some(ItemSort {
                    key: SortKey::Added,
                    descending: true
                }),
                filter: None
            })
        );
    }

    #[test]
    fn a_filter_in_the_default_order_leaves_the_sort_out() {
        assert_eq!(genre("Drama").request().unwrap().sort, None);
    }

    #[test]
    fn a_sort_alone_is_not_a_filter() {
        assert!(!sorted(SortKey::Rating, false).filters());
    }

    #[test]
    fn ticking_a_value_twice_keeps_it_once() {
        let mut choice = genre("Drama");
        choice.set(&Value::Genre("drama".into()), true);
        assert_eq!(choice.filter.genres.len(), 1);
    }

    #[test]
    fn unticking_a_value_takes_it_off_case_aside() {
        let mut choice = genre("Drama");
        choice.set(&Value::Genre("DRAMA".into()), false);
        assert!(choice.filter.is_empty());
    }

    #[test]
    fn the_default_sort_reads_title_a_to_z() {
        assert_eq!(sort_label(ItemSort::DEFAULT), "Title · A to Z");
    }

    #[test]
    fn the_sort_label_says_the_key_and_its_direction() {
        let sort = ItemSort {
            key: SortKey::Released,
            descending: true,
        };
        assert_eq!(sort_label(sort), "Released · Newest");
    }

    #[test]
    fn last_played_newest_first_reads_recently() {
        let sort = ItemSort {
            key: SortKey::LastPlayed,
            descending: true,
        };
        assert_eq!(sort_label(sort), "Last played · Recently");
    }

    #[test]
    fn each_key_words_its_directions() {
        let worded: Vec<[&str; 2]> = SortKey::ALL.iter().copied().map(directions).collect();
        assert_eq!(
            worded,
            vec![
                ["A to Z", "Z to A"],
                ["Oldest", "Newest"],
                ["Oldest", "Newest"],
                ["Longest ago", "Recently"],
                ["Lowest", "Highest"],
                ["Lowest", "Highest"],
                ["Shortest", "Longest"],
                ["Smallest", "Largest"],
            ]
        );
    }

    #[test]
    fn the_sort_menu_lists_a_title_a_to_z_first() {
        assert_eq!(menu_directions(SortKey::Title), [false, true]);
    }

    #[test]
    fn the_sort_menu_lists_a_date_newest_first() {
        assert_eq!(menu_directions(SortKey::Released), [true, false]);
    }

    fn films() -> Noun {
        noun(LibraryKind::Movies)
    }

    #[test]
    fn a_release_date_sort_notes_where_undated_films_go() {
        assert_eq!(
            sort_note(SortKey::Released, films(), SortKey::ALL).as_deref(),
            Some("Films without a release date come last, either way.")
        );
    }

    #[test]
    fn a_key_every_item_has_notes_what_the_library_cannot_sort_by() {
        let offered = [
            SortKey::Title,
            SortKey::Released,
            SortKey::Added,
            SortKey::LastPlayed,
            SortKey::Duration,
        ];
        assert_eq!(
            sort_note(SortKey::Duration, films(), &offered).as_deref(),
            Some("This library has no size or ratings to sort by.")
        );
    }

    #[test]
    fn a_library_with_every_key_has_no_note_by_title() {
        assert_eq!(sort_note(SortKey::Title, films(), SortKey::ALL), None);
    }

    #[test]
    fn each_kind_names_what_it_lists() {
        let nouns: Vec<&str> = [LibraryKind::Movies, LibraryKind::Shows, LibraryKind::Music]
            .into_iter()
            .map(|kind| noun(kind).many)
            .collect();
        assert_eq!(nouns, vec!["films", "shows", "artists"]);
    }

    #[test]
    fn the_sort_menu_lists_the_librarys_keys_in_its_order_without_unknown_ones() {
        let values = ItemFilterValues {
            sorts: vec![SortKey::Added, SortKey::Unknown, SortKey::Title],
            ..ItemFilterValues::default()
        };
        assert_eq!(sort_keys(&values), vec![SortKey::Added, SortKey::Title]);
    }

    fn genres(counts: &[Option<u32>]) -> Body {
        let values = ItemFilterValues {
            genres: counts
                .iter()
                .enumerate()
                .map(|(n, &count)| Counted {
                    value: format!("Genre {n}"),
                    count,
                })
                .collect(),
            filters: vec![FilterPart::Genres],
            ..ItemFilterValues::default()
        };
        sections(&values, MetaScope::Home, &known()).remove(0).body
    }

    #[test]
    fn a_value_keeps_the_count_the_server_sent() {
        let Body::Checks(checks) = genres(&[Some(42)]) else {
            panic!("no checks");
        };
        assert_eq!(checks[0].count, Some(42));
    }

    #[test]
    fn a_value_the_server_sent_no_count_for_shows_none() {
        let Body::Checks(checks) = genres(&[None]) else {
            panic!("no checks");
        };
        assert_eq!(
            (checks[0].label.as_str(), checks[0].count),
            ("Genre 0", None)
        );
    }

    #[test]
    fn hdr_says_it_includes_dolby_vision() {
        assert_eq!(
            Value::DynamicRange(DynamicRange::Hdr).label().as_deref(),
            Some("HDR (includes Dolby Vision)")
        );
    }

    #[test]
    fn a_long_section_offers_to_show_all_its_values() {
        assert_eq!(
            show_all_label(Part::Filter(FilterPart::Genres), 23),
            "Show all 23 genres"
        );
    }

    /// Of nine rows, the first two not offered: the six shown are the
    /// first six offered, and "Show all" counts the seven offered.
    #[test]
    fn a_section_folds_the_rows_offered_not_every_row() {
        let offered = [false, false, true, true, true, true, true, true, true];
        assert_eq!(
            fold(&offered, false),
            (
                vec![false, false, true, true, true, true, true, true, false],
                Some(7)
            )
        );
    }

    /// Once "Show all" is pressed every row shows, and it is gone.
    #[test]
    fn a_section_shown_whole_folds_nothing() {
        assert_eq!(fold(&[true; 8], true), (vec![true; 8], None));
    }

    #[test]
    fn six_content_ratings_sit_three_across() {
        assert_eq!(columns(Part::Filter(FilterPart::ContentRatings), 6), 3);
    }

    #[test]
    fn four_resolutions_sit_two_across() {
        assert_eq!(columns(Part::Filter(FilterPart::Resolutions), 4), 2);
    }

    #[test]
    fn genres_sit_one_under_another() {
        assert_eq!(columns(Part::Filter(FilterPart::Genres), 6), 1);
    }

    #[test]
    fn sections_follow_the_librarys_order_without_unknown_parts() {
        let values = ItemFilterValues {
            genres: vec![Counted {
                value: "Drama".into(),
                count: None,
            }],
            filters: vec![FilterPart::Genres, FilterPart::Unknown, FilterPart::Watched],
            ..ItemFilterValues::default()
        };
        let parts: Vec<Part> = sections(&values, MetaScope::Home, &known())
            .into_iter()
            .map(|s| s.part)
            .collect();
        assert_eq!(
            parts,
            vec![
                Part::Filter(FilterPart::Genres),
                Part::Filter(FilterPart::Watched)
            ]
        );
    }

    #[test]
    fn unknown_values_are_not_offered() {
        let values = ItemFilterValues {
            resolutions: vec![
                Counted {
                    value: Resolution::Unknown,
                    count: Some(3),
                },
                Counted {
                    value: Resolution::Uhd,
                    count: Some(2),
                },
            ],
            filters: vec![FilterPart::Resolutions],
            ..ItemFilterValues::default()
        };
        assert_eq!(
            sections(&values, MetaScope::Home, &known())[0].body,
            Body::Checks(vec![Check {
                value: Value::Resolution(Resolution::Uhd),
                label: "4K".into(),
                count: Some(2),
                server: None,
            }])
        );
    }

    #[test]
    fn a_part_with_nothing_to_pick_is_left_out() {
        let values = ItemFilterValues {
            filters: vec![FilterPart::Genres],
            ..ItemFilterValues::default()
        };
        assert!(sections(&values, MetaScope::Home, &known()).is_empty());
    }

    #[test]
    fn years_are_offered_newest_first() {
        let values = ItemFilterValues {
            years: [1995, 2016, 1979]
                .map(|value| Counted { value, count: None })
                .to_vec(),
            filters: vec![FilterPart::Years],
            ..ItemFilterValues::default()
        };
        let Body::Years(years) = &sections(&values, MetaScope::Home, &known())[0].body else {
            panic!("no years");
        };
        let years: Vec<u16> = years.iter().map(|c| c.value).collect();
        assert_eq!(years, vec![2016, 1995, 1979]);
    }

    #[test]
    fn a_from_after_the_to_moves_the_to_up() {
        let mut choice = Choice::default();
        choice.set_year_to(Some(1990));
        choice.set_year_from(Some(2000));
        assert_eq!(
            (choice.filter.year_from, choice.filter.year_to),
            (Some(2000), Some(2000))
        );
    }

    #[test]
    fn a_to_before_the_from_moves_the_from_back() {
        let mut choice = Choice::default();
        choice.set_year_from(Some(2000));
        choice.set_year_to(Some(1990));
        assert_eq!(
            (choice.filter.year_from, choice.filter.year_to),
            (Some(1990), Some(1990))
        );
    }

    #[test]
    fn any_year_leaves_the_other_end_as_it_is() {
        let mut choice = Choice::default();
        choice.set_year_from(Some(1990));
        choice.set_year_to(Some(1999));
        choice.set_year_from(None);
        assert_eq!(
            (choice.filter.year_from, choice.filter.year_to),
            (None, Some(1999))
        );
    }

    #[test]
    fn a_decade_is_one_chip() {
        assert_eq!(
            years_text(Some(1990), Some(1999)).as_deref(),
            Some("1990–1999")
        );
    }

    #[test]
    fn a_range_open_at_the_end_reads_from() {
        assert_eq!(years_text(Some(2010), None).as_deref(), Some("From 2010"));
    }

    #[test]
    fn a_range_open_at_the_start_reads_until() {
        assert_eq!(years_text(None, Some(1985)).as_deref(), Some("Until 1985"));
    }

    /// Movies' board: Unwatched, Sci-Fi or Thriller, 1990–2016, 4K, HDR.
    fn boards_choice() -> Choice {
        let mut choice = Choice::default();
        choice.set(&Value::DynamicRange(DynamicRange::Hdr), true);
        choice.set(&Value::Resolution(Resolution::Uhd), true);
        choice.set(&Value::Genre("Sci-Fi".into()), true);
        choice.set(&Value::Genre("Thriller".into()), true);
        choice.set(&Value::Watched(WatchedState::Unwatched), true);
        choice.set_year_from(Some(1990));
        choice.set_year_to(Some(2016));
        choice
    }

    #[test]
    fn chips_name_each_part_its_values_joined_by_or() {
        let texts: Vec<String> = chips(&boards_choice(), &[], &known())
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(
            texts,
            vec![
                "Unwatched",
                "Sci-Fi or Thriller",
                "1990–2016",
                "4K",
                "HDR (includes Dolby Vision)"
            ]
        );
    }

    #[test]
    fn a_value_this_build_cannot_name_gets_no_chip() {
        let mut choice = Choice::default();
        choice.set(&Value::Watched(WatchedState::Unknown), true);
        assert!(chips(&choice, &[], &known()).is_empty());
    }

    #[test]
    fn the_badge_counts_parts_not_values() {
        assert_eq!(parts_in_use(&boards_choice().filter), 5);
    }

    fn source(key: &str, title: &str, server: &str) -> LibrarySource {
        LibrarySource {
            id: key.parse().unwrap(),
            title: title.into(),
            server: server.into(),
        }
    }

    /// Movies' sources on the meta-libraries board: Movies and Home Videos
    /// on Tower, Kids on Cabin.
    fn movies_sources() -> Vec<LibrarySource> {
        vec![
            source("plex:1", "Movies", "Tower"),
            source("plex:5", "Home Videos", "Tower"),
            source("plex:cabin:3", "Kids", "Cabin"),
        ]
    }

    /// Panel 1: Home Videos and Kids chosen, with Unwatched.
    fn two_sources() -> Choice {
        let mut choice = Choice::default();
        choice.set(&Value::Watched(WatchedState::Unwatched), true);
        choice.set(&Value::Source("plex:5".parse().unwrap()), true);
        choice.set(&Value::Source("plex:cabin:3".parse().unwrap()), true);
        choice
    }

    /// Source leads the pane, each source by its title with its server
    /// beside it, though the server lists the part after Watched.
    #[test]
    fn the_source_part_leads_the_pane_naming_each_server() {
        let values = ItemFilterValues {
            filters: vec![FilterPart::Watched, FilterPart::Sources],
            sources: movies_sources(),
            ..ItemFilterValues::default()
        };
        let sections = sections(&values, MetaScope::Home, &known());
        assert_eq!(sections[0].title, "Source");
        let Body::Checks(rows) = &sections[0].body else {
            panic!("source rows are checks");
        };
        let named: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|c| (c.label.as_str(), c.server.as_deref()))
            .collect();
        assert_eq!(
            named,
            [
                ("Movies", Some("Tower")),
                ("Home Videos", Some("Tower")),
                ("Kids", Some("Cabin"))
            ]
        );
    }

    /// Each chosen source is a chip of its own, ahead of the other parts.
    #[test]
    fn each_chosen_source_is_a_chip_before_the_rest() {
        let texts: Vec<String> = chips(&two_sources(), &movies_sources(), &known())
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(texts, ["Home Videos · Tower", "Kids · Cabin", "Unwatched"]);
    }

    /// Removing a source's chip keeps the other source and the rest.
    #[test]
    fn a_source_s_chip_takes_off_that_source_alone() {
        let mut choice = two_sources();
        let kids = chips(&choice, &movies_sources(), &known()).remove(1);
        choice.remove(&kids.remove);
        assert_eq!(choice.filter.sources, ["plex:5".parse().unwrap()]);
        assert_eq!(choice.filter.watched, [WatchedState::Unwatched]);
    }

    /// The board's badge: two sources and Unwatched are 3.
    #[test]
    fn the_badge_counts_each_source() {
        assert_eq!(parts_in_use(&two_sources().filter), 3);
    }

    /// A saved source no longer shared is dropped as the library opens,
    /// or the filter would keep nothing.
    #[test]
    fn a_source_no_longer_listed_is_dropped() {
        let mut choice = two_sources();
        let mut values = ItemFilterValues {
            sources: movies_sources(),
            ..ItemFilterValues::default()
        };
        values.sources.retain(|s| s.server != "Cabin");
        choice.keep_listed(&values);
        assert_eq!(choice.filter.sources, ["plex:5".parse().unwrap()]);
    }

    #[test]
    fn no_filter_has_no_parts_in_use() {
        assert_eq!(parts_in_use(&ItemFilter::default()), 0);
    }

    #[test]
    fn one_part_in_use_is_named_so() {
        assert_eq!(badge_label(1), "1 filter in use");
    }

    #[test]
    fn a_year_from_alone_puts_the_years_in_use() {
        let mut choice = Choice::default();
        choice.set_year_from(Some(1990));
        assert!(in_use(&choice.filter, FilterPart::Years));
    }

    #[test]
    fn resetting_the_years_clears_both_ends() {
        let mut choice = Choice::default();
        choice.set_year_from(Some(1990));
        choice.set_year_to(Some(1999));
        choice.reset(FilterPart::Years);
        assert!(choice.filter.is_empty());
    }

    #[test]
    fn resetting_a_part_leaves_the_others_and_the_sort() {
        let mut choice = boards_choice();
        choice.sort = ItemSort {
            key: SortKey::Released,
            descending: true,
        };
        choice.reset(FilterPart::Genres);
        assert_eq!(
            (
                parts_in_use(&choice.filter),
                choice.filter.genres.len(),
                choice.sort.key
            ),
            (4, 0, SortKey::Released)
        );
    }

    #[test]
    fn the_count_says_how_many_of_all_films() {
        let cases = [
            (
                "a filter shows how many of all",
                Some(37),
                412,
                "37 of 412 films",
            ),
            (
                "without a filter it is the librarys",
                None,
                412,
                "412 films",
            ),
            ("one film is one", None, 1, "1 film"),
        ];
        for (label, shown, all, expected) in cases {
            assert_eq!(count_text(shown, all, films()), expected, "{label}");
        }
    }

    #[test]
    fn the_count_sets_its_number_apart() {
        assert_eq!(
            count_parts(Some(37), 412, films()),
            ("37".to_owned(), " of 412 films".to_owned())
        );
    }

    #[test]
    fn the_chips_row_says_whose_choice_it_is() {
        assert_eq!(kept_for("Movies"), "Kept for Movies");
    }

    #[test]
    fn the_toast_says_the_choice_is_back() {
        assert_eq!(
            restored_text("Movies"),
            "Your sort and filters for Movies are back."
        );
    }

    #[test]
    fn the_empty_state_says_what_clearing_shows() {
        assert_eq!(
            nothing_matches_text(films(), "Movies"),
            "Remove a filter above, or clear them all to see every film in Movies."
        );
    }

    fn shown(choice: &Choice) -> Plan {
        Plan::Sorted(choice.request().unwrap())
    }

    #[test]
    fn a_choice_greets_only_when_restored_and_sent_on_the_first_open() {
        let drama = genre("Drama");
        let cases = [
            (
                "a restored choice greets on the first open",
                &drama,
                shown(&drama),
                true,
                true,
            ),
            (
                "a restored choice does not greet again",
                &drama,
                shown(&drama),
                false,
                false,
            ),
            (
                "the default does not greet",
                &Choice::default(),
                Plan::Plain,
                true,
                false,
            ),
            (
                "a refused choice does not greet",
                &drama,
                Plan::Refused("gone".into()),
                true,
                false,
            ),
            (
                "a choice shown plainly for want of values does not greet",
                &drama,
                Plan::Plain,
                true,
                false,
            ),
        ];
        for (label, choice, plan, first, expected) in cases {
            assert_eq!(greets(choice, &plan, first), expected, "{label}");
        }
    }

    #[test]
    fn without_the_librarys_values_the_choice_is_not_sent() {
        assert_eq!(plan(&genre("Drama"), None), Plan::Plain);
    }

    #[test]
    fn a_choice_the_library_no_longer_lists_is_refused_before_sending() {
        let values = ItemFilterValues {
            sorts: vec![SortKey::Title],
            ..ItemFilterValues::default()
        };
        assert!(matches!(
            plan(&sorted(SortKey::Duration, false), Some(&values)),
            Plan::Refused(_)
        ));
    }

    #[test]
    fn a_sorted_first_page_asks_the_server_for_that_order() {
        let session = session(|_, _, _| Ok(Vec::new()));
        let request = sorted(SortKey::Added, true).request().unwrap();
        ready(first(&session, &movies().id, &request, 500));
        assert_eq!(
            session.sorted_asked(),
            [(
                movies().id,
                Some(ItemSort {
                    key: SortKey::Added,
                    descending: true
                }),
                None
            )]
        );
    }

    #[test]
    fn a_sorted_first_page_is_in_the_servers_order() {
        let session = session(|_, _, _| Ok(vec![movie("2", "Heat"), movie("1", "Arrival")]));
        let request = sorted(SortKey::Added, true).request().unwrap();
        let First::Items(page) = ready(first(&session, &movies().id, &request, 500)) else {
            panic!("no items");
        };
        assert_eq!(titles(&page.items), ["Heat", "Arrival"]);
    }

    #[test]
    fn a_genre_narrows_the_movies_and_the_count_says_of_how_many() {
        // The server keeps 4 of the 8.
        let session = session(|_, _, _| Ok(eight_films().into_iter().take(4).collect()));
        let request = genre("Drama").request().unwrap();
        let First::Items(kept) = ready(first(&session, &movies().id, &request, 500)) else {
            panic!("no items");
        };
        let all = ready(session.items(&movies().id, 0, 1)).unwrap().total;
        assert_eq!(count_text(Some(kept.total), all, films()), "4 of 8 films");
    }

    /// A music library lists genres only; Watched is not added for it.
    #[test]
    fn a_music_library_has_no_watched_section() {
        let values = ItemFilterValues {
            genres: vec![Counted {
                value: "Jazz".into(),
                count: None,
            }],
            sorts: vec![SortKey::Title, SortKey::Added],
            filters: vec![FilterPart::Genres],
            ..ItemFilterValues::default()
        };
        assert!(
            !sections(&values, MetaScope::Home, &known())
                .iter()
                .any(|s| s.part == Part::Filter(FilterPart::Watched))
        );
    }

    #[test]
    fn a_filter_that_keeps_nothing_is_the_empty_state() {
        let session = session(|_, _, _| Ok(Vec::new()));
        let mut choice = genre("Horror");
        choice.set(&Value::Resolution(Resolution::Uhd), true);
        let request = choice.request().unwrap();
        assert!(matches!(
            ready(first(&session, &movies().id, &request, 500)),
            First::Nothing(_)
        ));
    }

    #[test]
    fn a_sort_the_server_refuses_after_all_falls_back() {
        // The library listed duration before it changed; the server no
        // longer has it.
        let session = session(|_, _, _| Err(BackendError::InvalidInput("no duration".into())));
        let request = sorted(SortKey::Duration, true).request().unwrap();
        assert!(matches!(
            ready(first(&session, &movies().id, &request, 500)),
            First::Refused
        ));
    }

    #[test]
    fn an_error_other_than_a_refusal_is_a_failure() {
        assert!(matches!(
            answer_to(BackendError::Unreachable("down".into())),
            First::Failed(_)
        ));
    }

    /// Home is no scope at all: a library in Home with nothing else
    /// chosen asks as a plain one, and Clear all is back in Home.
    #[test]
    fn home_is_kept_as_no_scope() {
        let mut choice = Choice::default();
        choice.set_scope(MetaScope::All);
        assert_eq!(choice.scope(), MetaScope::All);
        assert!(choice.request().is_some());
        choice.set_scope(MetaScope::Home);
        assert_eq!(choice, Choice::default());
        assert_eq!(choice.request(), None);
    }

    /// The scope is in the header bar, not the badge or the chips.
    #[test]
    fn a_scope_has_no_chip_and_no_count_in_the_badge() {
        let mut choice = Choice::default();
        choice.set_scope(MetaScope::Federated);
        assert!(chips(&choice, &[], &known()).is_empty());
        assert_eq!(parts_in_use(&choice.filter), 0);
    }

    /// The board's titles: Home filtered, Federated, All.
    #[test]
    fn the_count_names_the_scope() {
        let home = |kept, scope| {
            let (n, rest) = scoped_count_parts(kept, 412, films(), scope, "Home Media");
            n + &rest
        };
        assert_eq!(home(None, MetaScope::Home), "412 films on Home Media");
        assert_eq!(
            home(Some(160), MetaScope::Home),
            "160 of 412 films on Home Media"
        );
        assert_eq!(
            home(Some(236), MetaScope::Federated),
            "236 films on your other servers"
        );
        assert_eq!(
            home(Some(648), MetaScope::All),
            "648 films from all your servers"
        );
    }

    /// Only a library whose values list the Scope part has the control.
    #[test]
    fn the_scope_control_shows_where_the_part_is_offered() {
        let offered = ItemFilterValues {
            filters: vec![FilterPart::Scope],
            ..ItemFilterValues::default()
        };
        assert!(offers_scope(Some(&offered)));
        assert!(!offers_scope(Some(&ItemFilterValues::default())));
        assert!(!offers_scope(None));
    }

    /// The offline notice names each source with its server.
    #[test]
    fn the_notice_names_each_offline_source() {
        assert_eq!(offline_text(&[]), None);
        let kids = source("plex:cabin:3", "Kids", "Cabin");
        assert_eq!(
            offline_text(std::slice::from_ref(&kids)).as_deref(),
            Some("Kids (Cabin) is offline. Some items are missing.")
        );
        let films = source("plex:cabin:4", "Films", "Cabin");
        assert_eq!(
            offline_text(&[kids, films]).as_deref(),
            Some("Kids (Cabin) and Films (Cabin) are offline. Some items are missing.")
        );
    }

    /// A meta library's sources on three Spoolframe servers: this one's
    /// own on two Plex servers (Tower, Cabin), Bob's two and Carol's one.
    fn mixed_sources() -> Vec<LibrarySource> {
        vec![
            source("plex:1", "Movies", "Tower"),
            source("fed:bobbobbobbobbobb:plex:1", "Movies", "Bob's Plex"),
            source("plex:cabin:3", "Kids", "Cabin"),
            source("fed:bobbobbobbobbobb:plex:7", "Docs", "Bob's Plex"),
            source("fed:carolcarolcarolc:plex:2", "Films", "Attic"),
        ]
    }

    /// Movies in All: every source listed.
    fn movies_values() -> ItemFilterValues {
        ItemFilterValues {
            filters: vec![FilterPart::Sources, FilterPart::Scope, FilterPart::Watched],
            sources: mixed_sources(),
            ..ItemFilterValues::default()
        }
    }

    /// Movies in Federated: the paired servers' sources alone.
    fn federated_values() -> ItemFilterValues {
        let mut values = movies_values();
        values.sources.retain(|s| Server::of(&s.id) != Server::Home);
        values
    }

    fn bob() -> Server {
        Server::Paired("bobbobbobbobbobb".into())
    }

    fn carol() -> Server {
        Server::Paired("carolcarolcarolc".into())
    }

    /// The servers as the app knows them, in its order.
    fn known() -> Vec<(Server, String)> {
        vec![
            (Server::Home, "Home Media".into()),
            (bob(), "Bob's Media".into()),
            (carol(), "Carol's Media".into()),
        ]
    }

    /// In `scope`, with `servers` picked.
    fn on_servers(scope: MetaScope, servers: &[Server]) -> Choice {
        let mut choice = Choice::default();
        choice.set_scope(scope);
        choice.servers = servers.to_vec();
        choice
    }

    fn ids(keys: &[&str]) -> Vec<LibraryId> {
        keys.iter().map(|k| k.parse().unwrap()).collect()
    }

    fn pick(choice: &mut Choice, key: &str) {
        choice.set(&Value::Source(key.parse().unwrap()), true);
    }

    /// The asked filter's sources.
    fn asked_sources(choice: &Choice, values: Option<&ItemFilterValues>) -> Option<Vec<LibraryId>> {
        Some(choice.request_in(values)?.filter?.sources)
    }

    /// A source's Spoolframe server is in its id, not its Plex server's
    /// name: this one's own on two Plex servers are both Home.
    #[test]
    fn a_source_is_on_the_server_its_id_names() {
        let servers: Vec<Server> = mixed_sources().iter().map(|s| Server::of(&s.id)).collect();
        assert_eq!(servers, [Server::Home, bob(), Server::Home, bob(), carol()]);
    }

    /// This server alone asks for each of its own sources, whichever Plex
    /// server they are on.
    #[test]
    fn a_server_alone_asks_for_each_of_its_sources() {
        let choice = on_servers(MetaScope::All, &[Server::Home]);
        assert_eq!(
            asked_sources(&choice, Some(&movies_values())),
            Some(ids(&["plex:1", "plex:cabin:3"]))
        );
    }

    /// With sources picked on it, those alone are asked.
    #[test]
    fn sources_picked_on_a_server_are_asked_as_they_are() {
        let mut choice = on_servers(MetaScope::All, &[bob()]);
        pick(&mut choice, "fed:bobbobbobbobbobb:plex:7");
        assert_eq!(
            asked_sources(&choice, Some(&movies_values())),
            Some(ids(&["fed:bobbobbobbobbobb:plex:7"]))
        );
    }

    /// Asking a server's sources leaves the saved picks as they were.
    #[test]
    fn asking_a_servers_sources_does_not_pick_them() {
        let choice = on_servers(MetaScope::Federated, &[bob()]);
        let _ = choice.request_in(Some(&federated_values()));
        assert!(choice.filter.sources.is_empty());
    }

    /// Without the library's list a server's sources are not known: no
    /// request is made early for it.
    #[test]
    fn a_server_alone_makes_no_request_without_the_list() {
        assert_eq!(on_servers(MetaScope::Federated, &[bob()]).request(), None);
    }

    /// A server picked is a filter: Clear all is offered.
    #[test]
    fn a_server_picked_filters() {
        assert!(on_servers(MetaScope::Federated, &[carol()]).filters());
    }

    /// Home has no Server section: its picks go.
    #[test]
    fn back_in_home_no_server_is_picked() {
        let mut choice = on_servers(MetaScope::All, &[carol()]);
        choice.set_scope(MetaScope::Home);
        assert!(choice.servers.is_empty());
    }

    /// From All to Federated: a paired server stays, this one goes, its
    /// sources with it.
    #[test]
    fn a_server_the_new_scope_does_not_list_is_dropped() {
        let mut choice = on_servers(MetaScope::All, &[Server::Home, bob()]);
        pick(&mut choice, "plex:1");
        pick(&mut choice, "fed:bobbobbobbobbobb:plex:1");
        choice.set_scope(MetaScope::Federated);
        choice.keep_listed(&federated_values());
        assert_eq!(
            (choice.servers.clone(), choice.filter.sources.clone()),
            (vec![bob()], ids(&["fed:bobbobbobbobbobb:plex:1"]))
        );
    }

    /// Federated is the paired servers': this one is never kept there,
    /// whatever the list.
    #[test]
    fn federated_keeps_no_pick_of_this_server() {
        let mut choice = on_servers(MetaScope::Federated, &[Server::Home, bob()]);
        choice.keep_listed(&movies_values());
        assert_eq!(choice.servers, [bob()]);
    }

    /// From Federated to All every pick is still listed, and stays.
    #[test]
    fn a_server_still_listed_stays() {
        let mut choice = on_servers(MetaScope::Federated, &[carol()]);
        pick(&mut choice, "fed:carolcarolcarolc:plex:2");
        let before = choice.clone();
        choice.set_scope(MetaScope::All);
        choice.keep_listed(&movies_values());
        assert_eq!(
            (choice.servers, choice.filter.sources),
            (before.servers, before.filter.sources)
        );
    }

    /// Unpicking a server drops the sources picked on it, and keeps those
    /// on the servers still picked.
    #[test]
    fn unpicking_a_server_drops_its_sources() {
        let mut choice = on_servers(MetaScope::All, &[bob(), carol()]);
        pick(&mut choice, "fed:bobbobbobbobbobb:plex:7");
        pick(&mut choice, "fed:carolcarolcarolc:plex:2");
        let before = choice.clone();
        choice.set(&Value::Server(carol()), false);
        choice.settle(&before, &movies_values());
        assert_eq!(choice.filter.sources, ids(&["fed:bobbobbobbobbobb:plex:7"]));
    }

    /// The last server unpicked takes its sources too.
    #[test]
    fn unpicking_the_last_server_drops_its_sources() {
        let mut choice = on_servers(MetaScope::All, &[Server::Home]);
        pick(&mut choice, "plex:cabin:3");
        let before = choice.clone();
        choice.set(&Value::Server(Server::Home), false);
        choice.settle(&before, &movies_values());
        assert!(choice.filter.sources.is_empty());
    }

    /// A source on a server not picked would be a hidden row still
    /// filtering: picking another server drops it.
    #[test]
    fn picking_a_server_drops_sources_off_it() {
        let mut choice = on_servers(MetaScope::All, &[]);
        pick(&mut choice, "fed:carolcarolcarolc:plex:2");
        let before = choice.clone();
        choice.set(&Value::Server(bob()), true);
        choice.settle(&before, &movies_values());
        assert!(choice.filter.sources.is_empty());
    }

    /// Clear all: no server, no part, back in Home; the sort stays.
    #[test]
    fn clearing_all_drops_the_servers_too() {
        let mut choice = on_servers(MetaScope::All, &[carol()]);
        choice.sort = ItemSort {
            key: SortKey::Added,
            descending: true,
        };
        choice.clear_filters();
        assert_eq!(
            choice,
            Choice {
                sort: choice.sort,
                ..Choice::default()
            }
        );
    }

    fn titles_of(sections: &[Section]) -> Vec<&'static str> {
        sections.iter().map(|s| s.title).collect()
    }

    /// The Server section's rows, by label.
    fn server_rows(values: &ItemFilterValues, scope: MetaScope) -> Vec<String> {
        server_rows_in(values, scope, &known())
    }

    /// The Server section's rows, by label, as `known` calls them.
    fn server_rows_in(
        values: &ItemFilterValues,
        scope: MetaScope,
        known: &[(Server, String)],
    ) -> Vec<String> {
        sections(values, scope, known)
            .into_iter()
            .find(|s| s.part == Part::Servers)
            .map(|s| match s.body {
                Body::Checks(rows) => rows.into_iter().map(|c| c.label).collect(),
                Body::Years(_) => panic!("server rows are checks"),
            })
            .unwrap_or_default()
    }

    /// Home's sources are this server's own: no Server section.
    #[test]
    fn home_has_no_server_section() {
        let sections = sections(&movies_values(), MetaScope::Home, &known());
        assert_eq!(titles_of(&sections), ["Source", "Watched"]);
    }

    /// Past Home, Server leads the pane, then Source.
    #[test]
    fn past_home_the_servers_lead_the_pane() {
        for (scope, values) in [
            (MetaScope::Federated, federated_values()),
            (MetaScope::All, movies_values()),
        ] {
            let sections = sections(&values, scope, &known());
            assert_eq!(
                titles_of(&sections),
                ["Server", "Source", "Watched"],
                "{scope:?}"
            );
        }
    }

    /// Federated lists the paired servers alone, each once, by their names.
    #[test]
    fn federated_lists_the_paired_servers() {
        assert_eq!(
            server_rows(&federated_values(), MetaScope::Federated),
            ["Bob's Media", "Carol's Media"]
        );
    }

    /// All lists this server first, then the paired ones; never a Plex
    /// server's name.
    #[test]
    fn all_lists_this_server_and_the_paired_ones() {
        assert_eq!(
            server_rows(&movies_values(), MetaScope::All),
            ["Home Media", "Bob's Media", "Carol's Media"]
        );
    }

    /// The servers come in the app's order, not the sources': with Carol's
    /// ahead of Bob's (Bob's offline), Carol's is first.
    #[test]
    fn the_servers_come_in_the_apps_order() {
        let known = [
            (Server::Home, "Home Media".to_owned()),
            (carol(), "Carol's Media".to_owned()),
            (bob(), "Bob's Media".to_owned()),
        ];
        assert_eq!(
            servers_in(&mixed_sources(), MetaScope::All, &known),
            [Server::Home, carol(), bob()]
        );
    }

    /// A paired server the app does not know yet still lists, after the
    /// known ones, and is not called by its id.
    #[test]
    fn a_server_not_known_yet_is_a_paired_server() {
        let known = [
            (Server::Home, "Home Media".to_owned()),
            (carol(), "Carol's Media".to_owned()),
        ];
        let mut values = federated_values();
        values.sources.reverse();
        assert_eq!(
            server_rows_in(&values, MetaScope::Federated, &known),
            ["Carol's Media", "a paired server"]
        );
    }

    /// Source rows still name each source's Plex server.
    #[test]
    fn source_rows_keep_their_plex_server() {
        let sections = sections(&movies_values(), MetaScope::All, &known());
        let Body::Checks(rows) = &sections[1].body else {
            panic!("source rows are checks");
        };
        assert_eq!(rows[2].server.as_deref(), Some("Cabin"));
    }

    /// The source rows the pane shows: with Bob's picked, his two.
    #[test]
    fn source_rows_narrow_to_the_servers_picked() {
        let choice = on_servers(MetaScope::All, &[bob()]);
        let shown: Vec<String> = mixed_sources()
            .into_iter()
            .filter(|s| choice.shows_source(s))
            .map(|s| s.title)
            .collect();
        assert_eq!(shown, ["Movies", "Docs"]);
    }

    /// With no server picked every source row shows.
    #[test]
    fn with_no_server_picked_every_source_row_shows() {
        let choice = on_servers(MetaScope::All, &[]);
        assert!(mixed_sources().iter().all(|s| choice.shows_source(s)));
    }

    /// One source row alone is no choice: the Source section hides.
    #[test]
    fn one_source_row_hides_the_source_section() {
        let choice = on_servers(MetaScope::All, &[carol()]);
        assert!(!choice.shows_sources(&mixed_sources()));
    }

    /// Two rows or more show the section.
    #[test]
    fn two_source_rows_show_the_source_section() {
        let choice = on_servers(MetaScope::All, &[bob()]);
        assert!(choice.shows_sources(&mixed_sources()));
    }

    /// A source picked keeps the section, one row or not, so it can be
    /// unpicked there.
    #[test]
    fn a_source_picked_shows_the_source_section() {
        let mut choice = on_servers(MetaScope::All, &[carol()]);
        pick(&mut choice, "fed:carolcarolcarolc:plex:2");
        assert!(choice.shows_sources(&mixed_sources()));
    }

    /// Ticking a server row picks it.
    #[test]
    fn a_server_row_picks_its_server() {
        let mut choice = on_servers(MetaScope::Federated, &[]);
        choice.set(&Value::Server(carol()), true);
        assert!(choice.has(&Value::Server(carol())));
    }

    /// Bob's picked, his Docs, and Unwatched.
    fn on_bobs() -> Choice {
        let mut choice = on_servers(MetaScope::All, &[bob()]);
        pick(&mut choice, "fed:bobbobbobbobbobb:plex:7");
        choice.set(&Value::Watched(WatchedState::Unwatched), true);
        choice
    }

    /// A server picked is a chip of its own, by its name, before the
    /// sources'.
    #[test]
    fn each_server_picked_is_a_chip_before_the_sources() {
        let texts: Vec<String> = chips(&on_bobs(), &mixed_sources(), &known())
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(
            texts,
            ["Server: Bob's Media", "Docs · Bob's Plex", "Unwatched"]
        );
    }

    /// Removing a server's chip unpicks it and, settled, its sources; the
    /// rest stays.
    #[test]
    fn a_server_s_chip_takes_off_the_server_and_its_sources() {
        let mut choice = on_bobs();
        let before = choice.clone();
        let bobs = chips(&choice, &mixed_sources(), &known()).remove(0);
        choice.remove(&bobs.remove);
        choice.settle(&before, &movies_values());
        assert_eq!(
            (
                choice.servers.len(),
                choice.filter.sources.len(),
                choice.filter.watched.as_slice()
            ),
            (0, 0, &[WatchedState::Unwatched][..])
        );
    }

    /// The badge counts each server as it counts each source: Bob's, Docs
    /// and Unwatched are 3.
    #[test]
    fn the_badge_counts_each_server() {
        assert_eq!(on_bobs().badge(), 3);
    }

    /// The Server section's Reset shows while one is picked, and unpicks
    /// them all.
    #[test]
    fn the_server_reset_unpicks_every_server() {
        let mut choice = on_servers(MetaScope::All, &[Server::Home, carol()]);
        assert!(choice.uses(Part::Servers));
        choice.clear(Part::Servers);
        assert!(!choice.uses(Part::Servers));
    }

    /// A filtered page that keeps nothing still says which sources were
    /// out of reach.
    #[test]
    fn an_empty_page_keeps_its_offline_sources() {
        let kids = source("plex:cabin:3", "Kids", "Cabin");
        let session = session(|_, _, _| Ok(Vec::new()))
            .with_offline_sources(&movies().id, vec![kids.clone()]);
        let request = genre("Horror").request().unwrap();
        let First::Nothing(offline) = ready(first(&session, &movies().id, &request, 500)) else {
            panic!("not the empty state");
        };
        assert_eq!(offline, [kids]);
    }
}
