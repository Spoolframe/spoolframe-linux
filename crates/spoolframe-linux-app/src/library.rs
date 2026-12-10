//! A library as a grid of posters that loads as it scrolls.
//!
//! A library can hold thousands of items, and the server serves them in
//! pages (100 items by default, a setting; at most 500). The grid is a GtkGridView over a list as long as
//! the library: it builds widgets only for the rows on screen and recycles
//! them, and a page is fetched the first time one of its items comes into
//! view. Until then its items are placeholder tiles.
//!
//! Libraries change rarely, so a session keeps each one's items in memory
//! ([`Cache`]): opening a library again shows it at once, and the pages
//! already seen are fetched again in the background to pick up changes.
//! Every library's first page is fetched in the background as soon as the
//! libraries are known, so even a first visit rarely waits.
//!
//! A library can be sorted from the header bar's Sort menu and filtered
//! from the Filters pane beside the grid ([`View`]), by what it says it
//! offers. Sorted or filtered pages are fetched afresh and not kept; the
//! choice itself is saved per profile and library ([`SavedChoices`]), and
//! comes back when the library opens again, after a restart too, with a
//! toast the first time in a session.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::prelude::*;
use gtk::{gio, glib};
use spoolframe_linux_core::backend::{
    BackendError, Counted, FilterPart, ItemFilterValues, ItemSort, LibrarySource, MetaScope,
    Session, SortKey,
};
use spoolframe_types::{Item, Library, LibraryId};
use tracing::Instrument as _;
use tracing::field::Empty;

use crate::library_browse::{
    self as browse, Body, Choice, First, Noun, Part, Plan, Request, Section, Value,
};
use crate::perf::{self, Cause};
use crate::saved_choices::SavedChoices;
use crate::views::{self, Cards};

// A span here that is a root of its own names `parent` (and
// `follows_from`) before `target`: tracing-attributes 0.1.31 refuses
// either after a `target` (its duplicate check reads the wrong argument).

/// The scroller's class while a change is on its way ([`View::pending`]).
const PENDING: &str = "library-pending";

/// The root page shows something else in `scroller`: a change still on
/// its way to a library page no longer dims it, nor keeps it from clicks.
pub fn left(scroller: &gtk::ScrolledWindow) {
    scroller.remove_css_class(PENDING);
    scroller.set_can_target(true);
}

/// How many items a page asks for: the setting read at start-up
/// ([`set_page_size`], Settings › Connection › Library), the default
/// until then. The server's largest is 500.
static PAGE_SIZE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(crate::settings::DEFAULT_PAGE_SIZE);

/// Sets the page size for this run; once, at start-up, before a library
/// is fetched: a page fetched is kept by the size it was asked for.
pub fn set_page_size(size: u32) {
    PAGE_SIZE.store(size, std::sync::atomic::Ordering::Relaxed);
}

/// The page size this run.
fn page_size() -> u32 {
    PAGE_SIZE.load(std::sync::atomic::Ordering::Relaxed)
}

/// One cell of the grid: an item once its page has loaded.
type Cell = Option<Item>;

/// Shared by the grid's factory and its page fetches.
struct Pages {
    session: Arc<dyn Session>,
    library: Library,
    store: gio::ListStore,
    /// Pages fetched or being fetched.
    asked: RefCell<HashSet<u32>>,
    /// How its items are ordered and kept; `None` for the library as
    /// `items` gives it.
    request: Option<Request>,
    /// Told when the server refuses `request` for a later page: the
    /// library changed since it listed what it offers.
    refused: Option<Rc<dyn Fn()>>,
    /// A meta library's sources the last page fetched left out, their
    /// server out of reach.
    offline: RefCell<Vec<LibrarySource>>,
}

impl Pages {
    /// Fetches the page holding `position`, unless it was asked for.
    fn want(self: &Rc<Self>, position: u32) {
        if perf::experiments().no_bind_paging {
            return;
        }
        let page = position / page_size();
        if self.asked.borrow_mut().insert(page) {
            self.fetch(page, Asker::Bind(position));
        }
    }

    /// Fetches `page` and puts its items in place. Its own root, linked
    /// to what asked (a scroll, a refresh behind an opened library): as a
    /// child it would hold that span open until the page came, and an
    /// interaction would seem to last as long as its background work.
    #[tracing::instrument(
        parent = None,
        follows_from = [tracing::Span::current().id()],
        target = "spoolframe_perf",
        level = "trace",
        name = "library.page",
        skip_all,
        fields(
            page,
            sorted = self.request.is_some(),
            by = by.as_str(),
            position = by.position(),
            returned = Empty,
            total = Empty,
            outcome = Empty,
        )
    )]
    fn fetch(self: &Rc<Self>, page: u32, by: Asker) {
        let session = self.session.clone();
        let id = self.library.id.clone();
        let request = self.request.clone();
        let fetch = perf::spawn_timed(async move {
            browse::page(
                session.as_ref(),
                &id,
                request.as_ref(),
                page * page_size(),
                page_size(),
            )
            .await
        });
        let pages = Rc::downgrade(self);
        glib::spawn_future_local(
            async move {
                let result = fetch.output().await;
                let span = tracing::Span::current();
                let Some(pages) = pages.upgrade() else {
                    span.record("outcome", "gone");
                    return;
                };
                match result {
                    Ok(Ok(fetched)) => {
                        span.record("returned", fetched.items.len());
                        span.record("total", fetched.total);
                        span.record("outcome", "ok");
                        pages.resize(fetched.total);
                        pages.fill(page * page_size(), fetched.items);
                        pages.offline.replace(fetched.unavailable_sources);
                    }
                    Ok(Err(BackendError::InvalidInput(why))) if pages.refused.is_some() => {
                        span.record("outcome", "refused");
                        tracing::info!(why, page, "sorted library page refused");
                        if let Some(refused) = &pages.refused {
                            refused();
                        }
                    }
                    Ok(Err(e)) => {
                        span.record("outcome", "error");
                        tracing::warn!(error = %e, page, "library page not loaded");
                        // Asked again when its items come into view again.
                        pages.asked.borrow_mut().remove(&page);
                    }
                    Err(e) => {
                        span.record("outcome", "error");
                        tracing::warn!(error = %e, page, "library page fetch failed")
                    }
                }
            }
            .in_current_span(),
        );
    }

    /// Makes the list as long as the library now is: placeholders added at
    /// the end, or cells taken off it.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "pages.resize",
        skip_all,
        fields(total, before = self.store.n_items(), alloc_us = Empty, splice_us = Empty)
    )]
    fn resize(&self, total: u32) {
        let total = perf::experiments()
            .cap_model
            .map_or(total, |cap| total.min(cap));
        let now = self.store.n_items();
        let span = tracing::Span::current();
        if total > now {
            let started = std::time::Instant::now();
            let more: Vec<glib::BoxedAnyObject> = (now..total)
                .map(|_| glib::BoxedAnyObject::new(None as Cell))
                .collect();
            span.record("alloc_us", perf::micros(started.elapsed()));
            let started = std::time::Instant::now();
            self.store.splice(now, 0, &more);
            span.record("splice_us", perf::micros(started.elapsed()));
        } else if total < now {
            let started = std::time::Instant::now();
            self.store
                .splice(total, now - total, &[] as &[glib::BoxedAnyObject]);
            span.record("splice_us", perf::micros(started.elapsed()));
        }
    }

    /// Fetches again every page fetched before, to pick up changes.
    fn refresh(self: &Rc<Self>) {
        let pages: Vec<u32> = self.asked.borrow().iter().copied().collect();
        for page in pages {
            self.fetch(page, Asker::Refresh);
        }
    }

    /// Puts a page's items in place of its placeholders. Items past the
    /// list (the library grew since it was opened) are left out.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "pages.fill",
        skip_all,
        fields(offset, items = items.len(), convert_us = Empty, splice_us = Empty)
    )]
    fn fill(&self, offset: u32, items: Vec<Item>) {
        let span = tracing::Span::current();
        let started = std::time::Instant::now();
        let room = self.store.n_items().saturating_sub(offset) as usize;
        let cells: Vec<glib::BoxedAnyObject> = items
            .into_iter()
            .take(room)
            .map(|item| glib::BoxedAnyObject::new(Some(item) as Cell))
            .collect();
        span.record("convert_us", perf::micros(started.elapsed()));
        // Bound cards are made again here: the model says these items
        // changed.
        let started = std::time::Instant::now();
        self.store.splice(offset, cells.len() as u32, &cells);
        span.record("splice_us", perf::micros(started.elapsed()));
    }
}

/// What asked for a page, for its span.
#[derive(Debug, Clone, Copy)]
enum Asker {
    /// The grid bound a placeholder at this position.
    Bind(u32),
    /// The library opened again: its pages fetched before, again.
    Refresh,
    /// The SDK saw the page change.
    Changed,
}

impl Asker {
    fn as_str(self) -> &'static str {
        match self {
            Asker::Bind(_) => "bind",
            Asker::Refresh => "refresh",
            Asker::Changed => "changed",
        }
    }

    fn position(self) -> Option<u32> {
        match self {
            Asker::Bind(position) => Some(position),
            Asker::Refresh | Asker::Changed => None,
        }
    }
}

/// Each library's sort and filter, by its id.
type Choices = Rc<RefCell<SavedChoices>>;

/// The libraries of one session, as far as they have been fetched.
pub struct Cache {
    session: Arc<dyn Session>,
    libraries: RefCell<HashMap<String, Rc<Pages>>>,
    /// Loaded with the cache and saved on every change: a library opens
    /// sorted and filtered as it was left, until the choice is changed or
    /// cleared.
    choices: Choices,
    /// The libraries opened this session: a saved choice is "back" only
    /// on the first, not each time the library opens again.
    opened: RefCell<HashSet<String>>,
    /// The library page showing, or shown last. Its menus hold it only
    /// weakly; the next library opened replaces it, and so does the page
    /// itself in another scope.
    shown: Holder,
    /// The pages made for the library open, by scope ([`present`]).
    scoped: Scoped,
}

/// Where the library page showing is kept alive.
type Holder = Rc<RefCell<Option<Rc<View>>>>;

/// A library's pages made in each scope, to be shown again when the user
/// comes back to one and what it offers is the same: its menus, pane
/// and toggles are not made again. Only the library open's: opening
/// another forgets them, and with them the pages' hold on each other.
type Scoped = Rc<ScopedViews>;

/// The pages made in each scope ([`Scoped`]).
type ScopedViews = RefCell<Vec<(MetaScope, Rc<View>)>>;

impl Cache {
    /// The cache of `session`'s libraries, opening them as `choices` has
    /// them.
    pub fn new(session: Arc<dyn Session>, choices: SavedChoices) -> Rc<Self> {
        Rc::new(Self {
            session,
            libraries: RefCell::new(HashMap::new()),
            choices: Rc::new(RefCell::new(choices)),
            opened: RefCell::new(HashSet::new()),
            shown: Rc::new(RefCell::new(None)),
            scoped: Rc::default(),
        })
    }

    /// The profile's saved choices, read once the cache was made: a
    /// library opened before has them from now on.
    pub fn choices_read(&self, saved: SavedChoices) {
        self.choices.borrow_mut().read(saved);
    }

    /// Fetches `library`'s first page in the background, if it has not
    /// been fetched yet.
    #[tracing::instrument(
        parent = None,
        target = "spoolframe_perf",
        level = "trace",
        name = "library.interaction",
        skip_all,
        fields(interaction_id = perf::interaction_id(), cause = Cause::Prefetch.as_str())
    )]
    pub fn prefetch(self: &Rc<Self>, library: Library) {
        if self
            .libraries
            .borrow()
            .contains_key(&library.id.to_string())
        {
            return;
        }
        let cache = self.clone();
        glib::spawn_future_local(
            async move {
                if let Err(e) = cache.pages(library).await {
                    tracing::debug!(error = %e, "library not fetched ahead");
                }
            }
            .in_current_span(),
        );
    }

    /// `library`'s pages: kept ones, or a first page fetched now.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.first_page",
        skip_all,
        fields(cache = Empty, returned = Empty, total = Empty)
    )]
    async fn pages(&self, library: Library) -> Result<Rc<Pages>, BackendError> {
        let span = tracing::Span::current();
        let key = library.id.to_string();
        if let Some(pages) = self.libraries.borrow().get(&key) {
            span.record("cache", "hit");
            return Ok(pages.clone());
        }
        span.record("cache", "miss");
        let first = {
            let (session, id) = (self.session.clone(), library.id.clone());
            perf::spawn_timed(async move { session.items(&id, 0, page_size()).await })
                .output()
                .await
                .map_err(unfinished)??
        };
        span.record("returned", first.items.len());
        span.record("total", first.total);
        // Fetched twice at once (ahead, and by opening it): keep the first.
        if let Some(pages) = self.libraries.borrow().get(&key) {
            span.record("cache", "raced");
            return Ok(pages.clone());
        }
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let pages = Rc::new(Pages {
            session: self.session.clone(),
            library,
            store,
            asked: RefCell::new(HashSet::from([0])),
            request: None,
            refused: None,
            offline: RefCell::new(first.unavailable_sources),
        });
        pages.resize(first.total);
        pages.fill(0, first.items);
        self.libraries.borrow_mut().insert(key, pages.clone());
        Ok(pages)
    }

    /// The libraries changed (sharing, P9-12): the library page showing
    /// reads its sorts and filters again and, if its sources or values
    /// changed, is made again from them, quietly; a chosen source no
    /// longer listed is dropped. Its Filters pane stays as open as it was.
    #[tracing::instrument(
        parent = None,
        target = "spoolframe_perf",
        level = "trace",
        name = "library.interaction",
        skip_all,
        fields(interaction_id = perf::interaction_id(), cause = Cause::Refresh.as_str(), outcome = Empty)
    )]
    pub fn refresh_shown(&self) {
        let span = tracing::Span::current();
        let Some(view) = self.shown.borrow().clone() else {
            span.record("outcome", "nothing_shown");
            return;
        };
        let base = view.shared.base.clone();
        let choice = view.choice.borrow().clone();
        let shown = view.shared.values.clone();
        let open = view.widgets.filters.is_active();
        let values = values_in(&base.session, &base.library.id, choice.filter.scope);
        // A change the user makes meanwhile wins over this.
        let ticket = base.intent.get();
        glib::spawn_future_local(
            async move {
                let values = loaded(values.output().await);
                if values.is_none() || values == shown {
                    span.record("outcome", "unchanged");
                    return;
                }
                let holder = base.holder.clone();
                // Only if that page is still the one showing.
                if !holder
                    .borrow()
                    .as_ref()
                    .is_some_and(|v| Rc::ptr_eq(v, &view))
                {
                    span.record("outcome", "stale");
                    return;
                }
                match present(base, values, choice, false, Some(ticket), None).await {
                    Ok(true) => {
                        span.record("outcome", "rebuilt");
                        if let Some(view) = holder.borrow().as_ref() {
                            view.widgets.filters.set_active(open);
                        }
                    }
                    Ok(false) => {
                        span.record("outcome", "stale");
                    }
                    Err(e) => {
                        span.record("outcome", "error");
                        tracing::warn!(error = %e, "library not made again after sharing changed")
                    }
                }
            }
            .in_current_span(),
        );
    }

    /// The SDK's re-read of one of `library`'s pages at `offset` came back
    /// different: every page held for `library` that was fetched at that
    /// position is fetched again, plain or sorted or filtered, and gets
    /// the new value the SDK keeps. The SDK's key words the order its own
    /// way, so which of the pages it was is not told; a sorted page
    /// fetches again with its own sort and filter.
    #[tracing::instrument(
        parent = None,
        target = "spoolframe_perf",
        level = "trace",
        name = "library.interaction",
        skip_all,
        fields(interaction_id = perf::interaction_id(), cause = Cause::Refresh.as_str(), offset, refetched = Empty)
    )]
    pub fn changed(&self, library: &LibraryId, offset: u32) {
        let page = offset / page_size();
        let mut refetched = 0;
        for pages in self.held(library) {
            let refetch = pages.asked.borrow().contains(&page);
            if refetch {
                pages.fetch(page, Asker::Changed);
                refetched += 1;
            }
        }
        tracing::Span::current().record("refetched", refetched);
    }

    /// The pages held for `library`: the plain ones the cache keeps, and
    /// the sorted or filtered ones its grid shows, if it is showing them.
    /// A sorted list the grid left is not held: it is fetched again when
    /// chosen again.
    fn held(&self, library: &LibraryId) -> Vec<Rc<Pages>> {
        let mut held: Vec<Rc<Pages>> = self
            .libraries
            .borrow()
            .get(&library.to_string())
            .cloned()
            .into_iter()
            .collect();
        let shown = self
            .shown
            .borrow()
            .as_ref()
            .filter(|view| view.shared.base.library.id == *library)
            .and_then(|view| {
                let grid = view.shared.base.grid.borrow();
                let (_, shown) = grid.as_ref()?;
                shown.pages.borrow().clone()
            });
        if let Some(shown) = shown
            && !held.iter().any(|pages| Rc::ptr_eq(pages, &shown))
        {
            held.push(shown);
        }
        held
    }

    /// Opens `library` in `slots`: its grid, sorted and filtered as it was
    /// left, the header's Sort menu and Filters button, and the Filters
    /// pane; or what went wrong getting its first page. A library seen
    /// before shows at once, and refreshes behind it.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.open",
        skip_all,
        fields(kind = ?library.kind, kept = Empty)
    )]
    pub async fn open(
        &self,
        library: Library,
        cards: Rc<Cards>,
        slots: Slots,
    ) -> Result<(), BackendError> {
        let key = library.id.to_string();
        let choice = self.choices.borrow().get(&key).cloned().unwrap_or_default();
        // Asked alongside the first page, in the scope the library was
        // left in; the page works without it.
        let values = values_in(&self.session, &library.id, choice.filter.scope);
        // So is the sorted first page: the values only say whether the
        // library still offers it, which it mostly does.
        // Stopped as a later change's fetches are: it is this opening's.
        let inflight = Inflight::default();
        let early = ask_early(&self.session, &library.id, &choice, Some(&inflight));
        let kept = self.libraries.borrow().get(&key).cloned();
        tracing::Span::current().record("kept", kept.is_some());
        let plain = match kept {
            Some(pages) => {
                pages.refresh();
                pages
            }
            None => match self.pages(library.clone()).await {
                Ok(pages) => pages,
                Err(e) => {
                    // No page is made to show the early one in.
                    stop(&inflight);
                    return Err(e);
                }
            },
        };
        let values = loaded(values.output().await);
        let first_time = self.opened.borrow_mut().insert(key);
        let base = Base {
            session: self.session.clone(),
            library,
            cards,
            slots,
            plain,
            choices: self.choices.clone(),
            holder: self.shown.clone(),
            grid: Rc::default(),
            scoped: Rc::downgrade(&self.scoped),
            intent: Rc::default(),
            desired: Rc::default(),
            inflight,
        };
        present(base, values, choice, first_time, None, early)
            .await
            .map(|_| ())
    }
}

/// What a call that did not finish (stopped, or panicked) is told as.
fn unfinished(e: impl std::fmt::Display) -> BackendError {
    BackendError::Other(format!("the call did not finish: {e}"))
}

/// What every page of one library is made from, whatever its scope.
#[derive(Clone)]
struct Base {
    session: Arc<dyn Session>,
    library: Library,
    cards: Rc<Cards>,
    slots: Slots,
    /// The library unsorted and unfiltered, in Home: the cached pages,
    /// and the count a filter's is out of.
    plain: Rc<Pages>,
    choices: Choices,
    holder: Holder,
    /// The one grid its pages show, kept across scopes, sorts and filters
    /// ([`View::grid_for`]); made the first time.
    grid: KeptGrid,
    /// The cache's pages by scope, held weakly: they hold this, and a
    /// cache replaced lets go of the last library's grids and stores.
    scoped: Weak<ScopedViews>,
    /// The changes asked for this opening, counted: an answer to one
    /// overtaken by a later is dropped ([`View::choose`]). The one ticket
    /// every answer is checked against ([`View::current`]).
    intent: Rc<std::cell::Cell<u64>>,
    /// The choice on its way and not yet shown, if one is.
    desired: Rc<RefCell<Option<Choice>>>,
    /// The fetches on the runtime for the changes asked: stopped when a
    /// later one is asked, as their answers would be dropped.
    inflight: Inflight,
}

