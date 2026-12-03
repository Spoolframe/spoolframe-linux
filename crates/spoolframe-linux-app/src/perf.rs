//! Timings of the library's interactions, for finding where a scope or a
//! filter change spends its time (Proposal 3). Spans and events under the
//! `spoolframe_perf` target ([`TARGET`]), off unless asked for: by the
//! local log (`SPOOLFRAME_LINUX_LOG=warn,spoolframe_perf=trace`) or by
//! telemetry export. Off, a span here is not made at all (see
//! [`crate::telemetry`]), and the probes below are not started.
//!
//! What is recorded is shapes, never content: enums, counts, ids and
//! microseconds. No title, genre, rating, source id or server name.
//!
//! One user intent (a scope toggled, a filter ticked) is one root span,
//! `library.interaction`, with a process-wide `interaction_id`. Its work
//! is its children, carried across the runtime and back by
//! `tracing::Instrument`; the root ends when the last of them does, and
//! the first frame drawn after its result (or the frame probe giving up)
//! is the last.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use tracing::Span;
use tracing::field::Empty;

pub(crate) use crate::telemetry::PERF as TARGET;

/// Whether performance spans are wanted now, by the local log or export.
pub(crate) fn on() -> bool {
    tracing::enabled!(target: TARGET, tracing::Level::TRACE)
}

/// `d` in whole microseconds, as every `*_us` field has it.
pub(crate) fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// The next of a process-wide count, from 1.
fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

/// A new user intent's id.
pub(crate) fn interaction_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = next(&NEXT);
    LAST_ID.with(|last| last.set(id));
    id
}

/// What started an interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    Scope,
    Filter,
    Sort,
    Clear,
    Open,
    Refresh,
    Prefetch,
}

impl Cause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Cause::Scope => "scope",
            Cause::Filter => "filter",
            Cause::Sort => "sort",
            Cause::Clear => "clear",
            Cause::Open => "open",
            Cause::Refresh => "refresh",
            Cause::Prefetch => "prefetch",
        }
    }
}

thread_local! {
    /// How deep the app is in setting its own controls: a control's
    /// handler run then is the app's doing, not the user's.
    static SYNCING: Cell<u32> = const { Cell::new(0) };
}

/// Runs `work` as the app setting its own controls: a handler it sets off
/// reports `origin = "programmatic"`.
pub(crate) fn syncing<T>(work: impl FnOnce() -> T) -> T {
    struct Depth;
    impl Drop for Depth {
        fn drop(&mut self) {
            SYNCING.with(|s| s.set(s.get() - 1));
        }
    }
    SYNCING.with(|s| s.set(s.get() + 1));
    let _depth = Depth;
    work()
}

/// `"programmatic"` inside [`syncing`], else `"user"`.
pub(crate) fn origin() -> &'static str {
    if SYNCING.with(Cell::get) > 0 {
        "programmatic"
    } else {
        "user"
    }
}

/// `work`, timed where it runs: `queue_us` from now to its first poll,
/// `work_us` from there to its end, as a `task.done` event in the span
/// current when it is polled. Hands back its output and when it ended,
/// for [`delivered`] on the thread that waits for it.
pub(crate) fn timed<F: Future>(work: F) -> impl Future<Output = (F::Output, Instant)> {
    let queued = Instant::now();
    async move {
        let started = Instant::now();
        let output = work.await;
        let done = Instant::now();
        tracing::trace!(
            target: TARGET,
            queue_us = micros(started - queued),
            work_us = micros(done - started),
            "task.done"
        );
        (output, done)
    }
}

/// How long a result that was ready at `done` took to reach the thread
/// that uses it: a `task.delivered` event.
pub(crate) fn delivered(done: Instant) {
    tracing::trace!(
        target: TARGET,
        deliver_us = micros(done.elapsed()),
        "task.delivered"
    );
}

