//! Telemetry export's place in the app's one subscriber, installed with
//! logging at start and sending nothing until export is turned on.
//!
//! The subscriber is installed once, before the helpers are forked and
//! before any thread: [`subscriber`] starts nothing and sends nothing. It
//! holds, for good:
//!
//! - the spans' layer ([`spoolframe_telemetry::spans_layer`]), sending the
//!   app's spans to the export's [`Tracer`] while there is one. Never in a
//!   slot: a span's OpenTelemetry context, which stitching sends to the
//!   server, is found by downcasting to it, and a slot cannot be downcast
//!   through;
//! - the log bridge's slot ([`Bridge`]), empty until logs are exported.
//!
//! The export itself is started later, from the primary process and on its
//! runtime (`telemetry_export`), and changed while the app runs, never by
//! installing another subscriber.
//!
//! What is exported has its own filter, not the local log's:
//! `SPOOLFRAME_LINUX_LOG` at `warn` must not keep performance spans from a
//! collector, and `spoolframe_perf=trace` for the local log must not export
//! anything. With neither wanting them, the performance spans are not made
//! at all. The slot's filter is the one that has them made for export,
//! logs exported or not (see [`Exported`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use spoolframe_telemetry::{OtelLayer, Swap, Tracer};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, span};
use tracing_subscriber::Registry;
use tracing_subscriber::filter::{EnvFilter, Filtered, LevelFilter};
use tracing_subscriber::layer::{Context, Filter, Layer, Layered, SubscriberExt as _};

/// The performance spans' and events' target (see `perf`).
pub(crate) const PERF: &str = "spoolframe_perf";

/// The log bridge's slot, as a layer of the registry. What it holds has no
/// per-layer filter of its own: a layer put in the slot is not registered
/// with the subscriber, so its filter would never be asked; [`Exported`]
/// filters for it.
pub(crate) type Slot = Filtered<Bridge, Exported, Registry>;

/// The slot the log bridge is put in while logs are exported, and taken
/// out of: a lock around it, and nothing more.
///
/// Not `tracing_subscriber::reload`: its every swap rebuilds the interest
/// of every callsite in the process (`rebuild_interest_cache`), with the
/// dispatcher that is the default *on the thread that swaps* whenever only
/// one dispatcher is alive. Export swaps on its runtime's threads, where
/// the app's subscriber is the default only while it is the global one (a
/// scoped one, as in tests, never is): every callsite already hit was
/// then left disabled for good, a performance span among them, and one
/// test's swap could disable another's events. Nothing here needs a rebuild:
/// [`Exported`]'s interest does not depend on what the slot holds, nor
/// does the subscriber's maximum level.
#[derive(Clone, Default)]
pub(crate) struct Bridge(Arc<RwLock<Option<OtelLayer>>>);

impl Bridge {
    /// What the slot holds. A panic while it was held for writing left
    /// either the old layer or the new one, each whole.
    fn held(&self) -> RwLockReadGuard<'_, Option<OtelLayer>> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts `bridge` in the slot; the layer it held is dropped once the
    /// lock is let go, so what it logs on its way out cannot wait on it.
    fn put(&self, bridge: Option<OtelLayer>) {
        let old = std::mem::replace(
            &mut *self.0.write().unwrap_or_else(PoisonError::into_inner),
            bridge,
        );
        drop(old);
    }
}

/// What reaches the slot, passed to what it holds. Whether it is asked at
/// all is [`Exported`]'s to say, so neither `enabled` nor the callsite's
/// interest is passed on: a bridge's answer would be the whole
/// subscriber's.
impl Layer<Registry> for Bridge {
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_new_span(attrs, id, cx);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_record(id, values, cx);
        }
    }

    fn on_follows_from(&self, id: &span::Id, follows: &span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_follows_from(id, follows, cx);
        }
    }

    fn on_event(&self, event: &Event<'_>, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_event(event, cx);
        }
    }

    fn on_enter(&self, id: &span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_enter(id, cx);
        }
    }

    fn on_exit(&self, id: &span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_exit(id, cx);
        }
    }

    fn on_close(&self, id: span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_close(id, cx);
        }
    }

    fn on_id_change(&self, old: &span::Id, new: &span::Id, cx: Context<'_, Registry>) {
        if let Some(bridge) = &*self.held() {
            bridge.on_id_change(old, new, cx);
        }
    }
}