/// Fetches that a later change stops ([`Base::stop_inflight`]).
type Inflight = Rc<RefCell<Vec<tokio::task::AbortHandle>>>;

impl Base {
    /// Stops the fetches for earlier changes: a later change's answer is
    /// the one waited for, and the server need not finish theirs.
    fn stop_inflight(&self) {
        stop(&self.inflight);
    }

    /// Whether this opening's page still shows: the user did not go to
    /// another place meanwhile, nor open another library (or this one
    /// again) in its place.
    fn showing(&self) -> bool {
        self.holder.borrow().as_ref().is_some_and(|view| {
            Rc::ptr_eq(&view.shared.base.grid, &self.grid) && view.shows_in(&self.slots.scroller)
        })
    }
}

/// Stops `inflight`'s fetches not yet finished.
fn stop(inflight: &Inflight) {
    let handles: Vec<_> = inflight.borrow_mut().drain(..).collect();
    let mut stopped = 0;
    for handle in handles.iter().filter(|h| !h.is_finished()) {
        handle.abort();
        stopped += 1;
    }
    if stopped > 0 {
        tracing::trace!(target: perf::TARGET, stopped, "library.stopped");
    }
}

/// A library's kept grid and what it shows, once made.
type KeptGrid = Rc<RefCell<Option<(gtk::GridView, Rc<Shown>)>>>;

/// What [`values_in`] hands back: the values, and when they were ready.
type Values = perf::Spawned<Result<ItemFilterValues, BackendError>>;

/// The scope to ask `library`'s values in: a meta library's always named
/// (Home when none is chosen), as the SDK keeps `None` and Home apart and
/// would read them twice; none for any other library, which has no
/// scopes.
fn asked_scope(library: &LibraryId, scope: Option<MetaScope>) -> Option<MetaScope> {
    library
        .meta_kind()
        .map(|_| scope.unwrap_or(MetaScope::Home))
}

/// `library`'s sorts and filters in `scope`, fetched on the runtime.
fn values_in(session: &Arc<dyn Session>, library: &LibraryId, scope: Option<MetaScope>) -> Values {
    let (session, id) = (session.clone(), library.clone());
    let scope = asked_scope(library, scope);
    let span = tracing::trace_span!(
        target: "spoolframe_perf",
        "library.values",
        scope = ?scope,
        sources = Empty,
    );
    span.in_scope(|| {
        perf::spawn_timed(async move {
            let values = session.item_filter_values(&id, scope).await;
            if let Ok(values) = &values {
                tracing::Span::current().record("sources", values.sources.len());
            }
            values
        })
    })
}

/// The values, or `None` (logged) when they did not load.
fn loaded(
    values: Result<Result<ItemFilterValues, BackendError>, tokio::task::JoinError>,
) -> Option<ItemFilterValues> {
    match values {
        Ok(Ok(values)) => Some(values),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "library's sorts and filters not loaded");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "library's sorts and filters fetch failed");
            None
        }
    }
}

/// Builds the page of `base`'s library for `choice` with `values`, and
/// keeps it as the one showing. A source the values no longer list is
/// dropped first. With `first_time`, a saved choice that comes back is
/// told. False when, asked for with a `ticket`, it was stale and nothing
/// was put in.
#[tracing::instrument(
    target = "spoolframe_perf",
    level = "trace",
    name = "library.present",
    skip_all,
    fields(values = values.is_some(), sources_dropped = Empty, plan = Empty, reused = Empty, stale = Empty, early = Empty)
)]
async fn present(
    base: Base,
    values: Option<ItemFilterValues>,
    mut choice: Choice,
    first_time: bool,
    ticket: Option<u64>,
    early: Early,
) -> Result<bool, BackendError> {
    if let Some(values) = &values {
        let before = choice.clone();
        choice.keep_listed(values);
        // A source gone is gone from the saved choice too, so it does not
        // come back should the library list it again.
        tracing::Span::current().record("sources_dropped", choice != before);
        if choice != before {
            base.choices
                .borrow_mut()
                .set(&base.library.id.to_string(), choice.clone());
        }
    }
    let plan = browse::plan(&choice, values.as_ref());
    tracing::Span::current().record("plan", plan_kind(&plan));
    // A sorted or filtered first page is waited for as a plain one is,
    // so the page lands whole.
    let first = match &plan {
        Plan::Sorted(request) => match early_or_now(early, &base, request).await {
            First::Failed(e) => return Err(e),
            first => Some(first),
        },
        Plan::Plain | Plan::Refused(_) => None,
    };
    // Asked for while a page showed: not when a later change overtook
    // it, or the user went elsewhere.
    if let Some(ticket) = ticket
        && (base.intent.get() != ticket || !base.showing())
    {
        tracing::Span::current().record("stale", true);
        return Ok(false);
    }
    let greet = browse::greets(&choice, &plan, first_time);
    let holder = base.holder.clone();
    let view = scoped_view(base, values, choice.scope());
    if let Some(shown) = holder.borrow().as_ref() {
        shown.uninstall();
    }
    view.install();
    view.start(choice, first, greet);
    holder.replace(Some(view));
    Ok(true)
}

/// The page made before in `scope` for this library, when what it offers
/// is still `values`; else a new one, kept for next time. With the cache
/// gone, only made.
fn scoped_view(base: Base, values: Option<ItemFilterValues>, scope: MetaScope) -> Rc<View> {
    let Some(scoped) = base.scoped.upgrade() else {
        return View::new(Shared {
            noun: browse::noun(base.library.kind),
            base,
            values,
            scope,
        });
    };
    let mut scoped = scoped.borrow_mut();
    // Only this opening's: a library opened again is made afresh, its
    // grid and pages with it.
    scoped.retain(|(_, view)| Rc::ptr_eq(&view.shared.base.grid, &base.grid));
    let views = &mut *scoped;
    if let Some((_, view)) = views
        .iter()
        .find(|(kept, view)| *kept == scope && view.shared.values == values)
    {
        tracing::Span::current().record("reused", true);
        return view.clone();
    }
    views.retain(|(kept, _)| *kept != scope);
    let view = View::new(Shared {
        noun: browse::noun(base.library.kind),
        base,
        values,
        scope,
    });
    views.push((scope, view.clone()));
    view
}

/// A sorted first page asked for before the library's values came, and
/// what it asked.
type Early = Option<(Request, glib::JoinHandle<First>)>;

/// `choice`'s sorted first page, asked for now, alongside the values that
/// say whether the library still offers it; `None` for the plain library.
fn ask_early(
    session: &Arc<dyn Session>,
    library: &LibraryId,
    choice: &Choice,
    inflight: Option<&Inflight>,
) -> Early {
    let request = choice.request()?;
    let (session, id, asked) = (session.clone(), library.clone(), request.clone());
    let inflight = inflight.cloned();
    let first = glib::spawn_future_local(
        async move { sorted_first(&session, &id, &asked, inflight.as_ref()).await }
            .in_current_span(),
    );
    Some((request, first))
}

/// The early page when it asked for `request` (the values left the choice
/// as it was); else `request`'s, asked for now.
async fn early_or_now(early: Early, base: &Base, request: &Request) -> First {
    match early {
        Some((asked, first)) if asked == *request => {
            tracing::Span::current().record("early", true);
            first.await.unwrap_or_else(|e| First::Failed(unfinished(e)))
        }
        _ => {
            sorted_first(
                &base.session,
                &base.library.id,
                request,
                Some(&base.inflight),
            )
            .await
        }
    }
}

/// A plan's kind, for a span: never a refusal's reason, which is text.
fn plan_kind(plan: &Plan) -> &'static str {
    match plan {
        Plan::Plain => "plain",
        Plan::Sorted(_) => "sorted",
        Plan::Refused(_) => "refused",
    }
}

/// `request`'s first page of `library`, fetched on the runtime.
#[tracing::instrument(
    target = "spoolframe_perf",
    level = "trace",
    name = "library.sorted_first",
    skip_all,
    fields(
        sort = ?request.sort.map(|s| s.key),
        filter_parts = request.filter.as_ref().map_or(0, browse::parts_in_use),
        outcome = Empty,
        returned = Empty,
        total = Empty,
    )
)]
async fn sorted_first(
    session: &Arc<dyn Session>,
    library: &LibraryId,
    request: &Request,
    inflight: Option<&Inflight>,
) -> First {
    let (session, id, request) = (session.clone(), library.clone(), request.clone());
    let task = perf::spawn_timed(async move {
        browse::first(session.as_ref(), &id, &request, page_size()).await
    });
    if let Some(inflight) = inflight {
        inflight.borrow_mut().push(task.abort_handle());
    }
    let first = task
        .output()
        .await
        .unwrap_or_else(|e| First::Failed(unfinished(e)));
    let span = tracing::Span::current();
    match &first {
        First::Items(page) => {
            span.record("outcome", "items");
            span.record("returned", page.items.len());
            span.record("total", page.total);
        }
        First::Nothing(_) => {
            span.record("outcome", "nothing");
        }
        First::Refused => {
            span.record("outcome", "refused");
        }
        First::Failed(_) => {
            span.record("outcome", "error");
        }
    }
    first
}

/// Where a library page's parts go; the app's root page holds the places
/// and empties them when another root shows.
#[derive(Clone)]
pub struct Slots {
    /// The grid, or the empty state.
    pub scroller: gtk::ScrolledWindow,
    /// At the header bar's end: the Sort menu and the Filters button.
    pub controls: adw::Bin,
    /// Over the grid: the library's name and count, then the chips.
    pub bar: adw::Bin,
    /// Around the bar and the grid: its sidebar, at the right, is the
    /// Filters pane, and the grid stays in view beside it.
    pub pane: adw::OverlaySplitView,
    pub toasts: adw::ToastOverlay,
}

/// What a [`View`] is made from.
struct Shared {
    base: Base,
    /// What the library's items are called, for its count.
    noun: Noun,
    /// The scope it shows, which `values` are of.
    scope: MetaScope,
    /// What the library offers in the scope shown; `None` when that did
    /// not load, and the page has no menus.
    values: Option<ItemFilterValues>,
}

/// A library page: its grid, the Sort menu and the Filters pane.
pub struct View {
    shared: Shared,
    /// Its Filters button following the pane, while installed.
    pane: RefCell<Option<glib::Binding>>,
    /// The choice its grid shows; [`View::choice`] is the one asked for
    /// last, ahead of it while a change is on its way.
    displayed: RefCell<Choice>,
    /// Its toggles and menus at the header bar's end, made once.
    header: std::cell::OnceCell<gtk::Box>,
    choice: RefCell<Choice>,
    /// Set while the page sets its own controls to what it shows
    /// ([`View::sync`]): the handlers that sets off are the app's, and do
    /// nothing ([`acting`]).
    syncing: std::cell::Cell<bool>,
    /// What it put in the scroller last. A load's answer replaces it only
    /// while it is still there: the user has not gone elsewhere.
    shown: RefCell<Option<gtk::Widget>>,
    widgets: Widgets,
    /// What it told the user, for the tests: a toast overlay does not say.
    #[cfg(test)]
    toasted: RefCell<Vec<String>>,
}

/// The menu's, the pane's and the bar's widgets, to show a choice made
/// elsewhere (a chip removed, a fall back) in them.
struct Widgets {
    /// Home | Federated | All, before Sort; empty where the library
    /// offers no scope.
    scopes: Vec<(MetaScope, gtk::ToggleButton)>,
    sort: gtk::MenuButton,
    /// The Sort button's text: "Released · Newest".
    sort_label: gtk::Label,
    keys: Vec<(SortKey, gtk::CheckButton)>,
    /// The two direction rows, top first; which is which follows the key
    /// ([`browse::menu_directions`]).
    directions: [gtk::CheckButton; 2],
    /// The line under the Sort menu.
    note: gtk::Label,
    /// The keys the menu lists, for the note.
    offered: Vec<SortKey>,
    filters: gtk::ToggleButton,
    /// On the Filters button: how many parts are in use.
    badge: gtk::Label,
    /// The Filters pane, the split view's sidebar.
    pane: gtk::ScrolledWindow,
    /// The pane's Clear all.
    clear: gtk::Button,
    /// Watched's three toggles.
    toggles: Vec<(Value, gtk::ToggleButton)>,
    checks: Vec<(Value, gtk::CheckButton)>,
    /// Rows past a long section's first ones, shown once ticked or once
    /// "Show all" is pressed.
    more: Vec<gtk::CheckButton>,
    resets: Vec<(Part, gtk::Button)>,
    /// The source rows, each by its source, shown while on a server
    /// picked ([`Choice::shows_source`]), and each row's check.
    sources: Vec<(LibraryId, gtk::Widget, gtk::CheckButton)>,
    /// The Source section, shown with two rows or more to pick from, or
    /// while one is picked ([`Choice::shows_sources`]).
    source_section: Option<gtk::Box>,
    /// A long Source section's "Show all", and whether it was pressed: it
    /// folds the sources of the servers picked, not every source.
    source_fold: Option<(gtk::Button, Rc<std::cell::Cell<bool>>)>,
    /// The years offered, newest first, and the From and To dropdowns.
    years: Option<(Vec<u16>, gtk::DropDown, gtk::DropDown)>,
    bar: gtk::Box,
    /// Under the header bar: a meta library's sources out of reach.
    offline: adw::Banner,
    chips: gtk::FlowBox,
    /// The count's number, set apart, and the rest: "37", " of 412 films".
    count: (gtk::Label, gtk::Label),
    /// The two together, named as one line for a screen reader.
    counted: gtk::Box,
    empty: adw::StatusPage,
    /// By the count while a change is on its way ([`View::pending`]).
    loading: gtk::Spinner,
}