/// Running totals of the main thread's grid and artwork work, never
/// reset: a probe reads what changed since it began ([`Counts::since`]),
/// so two probes at once do not take each other's counts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    /// A grid factory's calls, and the time its binds took.
    pub setup: u64,
    pub bind: u64,
    pub unbind: u64,
    pub bind_us: u64,
    /// Poster cards built, and placeholders built for items not loaded.
    pub cards: u64,
    pub placeholders: u64,
    /// Artwork asked for by a tile, and how each ended: bytes from the
    /// device's cache (`art_cached`) or the server; decoded (with the time
    /// it took, off the main thread, and how many took over a frame);
    /// painted, or dropped because its tile had gone, or failed.
    pub art_requested: u64,
    /// Painted at once from the decoded artwork kept.
    pub art_texture_hit: u64,
    pub art_cached: u64,
    pub art_decoded: u64,
    pub art_decode_us: u64,
    pub art_slow_decodes: u64,
    pub art_painted: u64,
    pub art_dropped: u64,
    pub art_failed: u64,
    /// Time artwork bytes took to come back from the device cache or the
    /// server, off the main thread; the decode is off it too, and painting
    /// the decoded image is on it.
    pub art_fetch_us: u64,
    pub art_paint_us: u64,
    /// A control's handler run while the app set its own controls.
    pub reentries: u64,
}

impl Counts {
    /// What was counted since `start`.
    pub(crate) fn since(self, start: Counts) -> Counts {
        Counts {
            setup: self.setup - start.setup,
            bind: self.bind - start.bind,
            unbind: self.unbind - start.unbind,
            bind_us: self.bind_us - start.bind_us,
            cards: self.cards - start.cards,
            placeholders: self.placeholders - start.placeholders,
            art_requested: self.art_requested - start.art_requested,
            art_texture_hit: self.art_texture_hit - start.art_texture_hit,
            art_cached: self.art_cached - start.art_cached,
            art_decoded: self.art_decoded - start.art_decoded,
            art_decode_us: self.art_decode_us - start.art_decode_us,
            art_slow_decodes: self.art_slow_decodes - start.art_slow_decodes,
            art_painted: self.art_painted - start.art_painted,
            art_dropped: self.art_dropped - start.art_dropped,
            art_failed: self.art_failed - start.art_failed,
            art_fetch_us: self.art_fetch_us - start.art_fetch_us,
            art_paint_us: self.art_paint_us - start.art_paint_us,
            reentries: self.reentries - start.reentries,
        }
    }

    /// Artwork asked for and not yet ended.
    fn art_pending(self) -> u64 {
        self.art_requested
            .saturating_sub(self.art_painted + self.art_dropped + self.art_failed)
    }

    /// Whether any grid or artwork work was done.
    fn busy(self) -> bool {
        self.setup + self.bind + self.unbind + self.art_decoded + self.art_painted > 0
    }
}

thread_local! {
    static COUNTS: Cell<Counts> = Cell::new(Counts::default());
}

/// Counts work; `count` says which. Cheap enough to run with performance
/// spans off.
pub(crate) fn count(count: impl FnOnce(&mut Counts)) {
    COUNTS.with(|c| {
        let mut now = c.get();
        count(&mut now);
        c.set(now);
    });
}

/// The running totals now, for a span to report what one step did.
pub(crate) fn counts() -> Counts {
    COUNTS.with(Cell::get)
}

/// A decode longer than a 60 Hz frame.
pub(crate) const SLOW_DECODE: Duration = Duration::from_micros(16_667);

/// How long the probe below waits for a first frame before giving up.
const FRAME_WAIT: Duration = Duration::from_secs(1);

/// How long, from the interaction's start, it waits for the work behind
/// that frame to settle.
const SETTLE_WAIT: Duration = Duration::from_secs(3);

thread_local! {
    /// When the latest interaction began, its id and the counts then, for
    /// [`first_frame`].
    static BEGAN: Cell<Option<(Instant, u64, Counts)>> = const { Cell::new(None) };
    /// The id [`interaction_id`] gave last on this thread.
    static LAST_ID: Cell<u64> = const { Cell::new(0) };
}

/// An interaction under way, holding its root span (the one current when
/// it [`begin`]s): the work that goes on after the root's own code returns
/// (a load on its way, the wait for its frame) holds it too ([`hold`]),
/// and the last to let go ends the interaction.
///
/// The export takes a span's end from its last exit, not its close
/// (tracing-opentelemetry 0.34), and the root is entered once, by the
/// handler that began it: its work goes on in child spans. Its duration
/// read a fraction of a millisecond. Entered once more as it is let go,
/// it ends with its work.
pub(crate) struct Interaction {
    span: Span,
}