/// The registry with the slot.
type WithSlot = Layered<Slot, Registry>;

/// The spans' layer, boxed: its type is the crate's own.
type Spans = Box<dyn Layer<WithSlot> + Send + Sync>;

/// The registry with the slot and the spans' layer.
type WithSpans = Layered<Spans, WithSlot>;

/// The subscriber: the slot, the spans' layer, then `L` (the local log)
/// under its filter, then the [`Gate`] over all of them.
pub(crate) type Subscriber<L> =
    Layered<Gate, Layered<Filtered<L, EnvFilter, WithSpans>, WithSpans>>;

/// Whether export would take `meta`: the app's own targets (its crates and
/// the SDK, all `spoolframe*`) at info and above, and every performance
/// span and event. Never the exporter's own (`spoolframe_telemetry`):
/// exporting its warnings would feed it; nor what is for this computer's
/// log only. Fixed for a callsite, so one it never takes is never asked
/// again.
fn ours(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    if target == PERF {
        return true;
    }
    target.starts_with("spoolframe")
        && !target.starts_with("spoolframe_telemetry")
        && target != spoolframe_telemetry::LOCAL_ONLY
        && *meta.level() <= Level::INFO
}

/// The slot's filter: [`ours`], while anything is exported. It is the
/// filter the registry asks whether a span is made at all (with per-layer
/// filters, one of them must say yes), so it says yes for spans export
/// takes too, not only for the log bridge: with logs off and the local log
/// at its default, a performance span was otherwise never made. The slot is
/// empty then, so nothing more reaches it.
#[derive(Debug, Clone)]
pub(crate) struct Exported {
    armed: Arc<AtomicBool>,
    tracer: Tracer,
}

impl<S> Filter<S> for Exported {
    fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        (self.armed.load(Ordering::Relaxed) || self.tracer.on()) && ours(meta)
    }

    // Ours are asked each time, as arming changes the answer; the rest
    // never.
    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if ours(meta) {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }
}

/// The subscriber's own filter: what the local log keeps, and export's own
/// while it runs. Per-layer filters alone only decide which layer sees a
/// span or an event: with two of them, the registry still says yes to one
/// both refuse, so `enabled!` holds and the span is made. The gate says no
/// first. It runs the local log's filter itself (a second one, from the
/// same directives), so that its span-scoped directives see the spans.
pub(crate) struct Gate {
    local: EnvFilter,
    armed: Arc<AtomicBool>,
    tracer: Tracer,
}

impl Gate {
    /// Whether anything is exported now: the log bridge, or spans.
    fn exporting(&self) -> bool {
        self.armed.load(Ordering::Relaxed) || self.tracer.on()
    }
}

impl<S> Layer<S> for Gate
where
    S: tracing::Subscriber,
    EnvFilter: Layer<S>,
{
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        let local = self.local.register_callsite(meta);
        match (local.is_never(), ours(meta)) {
            (true, false) => Interest::never(),
            (true, true) => Interest::sometimes(),
            (false, _) => local,
        }
    }

    fn enabled(&self, meta: &Metadata<'_>, cx: Context<'_, S>) -> bool {
        (self.exporting() && ours(meta)) || self.local.enabled(meta, cx)
    }

    // None: export can start at any time, and a cap here would leave its
    // trace-level spans out for good.
    fn max_level_hint(&self) -> Option<LevelFilter> {
        None
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, cx: Context<'_, S>) {
        self.local.on_new_span(attrs, id, cx);
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, cx: Context<'_, S>) {
        self.local.on_record(id, values, cx);
    }

    fn on_enter(&self, id: &span::Id, cx: Context<'_, S>) {
        self.local.on_enter(id, cx);
    }

    fn on_exit(&self, id: &span::Id, cx: Context<'_, S>) {
        self.local.on_exit(id, cx);
    }

    fn on_close(&self, id: span::Id, cx: Context<'_, S>) {
        self.local.on_close(id, cx);
    }
}