impl View {
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.view",
        skip_all
    )]
    fn new(shared: Shared) -> Rc<Self> {
        Rc::new_cyclic(|view: &Weak<View>| {
            let widgets = Widgets::new(view, &shared);
            View {
                pane: RefCell::new(None),
                displayed: RefCell::new(Choice::default()),
                header: std::cell::OnceCell::new(),
                shared,
                choice: RefCell::new(Choice::default()),
                syncing: std::cell::Cell::new(false),
                shown: RefCell::new(None),
                widgets,
                #[cfg(test)]
                toasted: RefCell::new(Vec::new()),
            }
        })
    }

    /// The change on its way is dropped: the user is back at what shows.
    fn take_back(self: &Rc<Self>) {
        let base = &self.shared.base;
        base.intent.set(base.intent.get() + 1);
        base.stop_inflight();
        self.give_up();
    }

    /// A change that did not come: the page goes back to what it shows,
    /// its controls and the choice saved with it.
    fn give_up(self: &Rc<Self>) {
        let base = &self.shared.base;
        base.desired.replace(None);
        let shown = self.displayed.borrow().clone();
        base.choices
            .borrow_mut()
            .set(&base.library.id.to_string(), shown.clone());
        self.choice.replace(shown);
        self.pending(false);
        self.sync();
    }

    /// Puts its menus, bar and pane in the root page's places. The pane
    /// opens closed; the Filters button and the pane (closed by a click
    /// beside it when it overlays) follow each other.
    fn install(&self) {
        let slots = &self.shared.base.slots;
        let header = self.header.get_or_init(|| self.widgets.header());
        slots.controls.set_child(Some(header));
        slots.bar.set_child(Some(&self.widgets.bar));
        slots.pane.set_sidebar(Some(&self.widgets.pane));
        let binding = self
            .widgets
            .filters
            .bind_property("active", &slots.pane, "show-sidebar")
            .bidirectional()
            .sync_create()
            .build();
        self.pane.replace(Some(binding));
    }

    /// Lets go of the pane, as another page takes the places: kept, it
    /// would follow the other page's Filters button.
    /// Its spinner stops: left while a change was on its way, it would
    /// still turn when shown again.
    fn uninstall(&self) {
        if let Some(binding) = self.pane.take() {
            binding.unbind();
        }
        self.stop_spinner();
    }

    /// The spinner by the count stops, as nothing is on its way to this
    /// page any more.
    fn stop_spinner(&self) {
        self.widgets.loading.set_visible(false);
        self.widgets.loading.set_spinning(false);
    }

    /// Shows `choice`, with its `first` page when it was fetched; a choice
    /// the library refuses falls back. With `greet`, the user is told the
    /// saved choice is back, once it shows.
    fn start(self: &Rc<Self>, choice: Choice, first: Option<First>, greet: bool) {
        self.choice.replace(choice.clone());
        self.sync();
        match (browse::plan(&choice, self.shared.values.as_ref()), first) {
            (Plan::Sorted(request), Some(first)) => {
                if let Some(e) = self.show(request, first, self.shared.base.intent.get()) {
                    self.toast(&e.to_string());
                }
            }
            (Plan::Refused(why), _) => self.fall_back(&why),
            _ => self.plain(),
        }
        // Not when the server refused it after all: that fell back.
        if greet && *self.choice.borrow() == choice {
            self.greet();
        }
    }

    /// "Your sort and filters for Movies are back.", with Clear all, which
    /// puts the library back to its default order and everything.
    fn greet(self: &Rc<Self>) {
        let text = browse::restored_text(&self.shared.base.library.title);
        let toast = crate::markup::toast(&text);
        toast.set_button_label(Some("Clear all"));
        toast.connect_button_clicked(on(&Rc::downgrade(self), |view| {
            view.change(Cause::Clear, |c| *c = Choice::default())
        }));
        self.shared.base.slots.toasts.add_toast(toast);
        #[cfg(test)]
        self.toasted.borrow_mut().push(text);
    }

    /// Changes the choice by `edit`, and shows it if it changed. One call
    /// is one interaction: its span is the root of the work it sets off,
    /// and ends with the last of it. While a change is on its way, `edit`
    /// changes that one: a sort picked while another scope comes is a
    /// sort in that scope.
    #[tracing::instrument(
        parent = None,
        target = "spoolframe_perf",
        level = "trace",
        name = "library.interaction",
        skip_all,
        fields(
            interaction_id = perf::interaction_id(),
            cause = cause.as_str(),
            origin = perf::origin(),
            experiment = perf::experiments().label.as_str(),
            shown_scope = ?self.choice.borrow().scope(),
            scope = Empty,
            sort = Empty,
            descending = Empty,
            filter_parts = Empty,
            outcome = Empty,
        )
    )]
    fn change(self: &Rc<Self>, cause: Cause, edit: impl FnOnce(&mut Choice)) {
        let desired = self.shared.base.desired.borrow().clone();
        let mut choice = desired
            .clone()
            .unwrap_or_else(|| self.choice.borrow().clone());
        let before = choice.clone();
        edit(&mut choice);
        // The values are the shown scope's: a choice in another is kept
        // to that scope's list as it comes ([`present`]).
        if let Some(values) = &self.shared.values
            && choice.scope() == self.choice.borrow().scope()
        {
            choice.settle(&before, values);
        }
        let span = tracing::Span::current();
        span.record("scope", tracing::field::debug(choice.scope()));
        span.record("sort", tracing::field::debug(choice.sort.key));
        span.record("descending", choice.sort.descending);
        span.record("filter_parts", choice.badge());
        if choice == *self.choice.borrow() {
            if desired.is_some_and(|desired| desired != choice) {
                // Back to what shows while another is on its way: that
                // one is dropped when it comes.
                span.record("outcome", "taken_back");
                self.take_back();
                return;
            }
            span.record("outcome", "no_change");
            return;
        }
        if desired.as_ref() == Some(&choice) {
            span.record("outcome", "on_its_way");
            return;
        }
        span.record("outcome", "changed");
        let _interaction = perf::begin();
        self.choose(choice);
    }

    /// Saves `choice` for the library, shows it in the menu, the pane and
    /// the bar, and loads the grid for it from its first page. In another
    /// scope the page is made again ([`View::rescope`]).
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.choose",
        skip_all,
        fields(branch = Empty)
    )]
    fn choose(self: &Rc<Self>, choice: Choice) {
        let base = &self.shared.base;
        base.choices
            .borrow_mut()
            .set(&base.library.id.to_string(), choice.clone());
        base.intent.set(base.intent.get() + 1);
        base.stop_inflight();
        base.desired.replace(Some(choice.clone()));
        if choice.scope() != self.choice.borrow().scope() {
            tracing::Span::current().record("branch", "rescope");
            self.pending(true);
            self.rescope(choice, base.intent.get());
            return;
        }
        tracing::Span::current().record("branch", "load");
        self.choice.replace(choice);
        self.sync();
        self.load();
    }

    /// Makes the page again for `choice` in another scope: the scope has
    /// its own sources and values (the paired servers' in Federated and
    /// All), so its menus and pane are built from them. The Filters pane
    /// stays as open as it was.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.rescope",
        skip_all,
        fields(generation = ticket, outcome = Empty)
    )]
    fn rescope(self: &Rc<Self>, choice: Choice, ticket: u64) {
        let base = self.shared.base.clone();
        let open = self.widgets.filters.is_active();
        let values = values_in(&base.session, &base.library.id, choice.filter.scope);
        base.inflight.borrow_mut().push(values.abort_handle());
        // Asked with the values, not after them ([`ask_early`]).
        let early = ask_early(
            &base.session,
            &base.library.id,
            &choice,
            Some(&base.inflight),
        );
        let toasts = base.slots.toasts.clone();
        let base_intent = base.intent.clone();
        let asker = Rc::downgrade(self);
        let interaction = perf::hold();
        glib::spawn_future_local(
            async move {
                let _interaction = interaction;
                let holder = base.holder.clone();
                let values = loaded(values.output().await);
                match present(base, values, choice, false, Some(ticket), early).await {
                    Ok(true) => {
                        tracing::Span::current().record("outcome", "ok");
                        if let Some(view) = holder.borrow().as_ref() {
                            view.widgets.filters.set_active(open);
                        }
                    }
                    Ok(false) => {
                        tracing::Span::current().record("outcome", "stale");
                        // Left for another place: nothing comes to the
                        // page that asked. Overtaken, the later change
                        // ends its spinner.
                        if base_intent.get() == ticket
                            && let Some(view) = asker.upgrade()
                        {
                            view.stop_spinner();
                        }
                    }
                    Err(_) if base_intent.get() != ticket => {
                        // Stopped, or overtaken: a later change is shown.
                        tracing::Span::current().record("outcome", "stale");
                    }
                    Err(e) => {
                        tracing::Span::current().record("outcome", "error");
                        tracing::warn!(error = %e, "library not loaded in its new scope");
                        // What showed stays, no longer pending, and so do
                        // its toggles and the choice saved; unless a later
                        // change is on its way.
                        if let Some(view) = holder.borrow().as_ref()
                            && view.shared.base.intent.get() == ticket
                        {
                            view.give_up();
                            toasts.add_toast(crate::markup::toast(&e.to_string()));
                        }
                    }
                }
            }
            .in_current_span(),
        );
    }

    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.load",
        skip_all,
        fields(generation = self.shared.base.intent.get(), plan = Empty, outcome = Empty)
    )]
    fn load(self: &Rc<Self>) {
        // The change asked for last ([`View::choose`]) is this one.
        let ticket = self.shared.base.intent.get();
        let choice = self.choice.borrow().clone();
        let plan = browse::plan(&choice, self.shared.values.as_ref());
        tracing::Span::current().record("plan", plan_kind(&plan));
        match plan {
            Plan::Plain => self.plain(),
            Plan::Refused(why) => self.fall_back(&why),
            Plan::Sorted(request) => {
                self.pending(true);
                let view = Rc::downgrade(self);
                let (session, id, inflight) = (
                    self.shared.base.session.clone(),
                    self.shared.base.library.id.clone(),
                    self.shared.base.inflight.clone(),
                );
                let interaction = perf::hold();
                glib::spawn_future_local(
                    async move {
                        let _interaction = interaction;
                        let first = sorted_first(&session, &id, &request, Some(&inflight)).await;
                        let span = tracing::Span::current();
                        let Some(view) = view.upgrade() else {
                            span.record("outcome", "gone");
                            return;
                        };
                        if !view.current(ticket) {
                            span.record("outcome", "stale");
                            // Left for another place: see `rescope`.
                            if view.shared.base.intent.get() == ticket {
                                view.stop_spinner();
                            }
                            return;
                        }
                        span.record("outcome", "shown");
                        if let Some(e) = view.show(request, first, ticket) {
                            view.give_up();
                            span.record("outcome", "error");
                            tracing::warn!(error = %e, "sorted library not loaded");
                            view.toast(&e.to_string());
                        }
                    }
                    .in_current_span(),
                );
            }
        }
    }

    /// The library as `items` gives it, and its own count.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.plain",
        skip_all
    )]
    fn plain(self: &Rc<Self>) {
        self.count(None);
        self.offline(&self.shared.base.plain.offline.borrow());
        self.put(self.grid_for(&self.shared.base.plain, false).upcast());
    }

    /// The library's grid showing `pages`, their paired servers' items
    /// badged with `servers`: the one made for this library before, its
    /// cards bound again in place, or a new one.
    fn grid_for(&self, pages: &Rc<Pages>, servers: bool) -> gtk::GridView {
        let base = &self.shared.base;
        if let Some((grid, shown)) = base.grid.borrow().as_ref() {
            // A new list starts at its top. Scrolled first: the cards bound
            // now are at the old offset, and bound again there they would
            // fetch the new list's pages around it. They are bound again
            // once the grid has moved ([`Shown::show`]).
            let scrolled = grid.vadjustment().filter(|a| a.value() > 0.0);
            if let Some(adjustment) = &scrolled {
                adjustment.set_value(0.0);
            }
            shown.show(pages, servers, scrolled.is_none());
            return grid.clone();
        }
        let (grid, shown) = kept_grid(base.cards.clone(), base.slots.scroller.width());
        shown.show(pages, servers, true);
        base.grid.replace(Some((grid.clone(), shown)));
        grid
    }

    /// While a change is on its way, the grid showing is dimmed and takes
    /// no clicks, and a spinner turns by the count: the toggle or the tick
    /// says at once what was asked, and this that it is coming, so the
    /// old content is not taken for the new. The next content put in
    /// ([`View::put`]) ends it, and so does a failure.
    fn pending(&self, on: bool) {
        let scroller = &self.shared.base.slots.scroller;
        if on {
            scroller.add_css_class(PENDING);
        } else {
            scroller.remove_css_class(PENDING);
        }
        scroller.set_can_target(!on);
        self.widgets.loading.set_visible(on);
        self.widgets.loading.set_spinning(on);
    }

    /// The notice under the header bar while `sources` are out of reach;
    /// hidden with none.
    fn offline(&self, sources: &[LibrarySource]) {
        let text = browse::offline_text(sources);
        let banner = &self.widgets.offline;
        banner.set_title(text.as_deref().unwrap_or_default());
        banner.set_revealed(text.is_some());
    }

    /// Whether what it put in last is still in `scroller`.
    fn shows_in(&self, scroller: &gtk::ScrolledWindow) -> bool {
        self.shown
            .borrow()
            .as_ref()
            .is_some_and(|shown| holds(scroller, shown))
    }

    /// Whether change `ticket` is the latest, and the page still shows.
    fn still(&self, ticket: u64) -> bool {
        self.shared.base.intent.get() == ticket && self.shows_in(&self.shared.base.slots.scroller)
    }

    /// [`View::still`], and the trace told why not.
    fn current(&self, ticket: u64) -> bool {
        let still = self.still(ticket);
        if !still {
            let latest = self.shared.base.intent.get();
            tracing::trace!(
                target: perf::TARGET,
                generation = ticket,
                latest,
                reason = if latest == ticket { "not_showing" } else { "superseded" },
                "library.stale"
            );
        }
        still
    }

    /// Shows `request`'s first page; a failure is handed back, and what
    /// showed stays.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.show",
        skip_all,
        fields(generation = ticket)
    )]
    fn show(self: &Rc<Self>, request: Request, first: First, ticket: u64) -> Option<BackendError> {
        // A sort alone keeps every item: the library's own count.
        let filters = request.filter.is_some();
        match first {
            First::Items(page) => {
                let refused: Rc<dyn Fn()> = {
                    let view = Rc::downgrade(self);
                    Rc::new(move || {
                        if let Some(view) = view.upgrade()
                            && view.current(ticket)
                        {
                            view.fall_back("a later page was refused");
                        }
                    })
                };
                let pages = Rc::new(Pages {
                    session: self.shared.base.session.clone(),
                    library: self.shared.base.library.clone(),
                    store: gio::ListStore::new::<glib::BoxedAnyObject>(),
                    asked: RefCell::new(HashSet::from([0])),
                    request: Some(request),
                    refused: Some(refused),
                    offline: RefCell::new(Vec::new()),
                });
                pages.resize(page.total);
                pages.fill(0, page.items);
                self.count(filters.then_some(page.total));
                self.offline(&page.unavailable_sources);
                // Past Home the grid mixes servers: each paired one's
                // items are badged.
                let servers = self.choice.borrow().scope() != MetaScope::Home;
                self.put(self.grid_for(&pages, servers).upcast());
                None
            }
            First::Nothing(offline) => {
                self.count(Some(0));
                self.offline(&offline);
                self.put(self.widgets.empty.clone().upcast());
                None
            }
            First::Refused => {
                self.fall_back("the server refused it");
                None
            }
            First::Failed(e) => Some(e),
        }
    }

    /// The server or the library's list refuses the choice: the library
    /// changed. Everything shows again, the saved choice is forgotten so
    /// the next start does not ask again, and the user is told why.
    fn fall_back(self: &Rc<Self>, why: &str) {
        // The reason itself is text that can name a filter's value: it
        // stays in the local log, and the performance trace only marks it.
        tracing::trace!(target: perf::TARGET, "library.fell_back");
        tracing::info!(why, "library sort and filter fell back");
        self.choose(Choice::default());
        self.toast(browse::FELL_BACK);
    }

    /// Puts `widget` in the scroller, and has the first frame drawn with it
    /// reported (in a `frame.wait` under the caller's span: the probe
    /// outlives `library.put`, which times the swap alone, the old child's
    /// teardown with it).
    fn put(self: &Rc<Self>, widget: gtk::Widget) {
        self.pending(false);
        // What shows is what was asked for now.
        self.displayed.replace(self.choice.borrow().clone());
        let base = &self.shared.base;
        if base.desired.borrow().as_ref() == Some(&*self.choice.borrow()) {
            base.desired.replace(None);
        }
        let scroller = &self.shared.base.slots.scroller;
        // Apart: the old child's teardown, then the new one's attaching,
        // where a new grid builds and binds its cards as it is mapped.
        let span = tracing::trace_span!(
            target: "spoolframe_perf",
            "library.put",
            teardown_us = Empty,
            attach_us = Empty,
            attach_binds = Empty,
            attach_bind_us = Empty,
            attach_cards = Empty,
            attach_art = Empty,
        );
        span.in_scope(|| {
            if scroller.child().as_ref() == Some(&widget) {
                // The kept grid, its cards bound again already.
                return;
            }
            let started = std::time::Instant::now();
            // Kept until the main loop is idle: its last reference going
            // disposes a grid's few hundred cards, which the new grid's
            // first frame need not wait for.
            let old = scroller.child();
            scroller.set_child(gtk::Widget::NONE);
            if let Some(old) = old {
                let mut old = Some(old);
                glib::idle_add_local_full(glib::Priority::LOW, move || {
                    drop(old.take());
                    glib::ControlFlow::Break
                });
            }
            span.record("teardown_us", perf::micros(started.elapsed()));
            let (started, before) = (std::time::Instant::now(), perf::counts());
            scroller.set_child(Some(&widget));
            let did = perf::counts().since(before);
            span.record("attach_us", perf::micros(started.elapsed()));
            span.record("attach_binds", did.bind);
            span.record("attach_bind_us", did.bind_us);
            span.record("attach_cards", did.cards);
            span.record("attach_art", did.art_requested);
        });
        let ticket = base.intent.get();
        let view = Rc::downgrade(self);
        self.shown.replace(Some(widget));
        perf::first_frame(scroller, move || {
            // Still this result: no newer change, and it still shows.
            view.upgrade().is_some_and(|view| view.still(ticket))
        });
    }

    /// The count beside the library's name: `kept` of all, or all; with
    /// a scope control, where they are ("on Home Media").
    fn count(&self, kept: Option<u32>) {
        let all = self.shared.base.plain.store.n_items();
        let noun = self.shared.noun;
        let (number, rest) = if browse::offers_scope(self.shared.values.as_ref()) {
            let home = self.shared.base.cards.servers.home();
            let scope = self.choice.borrow().scope();
            browse::scoped_count_parts(kept, all, noun, scope, &home)
        } else {
            browse::count_parts(kept, all, noun)
        };
        self.widgets.count.0.set_label(&number);
        self.widgets.count.1.set_label(&rest);
        self.widgets
            .counted
            .update_property(&[gtk::accessible::Property::Label(&(number + &rest))]);
    }

    fn toast(&self, text: &str) {
        self.shared
            .base
            .slots
            .toasts
            .add_toast(crate::markup::toast(text));
        #[cfg(test)]
        self.toasted.borrow_mut().push(text.to_owned());
    }

    /// Shows the choice in the Sort menu and its button, the pane, the
    /// badge and the chips. A handler a tick sets off here is the app's,
    /// not the user's, and does nothing ([`acting`]).
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.sync",
        skip_all,
        fields(chips = Empty)
    )]
    fn sync(self: &Rc<Self>) {
        let was = self.syncing.replace(true);
        perf::syncing(|| self.set_controls());
        self.syncing.set(was);
    }

    fn set_controls(self: &Rc<Self>) {
        let choice = self.choice.borrow().clone();
        let filter = &choice.filter;
        let widgets = &self.widgets;
        let key = choice.sort.key;
        widgets
            .sort_label
            .set_label(&browse::sort_label(choice.sort));
        if let Some((_, radio)) = widgets.keys.iter().find(|(k, _)| *k == key) {
            radio.set_active(true);
        }
        let order = browse::menu_directions(key);
        for (radio, descending) in widgets.directions.iter().zip(order) {
            radio.set_label(Some(browse::directions(key)[usize::from(descending)]));
            if descending == choice.sort.descending {
                radio.set_active(true);
            }
        }
        let note = browse::sort_note(key, self.shared.noun, &widgets.offered);
        widgets.note.set_label(note.as_deref().unwrap_or_default());
        widgets.note.set_visible(note.is_some());

        for (value, toggle) in &widgets.toggles {
            toggle.set_active(choice.has(value));
        }
        for (value, check) in &widgets.checks {
            check.set_active(choice.has(value));
        }
        for check in &widgets.more {
            if check.is_active() {
                check.set_visible(true);
            }
        }
        for (part, reset) in &widgets.resets {
            reset.set_visible(choice.uses(*part));
        }
        let listed = self
            .shared
            .values
            .as_ref()
            .map_or(&[][..], |v| v.sources.as_slice());
        let offered: Vec<bool> = widgets
            .sources
            .iter()
            .map(|(id, row, _)| {
                let shows = listed
                    .iter()
                    .find(|s| s.id == *id)
                    .is_none_or(|s| choice.shows_source(s));
                row.set_visible(shows);
                shows
            })
            .collect();
        if let Some((show_all, pressed)) = &widgets.source_fold {
            let (unfolded, folded) = browse::fold(&offered, pressed.get());
            for ((_, _, check), unfolded) in widgets.sources.iter().zip(unfolded) {
                check.set_visible(unfolded || check.is_active());
            }
            if let Some(n) = folded {
                show_all.set_label(&browse::show_all_label(
                    Part::Filter(FilterPart::Sources),
                    n,
                ));
            }
            show_all.set_visible(folded.is_some());
        }
        if let Some(section) = &widgets.source_section {
            section.set_visible(choice.shows_sources(listed));
        }
        if let Some((years, from, to)) = &widgets.years {
            from.set_selected(year_index(years, filter.year_from));
            to.set_selected(year_index(years, filter.year_to));
        }
        widgets.clear.set_sensitive(choice.filters());

        let parts = choice.badge();
        widgets.badge.set_label(&parts.to_string());
        widgets
            .badge
            .update_property(&[gtk::accessible::Property::Label(&browse::badge_label(
                parts,
            ))]);
        widgets.badge.set_visible(parts > 0);

        let view = Rc::downgrade(self);
        widgets.chips.remove_all();
        widgets
            .chips
            .append(&kept_for(&self.shared.base.library.title));
        let sources = self
            .shared
            .values
            .as_ref()
            .map_or(&[][..], |v| v.sources.as_slice());
        let servers = &self.shared.base.cards.servers;
        let chips = browse::chips(&choice, sources, &servers.known());
        let chips_made = chips.len();
        // A scope alone has no chip: the header bar shows it.
        let shown = !chips.is_empty() && self.shared.values.is_some();
        for chip in chips {
            widgets.chips.append(&chip_widget(&view, chip));
        }
        widgets
            .chips
            .append(&clear_all(&view, &["flat", "filter-clear"]));
        widgets.chips.set_visible(shown);
        tracing::Span::current().record("chips", chips_made);

        let scope = choice.scope();
        for (s, toggle) in &widgets.scopes {
            toggle.set_active(*s == scope);
        }
    }
}

/// The view a control's handler acts on: while it lives, and not while
/// it sets its own controls ([`View::sync`]), which is no change of the
/// user's.
fn acting(view: &Weak<View>) -> Option<Rc<View>> {
    view.upgrade().filter(|view| !view.syncing.get())
}

