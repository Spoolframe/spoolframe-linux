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
    next(&NEXT)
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

thread_local! {
    /// The grids' factory calls since the last frame reported.
    static FACTORY: Cell<Factory> = const { Cell::new(Factory { setup: 0, bind: 0, unbind: 0 }) };
}

/// Counts of a grid factory's calls: summed, never one event each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Factory {
    pub setup: u32,
    pub bind: u32,
    pub unbind: u32,
}

/// Counts one factory call; `count` picks which.
pub(crate) fn factory(count: impl FnOnce(&mut Factory)) {
    FACTORY.with(|f| {
        let mut now = f.get();
        count(&mut now);
        f.set(now);
    });
}

/// The factory calls since the last call, counting again from zero.
fn factory_taken() -> Factory {
    FACTORY.with(|f| {
        f.replace(Factory {
            setup: 0,
            bind: 0,
            unbind: 0,
        })
    })
}

/// How long the probe below waits for a frame before giving up.
const FRAME_WAIT: Duration = Duration::from_secs(1);

thread_local! {
    /// When the latest interaction began, for [`first_frame`].
    static BEGAN: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Marks now as the latest interaction's start.
pub(crate) fn begin() {
    BEGAN.with(|b| b.set(Some(Instant::now())));
}

/// Reports, in the span current now, the first frame `widget` draws after
/// now: its delay from the latest [`begin`] and the grid factory's calls
/// meanwhile, or that it was no longer `current` by then; or that no
/// frame came within [`FRAME_WAIT`] (a widget not mapped draws none). A
/// frame drawn is a stand-in for one shown: the compositor's own delay
/// is not in it. Does nothing while performance spans are off.
pub(crate) fn first_frame(widget: &impl IsA<gtk::Widget>, current: impl Fn() -> bool + 'static) {
    if !on() {
        return;
    }
    let span = Span::current();
    let since = BEGAN.with(Cell::get).unwrap_or_else(Instant::now);
    let Some(clock) = widget.frame_clock() else {
        tracing::trace!(target: TARGET, parent: &span, "frame.unavailable");
        return;
    };
    // Taken now, so the count is this result's.
    factory_taken();
    // Whichever comes first, the frame or the wait's end, disconnects.
    let handler: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::default();
    let timeout: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let id = {
        let (handler, timeout, span) = (handler.clone(), timeout.clone(), span.clone());
        clock.connect_after_paint(move |clock| {
            if let Some(id) = handler.borrow_mut().take() {
                clock.disconnect(id);
            }
            if let Some(source) = timeout.borrow_mut().take() {
                source.remove();
            }
            let calls = factory_taken();
            let since_us = micros(since.elapsed());
            if current() {
                tracing::trace!(
                    target: TARGET,
                    parent: &span,
                    since_us,
                    setup = calls.setup,
                    bind = calls.bind,
                    unbind = calls.unbind,
                    "frame.presented"
                );
            } else {
                tracing::trace!(target: TARGET, parent: &span, since_us, "frame.superseded");
            }
        })
    };
    handler.replace(Some(id));
    // Neither can have run yet: this thread has not returned to the main
    // loop, so the ids are in place before either looks.
    let source = {
        let timeout = timeout.clone();
        glib::timeout_add_local_once(FRAME_WAIT, move || {
            timeout.borrow_mut().take();
            if let Some(id) = handler.borrow_mut().take() {
                clock.disconnect(id);
                tracing::trace!(target: TARGET, parent: &span, "frame.missed");
            }
        })
    };
    timeout.replace(Some(source));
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

#[cfg(test)]
mod tests {
    use super::*;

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