impl Drop for Interaction {
    fn drop(&mut self) {
        self.span.in_scope(|| {});
    }
}

thread_local! {
    /// The latest interaction, while anything holds it.
    static CURRENT: RefCell<std::rc::Weak<Interaction>> = const { RefCell::new(std::rc::Weak::new()) };
}

/// Begins the interaction given an id last, in the span current now (its
/// root): its start for [`first_frame`], and what its work holds. The
/// caller keeps it until its own code returns.
#[must_use = "the interaction ends when this is dropped, unless its work holds it"]
pub(crate) fn begin() -> Rc<Interaction> {
    let id = LAST_ID.with(Cell::get);
    BEGAN.with(|b| b.set(Some((Instant::now(), id, counts()))));
    let interaction = Rc::new(Interaction {
        span: Span::current(),
    });
    CURRENT.with(|c| c.replace(Rc::downgrade(&interaction)));
    interaction
}

/// The interaction under way, for work that goes on after its handler
/// returns to hold until it is done; `None` when none is.
pub(crate) fn hold() -> Option<Rc<Interaction>> {
    CURRENT.with(|c| c.borrow().upgrade())
}

/// Probes the first frame `widget` draws after now, in a `frame.wait` span
/// under the span current now (so it, and the interaction above it, last
/// until that frame):
///
/// - `frame.presented`: its delay from the latest [`begin`], the work
///   counted since then (the new grid's binds while it was put in
///   included), and how long the frame's update, layout and paint took; or `frame.superseded` when it was no longer
///   `current` by then; or `frame.missed` when no frame came within
///   [`FRAME_WAIT`] (a widget not mapped draws none).
/// - `frame.settle`, a root of its own linked to the wait: from that frame
///   to the last one that bound cards or painted artwork, once a frame
///   does neither and no artwork is pending, or at [`SETTLE_WAIT`]. Its
///   own root, as the interaction would otherwise last as long.
///
/// A frame drawn is a stand-in for one shown: the compositor's own delay
/// is not in it. Does nothing while performance spans are off.
pub(crate) fn first_frame(widget: &impl IsA<gtk::Widget>, current: impl Fn() -> bool + 'static) {
    if !on() {
        return;
    }
    let (since, id, start) = BEGAN
        .with(Cell::get)
        .unwrap_or_else(|| (Instant::now(), 0, counts()));
    let Some(clock) = widget.frame_clock() else {
        tracing::trace!(target: TARGET, "frame.unavailable");
        return;
    };
    let wait = tracing::trace_span!(target: TARGET, "frame.wait");
    let probe = Rc::new(Probe {
        since,
        id,
        start,
        last: Cell::new(counts()),
        phases: RefCell::new(Vec::new()),
        phase_handlers: RefCell::new(Vec::new()),
        wait: RefCell::new(Some(wait)),
        settle: RefCell::new(None),
        busy_us: Cell::new(0),
        interaction: RefCell::new(hold()),
        handler: RefCell::new(None),
        timeout: RefCell::new(None),
        current: Box::new(current),
    });
    let handler = {
        let probe = probe.clone();
        clock.connect_after_paint(move |clock| probe.painted(clock))
    };
    probe.handler.replace(Some(handler));
    probe.time_phases(&clock);
    // Neither can have run yet: this thread has not returned to the main
    // loop, so the ids are in place before either looks.
    let timeout = {
        let (probe, clock) = (probe.clone(), clock.clone());
        glib::timeout_add_local_once(FRAME_WAIT, move || probe.no_frame(&clock))
    };
    probe.timeout.replace(Some(timeout));
}

/// One [`first_frame`] probe's state.
struct Probe {
    since: Instant,
    id: u64,
    /// The counts when it began, and at the last frame.
    start: Counts,
    last: Cell<Counts>,
    /// When the first frame's phases ended: before-paint, update, layout
    /// and paint, each stamped by a handler run after GTK's own.
    phases: RefCell<Vec<(Phase, Instant)>>,
    phase_handlers: RefCell<Vec<glib::SignalHandlerId>>,
    /// Held until the first frame; then the settle span, until it ends.
    wait: RefCell<Option<Span>>,
    settle: RefCell<Option<Span>>,
    /// The last frame with work in it, from the interaction's start.
    busy_us: Cell<u64>,
    /// Held until the first frame, or until none came: the interaction
    /// ends then, if nothing else holds it.
    interaction: RefCell<Option<Rc<Interaction>>>,
    handler: RefCell<Option<glib::SignalHandlerId>>,
    timeout: RefCell<Option<glib::SourceId>>,
    current: Box<dyn Fn() -> bool>,
}