/// A handler that runs `act` on the view ([`acting`]).
fn on<W>(view: &Weak<View>, act: impl Fn(&Rc<View>) + 'static) -> impl Fn(&W) + 'static {
    let view = view.clone();
    move |_| {
        if let Some(view) = acting(&view) {
            act(&view);
        }
    }
}

/// A Clear all: every filter part off; the sort stays.
fn clear_all(view: &Weak<View>, classes: &[&str]) -> gtk::Button {
    let clear = gtk::Button::builder()
        .label("Clear all")
        .valign(gtk::Align::Center)
        .css_classes(classes)
        .build();
    clear.connect_clicked(on(view, |view| {
        view.change(Cause::Clear, Choice::clear_filters)
    }));
    clear
}

/// The dropdown position of `year`: "Any" is the first.
fn year_index(years: &[u16], year: Option<u16>) -> u32 {
    year.and_then(|y| years.iter().position(|&o| o == y))
        .map_or(0, |i| i as u32 + 1)
}

/// The year at dropdown position `index`; `None` for "Any".
fn year_at(years: &[u16], index: u32) -> Option<u16> {
    (index as usize)
        .checked_sub(1)
        .and_then(|i| years.get(i).copied())
}

/// The chips row's start: "Kept for Movies", by a clock turning back.
fn kept_for(library: &str) -> gtk::Widget {
    let kept = gtk::Box::builder()
        .spacing(6)
        .valign(gtk::Align::Center)
        .tooltip_text("Kept for this library until you change it")
        .css_classes(["dim-label", "caption-heading", "filter-kept"])
        .build();
    kept.append(&gtk::Image::from_icon_name(crate::icons::HISTORY));
    kept.append(&gtk::Label::new(Some(&browse::kept_for(library))));
    kept.upcast()
}

/// A chip, with a button that takes off its source or resets its part.
fn chip_widget(view: &Weak<View>, chip: browse::Chip) -> gtk::Widget {
    let widget = gtk::Box::builder()
        .spacing(2)
        .valign(gtk::Align::Center)
        .css_classes(["chip", "accent", "filter-chip"])
        .build();
    widget.append(&gtk::Label::new(Some(&chip.text)));
    let remove = gtk::Button::builder()
        .icon_name(crate::icons::CLOSE)
        .tooltip_text(format!("Remove {}", chip.text))
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular", "filter-chip-remove"])
        .build();
    let what = chip.remove;
    remove.connect_clicked(on(view, move |view| {
        view.change(Cause::Filter, |c| c.remove(&what))
    }));
    widget.append(&remove);
    widget.upcast()
}

impl Widgets {
    /// The Sort menu and the Filters pane for what the library offers,
    /// each button hidden when it offers nothing; with no values, neither
    /// shows.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "library.widgets",
        skip_all,
        fields(sections = Empty, checks = Empty)
    )]
    fn new(view: &Weak<View>, shared: &Shared) -> Self {
        let default = ItemFilterValues::default();
        let values = shared.values.as_ref().unwrap_or(&default);
        let (sort, sort_label, keys, directions, note, offered) = sort_menu(view, values);
        let scopes = if browse::offers_scope(shared.values.as_ref()) {
            scope_toggles(view)
        } else {
            Vec::new()
        };

        // The pane: its header, then a section per part, applied as it
        // is ticked.
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .css_classes(["library-filter-pane"])
            .build();
        let head = gtk::Box::builder().spacing(8).build();
        head.append(
            &gtk::Label::builder()
                .label("Filters")
                .xalign(0.0)
                .hexpand(true)
                .css_classes(["title-4"])
                .build(),
        );
        let clear = clear_all(view, &[]);
        head.append(&clear);
        column.append(&head);
        let mut parts = Parts::default();
        let servers = &shared.base.cards.servers;
        let sections = browse::sections(values, shared.scope, &servers.known());
        for section in &sections {
            column.append(&parts.section(view, section));
        }
        tracing::Span::current().record("sections", sections.len());
        tracing::Span::current().record("checks", parts.checks.len());
        let pane = gtk::ScrolledWindow::builder()
            .child(&column)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let badge = gtk::Label::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            .css_classes(["filter-badge", "numeric"])
            .build();
        let content = gtk::Box::builder().spacing(8).build();
        content.append(&gtk::Image::from_icon_name(crate::icons::FILTER));
        content.append(&gtk::Label::new(Some("Filters")));
        content.append(&badge);
        let filters = gtk::ToggleButton::builder()
            .child(&content)
            .tooltip_text("Show the filters")
            .visible(!sections.is_empty())
            .build();
        // Opening or closing the pane asks the server nothing: its own
        // span and first frame keep a slow slide apart from a slow load.
        filters.connect_toggled(|button| {
            let span = tracing::trace_span!(
                target: "spoolframe_perf",
                parent: None,
                "library.filters_pane",
                open = button.is_active(),
                origin = perf::origin(),
            );
            let _entered = span.enter();
            let _interaction = perf::begin();
            let weak = button.downgrade();
            perf::first_frame(button, move || weak.upgrade().is_some());
        });

        // Over the grid: the name and its count, then the chips (the
        // view fills them), which wrap.
        let count = (
            gtk::Label::builder()
                .css_classes(["heading", "numeric"])
                .build(),
            gtk::Label::builder()
                .css_classes(["dim-label", "numeric"])
                .build(),
        );
        let title = gtk::Box::builder()
            .spacing(12)
            .css_classes(["library-heading"])
            .build();
        title.append(
            &gtk::Label::builder()
                .label(&shared.base.library.title)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["title-1"])
                .build(),
        );
        // A paired server's library (P8, Browse): its server's badge by
        // the name.
        if let Some(server) = &shared.base.library.server {
            title.append(&crate::federation_view::badge(server, false));
        }
        let counted = gtk::Box::builder().valign(gtk::Align::Baseline).build();
        counted.append(&count.0);
        counted.append(&count.1);
        title.append(&counted);
        let loading = gtk::Spinner::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Loading")
            .build();
        title.append(&loading);
        let chips = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(8)
            .row_spacing(8)
            .max_children_per_line(64)
            .visible(false)
            .css_classes(["library-filters"])
            .build();
        let bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        // Plain text: the sources' and servers' names are the admin's.
        let offline = adw::Banner::builder()
            .use_markup(false)
            .revealed(false)
            .css_classes(["library-offline"])
            .build();
        bar.append(&offline);
        bar.append(&title);
        bar.append(&chips);

        let empty = adw::StatusPage::builder()
            .icon_name(crate::icons::NO_MATCH)
            .title("No items match these filters")
            // A status page's description is markup; the library's name
            // is the server's.
            .description(crate::markup::plain(&browse::nothing_matches_text(
                shared.noun,
                &shared.base.library.title,
            )))
            .child(&{
                let clear = clear_all(view, &["pill", "suggested-action"]);
                clear.set_halign(gtk::Align::Center);
                clear
            })
            .vexpand(true)
            .build();

        Widgets {
            scopes,
            sort,
            sort_label,
            keys,
            directions,
            note,
            offered,
            filters,
            badge,
            pane,
            clear,
            toggles: parts.toggles,
            checks: parts.checks,
            more: parts.more,
            resets: parts.resets,
            sources: parts.sources,
            source_section: parts.source_section,
            source_fold: parts.source_fold,
            years: parts.years,
            bar,
            offline,
            chips,
            count,
            counted,
            empty,
            loading,
        }
    }

    /// The header bar's part: the scope where there is one, Sort, then
    /// Filters.
    fn header(&self) -> gtk::Box {
        let header = gtk::Box::builder().spacing(8).build();
        if !self.scopes.is_empty() {
            let linked = gtk::Box::builder()
                .css_classes(["linked", "library-scope"])
                .build();
            linked.update_property(&[gtk::accessible::Property::Label("Servers")]);
            for (_, toggle) in &self.scopes {
                linked.append(toggle);
            }
            header.append(&linked);
        }
        header.append(&self.sort);
        header.append(&self.filters);
        header
    }
}

/// Home | Federated | All, one on at a time; the one turned on moves the
/// library to its scope.
fn scope_toggles(view: &Weak<View>) -> Vec<(MetaScope, gtk::ToggleButton)> {
    let mut group: Option<gtk::ToggleButton> = None;
    browse::SCOPES
        .into_iter()
        .map(|(scope, label)| {
            let toggle = gtk::ToggleButton::with_label(label);
            match &group {
                Some(first) => toggle.set_group(Some(first)),
                None => group = Some(toggle.clone()),
            }
            let weak = view.clone();
            toggle.connect_toggled(move |toggle| {
                if toggle.is_active()
                    && let Some(view) = acting(&weak)
                {
                    view.change(Cause::Scope, |c| c.set_scope(scope));
                }
            });
            (scope, toggle)
        })
        .collect()
}

/// The Sort menu's widgets: its button and the button's label, the key
/// rows, the two direction rows, the note and the keys listed.
type SortMenu = (
    gtk::MenuButton,
    gtk::Label,
    Vec<(SortKey, gtk::CheckButton)>,
    [gtk::CheckButton; 2],
    gtk::Label,
    Vec<SortKey>,
);

/// "Sort by", the library's keys, the two directions worded for the key
/// and a note on what sorts last.
fn sort_menu(view: &Weak<View>, values: &ItemFilterValues) -> SortMenu {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    column.append(&heading("Sort by"));
    let offered = browse::sort_keys(values);
    let mut keys = Vec::new();
    let mut group: Option<gtk::CheckButton> = None;
    for &key in &offered {
        let radio = radio(&mut group, browse::key_label(key).unwrap_or_default());
        radio.connect_toggled(when_on(view, move |view| {
            view.change(Cause::Sort, |c| c.sort.key = key)
        }));
        column.append(&radio);
        keys.push((key, radio));
    }
    column.append(
        &gtk::Separator::builder()
            .margin_top(4)
            .margin_bottom(4)
            .build(),
    );
    let mut group = None;
    let directions = [0, 1].map(|row: usize| {
        let radio = radio(&mut group, "");
        radio.connect_toggled(when_on(view, move |view| {
            view.change(Cause::Sort, |c| {
                c.sort.descending = browse::menu_directions(c.sort.key)[row]
            })
        }));
        column.append(&radio);
        radio
    });
    let note = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(30)
        .margin_top(6)
        .css_classes(["caption", "dim-label"])
        .build();
    column.append(&note);

    let sort_label = gtk::Label::new(Some(&browse::sort_label(ItemSort::DEFAULT)));
    let content = gtk::Box::builder().spacing(8).build();
    content.append(&gtk::Image::from_icon_name(crate::icons::SORT));
    content.append(&sort_label);
    let sort = gtk::MenuButton::builder()
        .child(&content)
        .always_show_arrow(true)
        .tooltip_text("Sort the library")
        .popover(
            &gtk::Popover::builder()
                .child(&column)
                .width_request(240)
                .css_classes(["library-menu"])
                .build(),
        )
        .visible(!keys.is_empty())
        .build();
    (sort, sort_label, keys, directions, note, offered)
}

/// The pane's sections as they are built, and the widgets that show a
/// choice in them.
#[derive(Default)]
struct Parts {
    toggles: Vec<(Value, gtk::ToggleButton)>,
    checks: Vec<(Value, gtk::CheckButton)>,
    more: Vec<gtk::CheckButton>,
    resets: Vec<(Part, gtk::Button)>,
    sources: Vec<(LibraryId, gtk::Widget, gtk::CheckButton)>,
    source_section: Option<gtk::Box>,
    source_fold: Option<(gtk::Button, Rc<std::cell::Cell<bool>>)>,
    years: Option<(Vec<u16>, gtk::DropDown, gtk::DropDown)>,
}

impl Parts {
    /// A section: its name and Reset (shown while the part is in use),
    /// then its values.
    fn section(&mut self, view: &Weak<View>, section: &Section) -> gtk::Box {
        let part = section.part;
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .build();
        let head = gtk::Box::builder().spacing(8).build();
        let title = heading(section.title);
        title.set_hexpand(true);
        title.set_margin_top(0);
        head.append(&title);
        let reset = gtk::Button::builder()
            .label("Reset")
            .visible(false)
            .tooltip_text(format!("Reset {}", section.title.to_lowercase()))
            .css_classes(["flat", "accent", "filter-reset"])
            .build();
        reset.connect_clicked(on(view, move |view| {
            view.change(Cause::Filter, |c| c.clear(part))
        }));
        head.append(&reset);
        self.resets.push((part, reset));
        column.append(&head);
        match (&section.body, part) {
            (Body::Checks(list), Part::Filter(FilterPart::Watched)) => {
                column.append(&self.watched(view, list))
            }
            (Body::Checks(list), _) => self.checks(view, part, list, &column),
            (Body::Years(offered), _) => column.append(&self.years(view, offered)),
        }
        if part == Part::Filter(FilterPart::Sources) {
            self.source_section = Some(column.clone());
        }
        column
    }

    /// Watched: a toggle per state, any of them on (an item in any of
    /// them is kept), none on for every item.
    fn watched(&mut self, view: &Weak<View>, list: &[browse::Check]) -> gtk::Box {
        let row = gtk::Box::builder()
            .homogeneous(true)
            .css_classes(["linked"])
            .build();
        for check in list {
            let toggle = gtk::ToggleButton::with_label(&check.label);
            let (value, weak) = (check.value.clone(), view.clone());
            toggle.connect_toggled(move |toggle| {
                if let Some(view) = acting(&weak) {
                    let on = toggle.is_active();
                    view.change(Cause::Filter, |c| c.set(&value, on));
                }
            });
            row.append(&toggle);
            self.toggles.push((check.value.clone(), toggle));
        }
        row
    }

    /// A check row per value with its count when the server says, laid
    /// out in [`browse::columns`]; a long single column shows its first
    /// rows and "Show all".
    fn checks(&mut self, view: &Weak<View>, part: Part, list: &[browse::Check], column: &gtk::Box) {
        let across = browse::columns(part, list.len());
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .column_homogeneous(true)
            .build();
        let folds = across == 1 && list.len() > browse::SHOWN_CHECKS;
        let mut more = Vec::new();
        for (n, check) in list.iter().enumerate() {
            let button = check_row(check);
            let value = check.value.clone();
            let weak = view.clone();
            button.connect_toggled(move |button| {
                if let Some(view) = acting(&weak) {
                    let on = button.is_active();
                    view.change(Cause::Filter, |c| c.set(&value, on));
                }
            });
            let n = n as u32;
            // A source's row is in a box of its own: the box is hidden off
            // the servers picked, the button folded under "Show all", and
            // neither undoes the other.
            let row: gtk::Widget = match &check.value {
                Value::Source(id) => {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    row.append(&button);
                    self.sources
                        .push((id.clone(), row.clone().upcast(), button.clone()));
                    row.upcast()
                }
                _ => button.clone().upcast(),
            };
            grid.attach(&row, (n % across) as i32, (n / across) as i32, 1, 1);
            if folds && n as usize >= browse::SHOWN_CHECKS {
                button.set_visible(false);
                more.push(button.clone());
            }
            self.checks.push((check.value.clone(), button));
        }
        column.append(&grid);
        if folds {
            let show_all = gtk::Button::builder()
                .label(browse::show_all_label(part, list.len()))
                .halign(gtk::Align::Start)
                .css_classes(["flat", "accent"])
                .build();
            let rows = more.clone();
            let pressed = Rc::new(std::cell::Cell::new(false));
            let held = pressed.clone();
            show_all.connect_clicked(move |button| {
                held.set(true);
                rows.iter().for_each(|row| row.set_visible(true));
                button.set_visible(false);
            });
            column.append(&show_all);
            if part == Part::Filter(FilterPart::Sources) {
                self.source_fold = Some((show_all, pressed));
            }
        }
        self.more.extend(more);
    }

    /// Years: From and to, each a dropdown of "Any" and the years, newest
    /// first, with their counts.
    fn years(&mut self, view: &Weak<View>, offered: &[Counted<u16>]) -> gtk::Box {
        let years: Vec<u16> = offered.iter().map(|c| c.value).collect();
        let row = gtk::Box::builder().spacing(8).build();
        let pick = |label: &str, name: &str, set: fn(&mut Choice, Option<u16>)| {
            row.append(
                &gtk::Label::builder()
                    .label(label)
                    .css_classes(["dim-label"])
                    .build(),
            );
            let dropdown = year_dropdown(offered);
            dropdown.update_property(&[gtk::accessible::Property::Label(name)]);
            let (weak, years) = (view.clone(), years.clone());
            dropdown.connect_selected_notify(move |dropdown| {
                if let Some(view) = acting(&weak) {
                    let year = year_at(&years, dropdown.selected());
                    view.change(Cause::Filter, |c| set(c, year));
                }
            });
            row.append(&dropdown);
            dropdown
        };
        let from = pick("From", "From year", Choice::set_year_from);
        let to = pick("to", "To year", Choice::set_year_to);
        self.years = Some((years, from, to));
        row
    }
}

/// A value's check row: its name, and at the end its count when the
/// server sent one, or a source's server.
fn check_row(check: &browse::Check) -> gtk::CheckButton {
    let row = gtk::Box::builder().spacing(8).build();
    row.append(
        &gtk::Label::builder()
            .label(&check.label)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build(),
    );
    if let Some(count) = check.count {
        row.append(
            &gtk::Label::builder()
                .label(count.to_string())
                .css_classes(["caption", "dim-label", "numeric"])
                .build(),
        );
    }
    if let Some(server) = &check.server {
        row.append(
            &gtk::Label::builder()
                .label(server)
                .css_classes(["caption", "dim-label"])
                .build(),
        );
    }
    let button = gtk::CheckButton::builder().child(&row).build();
    // A source is named with its server: two may share a title.
    let name = match &check.server {
        Some(server) => format!("{} on {server}", check.label),
        None => check.label.clone(),
    };
    button.update_property(&[gtk::accessible::Property::Label(&name)]);
    button
}

/// A year dropdown: "Any", then `offered`; its list shows each year's
/// count, its button the year alone.
fn year_dropdown(offered: &[Counted<u16>]) -> gtk::DropDown {
    let names: Vec<String> = std::iter::once("Any".to_owned())
        .chain(offered.iter().map(|c| c.value.to_string()))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let dropdown = gtk::DropDown::from_strings(&names);
    dropdown.set_hexpand(true);
    let counts: Vec<Option<u32>> = std::iter::once(None)
        .chain(offered.iter().map(|c| c.count))
        .collect();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        let row = gtk::Box::builder().spacing(12).build();
        row.append(&gtk::Label::builder().xalign(0.0).hexpand(true).build());
        row.append(
            &gtk::Label::builder()
                .css_classes(["caption", "dim-label", "numeric"])
                .build(),
        );
        item.set_child(Some(&row));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        let name = item.item().and_downcast::<gtk::StringObject>();
        let year = item.child().and_then(|row| row.first_child());
        let count = year.as_ref().and_then(|y| y.next_sibling());
        let (Some(name), Some(year), Some(count)) = (
            name,
            year.and_downcast::<gtk::Label>(),
            count.and_downcast::<gtk::Label>(),
        ) else {
            return;
        };
        year.set_label(&name.string());
        let n = counts.get(item.position() as usize).copied().flatten();
        count.set_label(&n.map(|n| n.to_string()).unwrap_or_default());
        count.set_visible(n.is_some());
    });
    dropdown.set_list_factory(Some(&factory));
    dropdown
}

/// A radio in `group`, the first made its leader.
fn radio(group: &mut Option<gtk::CheckButton>, label: &str) -> gtk::CheckButton {
    let radio = gtk::CheckButton::with_label(label);
    match group {
        Some(first) => radio.set_group(Some(first)),
        None => *group = Some(radio.clone()),
    }
    radio
}

/// A radio's handler: turning one on turns its group's last one off, and
/// only the one turned on acts.
fn when_on(
    view: &Weak<View>,
    act: impl Fn(&Rc<View>) + 'static,
) -> impl Fn(&gtk::CheckButton) + 'static {
    let view = view.clone();
    move |radio| {
        if radio.is_active()
            && let Some(view) = acting(&view)
        {
            act(&view);
        }
    }
}

/// Whether `scroller` holds `widget`: as it is, or in the viewport it
/// wraps a widget that does not scroll itself in.
fn holds(scroller: &gtk::ScrolledWindow, widget: &gtk::Widget) -> bool {
    let Some(child) = scroller.child() else {
        return false;
    };
    &child == widget
        || child
            .downcast_ref::<gtk::Viewport>()
            .and_then(|v| v.child())
            .as_ref()
            == Some(widget)
}

/// A section's name over its rows, as the tracks menu has them.
fn heading(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text.to_uppercase())
        .xalign(0.0)
        .margin_top(4)
        .css_classes(["caption-heading", "dim-label"])
        .build()
}

/// The most columns a grid `width` pixels wide shows: GTK keeps 30 rows
/// of `max_columns` cards built whatever the width (gtkgridview.c,
/// `GTK_GRID_VIEW_MAX_VISIBLE_ROWS`), so
/// 16 built some 480 cards for the twenty on screen, and decoded as many
/// posters. Never fewer than fit: the narrowest card (a poster) with its
/// padding, in the grid's own, rounded up by one; so the grid looks as it
/// did with 16. `None` before the grid has a width.
fn fit_columns(width: i32) -> Option<u32> {
    /// `.library-grid`'s side padding and `> child`'s, in style.css.
    const GRID_PADDING: i32 = 20;
    const CHILD_PADDING: i32 = 8;
    let card = views::PORTRAIT.0 + 2 * CHILD_PADDING;
    let room = width - 2 * GRID_PADDING;
    (width > 0).then(|| (room.max(0) / card + 1).clamp(1, MAX_COLUMNS as i32) as u32)
}

/// The most columns a library grid has, on the widest screen.
const MAX_COLUMNS: u32 = 16;

/// Keeps `grid`'s most columns to what its width fits ([`fit_columns`]),
/// as its window is resized: its horizontal adjustment's page is its
/// width. The `max_columns` experiment, when set, is kept instead.
fn fit_to_width(grid: &gtk::GridView) {
    if perf::experiments().max_columns.is_some() {
        return;
    }
    follow_adjustment(grid, gtk::Orientation::Horizontal, |grid, adjustment| {
        let weak = grid.downgrade();
        adjustment.connect_page_size_notify(move |adjustment| {
            if let (Some(grid), Some(columns)) =
                (weak.upgrade(), fit_columns(adjustment.page_size() as i32))
                && grid.max_columns() != columns
            {
                grid.set_max_columns(columns);
            }
        })
    });
}