/// What export is handed: the tracer the spans' layer sends to, and the
/// log bridge's slot.
#[derive(Clone)]
pub(crate) struct Handle {
    slot: Bridge,
    armed: Arc<AtomicBool>,
    tracer: Tracer,
}

impl Handle {
    /// Puts `bridge` in the slot (or empties it) and arms it when there is
    /// one. Emptied, it is disarmed first, so nothing reaches a bridge on
    /// its way out.
    pub(crate) fn install(&self, bridge: Option<OtelLayer>) {
        if bridge.is_none() {
            self.armed.store(false, Ordering::Relaxed);
        }
        let armed = bridge.is_some();
        self.slot.put(bridge);
        self.armed.store(armed, Ordering::Relaxed);
    }

    /// The slot, as the exporter fills it.
    pub(crate) fn swap(&self) -> Swap {
        let handle = self.clone();
        Box::new(move |bridge| handle.install(bridge))
    }

    pub(crate) fn tracer(&self) -> Tracer {
        self.tracer.clone()
    }
}

/// The app's one subscriber: `local` (the local log) keeping what
/// `directives` (an [`EnvFilter`]'s) say, the spans' layer with no tracer
/// and the empty, unarmed slot; with the handle export takes them by.
pub(crate) fn subscriber<L>(local: L, directives: &str) -> (Subscriber<L>, Handle)
where
    L: Layer<WithSpans>,
{
    let armed = Arc::new(AtomicBool::new(false));
    let tracer = Tracer::default();
    let bridge = Bridge::default();
    let slot = bridge.clone().with_filter(Exported {
        armed: armed.clone(),
        tracer: tracer.clone(),
    });
    let spans: Spans = Box::new(spoolframe_telemetry::spans_layer(&tracer, ours));
    let gate = Gate {
        local: EnvFilter::new(directives),
        armed: armed.clone(),
        tracer: tracer.clone(),
    };
    let subscriber = tracing_subscriber::registry()
        .with(slot)
        .with(spans)
        .with(local.with_filter(EnvFilter::new(directives)))
        .with(gate);
    (
        subscriber,
        Handle {
            slot: bridge,
            armed,
            tracer,
        },
    )
}