/// A frame clock phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Begun,
    Updated,
    LaidOut,
    Painted,
}

/// How long each phase of a frame took, in microseconds: update, layout
/// and paint, from the stamps [`Probe::time_phases`] took.
fn phase_times(stamps: &[(Phase, Instant)]) -> (u64, u64, u64) {
    let at = |phase| {
        stamps
            .iter()
            .rev()
            .find(|(p, _)| *p == phase)
            .map(|(_, t)| *t)
    };
    let between = |from, to| match (at(from), at(to)) {
        (Some(a), Some(b)) => micros(b.saturating_duration_since(a)),
        _ => 0,
    };
    (
        between(Phase::Begun, Phase::Updated),
        between(Phase::Updated, Phase::LaidOut),
        between(Phase::LaidOut, Phase::Painted),
    )
}

impl Probe {
    /// Stamps the end of each phase of the frames until the first is
    /// reported.
    fn time_phases(self: &Rc<Self>, clock: &gtk::gdk::FrameClock) {
        let stamp = |phase: Phase| {
            let probe = Rc::downgrade(self);
            move |_: &gtk::gdk::FrameClock| {
                if let Some(probe) = probe.upgrade() {
                    let mut phases = probe.phases.borrow_mut();
                    if phase == Phase::Begun {
                        phases.clear();
                    }
                    phases.push((phase, Instant::now()));
                }
            }
        };
        let handlers = vec![
            clock.connect_before_paint(stamp(Phase::Begun)),
            clock.connect_update(stamp(Phase::Updated)),
            clock.connect_layout(stamp(Phase::LaidOut)),
            clock.connect_paint(stamp(Phase::Painted)),
        ];
        self.phase_handlers.replace(handlers);
    }

    fn untime_phases(&self, clock: &gtk::gdk::FrameClock) {
        for id in self.phase_handlers.borrow_mut().drain(..) {
            clock.disconnect(id);
        }
    }

    fn painted(self: &Rc<Self>, clock: &gtk::gdk::FrameClock) {
        let now = counts();
        let frame = now.since(self.last.replace(now));
        let since_us = micros(self.since.elapsed());
        if frame.busy() {
            self.busy_us.set(since_us);
        }
        if let Some(wait) = self.wait.borrow_mut().take() {
            self.first(&wait, clock, now.since(self.start), since_us);
            return;
        }
        let total = now.since(self.start);
        if !frame.busy() && total.art_pending() == 0 {
            self.settled(clock, false);
        }
    }

    /// The first frame: reported in the wait span, which ends here, and
    /// the settle span begun, linked to it.
    fn first(
        self: &Rc<Self>,
        wait: &Span,
        clock: &gtk::gdk::FrameClock,
        work: Counts,
        since_us: u64,
    ) {
        if let Some(source) = self.timeout.borrow_mut().take() {
            source.remove();
        }
        self.untime_phases(clock);
        self.interaction.borrow_mut().take();
        let (update_us, layout_us, paint_us) = phase_times(&self.phases.borrow());
        if !(self.current)() {
            tracing::trace!(target: TARGET, parent: wait, since_us, "frame.superseded");
            self.stop(clock);
            return;
        }
        tracing::trace!(
            target: TARGET,
            parent: wait,
            since_us,
            setup = work.setup,
            bind = work.bind,
            unbind = work.unbind,
            bind_us = work.bind_us,
            cards = work.cards,
            art_requested = work.art_requested,
            art_decoded = work.art_decoded,
            art_decode_us = work.art_decode_us,
            update_us,
            layout_us,
            paint_us,
            "frame.presented"
        );
        let settle = tracing::trace_span!(
            target: TARGET,
            parent: None,
            "frame.settle",
            interaction_id = self.id,
            presented_us = since_us,
            settled_us = Empty,
            timed_out = Empty,
            setup = Empty,
            bind = Empty,
            unbind = Empty,
            bind_us = Empty,
            cards = Empty,
            placeholders = Empty,
            art_requested = Empty,
            art_texture_hit = Empty,
            art_cached = Empty,
            art_cache_bytes = Empty,
            rss_bytes = Empty,
            art_decoded = Empty,
            art_decode_us = Empty,
            art_slow_decodes = Empty,
            art_painted = Empty,
            art_dropped = Empty,
            art_failed = Empty,
            art_fetch_us = Empty,
            art_paint_us = Empty,
        );
        settle.follows_from(wait);
        self.settle.replace(Some(settle));
        let rest = SETTLE_WAIT.saturating_sub(self.since.elapsed());
        let (probe, clock) = (self.clone(), clock.clone());
        let source = glib::timeout_add_local_once(rest, move || {
            probe.timeout.borrow_mut().take();
            probe.settled(&clock, true);
        });
        self.timeout.replace(Some(source));
    }