/// Runs `connect` on `grid`'s adjustment along `orientation` each time it
/// is given one (by the scroller it is put in), and disconnects what it
/// connected to the one before, and when the grid goes.
fn follow_adjustment(
    grid: &gtk::GridView,
    orientation: gtk::Orientation,
    connect: impl Fn(&gtk::GridView, &gtk::Adjustment) -> glib::SignalHandlerId + 'static,
) {
    type Watch = Rc<RefCell<Option<(gtk::Adjustment, glib::SignalHandlerId)>>>;
    let watch: Watch = Rc::default();
    let unwatch = |watch: &Watch| {
        if let Some((adjustment, id)) = watch.borrow_mut().take() {
            adjustment.disconnect(id);
        }
    };
    let (property, adjustment_of): (&str, fn(&gtk::GridView) -> Option<gtk::Adjustment>) =
        if orientation == gtk::Orientation::Horizontal {
            ("hadjustment", |grid| grid.hadjustment())
        } else {
            ("vadjustment", |grid| grid.vadjustment())
        };
    {
        let watch = watch.clone();
        grid.connect_notify_local(Some(property), move |grid, _| {
            unwatch(&watch);
            if let Some(adjustment) = adjustment_of(grid) {
                let id = connect(grid, &adjustment);
                watch.replace(Some((adjustment, id)));
            }
        });
    }
    grid.connect_destroy(move |_| unwatch(&watch));
}

/// A grid over `pages`; their items fill in as they arrive, a paired
/// server's badged with `servers`. `width` is the scroller's, to build no
/// more cards than its columns need ([`fit_columns`]).
#[cfg(test)]
fn grid(pages: &Rc<Pages>, cards: Rc<Cards>, servers: bool, width: i32) -> gtk::GridView {
    let (grid, shown) = kept_grid(cards, width);
    shown.show(pages, servers, true);
    grid
}

/// A grid to be kept, and what its cards are bound from ([`Shown::show`]).
#[tracing::instrument(
    target = "spoolframe_perf",
    level = "trace",
    name = "library.grid",
    skip_all,
    fields(columns = Empty)
)]
fn kept_grid(cards: Rc<Cards>, width: i32) -> (gtk::GridView, Rc<Shown>) {
    let shown = Rc::new(Shown {
        pages: RefCell::default(),
        servers: std::cell::Cell::new(false),
        cards,
        nearing: Nearing::new(),
        shells: RefCell::default(),
        mirror: RefCell::default(),
        slots: gio::ListStore::new::<glib::BoxedAnyObject>(),
        stale: RefCell::default(),
        rebinding: RefCell::default(),
        grid: glib::WeakRef::new(),
    });
    let factory = gtk::SignalListItemFactory::new();
    {
        let shown = Rc::downgrade(&shown);
        factory.connect_setup(move |_, item| {
            perf::count(|c| c.setup += 1);
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            let card = views::GridCard::new();
            item.set_child(Some(card.widget()));
            // The card inside is a button; the list item itself is not.
            item.set_activatable(false);
            if let Some(shown) = shown.upgrade() {
                shown.shells.borrow_mut().insert(item.clone(), card);
            }
        });
    }
    {
        let shown = Rc::downgrade(&shown);
        factory.connect_teardown(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            if let Some(shown) = shown.upgrade() {
                shown.shells.borrow_mut().remove(item);
            }
        });
    }
    {
        let shown = shown.clone();
        factory.connect_bind(move |_, item| {
            shown.bind(item.downcast_ref::<gtk::ListItem>().expect("a list item"));
        });
    }
    {
        let shown = shown.clone();
        factory.connect_unbind(move |_, item| {
            shown.unbind(item.downcast_ref::<gtk::ListItem>().expect("a list item"));
        });
    }
    let columns = perf::experiments()
        .max_columns
        .or(fit_columns(width))
        .unwrap_or(MAX_COLUMNS);
    tracing::Span::current().record("columns", columns);
    let grid = gtk::GridView::builder()
        .model(&gtk::NoSelection::new(Some(shown.slots.clone())))
        .factory(&factory)
        .max_columns(columns)
        .min_columns(1)
        .css_classes(["library-grid"])
        .build();
    shown.grid.set(Some(&grid));
    fit_to_width(&grid);
    shown.nearing.watch(&grid);
    (grid, shown)
}

/// What a kept grid shows. Its model is one placeholder per position of
/// the shown pages, never replaced: GTK makes a card again whenever its
/// item object changes, a few hundred for a new list. A card is bound
/// from the shown pages' cell at its position, and a change binds again
/// in place only the cards bound.
struct Shown {
    pages: RefCell<Option<Rc<Pages>>>,
    servers: std::cell::Cell<bool>,
    cards: Rc<Cards>,
    nearing: Rc<Nearing>,
    /// Each list item's card, made once in `setup` and filled on each
    /// bind: made again on each, cards were most of a grid's main-thread
    /// time, in styling them and disposing of them. Those whose item is
    /// set are the ones bound.
    shells: RefCell<HashMap<gtk::ListItem, views::GridCard>>,
    /// The handler on the shown pages' store that follows it.
    mirror: RefCell<Option<glib::SignalHandlerId>>,
    /// The grid's model: a placeholder per position.
    slots: gio::ListStore,
    /// Cards bound at the old offset as a scrolled grid was given another
    /// list ([`Shown::show`]): bound again once the grid has moved, unless
    /// GTK binds or unbinds them first.
    stale: RefCell<HashSet<gtk::ListItem>>,
    /// The frame clock and handler that bind the stale cards again.
    rebinding: RefCell<Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>>,
    grid: glib::WeakRef<gtk::GridView>,
}

impl Shown {
    /// Shows `pages` from now on, and follows their pages filling in. The
    /// cards bound are bound again now with `rebind`; else once the grid
    /// has moved, for a grid just scrolled to its top.
    fn show(self: &Rc<Self>, pages: &Rc<Pages>, servers: bool, rebind: bool) {
        self.unfollow();
        self.pages.replace(Some(pages.clone()));
        self.servers.set(servers);
        self.follow(&pages.store, rebind);
        if !rebind {
            self.bind_after_frame();
        }
        let shown = Rc::downgrade(self);
        let id = pages
            .store
            .connect_items_changed(move |store, position, removed, added| {
                let Some(shown) = shown.upgrade() else {
                    return;
                };
                if removed == added {
                    // A page filled in.
                    shown.bind_again(position..position + added);
                } else {
                    shown.follow(store, true);
                }
            });
        self.mirror.replace(Some(id));
    }

    /// Stops following the pages shown: a kept library's store outlives
    /// the grid.
    fn unfollow(&self) {
        if let (Some(id), Some(pages)) = (self.mirror.take(), self.pages.borrow().as_ref()) {
            pages.store.disconnect(id);
        }
    }

    /// The slots as long as `store`; the cards bound, bound again with
    /// `rebind`.
    fn follow(&self, store: &gio::ListStore, rebind: bool) {
        let (now, total) = (self.slots.n_items(), store.n_items());
        if total > now {
            let more: Vec<glib::BoxedAnyObject> = (now..total)
                .map(|_| glib::BoxedAnyObject::new(()))
                .collect();
            self.slots.splice(now, 0, &more);
        } else if total < now {
            self.slots
                .splice(total, now - total, &[] as &[glib::BoxedAnyObject]);
        }
        if rebind {
            self.bind_again(0..now.min(total));
        }
    }

    /// The list items bound now.
    fn bound(&self) -> Vec<gtk::ListItem> {
        self.shells
            .borrow()
            .keys()
            .filter(|item| item.item().is_some())
            .cloned()
            .collect()
    }

    /// Binds again the cards bound in `positions`.
    fn bind_again(&self, positions: std::ops::Range<u32>) {
        for item in self.bound() {
            if positions.contains(&item.position()) {
                self.bind(&item);
            }
        }
    }

    /// Binds again, once the next frame has laid the grid out, the cards
    /// bound now that GTK has not bound since. Without a frame to wait
    /// for (the grid not shown), now.
    fn bind_after_frame(self: &Rc<Self>) {
        let Some(clock) = self
            .grid
            .upgrade()
            .filter(|grid| grid.is_mapped())
            .and_then(|grid| grid.frame_clock())
        else {
            self.bind_again(0..u32::MAX);
            return;
        };
        self.stale.replace(self.bound().into_iter().collect());
        if self.rebinding.borrow().is_some() {
            return;
        }
        let shown = Rc::downgrade(self);
        let id = clock.connect_after_paint(move |clock| {
            let Some(shown) = shown.upgrade() else {
                return;
            };
            if let Some((_, id)) = shown.rebinding.take() {
                clock.disconnect(id);
            }
            let stale = shown.stale.take();
            for item in stale.into_iter().filter(|item| item.item().is_some()) {
                shown.bind(&item);
            }
        });
        self.rebinding.replace(Some((clock.clone(), id)));
        clock.request_phase(gtk::gdk::FrameClockPhase::AFTER_PAINT);
    }

    fn bind(&self, item: &gtk::ListItem) {
        let started = std::time::Instant::now();
        let Some(pages) = self.pages.borrow().clone() else {
            return;
        };
        let Some(cell) = pages
            .store
            .item(item.position())
            .and_downcast::<glib::BoxedAnyObject>()
        else {
            return;
        };
        self.stale.borrow_mut().remove(item);
        let media = cell.borrow::<Cell>();
        if media.is_none() {
            pages.want(item.position());
        }
        let shells = self.shells.borrow();
        let Some(card) = shells.get(item) else {
            return;
        };
        // The card GTK made for this place, filled again: no new widgets.
        // The item before's artwork, if it waited, is not asked for.
        let later = card.fill(media.as_ref(), &self.cards, self.servers.get());
        self.nearing.bind(item.position(), card.card(), later);
        drop((shells, media));
        perf::count(|c| {
            c.bind += 1;
            c.bind_us += perf::micros(started.elapsed());
        });
    }

    fn unbind(&self, item: &gtk::ListItem) {
        perf::count(|c| c.unbind += 1);
        self.stale.borrow_mut().remove(item);
        if let Some(card) = self.shells.borrow().get(item) {
            self.nearing.unbind(card.card());
            card.clear();
        }
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.unfollow();
        if let Some((clock, id)) = self.rebinding.take() {
            clock.disconnect(id);
        }
    }
}

/// Cards' artwork put off until the card nears the screen: GTK builds a
/// grid's cards some 30 rows deep, a few of them on it. Asked for once a
/// card is within a screen of the visible part, looked at after each
/// layout that bound cards and as the grid scrolls; a card gone, unbound
/// or filled again first asks for nothing.
///
/// Which cards are near is told from their place in the list: the grid's
/// columns and rows are measured from the cards GTK placed ([`Layout`]),
/// and a look takes the waiting positions in the rows near the screen
/// alone, without touching the other cards. Unmeasured, just resized, or
/// shown to be off by the guard ([`Nearing::covers`]), a look checks each
/// waiting card's bounds instead ([`Nearing::ask_placed`]).
struct Nearing {
    /// The card bound at each position: what the grid is measured from.
    bound: RefCell<BTreeMap<u32, Bound>>,
    /// Each bound card's position, by the card's address: GTK unbinds a
    /// card by its widget.
    at: RefCell<HashMap<usize, u32>>,
    /// The artwork to ask for, by its card's position: a position bound
    /// again waits for its new item's alone.
    waiting: RefCell<BTreeMap<u32, views::LaterArt>>,
    /// The grid's rows as last measured; `None` before it has two placed.
    layout: std::cell::Cell<Option<Layout>>,
    /// Cards bound, or the grid's length or height changed, since it was
    /// measured: measured again at the next look.
    stale: std::cell::Cell<bool>,
    /// The grid's width changed since the last look. GTK sets its columns
    /// only in the layout after, so that look checks each card itself.
    resized: std::cell::Cell<bool>,
    /// Whether a look is queued for the next frame's end.
    queued: std::cell::Cell<bool>,
    /// Looks again in a row for cards not placed yet, when checking each
    /// card ([`UNPLACED_LOOKS`]).
    unplaced_looks: std::cell::Cell<u8>,
    grid: glib::WeakRef<gtk::GridView>,
    /// While the grid is shown: its frame clock, and the one handler on
    /// it that looks when a look is queued.
    painting: RefCell<Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>>,
    /// The positions whose artwork was asked for, for the tests to check.
    #[cfg(test)]
    asked: RefCell<std::collections::BTreeSet<u32>>,
}

/// A card bound at a position.
struct Bound {
    /// The card's address, as [`Nearing::at`] knows it.
    key: usize,
    card: glib::WeakRef<gtk::Widget>,
}

/// Frames looked at in a row while bound cards are not placed: GTK keeps
/// some built and never placed while off the screen, which would otherwise
/// be looked at on every frame. Only while each card is checked itself:
/// measured, a card's position says whether it is near.
const UNPLACED_LOOKS: u8 = 4;

/// A grid's rows, measured from the cards GTK placed: GTK tells neither
/// its columns nor its rows' heights. Rows need not be as tall as each
/// other (a caption may wrap), so rows away from the anchor are a guess:
/// `pitch` is the least step seen, which errs towards more rows, and a row
/// more each side absorbs the rest ([`Layout::near`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    columns: u32,
    /// The least height seen from one row's top to the next's.
    pitch: f32,
    /// A row placed nearest the screen's top, and its top in the grid's
    /// content.
    anchor_row: u32,
    anchor_y: f32,
}

impl Layout {
    /// The positions of the rows over `top..bottom` of the grid's content,
    /// with a row more each side.
    fn near(&self, top: f32, bottom: f32) -> std::ops::Range<u32> {
        let row = |y: f32| {
            let rows = ((y - self.anchor_y) / self.pitch).floor() as i64;
            (i64::from(self.anchor_row) + rows).max(0)
        };
        let first = (row(top) - 1).max(0) as u64;
        let last = row(bottom) as u64 + 1;
        let columns = u64::from(self.columns);
        let position = |p: u64| p.min(u64::from(u32::MAX)) as u32;
        position(first * columns)..position((last + 1) * columns)
    }
}

/// `card`'s bounds in `grid`'s visible part, while GTK shows it. GTK maps
/// only the cards in the rows over the screen; those it built off it are
/// hidden and keep the allocation they had last, a place they are not.
fn placed(grid: &gtk::GridView, card: &glib::WeakRef<gtk::Widget>) -> Option<gtk::graphene::Rect> {
    let card = card.upgrade()?;
    (card.is_mapped() && card.height() > 0)
        .then(|| card.compute_bounds(grid))
        .flatten()
}