/// The trace the span current now is part of, as the SDK sends it with a
/// request (its `TraceSource`), so the server's spans join it: none when
/// the span is not exported (export off, or not one of the app's), so the
/// server never gets a parent that is nowhere.
pub(crate) fn current_trace() -> Option<spoolframe_client_sdk::TraceParent> {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let context = tracing::Span::current().context();
    let span = context.span();
    let span = span.span_context();
    span.is_valid().then(|| spoolframe_client_sdk::TraceParent {
        trace_id: span.trace_id().to_bytes(),
        span_id: span.span_id().to_bytes(),
        sampled: span.is_sampled(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The targets of the events a layer saw.
    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<String>>>);

    impl Seen {
        fn targets(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for Seen {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0
                .lock()
                .unwrap()
                .push(event.metadata().target().to_owned());
        }
    }

    /// One performance event and one ordinary info event of the app's.
    fn emit() {
        tracing::trace!(target: "spoolframe_perf", "perf");
        tracing::info!(target: "spoolframe_linux_app::library", "info");
    }

    /// Runs [`emit`] under the app's subscriber with the local log at
    /// `local`, the slot holding a recorder when `armed`; what the local
    /// log and the slot each saw.
    fn run(local: &str, armed: bool) -> (Vec<String>, Vec<String>) {
        let log = Seen::default();
        let exported = Seen::default();
        let (subscriber, handle) = subscriber(log.clone(), local);
        if armed {
            handle.install(Some(Box::new(exported.clone())));
        }
        tracing::subscriber::with_default(subscriber, emit);
        (log.targets(), exported.targets())
    }

    #[test]
    fn performance_events_are_off_in_the_local_log_by_default() {
        assert_eq!(
            run("info", false).0,
            vec!["spoolframe_linux_app::library".to_owned()]
        );
    }

    #[test]
    fn the_local_log_takes_performance_events_when_asked() {
        assert_eq!(
            run("warn,spoolframe_perf=trace", false).0,
            vec!["spoolframe_perf".to_owned()]
        );
    }

    #[test]
    fn an_empty_slot_takes_nothing() {
        assert!(run("trace", false).1.is_empty());
    }

    /// A quiet local log keeps nothing from an armed slot.
    #[test]
    fn an_armed_slot_takes_its_own_whatever_the_local_log_keeps() {
        assert_eq!(
            run("error", true).1,
            vec![
                "spoolframe_perf".to_owned(),
                "spoolframe_linux_app::library".to_owned()
            ]
        );
    }

    /// Performance spans are not asked for at the default level, so they
    /// cost nothing while export is off.
    #[test]
    fn performance_spans_are_disabled_with_export_off() {
        let (subscriber, _handle) = subscriber(Seen::default(), "info");
        let on = tracing::subscriber::with_default(
            subscriber,
            || tracing::enabled!(target: "spoolframe_perf", Level::TRACE),
        );
        assert!(!on);
    }

    /// Armed, the slot has performance spans made though the local log
    /// keeps only errors.
    #[test]
    fn performance_spans_are_made_once_the_slot_is_armed() {
        let (subscriber, handle) = subscriber(Seen::default(), "error");
        handle.install(Some(Box::new(Seen::default())));
        let disabled = tracing::subscriber::with_default(subscriber, || {
            tracing::trace_span!(target: "spoolframe_perf", "probe").is_disabled()
        });
        assert!(!disabled);
    }

    /// Export puts the bridge in place from its runtime's threads, where
    /// the app's subscriber need not be the default: a performance span
    /// already made once is made again after, not left out for good.
    #[test]
    fn a_bridge_put_in_place_from_another_thread_leaves_spans_made() {
        let (subscriber, handle) = subscriber(Seen::default(), "error");
        let dispatch = tracing::Dispatch::new(subscriber);
        let disabled = || {
            tracing::dispatcher::with_default(&dispatch, || {
                tracing::trace_span!(target: "spoolframe_perf", "probe").is_disabled()
            })
        };
        let before = disabled();
        std::thread::scope(|s| {
            s.spawn(|| handle.install(Some(Box::new(Seen::default()))));
        });
        assert_eq!((before, disabled()), (true, false));
    }

    #[test]
    fn the_exporter_s_own_events_are_never_taken() {
        let exported = Seen::default();
        let (subscriber, handle) = subscriber(Seen::default(), "off");
        handle.install(Some(Box::new(exported.clone())));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "spoolframe_telemetry::export", "dropped");
        });
        assert!(exported.targets().is_empty());
    }

    #[test]
    fn an_emptied_slot_takes_nothing_more() {
        let exported = Seen::default();
        let (subscriber, handle) = subscriber(Seen::default(), "off");
        handle.install(Some(Box::new(exported.clone())));
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "spoolframe_perf", "before");
            handle.install(None);
            tracing::trace!(target: "spoolframe_perf", "after");
        });
        assert_eq!(exported.targets(), vec!["spoolframe_perf".to_owned()]);
    }
}