    /// The work behind the frame is done, or was waited for long enough.
    fn settled(&self, clock: &gtk::gdk::FrameClock, timed_out: bool) {
        if let Some(settle) = self.settle.borrow_mut().take() {
            let work = counts().since(self.start);
            settle.record("settled_us", self.busy_us.get());
            settle.record("timed_out", timed_out);
            for (name, value) in [
                ("setup", work.setup),
                ("bind", work.bind),
                ("unbind", work.unbind),
                ("bind_us", work.bind_us),
                ("cards", work.cards),
                ("placeholders", work.placeholders),
                ("art_requested", work.art_requested),
                ("art_texture_hit", work.art_texture_hit),
                ("art_cached", work.art_cached),
                ("art_decoded", work.art_decoded),
                ("art_decode_us", work.art_decode_us),
                ("art_slow_decodes", work.art_slow_decodes),
                ("art_painted", work.art_painted),
                ("art_dropped", work.art_dropped),
                ("art_failed", work.art_failed),
                ("art_fetch_us", work.art_fetch_us),
                ("art_paint_us", work.art_paint_us),
            ] {
                settle.record(name, value);
            }
            // To weigh the decoded-artwork budget (a setting): what it
            // holds, and the process's resident memory, as the change
            // settles.
            settle.record("art_cache_bytes", crate::artwork::texture_usage() as u64);
            if let Some(rss) = resident_bytes() {
                settle.record("rss_bytes", rss);
            }
        }
        if let Some(source) = self.timeout.borrow_mut().take() {
            source.remove();
        }
        self.stop(clock);
    }

    /// No frame within [`FRAME_WAIT`].
    fn no_frame(&self, clock: &gtk::gdk::FrameClock) {
        self.timeout.borrow_mut().take();
        self.untime_phases(clock);
        if let Some(wait) = self.wait.borrow_mut().take() {
            tracing::trace!(target: TARGET, parent: &wait, "frame.missed");
        }
        self.interaction.borrow_mut().take();
        self.stop(clock);
    }

    fn stop(&self, clock: &gtk::gdk::FrameClock) {
        self.interaction.borrow_mut().take();
        if let Some(id) = self.handler.borrow_mut().take() {
            clock.disconnect(id);
        }
    }
}

/// Controlled experiments, from `SPOOLFRAME_LINUX_EXPERIMENT` (a comma
/// list, read once): each turns one suspected cost off, so a run with it
/// can be compared with one without. Never on unless asked for; the list
/// is on every `library.interaction` as `experiment`.
///
/// - `no_art`: library grid cards draw no artwork.
/// - `no_bind_paging`: a grid binding a placeholder fetches no page.
/// - `max_columns=N`: the grid's most columns (GTK keeps 30 rows of them
///   built), instead of 16.
/// - `cap_model=N`: a library grid lists at most N items.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Experiments {
    pub no_art: bool,
    pub no_bind_paging: bool,
    pub max_columns: Option<u32>,
    pub cap_model: Option<u32>,
    /// As it was given, for the spans: `none` without any.
    pub label: String,
}