impl Nearing {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            bound: RefCell::default(),
            at: RefCell::default(),
            waiting: RefCell::default(),
            layout: std::cell::Cell::new(None),
            stale: std::cell::Cell::new(true),
            resized: std::cell::Cell::new(false),
            queued: std::cell::Cell::new(false),
            unplaced_looks: std::cell::Cell::new(0),
            grid: glib::WeakRef::new(),
            painting: RefCell::default(),
            #[cfg(test)]
            asked: RefCell::default(),
        })
    }

    /// The address a card is known by.
    fn key(card: &gtk::Widget) -> usize {
        card.as_ptr() as usize
    }

    /// `card` is bound at `position`, its artwork to ask for `later` (none
    /// when not put off). What waited at the position, or for the card
    /// where it was before, asks for nothing now: replaced.
    fn bind(self: &Rc<Self>, position: u32, card: &gtk::Widget, later: Option<views::LaterArt>) {
        let key = Self::key(card);
        {
            let mut bound = self.bound.borrow_mut();
            let mut waiting = self.waiting.borrow_mut();
            let mut at = self.at.borrow_mut();
            if let Some(old) = at.insert(key, position)
                && old != position
            {
                bound.remove(&old);
                waiting.remove(&old);
            }
            let card = card.downgrade();
            if let Some(replaced) = bound.insert(position, Bound { key, card })
                && replaced.key != key
            {
                at.remove(&replaced.key);
            }
            match later {
                Some(later) => waiting.insert(position, later),
                None => waiting.remove(&position),
            };
        }
        // Placed by the layout to come: measured again after it.
        self.stale.set(true);
        if self.waiting.borrow().contains_key(&position) {
            self.unplaced_looks.set(0);
            self.queue();
        }
    }

    /// `card` is unbound: its position no longer waits.
    fn unbind(&self, card: &gtk::Widget) {
        if let Some(position) = self.at.borrow_mut().remove(&Self::key(card)) {
            self.bound.borrow_mut().remove(&position);
            self.waiting.borrow_mut().remove(&position);
            self.stale.set(true);
        }
    }

    /// Looks once the next frame is painted: its layout has placed the
    /// cards bound before or during it. Before the grid is shown it has no
    /// frame clock: it looks when shown ([`Self::watch`]).
    fn queue(&self) {
        let painting = self.painting.borrow();
        let Some((clock, _)) = painting.as_ref() else {
            return;
        };
        if !self.queued.replace(true) {
            clock.request_phase(gtk::gdk::FrameClockPhase::AFTER_PAINT);
        }
    }

    /// The grid's size changed: measured again at the next look, and with
    /// `resized` that look checks each card itself.
    fn changed(&self, resized: bool) {
        self.stale.set(true);
        if resized {
            self.resized.set(true);
        }
        self.queue();
    }

    /// Looks on `clock`'s frames from now on; on none without one.
    fn paint_on(self: &Rc<Self>, clock: Option<gtk::gdk::FrameClock>) {
        if let Some((old, id)) = self.painting.take() {
            old.disconnect(id);
        }
        // A look queued on the clock before is not coming.
        self.queued.set(false);
        let Some(clock) = clock else {
            return;
        };
        let nearing = Rc::downgrade(self);
        let id = clock.connect_after_paint(move |_| {
            if let Some(nearing) = nearing.upgrade()
                && nearing.queued.replace(false)
            {
                nearing.ask_near();
            }
        });
        self.painting.replace(Some((clock, id)));
    }

    /// Asks for the artwork of each waiting card within a screen of the
    /// visible part: by position when the grid is measured, else by each
    /// card's bounds.
    fn ask_near(self: &Rc<Self>) {
        let Some(grid) = self.grid.upgrade() else {
            return;
        };
        // Nothing waits (most looks while scrolling a list seen before):
        // nothing measured either.
        if self.waiting.borrow().is_empty() {
            return;
        }
        let value = grid.vadjustment().map_or(0.0, |a| a.value()) as f32;
        let page = grid.height() as f32;
        let due = match self.near(&grid, value, page) {
            Some(near) => self.take(near),
            None => self.ask_placed(&grid, page),
        };
        // Asked for outside the borrow: a texture kept paints at once.
        for (_position, later) in due {
            #[cfg(test)]
            self.asked.borrow_mut().insert(_position);
            later();
        }
    }

    /// The positions within a screen of the visible part, `value..value +
    /// page` of the content, from the grid measured; `None` when it cannot
    /// be told so (not measured, just resized, or off and measured again
    /// in vain).
    fn near(&self, grid: &gtk::GridView, value: f32, page: f32) -> Option<std::ops::Range<u32>> {
        if self.resized.replace(false) {
            self.stale.set(true);
            return None;
        }
        let mut fresh = false;
        if self.stale.replace(false) || self.layout.get().is_none() {
            self.layout.set(self.measure(grid, value));
            fresh = true;
        }
        let near = |layout: Layout| layout.near(value - page, value + 2.0 * page);
        let range = near(self.layout.get()?);
        if self.covers(grid, &range, page) {
            return Some(range);
        }
        // Rows guessed far from the anchor, or moved since: measured again
        // where the grid is now.
        if !fresh {
            self.layout.set(self.measure(grid, value));
            if let Some(layout) = self.layout.get() {
                let range = near(layout);
                if self.covers(grid, &range, page) {
                    return Some(range);
                }
            }
        }
        self.stale.set(true);
        None
    }

    /// The grid's rows, from the cards GTK placed, `value` the top of its
    /// visible part in its content: its columns are the cards sharing a
    /// row's top, its rows' tops are those of the cards starting them.
    /// `None` until two rows are placed. GTK shows only the rows over the
    /// screen, so it measures those: the first two rows' cards and each
    /// row's first, not every card built.
    fn measure(&self, grid: &gtk::GridView, value: f32) -> Option<Layout> {
        let bound = self.bound.borrow();
        let at = |p: u32| bound.get(&p).and_then(|b| placed(grid, &b.card));
        let (first, top) = bound
            .iter()
            .find_map(|(&p, b)| placed(grid, &b.card).map(|r| (p, r)))?;
        // The cards from `from` on sharing the top `y`.
        let run = |from: u32, y: f32| {
            (from..)
                .take_while(|&p| at(p).is_some_and(|r| (r.y() - y).abs() < 0.5))
                .count() as u32
        };
        let count = run(first, top.y());
        let next = first + count;
        let second = at(next).filter(|r| r.y() > top.y())?;
        // The first card placed starts a row when it is as far left as the
        // next row's first; else its row is cut short, and the next is full
        // unless the list ends there.
        let columns = if (top.x() - second.x()).abs() < 0.5 {
            count
        } else {
            count.max(run(next, second.y()))
        };
        if columns == 0 || !next.is_multiple_of(columns) {
            return None;
        }
        let last = *bound.keys().next_back()?;
        let rows: Vec<(u32, f32)> = (first.div_ceil(columns)..=last / columns)
            .filter_map(|row| at(row * columns).map(|r| (row, r.y() + value)))
            .collect();
        let pitch = rows
            .windows(2)
            .map(|w| (w[1].1 - w[0].1) / (w[1].0 - w[0].0) as f32)
            .filter(|step| *step > 0.0)
            .fold(f32::INFINITY, f32::min);
        if !pitch.is_finite() {
            return None;
        }
        let (anchor_row, anchor_y) = rows
            .iter()
            .rev()
            .find(|(_, y)| *y <= value)
            .or(rows.first())
            .copied()?;
        Some(Layout {
            columns,
            pitch,
            anchor_row,
            anchor_y,
        })
    }

    /// The guard on a measured range: no card GTK shows outside `near` is
    /// on the screen, `0..page` of the grid. GTK maps only the cards in the
    /// rows over the screen, so the cards outside are told off by a flag
    /// each, and only the few mapped have their bounds looked at. Cards not
    /// built are not on the screen, and have no artwork waiting.
    fn covers(&self, grid: &gtk::GridView, near: &std::ops::Range<u32>, page: f32) -> bool {
        let bound = self.bound.borrow();
        !bound
            .range(..near.start)
            .chain(bound.range(near.end..))
            .any(|(_, b)| {
                placed(grid, &b.card).is_some_and(|r| r.y() + r.height() > 0.0 && r.y() < page)
            })
    }

    /// Takes the artwork waiting at `near`; the rest waits untouched.
    fn take(&self, near: std::ops::Range<u32>) -> Vec<(u32, views::LaterArt)> {
        let mut waiting = self.waiting.borrow_mut();
        let positions: Vec<u32> = waiting.range(near).map(|(&p, _)| p).collect();
        positions
            .into_iter()
            .filter_map(|p| waiting.remove(&p).map(|later| (p, later)))
            .collect()
    }

    /// Takes the artwork of each waiting card shown within a screen of the
    /// grid's visible part, `0..page`, by its bounds: the grid not
    /// measured. A card shown but not placed yet waits for the next look.
    fn ask_placed(&self, grid: &gtk::GridView, page: f32) -> Vec<(u32, views::LaterArt)> {
        let mut near = Vec::new();
        let mut unplaced = false;
        {
            let bound = self.bound.borrow();
            for &position in self.waiting.borrow().keys() {
                // Hidden by GTK, off the screen: its allocation is an old one.
                let Some(card) = bound
                    .get(&position)
                    .and_then(|b| b.card.upgrade())
                    .filter(|card| card.is_mapped())
                else {
                    continue;
                };
                if card.height() == 0 {
                    unplaced = true;
                } else if card
                    .compute_bounds(grid)
                    .is_some_and(|b| b.y() + b.height() > -page && b.y() < 2.0 * page)
                {
                    near.push(position);
                }
            }
        }
        // Placed by a layout to come; asked for then. Not again when only
        // far cards wait: the next scroll or bind looks again.
        if unplaced && self.unplaced_looks.get() < UNPLACED_LOOKS {
            self.unplaced_looks.set(self.unplaced_looks.get() + 1);
            self.queue();
        }
        let mut waiting = self.waiting.borrow_mut();
        near.into_iter()
            .filter_map(|p| waiting.remove(&p).map(|later| (p, later)))
            .collect()
    }

    /// Looks again as `grid` scrolls or changes size, in its scroller, and
    /// once it is shown.
    fn watch(self: &Rc<Self>, grid: &gtk::GridView) {
        self.grid.set(Some(grid));
        {
            let nearing = Rc::downgrade(self);
            follow_adjustment(grid, gtk::Orientation::Vertical, move |_, adjustment| {
                let nearing = nearing.clone();
                adjustment.connect_value_changed(move |_| {
                    if let Some(nearing) = nearing.upgrade() {
                        nearing.queue();
                    }
                })
            });
        }
        // Its length (its columns changed) or its height: measured again.
        {
            let nearing = Rc::downgrade(self);
            follow_adjustment(grid, gtk::Orientation::Vertical, move |_, adjustment| {
                let nearing = nearing.clone();
                adjustment.connect_changed(move |_| {
                    if let Some(nearing) = nearing.upgrade() {
                        nearing.changed(false);
                    }
                })
            });
        }
        // Its width: its page is the grid's width.
        {
            let nearing = Rc::downgrade(self);
            follow_adjustment(grid, gtk::Orientation::Horizontal, move |_, adjustment| {
                let nearing = nearing.clone();
                adjustment.connect_page_size_notify(move |_| {
                    if let Some(nearing) = nearing.upgrade() {
                        nearing.changed(true);
                    }
                })
            });
        }
        // Cards are bound before the grid is shown.
        {
            let nearing = Rc::downgrade(self);
            grid.connect_map(move |grid| {
                if let Some(nearing) = nearing.upgrade() {
                    nearing.paint_on(grid.frame_clock());
                    nearing.changed(false);
                }
            });
        }
        // Hidden, it is not looked at on every frame of its window.
        {
            let nearing = Rc::downgrade(self);
            grid.connect_unmap(move |_| {
                if let Some(nearing) = nearing.upgrade() {
                    nearing.paint_on(None);
                }
            });
        }
        // The grid holds the cards' wait: dropped with it.
        let nearing = self.clone();
        grid.connect_destroy(move |_| {
            nearing.paint_on(None);
            nearing.waiting.borrow_mut().clear();
            nearing.bound.borrow_mut().clear();
            nearing.at.borrow_mut().clear();
        });
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_linux_core::backend::{Resolution, WatchedState};
    use spoolframe_linux_core::mock::shell::{self, MockCatalog};
    use spoolframe_linux_core::mock::{movie, track};
    use spoolframe_types::LibraryKind;

    use super::*;

    fn counted<T>(values: &[T]) -> Vec<Counted<T>>
    where
        T: Clone,
    {
        values
            .iter()
            .map(|value| Counted {
                value: value.clone(),
                count: None,
            })
            .collect()
    }

    fn films() -> Vec<Item> {
        (1..=8)
            .map(|n| movie(&n.to_string(), &format!("Film {n}")))
            .collect()
    }

    /// Eight films, in the Movies library, sorted and filtered by most
    /// of what a server offers; a TV library that cannot be sorted by
    /// duration; and a music library filtered by genre only.
    fn catalog() -> MockCatalog {
        use FilterPart::*;
        use SortKey::*;
        let genres = counted(&[
            "Drama".to_owned(),
            "Horror".into(),
            "Science Fiction".into(),
        ]);
        let movies = ItemFilterValues {
            genres: genres.clone(),
            resolutions: counted(&[Resolution::FullHd, Resolution::Uhd]),
            sorts: vec![Title, Released, Added, Rating, Duration],
            filters: vec![Watched, Genres, Years, ContentRatings, Resolutions],
            ..ItemFilterValues::default()
        };
        let shows = ItemFilterValues {
            genres: genres.clone(),
            sorts: vec![Title, Released, Added, Rating],
            filters: vec![Watched, Genres],
            ..ItemFilterValues::default()
        };
        let music = ItemFilterValues {
            genres: counted(&["Jazz".to_owned()]),
            sorts: vec![Title, Added],
            filters: vec![Genres],
            ..ItemFilterValues::default()
        };
        MockCatalog::new()
            .with_library(
                shell::library("1", LibraryKind::Movies, "Movies"),
                films(),
                movies,
            )
            .with_library(
                shell::library("2", LibraryKind::Shows, "TV"),
                Vec::new(),
                shows,
            )
            .with_library(
                shell::library("3", LibraryKind::Music, "Music"),
                vec![track("1", "So What")],
                music,
            )
            .with_sorted(|_, _, filter| {
                let all = films();
                let filter = filter.cloned().unwrap_or_default();
                // No film is 4K; 4 are dramas.
                Ok(if filter.resolutions.contains(&Resolution::Uhd) {
                    Vec::new()
                } else if filter.genres.iter().any(|g| g == "Drama") {
                    all.into_iter().take(4).collect()
                } else {
                    all
                })
            })
    }

    fn pages() -> Pages {
        let session: Arc<dyn Session> = Arc::new(catalog());
        // A context of its own: tests run on parallel threads.
        let library = glib::MainContext::new()
            .block_on(session.libraries())
            .unwrap()
            .remove(0);
        Pages {
            session,
            library,
            store: gio::ListStore::new::<glib::BoxedAnyObject>(),
            asked: RefCell::new(HashSet::new()),
            request: None,
            refused: None,
            offline: RefCell::new(Vec::new()),
        }
    }

    /// A library that grew while kept gets placeholders for its new items;
    /// one that shrank loses the cells past its end.
    #[test]
    fn a_kept_library_follows_its_size() {
        let cases = [("grown", 3, 5), ("shrunk", 5, 2)];
        for (label, before, after) in cases {
            let pages = pages();
            pages.resize(before);
            pages.resize(after);
            assert_eq!(pages.store.n_items(), after, "{label}");
        }
    }

    /// The catalog's library of `kind` opened in fresh slots, once its
    /// page shows; the cache, the view and the scroller.
    fn opened(kind: LibraryKind) -> (Rc<Cache>, Rc<View>, gtk::ScrolledWindow) {
        let cache = cache(SavedChoices::default());
        let (view, scroller) = open_in(&cache, kind);
        (cache, view, scroller)
    }

    /// A cache over the catalog, with `choices`.
    fn cache(choices: SavedChoices) -> Rc<Cache> {
        gtk::init().unwrap();
        adw::init().unwrap();
        Cache::new(Arc::new(catalog()), choices)
    }

    fn library_of(cache: &Cache, kind: LibraryKind) -> Library {
        spoolframe_linux_core::testing::ready(cache.session.libraries())
            .unwrap()
            .into_iter()
            .find(|l| l.kind == kind)
            .unwrap()
    }

    /// The library of `kind` opened again from `cache`.
    fn open_in(cache: &Rc<Cache>, kind: LibraryKind) -> (Rc<View>, gtk::ScrolledWindow) {
        let scroller = gtk::ScrolledWindow::new();
        (open_with(cache, kind, &scroller), scroller)
    }

    /// Cards that open nothing and draw no artwork.
    fn no_cards() -> Rc<Cards> {
        Rc::new(Cards {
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
        })
    }

    /// [`open_in`], into a scroller the test made: one in a window draws.
    fn open_with(cache: &Rc<Cache>, kind: LibraryKind, scroller: &gtk::ScrolledWindow) -> Rc<View> {
        let library = library_of(cache, kind);
        let cards = no_cards();
        let slots = Slots {
            scroller: scroller.clone(),
            controls: adw::Bin::new(),
            bar: adw::Bin::new(),
            pane: adw::OverlaySplitView::new(),
            toasts: adw::ToastOverlay::new(),
        };
        let done = Rc::new(std::cell::Cell::new(false));
        {
            let (cache, done) = (cache.clone(), done.clone());
            glib::spawn_future_local(async move {
                cache.open(library, cards, slots).await.unwrap();
                done.set(true);
            });
        }
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || done.get()
        ));
        cache.shown.borrow().clone().unwrap()
    }

    /// The direction row now worded `label`.
    fn direction<'a>(view: &'a View, label: &str) -> &'a gtk::CheckButton {
        view.widgets
            .directions
            .iter()
            .find(|radio| radio.label().as_deref() == Some(label))
            .unwrap()
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_library_opened_again_keeps_its_sort() {
        let (cache, view, _) = opened(LibraryKind::Movies);
        let (_, added) = view
            .widgets
            .keys
            .iter()
            .find(|(key, _)| *key == SortKey::Added)
            .unwrap();
        added.set_active(true);
        direction(&view, "Newest").set_active(true);
        let (again, _) = open_in(&cache, LibraryKind::Movies);
        assert_eq!(again.widgets.sort_label.label(), "Added · Newest");
    }

    /// As after a restart: a new cache, its choices read from the store.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_library_keeps_its_sort_in_the_next_session() {
        use spoolframe_linux_core::backend::{Client as _, ServerKey};
        let client = shell::MockClient::new();
        let andrey = shell::profile(&ServerKey("h0me".repeat(6)), "andrey");
        let saved = || {
            let store = client.profile_store(&andrey.server, &andrey.username);
            spoolframe_linux_core::testing::runtime()
                .block_on(SavedChoices::in_store(store, None, &andrey))
        };
        let (view, _) = open_in(&cache(saved()), LibraryKind::Movies);
        view.change(Cause::Filter, |c| {
            c.sort = ItemSort {
                key: SortKey::Added,
                descending: true,
            }
        });
        crate::saved_queue::written();
        let (again, _) = open_in(&cache(saved()), LibraryKind::Movies);
        assert_eq!(again.widgets.sort_label.label(), "Added · Newest");
    }

    /// A cache over a catalog that counts the sorted or filtered pages it
    /// is asked for.
    fn counting() -> (Rc<Cache>, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        gtk::init().unwrap();
        adw::init().unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        let catalog = catalog().with_sorted(move |_, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(films())
        });
        (
            Cache::new(Arc::new(catalog), SavedChoices::default()),
            asked,
        )
    }

    /// Spins the main loop until `asked` reaches `count`, or a while passes.
    fn spin_to(asked: &std::sync::atomic::AtomicUsize, count: usize) -> bool {
        crate::ui_test::spin_until(std::time::Duration::from_secs(2), || {
            asked.load(std::sync::atomic::Ordering::SeqCst) >= count
        })
    }

    /// Spins until the Movies grid shows a sorted or filtered list, held
    /// besides the plain one the cache keeps.
    fn shows_a_list_of_its_own(cache: &Rc<Cache>) -> bool {
        let movies = library_of(cache, LibraryKind::Movies).id;
        crate::ui_test::spin_until(std::time::Duration::from_secs(2), || {
            cache.held(&movies).len() == 2
        })
    }

    fn sort_by_added(view: &Rc<View>) {
        view.change(Cause::Filter, |c| {
            c.sort = ItemSort {
                key: SortKey::Added,
                descending: true,
            }
        });
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_change_to_a_library_fetches_its_sorted_page_again() {
        let (cache, asked) = counting();
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        sort_by_added(&view);
        assert!(
            shows_a_list_of_its_own(&cache),
            "the sorted page was not shown"
        );
        cache.changed(&library_of(&cache, LibraryKind::Movies).id, 0);
        assert!(spin_to(&asked, 2), "the sorted page was not fetched again");
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_change_to_a_library_fetches_its_filtered_page_again() {
        let (cache, asked) = counting();
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        check(&view, &Value::Genre("Drama".into())).set_active(true);
        assert!(
            shows_a_list_of_its_own(&cache),
            "the filtered page was not shown"
        );
        cache.changed(&library_of(&cache, LibraryKind::Movies).id, 0);
        assert!(
            spin_to(&asked, 2),
            "the filtered page was not fetched again"
        );
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_change_to_another_library_leaves_the_sorted_page() {
        let (cache, asked) = counting();
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        sort_by_added(&view);
        assert!(shows_a_list_of_its_own(&cache));
        cache.changed(&library_of(&cache, LibraryKind::Music).id, 0);
        assert!(!spin_to(&asked, 2), "a page of another library was fetched");
    }

    fn grid_length(scroller: &gtk::ScrolledWindow) -> u32 {
        scroller
            .child()
            .and_downcast::<gtk::GridView>()
            .and_then(|grid| grid.model())
            .map_or(0, |model| model.n_items())
    }

    fn count_text(view: &View) -> String {
        let (number, rest) = &view.widgets.count;
        format!("{}{}", number.label(), rest.label())
    }

    fn check<'a>(view: &'a View, value: &Value) -> &'a gtk::CheckButton {
        let (_, check) = view
            .widgets
            .checks
            .iter()
            .find(|(v, _)| v == value)
            .unwrap();
        check
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn ticking_a_genre_narrows_the_grid_and_counts_it() {
        let (_cache, view, scroller) = opened(LibraryKind::Movies);
        check(&view, &Value::Genre("Drama".into())).set_active(true);
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || count_text(&view) == "4 of 8 films" && grid_length(&scroller) == 4
        ));
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn an_unfiltered_library_counts_all_its_items() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        assert_eq!(count_text(&view), "8 films");
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_music_library_offers_no_watched_filter() {
        let (_cache, view, _) = opened(LibraryKind::Music);
        assert!(view.widgets.toggles.is_empty());
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_watched_toggle_keeps_items_in_that_state() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        let (_, unwatched) = view
            .widgets
            .toggles
            .iter()
            .find(|(v, _)| *v == Value::Watched(WatchedState::Unwatched))
            .unwrap();
        unwatched.set_active(true);
        assert_eq!(
            view.choice.borrow().filter.watched,
            vec![WatchedState::Unwatched]
        );
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_badge_counts_the_parts_in_use() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        view.change(Cause::Filter, |c| {
            c.set(&Value::Genre("Drama".into()), true);
            c.set(&Value::Genre("Science Fiction".into()), true);
            c.set(&Value::Watched(WatchedState::Unwatched), true);
        });
        let badge = &view.widgets.badge;
        assert_eq!((badge.label().as_str(), badge.is_visible()), ("2", true));
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_parts_reset_shows_while_it_is_in_use() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        view.change(Cause::Filter, |c| {
            c.set(&Value::Genre("Drama".into()), true)
        });
        let shown: Vec<Part> = view
            .widgets
            .resets
            .iter()
            .filter(|(_, reset)| reset.is_visible())
            .map(|(part, _)| *part)
            .collect();
        assert_eq!(shown, vec![Part::Filter(FilterPart::Genres)]);
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_filters_button_opens_the_pane() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        view.widgets.filters.set_active(true);
        assert!(view.shared.base.slots.pane.shows_sidebar());
    }

    /// A choice saved before this session, as one read from the file.
    fn saved_drama(cache: &Cache) {
        let id = library_of(cache, LibraryKind::Movies).id.to_string();
        let mut drama = Choice::default();
        drama.set(&Value::Genre("Drama".into()), true);
        cache.choices.borrow_mut().set(&id, drama);
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_saved_choice_is_said_to_be_back_on_opening() {
        let cache = cache(SavedChoices::default());
        saved_drama(&cache);
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        assert_eq!(
            *view.toasted.borrow(),
            vec![browse::restored_text(&view.shared.base.library.title)]
        );
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_saved_choice_is_said_to_be_back_once_a_session() {
        let cache = cache(SavedChoices::default());
        saved_drama(&cache);
        open_in(&cache, LibraryKind::Movies);
        let (again, _) = open_in(&cache, LibraryKind::Movies);
        assert!(again.toasted.borrow().is_empty());
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_default_opens_without_a_toast() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        assert!(view.toasted.borrow().is_empty());
    }

    #[test]
    #[ignore = "needs a display; run on its own"]
    fn clearing_a_filter_that_keeps_nothing_shows_the_library_again() {
        let (_cache, view, scroller) = opened(LibraryKind::Movies);
        view.change(Cause::Filter, |c| {
            c.set(&Value::Genre("Horror".into()), true);
            c.set(
                &Value::Resolution(spoolframe_linux_core::backend::Resolution::Uhd),
                true,
            );
        });
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || holds(&scroller, view.widgets.empty.upcast_ref())
        ));
        view.change(Cause::Filter, Choice::clear_filters);
        assert_eq!(grid_length(&scroller), 8);
    }

    /// A choice the library no longer offers (the TV library has no
    /// duration), as one saved from before it changed, falls back and is
    /// forgotten.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_choice_the_library_refuses_falls_back_to_everything() {
        let (cache, view, _) = opened(LibraryKind::Shows);
        let id = view.shared.base.library.id.to_string();
        let refused = Choice {
            sort: ItemSort {
                key: SortKey::Duration,
                descending: true,
            },
            ..Choice::default()
        };
        cache.choices.borrow_mut().set(&id, refused.clone());
        view.choice.replace(refused);
        view.load();
        assert_eq!(
            (
                cache.choices.borrow().get(&id).cloned(),
                view.widgets.sort_label.label()
            ),
            (None, "Title · A to Z".into())
        );
    }

    /// Any year is the dropdown's first place, a year sits after it, and the
    /// first place picks any year again.
    #[test]
    fn the_year_dropdown_maps_years_to_places_and_back() {
        let years = [1995, 1979];
        assert_eq!(
            [year_index(&years, None), year_index(&years, Some(1979))],
            [0, 2],
            "year to place"
        );
        assert_eq!(
            [year_at(&years, 0), year_at(&years, 1)],
            [None, Some(1995)],
            "place to year"
        );
    }

    fn source(key: &str, title: &str, server: &str) -> LibrarySource {
        LibrarySource {
            id: key.parse().unwrap(),
            title: title.into(),
            server: server.into(),
        }
    }

    /// The paired server's Movies, a source in All only.
    fn bobs_movies() -> LibrarySource {
        source("fed:bob:plex:1", "Movies", "Bob's Media")
    }

    /// Movies as a meta library a paired server has a match for: Tower's
    /// Movies in Home, Bob's too in All, Cabin's Kids offline.
    fn meta_cache() -> Rc<Cache> {
        meta_parts().0
    }

    /// [`meta_cache`] and its server, whose sharing a test changes.
    fn meta_parts() -> (Rc<Cache>, Arc<MockCatalog>) {
        meta_parts_in_all(vec![source("plex:1", "Movies", "Tower"), bobs_movies()])
    }

    /// [`meta_parts`], with `in_all` the sources All lists.
    fn meta_parts_in_all(in_all: Vec<LibrarySource>) -> (Rc<Cache>, Arc<MockCatalog>) {
        gtk::init().unwrap();
        adw::init().unwrap();
        let movies = Library {
            id: LibraryId::meta(LibraryKind::Movies),
            title: "Movies".into(),
            kind: LibraryKind::Movies,
            server: None,
            sources: Vec::new(),
        };
        let home = ItemFilterValues {
            sorts: vec![SortKey::Title],
            filters: vec![FilterPart::Sources, FilterPart::Scope, FilterPart::Watched],
            sources: vec![source("plex:1", "Movies", "Tower")],
            ..ItemFilterValues::default()
        };
        let all = ItemFilterValues {
            sources: in_all,
            ..home.clone()
        };
        let id = movies.id.clone();
        // And a library of another kind, to open over Movies.
        let shows = ItemFilterValues {
            sorts: vec![SortKey::Title],
            ..ItemFilterValues::default()
        };
        let catalog = MockCatalog::new()
            .with_library(movies, films(), home)
            .with_library(
                shell::library("2", LibraryKind::Shows, "TV"),
                Vec::new(),
                shows,
            )
            .with_scope_values(&id, MetaScope::All, all)
            .with_offline_sources(&id, vec![source("plex:cabin:3", "Kids", "Cabin")])
            .with_sorted(|_, _, _| Ok(films()));
        let catalog = Arc::new(catalog);
        let cache = Cache::new(catalog.clone(), SavedChoices::default());
        (cache, catalog)
    }

    /// Movies' values in Home with `sources`.
    fn movies_with(sources: Vec<LibrarySource>) -> ItemFilterValues {
        ItemFilterValues {
            sorts: vec![SortKey::Title],
            filters: vec![FilterPart::Sources, FilterPart::Scope, FilterPart::Watched],
            sources,
            ..ItemFilterValues::default()
        }
    }

    /// Folding counts the sources of the servers picked: with Bob picked,
    /// his two sources show though the home server's six come first in
    /// All, and no "Show all" is left over them.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_sources_of_a_server_picked_show_though_others_come_first() {
        let mut in_all: Vec<LibrarySource> = (1..=6)
            .map(|n| source(&format!("plex:{n}"), &format!("Movies {n}"), "Tower"))
            .collect();
        in_all.push(bobs_movies());
        in_all.push(source("fed:bob:plex:2", "Kids", "Bob's Media"));
        let (cache, _) = meta_parts_in_all(in_all);
        let (home, _) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        check(&all, &Value::Server(browse::Server::Paired("bob".into()))).set_active(true);
        let shown: Vec<String> = all
            .widgets
            .checks
            .iter()
            .filter_map(|(value, button)| match value {
                Value::Source(id) => Some((id, button)),
                _ => None,
            })
            .filter(|(_, button)| {
                button.is_visible() && button.parent().is_some_and(|row| row.is_visible())
            })
            .map(|(id, _)| id.to_string())
            .collect();
        let show_all = all
            .widgets
            .source_fold
            .as_ref()
            .map(|(b, _)| b.is_visible());
        assert_eq!(
            (shown, show_all),
            (
                vec!["fed:bob:plex:1".to_owned(), "fed:bob:plex:2".to_owned()],
                Some(false)
            )
        );
    }

    /// Sharing changed while Movies is open with Kids chosen: Kids is no
    /// longer shared. The page is made again without it, the choice is
    /// saved without it, and the Filters pane stays open.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_source_no_longer_shared_goes_from_the_open_page() {
        let (cache, catalog) = meta_parts();
        let id = LibraryId::meta(LibraryKind::Movies);
        let tower = source("plex:1", "Movies", "Tower");
        let kids = source("plex:cabin:3", "Kids", "Cabin");
        catalog.set_values(&id, movies_with(vec![tower.clone(), kids.clone()]));
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        view.change(Cause::Filter, |c| {
            c.set(&Value::Source(kids.id.clone()), true)
        });
        view.widgets.filters.set_active(true);
        catalog.set_values(&id, movies_with(vec![tower]));
        cache.refresh_shown();
        let again = remade(&cache, &view);
        assert!(again.choice.borrow().filter.sources.is_empty());
        let saved = cache.choices.borrow().get(&id.to_string()).cloned();
        assert!(saved.unwrap_or_default().filter.sources.is_empty());
        assert!(again.widgets.filters.is_active());
        assert!(
            !again
                .widgets
                .checks
                .iter()
                .any(|(v, _)| *v == Value::Source(kids.id.clone()))
        );
    }

    /// Sharing that changed nothing the page shows leaves it be.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn sharing_that_changed_nothing_here_keeps_the_page() {
        let cache = meta_cache();
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        cache.refresh_shown();
        crate::ui_test::spin_until(std::time::Duration::from_millis(300), || false);
        assert!(Rc::ptr_eq(&cache.shown.borrow().clone().unwrap(), &view));
    }

    /// The view showing once it is no longer `old`: the page made again.
    fn remade(cache: &Cache, old: &Rc<View>) -> Rc<View> {
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || cache
                .shown
                .borrow()
                .as_ref()
                .is_some_and(|v| !Rc::ptr_eq(v, old))
        ));
        cache.shown.borrow().clone().unwrap()
    }

    fn scope_toggle(view: &View, scope: MetaScope) -> &gtk::ToggleButton {
        &view
            .widgets
            .scopes
            .iter()
            .find(|(s, _)| *s == scope)
            .unwrap()
            .1
    }

    /// Home | Federated | All shows where the library offers a scope, in
    /// Home; All makes the page again with All's sources (the paired
    /// server's Movies) and names where the films are from, the Filters
    /// pane open as it was.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn all_lists_the_paired_servers_sources_and_says_so() {
        let cache = meta_cache();
        let (home, _) = open_in(&cache, LibraryKind::Movies);
        assert_eq!(home.widgets.scopes.len(), 3);
        assert!(scope_toggle(&home, MetaScope::Home).is_active());
        assert_eq!(count_text(&home), "8 films on your server");
        home.widgets.filters.set_active(true);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        assert!(scope_toggle(&all, MetaScope::All).is_active());
        assert!(
            all.widgets
                .checks
                .iter()
                .any(|(v, _)| *v == Value::Source(bobs_movies().id))
        );
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || count_text(&all) == "8 films from all your servers"
        ));
        assert!(all.widgets.filters.is_active());
    }

    /// Clear all is back in Home, with Home's sources.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn clear_all_returns_to_home() {
        let cache = meta_cache();
        let (home, _) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        all.change(Cause::Filter, Choice::clear_filters);
        let back = remade(&cache, &all);
        assert!(scope_toggle(&back, MetaScope::Home).is_active());
        assert!(
            !back
                .widgets
                .checks
                .iter()
                .any(|(v, _)| *v == Value::Source(bobs_movies().id))
        );
    }

    /// Past Home the pane offers each Spoolframe server: ticking the
    /// paired one asks for its sources, hides the other sources' rows (and
    /// the Source section, one row being no choice) and puts a chip up,
    /// counted in the badge. Back in Home the Server section and
    /// the pick are gone.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_server_picked_in_all_asks_its_sources_and_goes_in_home() {
        let (cache, catalog) = meta_parts();
        let (home, _) = open_in(&cache, LibraryKind::Movies);
        let bobs = Value::Server(browse::Server::Paired("bob".into()));
        assert!(!home.widgets.checks.iter().any(|(v, _)| *v == bobs));
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        check(&all, &bobs).set_active(true);
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || catalog.sorted_asked().last().is_some_and(|(_, _, filter)| {
                filter.as_ref().map(|f| f.sources.clone()) == Some(vec![bobs_movies().id])
            })
        ));
        let towers = |view: &View| {
            view.widgets
                .sources
                .iter()
                .find(|(id, _, _)| id.to_string() == "plex:1")
                .map(|(_, row, _)| row.is_visible())
        };
        assert_eq!(towers(&all), Some(false));
        // Bob's one source is no choice: the Source section hides.
        assert_eq!(
            all.widgets.source_section.as_ref().map(|s| s.is_visible()),
            Some(false)
        );
        assert_eq!(all.widgets.badge.label(), "1");
        assert!(all.choice.borrow().filter.sources.is_empty());
        scope_toggle(&all, MetaScope::Home).set_active(true);
        let back = remade(&cache, &all);
        assert!(!back.widgets.checks.iter().any(|(v, _)| *v == bobs));
        assert!(back.choice.borrow().servers.is_empty());
    }

    /// A scope toggled is one interaction, down to the page it presents:
    /// the trace the performance work reads (Proposal 3).
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_change_traces_one_interaction_down_to_its_page() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = meta_cache();
            let (home, _) = open_in(&cache, LibraryKind::Movies);
            scope_toggle(&home, MetaScope::All).set_active(true);
            let all = remade(&cache, &home);
            assert!(crate::ui_test::spin_until(
                std::time::Duration::from_secs(5),
                || count_text(&all) == "8 films from all your servers"
            ));
        });
        let chain = ["library.rescope", "library.choose", "library.interaction"];
        assert!(
            trace
                .spans("library.present")
                .iter()
                .any(|present| trace.ancestry(present) == chain),
            "{:#?}",
            trace.records()
        );
    }

    /// The toggles the new page sets to its scope run their handlers; those
    /// are the app's, do nothing, and are no interaction: one click is one.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_app_setting_its_own_toggles_is_no_interaction_of_the_user_s() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = meta_cache();
            let (home, _) = open_in(&cache, LibraryKind::Movies);
            scope_toggle(&home, MetaScope::All).set_active(true);
            remade(&cache, &home);
        });
        let causes: Vec<_> = trace
            .spans("library.interaction")
            .into_iter()
            .filter(|r| r.field("cause") != Some("open"))
            .map(|r| r.field("cause").map(str::to_owned))
            .collect();
        assert_eq!(causes, [Some("scope".to_owned())]);
    }

    /// A library opened again refreshes its pages behind it; that work is
    /// not the opening's, which would otherwise last until it is done.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_refresh_behind_an_opened_library_is_its_own_root() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = cache(SavedChoices::default());
            open_in(&cache, LibraryKind::Movies);
            open_in(&cache, LibraryKind::Movies);
        });
        let pages = trace.spans("library.page");
        assert!(
            !pages.is_empty() && pages.iter().all(|p| p.parent.is_none()),
            "{pages:#?}"
        );
    }

    /// No width yet (not allocated): the default is kept.
    #[test]
    fn a_grid_with_no_width_has_no_fitted_columns() {
        assert_eq!(fit_columns(0), None);
    }

    /// Never fewer columns than fit (so the grid looks as it did), one more
    /// at most.
    #[test]
    fn a_grid_keeps_the_columns_its_width_fits_and_one_more() {
        let fits = |width: i32| ((width - 40) / 156) as u32;
        for width in [400, 1280, 1920] {
            let columns = fit_columns(width).unwrap();
            assert!(
                columns == fits(width) + 1,
                "{width}px: {columns} columns, {} fit",
                fits(width)
            );
        }
    }

    #[test]
    fn a_narrow_grid_keeps_one_column() {
        assert_eq!(fit_columns(100), Some(1));
    }

    #[test]
    fn a_wide_grid_keeps_sixteen_columns_at_most() {
        assert_eq!(fit_columns(7680), Some(MAX_COLUMNS));
    }

    /// GTK keeps 30 rows of a grid's most columns built: fitted to its
    /// width, a grid of thousands builds some 30 rows of the columns it
    /// shows, not of 16 (480 cards, and as many posters decoded).
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_grid_builds_cards_for_the_columns_its_width_fits() {
        let (window, scroller) = grid_window();
        let pages = Rc::new(pages());
        pages.resize(2000);
        let before = perf::counts();
        let width = scroller.width();
        scroller.set_child(Some(&grid(&pages, no_cards(), false, width)));
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        // Cards made, not binds: a page coming in binds its cards again.
        let built = perf::counts().since(before).setup;
        let columns = u64::from(fit_columns(width).unwrap());
        window.destroy();
        // A few rows past the 30 GTK keeps, as it builds around its anchor.
        assert!(
            built > 0 && built <= columns * 34,
            "{built} cards for {columns} columns at {width}px"
        );
    }

    /// GTK builds cards rows past the screen; their posters are asked for
    /// only near it, and the rest as the grid scrolls to them.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn posters_are_asked_for_near_the_screen_only() {
        use spoolframe_linux_core::backend::ServerKey;
        let (window, scroller) = grid_window();
        let pages = films_tagged("", "Film", 600, true);
        let mut cards = Rc::into_inner(no_cards()).unwrap();
        cards.art = Some(crate::artwork::Art::new(
            pages.session.clone(),
            ServerKey("test".into()),
            None,
        ));
        let before = perf::counts();
        let grid = grid(&pages, Rc::new(cards), false, scroller.width());
        scroller.set_child(Some(&grid));
        // Laid out (slowly, on a headless display), then looked at.
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        let first = perf::counts().since(before);
        let adjustment = scroller.vadjustment();
        adjustment.set_value(adjustment.upper());
        let scrolled = || perf::counts().since(before).art_requested;
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || {
            scrolled() > first.art_requested
        });
        let scrolled = scrolled();
        window.destroy();
        assert!(
            first.art_requested > 0
                && first.art_requested * 2 < first.cards
                && scrolled > first.art_requested,
            "{} asked of {} cards, {scrolled} after scrolling",
            first.art_requested,
            first.cards
        );
    }

    /// Rows of uneven heights (captions wrapping on every other row): the
    /// range told from the least step and a row more each side still holds
    /// every row within a screen of the visible part, with the anchor row
    /// measured up to two screens away.
    #[test]
    fn near_rows_of_uneven_heights_hold_every_row_near_the_screen() {
        let heights = |row: u32| if row.is_multiple_of(2) { 260.0 } else { 300.0 };
        let tops: Vec<f32> = (0..400)
            .scan(0.0, |top, row| {
                let this = *top;
                *top += heights(row);
                Some(this)
            })
            .collect();
        let (columns, page) = (6, 800.0);
        let mut missed = Vec::new();
        // Measured where the grid was before a scroll of up to two
        // screens either way.
        let scrolls = [-2.0 * page, -page, 0.0, page, 2.0 * page];
        let values = (0..200).map(|n| n as f32 * 337.0);
        for (value, scroll) in values.flat_map(|v| scrolls.map(|s| (v, s))) {
            let measured = (value - scroll).max(0.0);
            let anchor_row = tops.iter().rposition(|top| *top <= measured).unwrap() as u32;
            let layout = Layout {
                columns,
                pitch: 260.0,
                anchor_row,
                anchor_y: tops[anchor_row as usize],
            };
            let range = layout.near(value - page, value + 2.0 * page);
            for row in 0..tops.len() as u32 - 1 {
                let (top, bottom) = (tops[row as usize], tops[row as usize + 1]);
                let near = bottom > value - page && top < value + 2.0 * page;
                let held = range.contains(&(row * columns))
                    && range.contains(&(row * columns + columns - 1));
                if near && !held {
                    missed.push((value, row));
                }
            }
        }
        assert_eq!(missed, []);
    }

    /// The positions of the cards a kept grid has on its screen.
    fn on_screen(grid: &gtk::GridView, shown: &Shown) -> Vec<u32> {
        let page = grid.height() as f32;
        let mut positions: Vec<u32> = shown
            .bound()
            .into_iter()
            .filter(|item| {
                let card = item.child().unwrap();
                card.is_mapped()
                    && card.height() > 0
                    && card
                        .compute_bounds(grid)
                        .is_some_and(|b| b.y() + b.height() > 0.0 && b.y() < page)
            })
            .map(|item| item.position())
            .collect();
        positions.sort_unstable();
        positions
    }

    /// The positions of the cards a kept grid has built some `screens`
    /// screens below the screen: GTK places only the cards on it, so told
    /// from its last card's position, the screen holding as many.
    fn below(grid: &gtk::GridView, shown: &Shown, screens: u32) -> Vec<u32> {
        let last = on_screen(grid, shown).last().copied().unwrap_or(0);
        let mut positions: Vec<u32> = shown
            .bound()
            .into_iter()
            .map(|item| item.position())
            .filter(|p| *p > (screens + 1) * (last + 1))
            .collect();
        positions.sort_unstable();
        positions
    }

    /// A kept grid of `count` films with posters in a shown window, laid
    /// out.
    fn poster_grid(count: u32) -> (gtk::Window, gtk::ScrolledWindow, gtk::GridView, Rc<Shown>) {
        let (window, scroller) = grid_window();
        let (grid, shown) = kept_grid(cards_with_art("near"), scroller.width());
        shown.show(&films_tagged("near", "Film", count, true), false, true);
        scroller.set_child(Some(&grid));
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        (window, scroller, grid, shown)
    }

    /// Whether every card on the screen has had its poster asked for, once
    /// it has within `limit`.
    fn all_on_screen_asked(grid: &gtk::GridView, shown: &Shown, limit: u64) -> bool {
        crate::ui_test::spin_until(std::time::Duration::from_secs(limit), || {
            let asked = shown.nearing.asked.borrow();
            let on = on_screen(grid, shown);
            !on.is_empty() && on.iter().all(|p| asked.contains(p))
        })
    }

    /// Laid out, every card on the screen has its poster asked for, and
    /// none of those built screens below.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn every_card_on_the_screen_is_asked_and_none_far_below() {
        let (window, _scroller, grid, shown) = poster_grid(600);
        let all = all_on_screen_asked(&grid, &shown, 10);
        let far = below(&grid, &shown, 3);
        let asked = shown.nearing.asked.borrow().clone();
        window.destroy();
        let far_asked: Vec<&u32> = far.iter().filter(|p| asked.contains(p)).collect();
        assert!(
            all && !far.is_empty() && far_asked.is_empty(),
            "all on screen: {all}; far {far:?}, of them asked {far_asked:?}"
        );
    }

    /// Scrolled far at once, the cards now on the screen have their posters
    /// asked for, and none of the positions scrolled past.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_grid_scrolled_far_asks_for_the_new_screen_not_the_skipped_rows() {
        let (window, scroller, grid, shown) = poster_grid(2000);
        all_on_screen_asked(&grid, &shown, 10);
        let first = shown.nearing.asked.borrow().last().copied().unwrap_or(0);
        let adjustment = scroller.vadjustment();
        adjustment.set_value(adjustment.upper() / 2.0);
        let all = all_on_screen_asked(&grid, &shown, 10);
        let top = on_screen(&grid, &shown).first().copied().unwrap_or(0);
        let asked = shown.nearing.asked.borrow().clone();
        window.destroy();
        // Past the first screens asked, and over a screen above the new one.
        let skipped: Vec<u32> = asked
            .range(first + 1..top.saturating_sub(200))
            .copied()
            .collect();
        assert!(
            all && top > first + 400 && skipped.is_empty(),
            "all on screen: {all}; first {first}, top now {top}, skipped asked {skipped:?}"
        );
    }

    /// The window made narrower (fewer columns) as the grid is given
    /// another list: every card on the screen in its new rows has its new
    /// poster asked for, by the look that cannot trust the rows measured.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_resized_grid_asks_for_every_card_on_the_screen() {
        let (window, scroller, grid, shown) = poster_grid(2000);
        all_on_screen_asked(&grid, &shown, 10);
        let adjustment = scroller.vadjustment();
        adjustment.set_value(adjustment.page_size() * 6.0);
        all_on_screen_asked(&grid, &shown, 10);
        let before = on_screen(&grid, &shown);
        shown.nearing.asked.borrow_mut().clear();
        window.set_default_size(640, 800);
        shown.show(&films_tagged("wide", "Other", 2000, true), false, true);
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || {
            on_screen(&grid, &shown).len() < before.len()
        });
        let all = all_on_screen_asked(&grid, &shown, 10);
        let after = on_screen(&grid, &shown);
        let width = scroller.width();
        window.destroy();
        assert!(
            all && after.len() < before.len(),
            "all on screen: {all}; {width}px; before {before:?}, after {after:?}"
        );
    }

    /// Another list in the kept grid binds its cards again in place: GTK
    /// makes no new ones, and the first card shows the new list's first
    /// item.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_kept_grid_shows_another_list_without_new_cards() {
        let (window, scroller) = grid_window();
        let (grid, shown) = kept_grid(no_cards(), scroller.width());
        shown.show(&films_tagged("a", "Film", 300, false), false, true);
        scroller.set_child(Some(&grid));
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        let before = perf::counts();
        shown.show(&films_tagged("b", "Other", 300, false), false, true);
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        let did = perf::counts().since(before);
        let caption = caption_of(&card_at(&shown, 0));
        window.destroy();
        assert_eq!(
            (did.setup, did.bind > 0, caption.as_str()),
            (0, true, "Other 0")
        );
    }

    /// The first widget at or under `widget` with `class`, depth first.
    fn with_class(widget: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
        crate::ui_test::find(widget, |w| w.has_css_class(class))
    }

    /// The caption under a card.
    fn caption_of(card: &gtk::Widget) -> String {
        with_class(card, "card-caption")
            .and_downcast::<gtk::Label>()
            .unwrap()
            .label()
            .to_string()
    }

    /// `count` films keyed `tag`, titled `title` and their number, each
    /// with a poster of its own when `posters`.
    fn films_tagged(tag: &str, title: &str, count: u32, posters: bool) -> Rc<Pages> {
        use spoolframe_types::{Artwork, ArtworkId, ArtworkKind};
        let pages = Rc::new(pages());
        pages.resize(count);
        let films = (0..count)
            .map(|n| {
                let mut film = movie(&format!("{tag}{n}"), &format!("{title} {n}"));
                if let (true, Item::Movie(m)) = (posters, &mut film) {
                    m.artwork = vec![Artwork {
                        id: ArtworkId::new(
                            spoolframe_types::Namespace::Preview,
                            format!("{tag}-poster{n}"),
                        )
                        .unwrap(),
                        kind: ArtworkKind::Poster,
                    }];
                }
                film
            })
            .collect();
        pages.fill(0, films);
        pages
    }

    /// A window of the grid's usual size around a scroller, shown.
    fn grid_window() -> (gtk::Window, gtk::ScrolledWindow) {
        gtk::init().unwrap();
        adw::init().unwrap();
        let scroller = gtk::ScrolledWindow::new();
        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(800)
            .child(&scroller)
            .build();
        window.present();
        crate::ui_test::spin_until(std::time::Duration::from_secs(2), || scroller.width() > 0);
        (window, scroller)
    }

    /// The card a kept grid shows at `position`.
    fn card_at(shown: &Shown, position: u32) -> gtk::Widget {
        let item = shown
            .bound()
            .into_iter()
            .find(|item| item.position() == position)
            .unwrap();
        with_class(&item.child().unwrap(), "card-button").unwrap()
    }

    /// Another item bound in a card's place fills the card already there:
    /// the same widget, with the new item's caption.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_card_bound_again_is_filled_in_place() {
        let (window, scroller) = grid_window();
        let (grid, shown) = kept_grid(no_cards(), scroller.width());
        shown.show(&films_tagged("a", "Film", 300, false), false, true);
        scroller.set_child(Some(&grid));
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        let before = card_at(&shown, 0);
        shown.show(&films_tagged("b", "Other", 300, false), false, true);
        crate::ui_test::spin_until(std::time::Duration::from_millis(300), || false);
        let after = card_at(&shown, 0);
        let caption = caption_of(&after);
        window.destroy();
        assert_eq!((before == after, caption.as_str()), (true, "Other 0"));
    }

    /// Whether any card under `widget` shows a painted picture.
    fn painted(widget: &gtk::Widget) -> bool {
        crate::ui_test::find(widget, |w| {
            w.downcast_ref::<gtk::Picture>()
                .is_some_and(|p| p.is_visible() && p.paintable().is_some())
        })
        .is_some()
    }

    /// Cards whose posters are images served by a mock server.
    fn cards_with_art(server: &str) -> Rc<Cards> {
        use spoolframe_linux_core::backend::ServerKey;
        let mut cards = Rc::into_inner(no_cards()).unwrap();
        let session = spoolframe_linux_core::mock::playback::MockPlayback::new(None, []);
        cards.art = Some(crate::artwork::Art::new(
            Arc::new(session),
            ServerKey(server.into()),
            None,
        ));
        Rc::new(cards)
    }

    /// A card filled again draws its new item's poster, in the picture it
    /// kept.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_card_filled_again_draws_its_new_poster() {
        let (window, scroller) = grid_window();
        let (grid, shown) = kept_grid(cards_with_art("again"), scroller.width());
        shown.show(&films_tagged("one", "Film", 300, false), false, true);
        scroller.set_child(Some(&grid));
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        let before = perf::counts();
        shown.show(&films_tagged("two", "Other", 300, true), false, true);
        let drawn = crate::ui_test::spin_until(std::time::Duration::from_secs(10), || {
            perf::counts().since(before).art_painted > 0
        });
        let card = card_at(&shown, 0);
        let shows = painted(&card);
        window.destroy();
        assert_eq!((drawn, shows), (true, true));
    }

    /// Posters still loading for a list the grid no longer shows are not
    /// drawn on the cards now showing another, which has none.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_poster_loaded_after_its_card_moved_on_is_not_drawn() {
        let (window, scroller) = grid_window();
        let first = films_tagged("stale", "Film", 300, true);
        let (grid, shown) = kept_grid(cards_with_art("stale"), scroller.width());
        shown.show(&first, false, true);
        scroller.set_child(Some(&grid));
        let before = perf::counts();
        // Moved on as soon as posters are asked for, before they come.
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || {
            perf::counts().since(before).art_requested > 0
        });
        shown.show(&films_tagged("plain", "Other", 300, false), false, true);
        crate::ui_test::spin_until(std::time::Duration::from_secs(1), || false);
        let did = perf::counts().since(before);
        let drawn = painted(grid.upcast_ref());
        window.destroy();
        assert!(
            did.art_requested > 0 && !drawn,
            "{} asked, drawn: {drawn} {did:?}",
            did.art_requested
        );
    }

    /// A scope shown before, offering the same, is shown again with the
    /// menus and pane made for it then: none are made again.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_shown_again_keeps_its_menus() {
        let cache = meta_cache();
        let (home, _scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        let header = home.header.get().cloned();
        scope_toggle(&all, MetaScope::Home).set_active(true);
        let back = remade(&cache, &all);
        let same_header = back.header.get().cloned() == header && header.is_some();
        assert_eq!(
            (
                Rc::ptr_eq(&back, &home),
                same_header,
                all.pane.borrow().is_none()
            ),
            (true, true, true)
        );
    }

    /// A scope whose answer comes after a later one's is not shown: the
    /// later choice stays.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_overtaken_by_a_later_one_is_not_shown() {
        let (cache, catalog) = meta_parts();
        let federated = catalog.hold_values(MetaScope::Federated);
        let (home, _scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::Federated).set_active(true);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let all = remade(&cache, &home);
        federated.open();
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        let shown = cache.shown.borrow().clone().unwrap();
        assert_eq!(
            (Rc::ptr_eq(&shown, &all), shown.choice.borrow().scope()),
            (true, MetaScope::All)
        );
    }

    /// Back to the scope that shows while another is on its way: the other
    /// is dropped when it comes, and nothing waits on it meanwhile.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_taken_back_is_not_shown() {
        let (cache, catalog) = meta_parts();
        let all = catalog.hold_values(MetaScope::All);
        let (home, scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        scope_toggle(&home, MetaScope::Home).set_active(true);
        let settled = !scroller.has_css_class(PENDING) && !home.widgets.loading.is_visible();
        all.open();
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        let shown = cache.shown.borrow().clone().unwrap();
        assert_eq!(
            (
                settled,
                Rc::ptr_eq(&shown, &home),
                scope_toggle(&shown, MetaScope::Home).is_active()
            ),
            (true, true, true)
        );
    }

    /// A meta library's values are always asked in a named scope; any
    /// other library's in none.
    #[test]
    fn values_are_asked_in_one_form_of_their_scope() {
        let meta = LibraryId::meta(LibraryKind::Movies);
        let source = LibraryId::new(spoolframe_types::Namespace::Plex, "1").unwrap();
        assert_eq!(
            (
                asked_scope(&meta, None),
                asked_scope(&meta, Some(MetaScope::All)),
                asked_scope(&source, None),
            ),
            (Some(MetaScope::Home), Some(MetaScope::All), None)
        );
    }

    /// Another scope's first page is asked for alongside its values, not
    /// after them, and only once when the values leave the choice as it
    /// was.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_asks_its_first_page_with_its_values() {
        let (cache, catalog) = meta_parts();
        let (home, _scroller) = open_in(&cache, LibraryKind::Movies);
        let before = catalog.sorted_asked().len();
        let values = catalog.hold_values(MetaScope::All);
        scope_toggle(&home, MetaScope::All).set_active(true);
        crate::ui_test::spin_until(std::time::Duration::from_secs(2), || {
            catalog.sorted_asked().len() > before
        });
        let asked_while_held = catalog.sorted_asked().len() - before;
        values.open();
        let all = remade(&cache, &home);
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || count_text(&all) == "8 films from all your servers"
        ));
        assert_eq!(
            (asked_while_held, catalog.sorted_asked().len() - before),
            (1, 1)
        );
    }

    /// A change taken back stops its fetch: the server is not waited on
    /// for an answer that would be dropped.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_change_taken_back_stops_its_fetch() {
        let (cache, catalog) = meta_parts();
        let (home, _scroller) = open_in(&cache, LibraryKind::Movies);
        let values = catalog.hold_values(MetaScope::All);
        let held = || Arc::strong_count(&values);
        scope_toggle(&home, MetaScope::All).set_active(true);
        // The test's, the catalog's and the waiting fetch's.
        let waiting = crate::ui_test::spin_until(std::time::Duration::from_secs(2), || held() == 3);
        scope_toggle(&home, MetaScope::Home).set_active(true);
        let stopped = crate::ui_test::spin_until(std::time::Duration::from_secs(2), || held() == 2);
        assert_eq!((waiting, stopped), (true, true));
    }

    /// A scope asked for is seen to be coming at once: the grid dims and
    /// the spinner turns before any answer, and both end with the new
    /// content.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_change_shows_it_is_coming_until_it_comes() {
        let cache = meta_cache();
        let (home, scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        let at_once = (
            scroller.has_css_class(PENDING),
            home.widgets.loading.is_visible(),
        );
        let all = remade(&cache, &home);
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || count_text(&all) == "8 films from all your servers"
        ));
        let after = (
            scroller.has_css_class(PENDING),
            all.widgets.loading.is_visible(),
        );
        assert_eq!((at_once, after), ((true, true), (false, false)));
    }

    /// A page fetched again behind a reopened library says so, and names
    /// no grid position: no scroll asked for it.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_page_fetched_again_says_a_refresh_asked_for_it() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = cache(SavedChoices::default());
            open_in(&cache, LibraryKind::Movies);
            open_in(&cache, LibraryKind::Movies);
        });
        let pages = trace.spans("library.page");
        assert!(
            pages
                .iter()
                .any(|p| p.field("by") == Some("refresh") && p.field("position").is_none()),
            "{pages:#?}"
        );
    }

    /// The wait for the first frame is under the work that showed the
    /// result, so it holds the interaction open, and not under
    /// `library.put`, which times the swap alone.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_first_frame_is_waited_for_under_the_interaction() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = meta_cache();
            let scroller = gtk::ScrolledWindow::new();
            let window = gtk::Window::builder().child(&scroller).build();
            window.present();
            let home = open_with(&cache, LibraryKind::Movies, &scroller);
            scope_toggle(&home, MetaScope::All).set_active(true);
            let all = remade(&cache, &home);
            assert!(crate::ui_test::spin_until(
                std::time::Duration::from_secs(5),
                || count_text(&all) == "8 films from all your servers"
            ));
            // The frame the result is drawn in.
            crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
            window.destroy();
        });
        // The opening itself, outside the app, has no interaction: the
        // scope change's wait is the one looked at.
        let waits: Vec<Vec<String>> = trace
            .spans("frame.wait")
            .iter()
            .map(|w| trace.ancestry(w))
            .filter(|up| up.iter().any(|s| s == "library.rescope"))
            .collect();
        assert!(
            !waits.is_empty()
                && waits.iter().all(|up| {
                    up.last().map(String::as_str) == Some("library.interaction")
                        && !up.iter().any(|s| s == "library.put")
                }),
            "{waits:#?}"
        );
    }

    /// A load overtaken by the next change says so when its page comes.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_load_overtaken_by_the_next_change_is_marked_stale() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = cache(SavedChoices::default());
            let (view, _) = open_in(&cache, LibraryKind::Movies);
            view.change(Cause::Filter, |c| {
                c.set(&Value::Genre("Drama".into()), true)
            });
            view.change(Cause::Sort, |c| c.sort.descending = !c.sort.descending);
            crate::ui_test::spin_until(std::time::Duration::from_secs(2), || false);
        });
        let outcomes: Vec<_> = trace
            .spans("library.load")
            .iter()
            .map(|r| r.field("outcome").map(str::to_owned))
            .collect();
        assert!(outcomes.contains(&Some("stale".to_owned())), "{outcomes:?}");
    }

    /// The trace has the choice's shape, never its values: a genre ticked
    /// is a count of parts in use, not its name.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn the_trace_never_names_a_filter_s_value() {
        let ((), trace) = perf::capture::capture(|| {
            let cache = cache(SavedChoices::default());
            let (view, _) = open_in(&cache, LibraryKind::Movies);
            view.change(Cause::Filter, |c| {
                c.set(&Value::Genre("Drama".into()), true)
            });
            crate::ui_test::spin_until(std::time::Duration::from_secs(2), || false);
        });
        let named: Vec<_> = trace
            .records()
            .into_iter()
            .filter(|r| r.fields.iter().any(|(_, v)| v.contains("Drama")))
            .collect();
        assert!(
            !trace.spans("library.interaction").is_empty() && named.is_empty(),
            "{named:#?}"
        );
    }

    /// A source out of reach is named under the header bar.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn an_offline_source_is_named_over_the_library() {
        let cache = meta_cache();
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        let banner = &view.widgets.offline;
        assert!(banner.is_revealed());
        assert_eq!(
            banner.title(),
            "Kids (Cabin) is offline. Some items are missing."
        );
    }

    /// A library with no scope part has no scope control and no banner.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_plain_library_has_no_scope_and_no_notice() {
        let (_cache, view, _) = opened(LibraryKind::Movies);
        assert!(view.widgets.scopes.is_empty());
        assert!(!view.widgets.offline.is_revealed());
        assert_eq!(count_text(&view), "8 films");
    }

    /// Leaving a library while a change is on its way: the root page's
    /// scroller is neither dimmed nor untouchable after, and the page that
    /// asked stops its spinner when the answer comes.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_change_left_on_its_way_leaves_nothing_dimmed() {
        let (cache, catalog) = meta_parts();
        let all = catalog.hold_values(MetaScope::All);
        let (home, scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&home, MetaScope::All).set_active(true);
        // As the app shows Home in the same place.
        left(&scroller);
        scroller.set_child(Some(&gtk::Label::new(Some("Home"))));
        all.open();
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        assert_eq!(
            (
                scroller.has_css_class(PENDING),
                scroller.can_target(),
                home.widgets.loading.is_visible(),
            ),
            (false, true, false)
        );
    }

    /// A sort picked while another scope is on its way is that scope's:
    /// the scope comes, sorted so.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_sort_picked_while_a_scope_comes_keeps_the_scope() {
        let (cache, catalog) = meta_parts();
        let all = catalog.hold_values(MetaScope::All);
        let (home, _scroller) = open_in(&cache, LibraryKind::Movies);
        let flipped = !home.choice.borrow().sort.descending;
        scope_toggle(&home, MetaScope::All).set_active(true);
        home.change(Cause::Sort, |c| c.sort.descending = flipped);
        all.open();
        let shown = remade(&cache, &home);
        let choice = shown.choice.borrow().clone();
        assert_eq!(
            (choice.scope(), choice.sort.descending),
            (MetaScope::All, flipped)
        );
    }

    /// A scope's answer that comes after another library opened in its
    /// place is not shown over it.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scope_that_comes_after_another_library_opened_is_not_shown() {
        let (cache, catalog) = meta_parts();
        let all = catalog.hold_values(MetaScope::All);
        let (movies, scroller) = open_in(&cache, LibraryKind::Movies);
        scope_toggle(&movies, MetaScope::All).set_active(true);
        let shows = open_with(&cache, LibraryKind::Shows, &scroller);
        all.open();
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        let shown = cache.shown.borrow().clone().unwrap();
        assert!(Rc::ptr_eq(&shown, &shows));
    }

    /// The sorted first page asked for as a library opens is the
    /// opening's to stop, as a later change's would be.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn an_opening_s_early_page_can_be_stopped() {
        let cache = cache(SavedChoices::default());
        saved_drama(&cache);
        let (view, _) = open_in(&cache, LibraryKind::Movies);
        assert!(!view.shared.base.inflight.borrow().is_empty());
    }

    /// A scrolled grid given another list is moved to its top first: the
    /// cards bound at the old offset fetch none of the new list's pages
    /// there, and the cards at the top show the new list once it has.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_scrolled_grid_given_another_list_fetches_no_page_at_the_old_offset() {
        let (window, scroller) = grid_window();
        let (grid, shown) = kept_grid(no_cards(), scroller.width());
        shown.show(&films_tagged("a", "Film", 2000, false), false, true);
        scroller.set_child(Some(&grid));
        crate::ui_test::spin_until(std::time::Duration::from_secs(10), || grid.height() > 0);
        let adjustment = scroller.vadjustment();
        adjustment.set_value(adjustment.upper());
        crate::ui_test::spin_until(std::time::Duration::from_millis(500), || false);
        // Its first page loaded, the rest placeholders.
        let next = films_tagged("b", "Other", page_size(), false);
        next.resize(2000);
        adjustment.set_value(0.0);
        shown.show(&next, false, false);
        let top = crate::ui_test::spin_until(std::time::Duration::from_secs(5), || {
            shown.bound().iter().any(|item| item.position() == 0)
                && caption_of(&card_at(&shown, 0)) == "Other 0"
        });
        let asked: Vec<u32> = next.asked.borrow().iter().copied().collect();
        window.destroy();
        assert!(top && asked.iter().all(|page| *page < 5), "{top} {asked:?}");
    }
}