impl Experiments {
    /// `list`'s experiments; an unknown one is logged and left out.
    pub(crate) fn parse(list: &str) -> Self {
        let mut on = Experiments::default();
        let mut known = Vec::new();
        for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let number = value.parse::<u32>().ok().filter(|n| *n > 0);
            let taken = match (key, number) {
                ("no_art", _) => {
                    on.no_art = true;
                    true
                }
                ("no_bind_paging", _) => {
                    on.no_bind_paging = true;
                    true
                }
                ("max_columns", Some(n)) => {
                    on.max_columns = Some(n);
                    true
                }
                ("cap_model", Some(n)) => {
                    on.cap_model = Some(n);
                    true
                }
                _ => false,
            };
            if taken {
                known.push(part);
            } else {
                tracing::warn!(experiment = part, "unknown experiment left out");
            }
        }
        on.label = if known.is_empty() {
            "none".to_owned()
        } else {
            known.join(",")
        };
        on
    }
}

/// The experiments this run, from the environment.
pub(crate) fn experiments() -> &'static Experiments {
    static ON: std::sync::OnceLock<Experiments> = std::sync::OnceLock::new();
    ON.get_or_init(|| {
        Experiments::parse(&std::env::var("SPOOLFRAME_LINUX_EXPERIMENT").unwrap_or_default())
    })
}

/// A beat of the main loop, to see how late it runs: a little more often
/// than a 60 Hz frame.
const BEAT: Duration = Duration::from_millis(16);

/// How often the beats' lateness is reported.
const REPORT_EVERY: Duration = Duration::from_secs(1);

/// The main loop's lateness over the beats since the last report.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Lateness {
    beats: u32,
    max_us: u64,
    /// Beats later than a 60 Hz frame, than 50 ms and than 100 ms.
    over_frame: u32,
    over_50ms: u32,
    over_100ms: u32,
}

impl Lateness {
    fn add(&mut self, late: Duration) {
        self.beats += 1;
        self.max_us = self.max_us.max(micros(late));
        let ms = late.as_secs_f64() * 1000.0;
        self.over_frame += u32::from(ms > 1000.0 / 60.0);
        self.over_50ms += u32::from(ms > 50.0);
        self.over_100ms += u32::from(ms > 100.0);
    }
}

/// Starts the main loop's heartbeat: a beat every [`BEAT`] at default
/// priority, its lateness summed and reported as one `mainloop.lateness`
/// event a second. Late beats point at the main loop being busy; they do
/// not prove a frame was lost. Not started while performance spans are
/// off: the beat would wake the app sixty times a second for nothing.
pub(crate) fn heartbeat() -> Option<glib::SourceId> {
    if !on() {
        return None;
    }
    let mut expected = Instant::now() + BEAT;
    let mut reported = Instant::now();
    let mut lateness = Lateness::default();
    Some(glib::timeout_add_local(BEAT, move || {
        let now = Instant::now();
        lateness.add(now.saturating_duration_since(expected));
        expected = now + BEAT;
        if now - reported >= REPORT_EVERY {
            let l = std::mem::take(&mut lateness);
            tracing::trace!(
                target: TARGET,
                beats = l.beats,
                max_us = l.max_us,
                over_frame = l.over_frame,
                over_50ms = l.over_50ms,
                over_100ms = l.over_100ms,
                "mainloop.lateness"
            );
            reported = now;
        }
        glib::ControlFlow::Continue
    }))
}

/// How often [`watch_frames`] reports.
const FRAMES_EVERY: u32 = 10;

/// What the window drew since the last `ui.frames` report.
struct Drawn {
    frames: u64,
    /// Layout to the end of painting, summed over the frames.
    work_us: u64,
    began: Option<Instant>,
    counts: Counts,
    last_id: u64,
}

/// Reports, as one `ui.frames` event every ten seconds, how many frames
/// `window` drew and how long they took, with what the user's work did
/// meanwhile: the interactions begun, the cards bound and the posters
/// asked for. Frames with none of those are the window redrawing on its
/// own (an animation, a tick), which a CPU profile cannot tell from the
/// user scrolling. Not started while performance spans are off.
pub(crate) fn watch_frames(window: &impl IsA<gtk::Widget>) {
    watch_frames_every(window, FRAMES_EVERY);
}

/// [`watch_frames`], reporting every `seconds`.
fn watch_frames_every(window: &impl IsA<gtk::Widget>, seconds: u32) {
    if !on() {
        return;
    }
    let hook = move |widget: &gtk::Widget| {
        let Some(clock) = widget.frame_clock() else {
            return;
        };
        let drawn = Rc::new(RefCell::new(Drawn {
            frames: 0,
            work_us: 0,
            began: None,
            counts: counts(),
            last_id: LAST_ID.with(Cell::get),
        }));
        {
            let drawn = drawn.clone();
            clock.connect_layout(move |_| {
                drawn.borrow_mut().began.get_or_insert_with(Instant::now);
            });
        }
        {
            let drawn = drawn.clone();
            clock.connect_after_paint(move |_| {
                let mut drawn = drawn.borrow_mut();
                drawn.frames += 1;
                if let Some(began) = drawn.began.take() {
                    drawn.work_us += micros(began.elapsed());
                }
            });
        }
        let clock = clock.downgrade();
        glib::timeout_add_seconds_local(seconds, move || {
            if clock.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            let mut drawn = drawn.borrow_mut();
            let now = counts();
            let did = now.since(drawn.counts);
            let last_id = LAST_ID.with(Cell::get);
            tracing::trace!(
                target: TARGET,
                frames = drawn.frames,
                work_us = drawn.work_us,
                interactions = last_id - drawn.last_id,
                binds = did.bind,
                art_requested = did.art_requested,
                "ui.frames"
            );
            drawn.frames = 0;
            drawn.work_us = 0;
            drawn.counts = now;
            drawn.last_id = last_id;
            glib::ControlFlow::Continue
        });
    };
    let widget = window.as_ref();
    if widget.is_realized() {
        hook(widget);
    } else {
        widget.connect_realize(move |widget| hook(widget));
    }
}

/// The process's resident memory, from `/proc/self/statm`; `None` where
/// it cannot be read.
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * u64::try_from(page).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window left alone reports its frames, with no work of the user's
    /// in them: the count a redraw of its own would show in.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn a_window_reports_the_frames_it_drew() {
        gtk::init().unwrap();
        let ((), trace) = capture::capture(|| {
            let window = gtk::Window::new();
            watch_frames_every(&window, 1);
            window.present();
            crate::ui_test::spin_until(Duration::from_millis(2500), || false);
            window.destroy();
        });
        let reports: Vec<_> = trace
            .records()
            .into_iter()
            .filter(|r| r.event && r.field("message") == Some("ui.frames"))
            .collect();
        assert!(
            !reports.is_empty()
                && reports
                    .iter()
                    .all(|r| r.field("interactions") == Some("0") && r.field("frames").is_some()),
            "{reports:#?}"
        );
    }

    /// The resident memory is read, and is more than nothing.
    #[test]
    fn the_resident_memory_is_read() {
        assert!(resident_bytes().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn a_handler_run_while_syncing_is_the_app_s() {
        assert_eq!(syncing(origin), "programmatic");
    }

    #[test]
    fn a_handler_run_otherwise_is_the_user_s() {
        syncing(|| ());
        assert_eq!(origin(), "user");
    }

    #[test]
    fn lateness_is_counted_by_how_late() {
        let mut l = Lateness::default();
        for ms in [0, 20, 60, 120] {
            l.add(Duration::from_millis(ms));
        }
        assert_eq!(
            (l.beats, l.max_us, l.over_frame, l.over_50ms, l.over_100ms),
            (4, 120_000, 3, 2, 1)
        );
    }

    fn counted(art_requested: u64, art_painted: u64, bind: u64) -> Counts {
        Counts {
            art_requested,
            art_painted,
            bind,
            ..Counts::default()
        }
    }

    /// Two probes at once each see what happened since they began, the
    /// one taking its count leaving the other's whole.
    #[test]
    fn a_probe_counts_from_its_own_start() {
        let (first, second, now) = (counted(0, 0, 0), counted(2, 0, 5), counted(3, 1, 9));
        assert_eq!((now.since(first).bind, now.since(second).bind), (9, 4));
    }

    #[test]
    fn experiments_are_read_from_a_list_and_named_as_given() {
        let on = Experiments::parse("no_art, max_columns=6,bogus,cap_model=0");
        assert_eq!(
            (on.no_art, on.max_columns, on.cap_model, on.label.as_str()),
            (true, Some(6), None, "no_art,max_columns=6")
        );
    }

    #[test]
    fn no_experiment_is_named_none() {
        assert_eq!(Experiments::parse("").label, "none");
    }

    #[test]
    fn a_frame_s_phases_are_timed_between_their_ends() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let stamps = [
            (Phase::Begun, t),
            (Phase::Updated, t + ms(1)),
            (Phase::LaidOut, t + ms(4)),
            (Phase::Painted, t + ms(6)),
        ];
        assert_eq!(phase_times(&stamps), (1_000, 3_000, 2_000));
    }

    #[test]
    fn artwork_asked_for_and_not_painted_is_pending() {
        assert_eq!(counted(5, 2, 0).art_pending(), 3);
    }

    #[test]
    fn a_frame_with_nothing_bound_or_painted_is_quiet() {
        assert!(!counted(4, 0, 0).busy());
    }

    /// With performance spans off the main loop is not woken for them.
    #[test]
    fn no_heartbeat_while_performance_spans_are_off() {
        let (subscriber, _handle) =
            crate::telemetry::subscriber(tracing_subscriber::layer::Identity::new(), "info");
        let beat = tracing::subscriber::with_default(subscriber, heartbeat);
        assert!(beat.is_none());
    }
}

/// A layer that keeps the performance spans and events it sees, for tests
/// to read the trace an interaction leaves.
#[cfg(test)]
pub(crate) mod capture {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry::LookupSpan;

    /// A span or an event: its name, its parent span's, and its fields
    /// as text, recorded values included.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct Record {
        pub id: u64,
        pub name: String,
        pub parent: Option<u64>,
        pub event: bool,
        pub fields: Vec<(String, String)>,
    }

    impl Record {
        pub(crate) fn field(&self, name: &str) -> Option<&str> {
            self.fields
                .iter()
                .rev()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        }
    }

    struct Fields<'a>(&'a mut Vec<(String, String)>);

    impl Visit for Fields<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push((field.name().to_owned(), value.to_owned()));
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct Capture(Arc<Mutex<Vec<Record>>>);

    impl Capture {
        pub(crate) fn records(&self) -> Vec<Record> {
            self.0.lock().unwrap().clone()
        }

        /// The spans named `name`.
        pub(crate) fn spans(&self, name: &str) -> Vec<Record> {
            self.records()
                .into_iter()
                .filter(|r| !r.event && r.name == name)
                .collect()
        }

        /// The names of `record`'s parent, its parent's, and on to the root.
        pub(crate) fn ancestry(&self, record: &Record) -> Vec<String> {
            let records = self.records();
            let mut names = Vec::new();
            let mut parent = record.parent;
            while let Some(id) = parent {
                let Some(span) = records.iter().find(|r| !r.event && r.id == id) else {
                    break;
                };
                names.push(span.name.clone());
                parent = span.parent;
            }
            names
        }
    }

    impl<S> Layer<S> for Capture
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, cx: Context<'_, S>) {
            let mut record = Record {
                id: id.into_u64(),
                name: attrs.metadata().name().to_owned(),
                parent: cx
                    .span(id)
                    .and_then(|s| s.parent())
                    .map(|p| p.id().into_u64()),
                ..Record::default()
            };
            attrs.record(&mut Fields(&mut record.fields));
            self.0.lock().unwrap().push(record);
        }

        fn on_record(&self, id: &span::Id, values: &span::Record<'_>, _: Context<'_, S>) {
            let mut records = self.0.lock().unwrap();
            if let Some(record) = records
                .iter_mut()
                .rev()
                .find(|r| !r.event && r.id == id.into_u64())
            {
                values.record(&mut Fields(&mut record.fields));
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, cx: Context<'_, S>) {
            let mut record = Record {
                name: event.metadata().name().to_owned(),
                parent: cx.event_span(event).map(|s| s.id().into_u64()),
                event: true,
                ..Record::default()
            };
            event.record(&mut Fields(&mut record.fields));
            // An event's message is its name here.
            if let Some((_, message)) = record.fields.iter().find(|(n, _)| n == "message") {
                record.name = message.clone();
            }
            self.0.lock().unwrap().push(record);
        }
    }

    /// Runs `work` with performance spans going to a [`Capture`] (and the
    /// rest of the log nowhere), and hands back what it saw.
    pub(crate) fn capture<T>(work: impl FnOnce() -> T) -> (T, Capture) {
        let capture = Capture::default();
        let (subscriber, _handle) =
            crate::telemetry::subscriber(capture.clone(), "off,spoolframe_perf=trace");
        let out = tracing::subscriber::with_default(subscriber, work);
        (out, capture)
    }
}
