//! Telemetry export, run (Proposal 3): the settings of Settings › This
//! computer › Telemetry, applied to the shared exporter
//! ([`spoolframe_telemetry::Exporter`]) while the app runs.
//!
//! Nothing here runs on the main thread but asking: building an export
//! loads TLS roots and makes an HTTP client, so it is done on the runtime,
//! and only the latest of the settings asked for takes effect. Settings
//! asked for while an older one was still being built win over it, and so
//! does turning export off: a late build never turns it back on.
//!
//! Made in the primary process only, once the helpers are forked and the
//! app is confined: a second launch, which hands itself to the running app,
//! and `--self-check` never export.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use spoolframe_linux_core::storage::Storage;
use spoolframe_telemetry::{ExportStatus, Exporter, Failure, Hooks, Protocol, Sampling, Timings};

use crate::telemetry;
use crate::telemetry_config::{self, Config};

/// The keyring's name for the collector's headers.
const HEADERS_SECRET: &str = "telemetry/otlp-headers";

/// How long a connection test waits for the collector.
const TEST_WAIT: Duration = Duration::from_secs(10);

/// What became of settings asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Applied {
    /// Exporting as asked.
    On,
    /// Off, and what was queued dropped unsent.
    Off,
    /// Newer settings were asked for before these were built: they decide.
    Superseded,
    /// These cannot be used; what ran before runs on. Said to the user.
    Invalid(String),
}

/// Applies settings to the exporter, latest asked for first. Cloned, it is
/// the same exporter and the same count.
#[derive(Clone)]
struct Applier {
    exporter: Arc<Exporter>,
    runtime: tokio::runtime::Handle,
    /// The latest settings asked for, counted; an older build gives way.
    asked: Arc<AtomicU64>,
    /// Held while settings are built and applied: one at a time, so the
    /// latest asked for is the last applied.
    applying: Arc<std::sync::Mutex<()>>,
}

impl Applier {
    /// Counts new settings as the latest asked for, now: what is asked
    /// later wins over them, whenever each is built.
    fn ask(&self) -> u64 {
        self.asked.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Applies `config` with `headers`, asked for as `asked`, on the
    /// runtime: unless newer settings were asked for since.
    async fn apply(self, asked: u64, config: Config, headers: Vec<(String, String)>) -> Applied {
        let Self {
            exporter,
            runtime,
            asked: latest,
            applying,
        } = self;
        let built = runtime.spawn_blocking(move || {
            // Holds nothing to spoil: a panic while held leaves it usable.
            let _one_at_a_time = applying
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if latest.load(Ordering::SeqCst) != asked {
                return Applied::Superseded;
            }
            if let Err(why) = config.check(&headers) {
                return Applied::Invalid(why.to_string());
            }
            if !config.enabled {
                exporter.disable_discarding();
                return Applied::Off;
            }
            match exporter.apply(Some(wire(&config, headers))) {
                Ok(()) => Applied::On,
                Err(why) => Applied::Invalid(why.to_string()),
            }
        });
        built
            .await
            .unwrap_or_else(|e| Applied::Invalid(format!("telemetry settings not applied: {e}")))
    }
}

/// The app's telemetry export.
pub(crate) struct Export {
    applier: Applier,
    /// The keyring, for the collector's headers; `None` in tests.
    storage: Option<Storage>,
}

impl Export {
    /// Export through `handle`'s tracer and slot, on `runtime`; off until
    /// settings are applied. Makes no thread and opens nothing.
    pub(crate) fn new(
        handle: &telemetry::Handle,
        runtime: tokio::runtime::Handle,
        storage: Option<Storage>,
    ) -> Self {
        let exporter = Exporter::new(
            handle.swap(),
            handle.tracer(),
            resource(),
            Hooks::default(),
            Timings::default(),
        );
        Self {
            applier: Applier {
                exporter: Arc::new(exporter),
                runtime,
                asked: Arc::default(),
                applying: Arc::default(),
            },
            storage,
        }
    }

    /// Applies the settings kept, with the headers the keyring keeps: at
    /// start, in the primary process. Counted as asked for now, so
    /// settings applied while the keyring is read win over these.
    pub(crate) fn start(&self, config: Config) {
        if !config.enabled {
            return;
        }
        let applier = self.applier.clone();
        let asked = applier.ask();
        let storage = self.storage.clone();
        self.applier.runtime.spawn(async move {
            let headers = match storage {
                Some(storage) => read_headers(&storage).await,
                None => Vec::new(),
            };
            match applier.apply(asked, config, headers).await {
                Applied::Invalid(why) => tracing::warn!(why, "telemetry export not started"),
                applied => tracing::debug!(?applied, "telemetry export at start"),
            }
        });
    }

    /// Exports as `config` says, with `headers`, from now on, or stops
    /// (dropping what was queued) when it is off. Built on the runtime;
    /// resolves to what became of it.
    pub(crate) fn apply(
        &self,
        config: Config,
        headers: Vec<(String, String)>,
    ) -> impl std::future::Future<Output = Applied> + Send + 'static {
        let applier = self.applier.clone();
        let asked = applier.ask();
        applier.apply(asked, config, headers)
    }

    /// Sends one test span to the collector `config` names, with
    /// `headers`, and says whether it took it; never through the running
    /// export, which goes on as it was.
    pub(crate) fn test(
        &self,
        config: Config,
        headers: Vec<(String, String)>,
    ) -> impl std::future::Future<Output = Result<(), Failure>> + Send + 'static {
        let resource = self.applier.exporter.resource().to_vec();
        let checked = config.check(&headers).map(|()| wire(&config, headers));
        let runtime = self.applier.runtime.clone();
        async move {
            let wire = checked.map_err(|_| Failure::Other)?;
            runtime
                .spawn(async move { spoolframe_telemetry::test(&wire, &resource, TEST_WAIT).await })
                .await
                .unwrap_or(Err(Failure::Other))
        }
    }

    /// How export is going; `None` while it is off.
    pub(crate) fn status(&self) -> Option<ExportStatus> {
        self.applier.exporter.status().map(|(_, status)| status)
    }

    /// Sends what is queued and stops, for at most the exporter's budget:
    /// once the app's main loop has returned, from outside the runtime.
    pub(crate) fn shutdown(&self) {
        let exporter = self.applier.exporter.clone();
        self.applier
            .runtime
            .block_on(async move { exporter.shutdown().await });
    }

    /// Keeps `headers` in the keyring, or removes them when there are none.
    pub(crate) async fn keep_headers(&self, headers: &[(String, String)]) -> anyhow::Result<()> {
        let Some(storage) = self.storage.clone() else {
            return Ok(());
        };
        let value = (!headers.is_empty()).then(|| telemetry_config::encode_headers(headers));
        self.applier
            .runtime
            .spawn(async move { storage.set_secret(HEADERS_SECRET, value).await })
            .await??;
        Ok(())
    }

    /// The headers the keyring keeps; none when there are none, or the
    /// keyring cannot be read (logged).
    pub(crate) async fn headers(&self) -> Vec<(String, String)> {
        let Some(storage) = self.storage.clone() else {
            return Vec::new();
        };
        self.applier
            .runtime
            .spawn(async move { read_headers(&storage).await })
            .await
            .unwrap_or_default()
    }
}

async fn read_headers(storage: &Storage) -> Vec<(String, String)> {
    match storage.secret(HEADERS_SECRET).await {
        Ok(Some(bytes)) => telemetry_config::decode_headers(&bytes),
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, "the collector's headers cannot be read from the keyring");
            Vec::new()
        }
    }
}

/// What every export carries: the app and its version, the computer's
/// name, so runs from two of them can be told apart, and an id for this
/// run only.
fn resource() -> Vec<(String, String)> {
    vec![
        ("host.name".into(), gtk::glib::host_name().to_string()),
        ("service.name".into(), "spoolframe-linux".into()),
        ("service.version".into(), env!("CARGO_PKG_VERSION").into()),
        (
            "service.instance.id".into(),
            gtk::glib::uuid_string_random().to_string(),
        ),
    ]
}

/// The settings as the exporter takes them.
fn wire(config: &Config, headers: Vec<(String, String)>) -> spoolframe_telemetry::Config {
    spoolframe_telemetry::Config {
        endpoint: config.endpoint.trim().to_owned(),
        protocol: Protocol::Http,
        headers,
        traces: config.traces,
        metrics: config.metrics,
        logs: config.logs,
        sampling: Sampling::ParentBasedRatio(config.sample_ratio),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_telemetry::testing::Collector;
    use tracing::Dispatch;

    /// An export with no keyring, its subscriber (local log off), and a
    /// runtime for both.
    fn export() -> (Export, Dispatch, tokio::runtime::Runtime) {
        export_with_local_log("off")
    }

    /// As [`export`], the local log keeping what `directives` say.
    fn export_with_local_log(directives: &str) -> (Export, Dispatch, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (subscriber, handle) =
            telemetry::subscriber(tracing_subscriber::layer::Identity::new(), directives);
        let export = Export::new(&handle, runtime.handle().clone(), None);
        (export, Dispatch::new(subscriber), runtime)
    }

    /// Traces to `collector`, every one of them, over plain HTTP.
    fn to(collector: &Collector) -> Config {
        Config {
            enabled: true,
            endpoint: collector.endpoint(),
            allow_plaintext: true,
            sample_ratio: 1.0,
            metrics: false,
            ..Config::default()
        }
    }

    /// An interaction's span, made and closed under `dispatch`.
    fn interaction(dispatch: &Dispatch) {
        tracing::dispatcher::with_default(dispatch, || {
            tracing::trace_span!(target: "spoolframe_perf", "library.interaction").in_scope(|| {});
        });
    }

    fn flush(export: &Export, runtime: &tokio::runtime::Runtime) {
        let exporter = export.applier.exporter.clone();
        runtime.block_on(async move { exporter.flush().await });
    }

    #[test]
    fn nothing_is_sent_until_export_is_turned_on() {
        let (export, dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        interaction(&dispatch);
        flush(&export, &runtime);
        assert_eq!(collector.requests(), 0);
    }

    #[test]
    fn turned_on_an_interaction_reaches_the_collector_as_the_app() {
        let (export, dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        assert_eq!(
            runtime.block_on(export.apply(to(&collector), Vec::new())),
            Applied::On
        );
        interaction(&dispatch);
        flush(&export, &runtime);
        let names: Vec<_> = collector.spans().into_iter().map(|s| s.name).collect();
        let app = collector
            .resource()
            .contains(&("service.name".into(), "spoolframe-linux".into()));
        assert_eq!((names, app), (vec!["library.interaction".to_owned()], true));
    }

    /// Spans exported with logs off: the slot's filter is the one the
    /// registry asks, and the log bridge's slot is empty then. The export
    /// also names the computer, so runs from two of them can be told apart.
    #[test]
    fn with_logs_off_an_interaction_still_reaches_the_collector() {
        // The local log at its default, as on a computer nobody set it on.
        let (export, dispatch, runtime) = export_with_local_log("info");
        let collector = runtime.block_on(Collector::http());
        // Made once before export starts, as the app's first interactions
        // are: its callsite is registered then.
        interaction(&dispatch);
        let config = Config {
            logs: false,
            ..to(&collector)
        };
        assert_eq!(
            runtime.block_on(export.apply(config, Vec::new())),
            Applied::On
        );
        interaction(&dispatch);
        flush(&export, &runtime);
        let names: Vec<_> = collector.spans().into_iter().map(|s| s.name).collect();
        let host = collector
            .resource()
            .contains(&("host.name".into(), gtk::glib::host_name().to_string()));
        assert_eq!(
            (names, host),
            (vec!["library.interaction".to_owned()], true)
        );
    }

    /// An interaction lasts until the last of its work ends: work that
    /// goes on after its handler returns holds it ([`crate::perf::hold`]),
    /// and the root's exported end is when that work let go, not when the
    /// handler returned.
    #[test]
    fn an_interaction_ends_when_its_work_does() {
        let (export, dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        runtime.block_on(export.apply(to(&collector), Vec::new()));
        tracing::dispatcher::with_default(&dispatch, || {
            let root = tracing::trace_span!(target: "spoolframe_perf", parent: None, "library.interaction");
            let (work, child) = root.in_scope(|| {
                let _interaction = crate::perf::begin();
                let child = tracing::trace_span!(target: "spoolframe_perf", "library.rescope");
                (crate::perf::hold(), child)
            });
            drop(root);
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(child);
            drop(work);
        });
        flush(&export, &runtime);
        let spans = collector.spans();
        let end = |name: &str| {
            spans
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.end_time_unix_nano)
                .unwrap()
        };
        assert!(
            end("library.interaction") >= end("library.rescope"),
            "the interaction ended {} ns before its work",
            end("library.rescope").saturating_sub(end("library.interaction"))
        );
    }

    #[test]
    fn turned_off_nothing_more_is_sent() {
        let (export, dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        runtime.block_on(export.apply(to(&collector), Vec::new()));
        let off = Config {
            enabled: false,
            ..to(&collector)
        };
        assert_eq!(
            runtime.block_on(export.apply(off, Vec::new())),
            Applied::Off
        );
        interaction(&dispatch);
        flush(&export, &runtime);
        assert_eq!(
            (collector.spans().len(), export.status().is_none()),
            (0, true)
        );
    }

    /// Settings that cannot be used leave the export as it was.
    #[test]
    fn unusable_settings_keep_the_export_running() {
        let (export, _dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        runtime.block_on(export.apply(to(&collector), Vec::new()));
        let plaintext = Config {
            allow_plaintext: false,
            ..to(&collector)
        };
        let applied = runtime.block_on(export.apply(plaintext, Vec::new()));
        assert_eq!(
            (
                matches!(applied, Applied::Invalid(_)),
                export.status().is_some()
            ),
            (true, true)
        );
    }

    /// Two settings asked for while the first is still being built: the
    /// later decides, whichever is built first.
    #[test]
    fn the_latest_settings_asked_for_win() {
        let (export, _dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        let held = export.applier.applying.clone();
        let hold = held.lock().unwrap();
        let first = runtime.spawn(export.apply(to(&collector), Vec::new()));
        let off = Config {
            enabled: false,
            ..to(&collector)
        };
        let second = runtime.spawn(export.apply(off, Vec::new()));
        drop(hold);
        let first = runtime.block_on(first).unwrap();
        let second = runtime.block_on(second).unwrap();
        assert_eq!(
            (first, second, export.status().is_none()),
            (Applied::Superseded, Applied::Off, true)
        );
    }

    /// The trace a request carries is the exported span it is made in.
    #[test]
    fn a_request_made_in_an_exported_span_carries_its_trace() {
        let (export, dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        runtime.block_on(export.apply(to(&collector), Vec::new()));
        let parent = tracing::dispatcher::with_default(&dispatch, || {
            tracing::trace_span!(target: "spoolframe_perf", "sdk.rpc")
                .in_scope(telemetry::current_trace)
        });
        flush(&export, &runtime);
        let sent = collector.spans();
        let span = sent.first().expect("the span was exported");
        let parent = parent.expect("a trace to carry");
        assert_eq!(
            (parent.trace_id.to_vec(), parent.span_id.to_vec()),
            (span.trace_id.clone(), span.span_id.clone())
        );
    }

    /// Off, a request carries no trace: the server never gets a parent
    /// that is nowhere.
    #[test]
    fn with_export_off_a_request_carries_no_trace() {
        let (_export, dispatch, _runtime) = export();
        let parent = tracing::dispatcher::with_default(&dispatch, || {
            tracing::trace_span!(target: "spoolframe_perf", "sdk.rpc")
                .in_scope(telemetry::current_trace)
        });
        assert!(parent.is_none());
    }

    /// A real collector takes the app's spans: `SPOOLFRAME_TEST_OTLP` names
    /// it (an https:// base URL, OTLP/HTTP, no headers). The test span and
    /// one interaction are sent, under service.name spoolframe-linux.
    #[test]
    #[ignore = "sends to the collector SPOOLFRAME_TEST_OTLP names"]
    fn a_real_collector_takes_the_app_s_spans() {
        let endpoint = std::env::var("SPOOLFRAME_TEST_OTLP").expect("SPOOLFRAME_TEST_OTLP");
        let (export, dispatch, runtime) = export();
        let config = Config {
            enabled: true,
            endpoint,
            sample_ratio: 1.0,
            ..Config::default()
        };
        assert_eq!(
            runtime.block_on(export.test(config.clone(), Vec::new())),
            Ok(())
        );
        assert_eq!(
            runtime.block_on(export.apply(config, Vec::new())),
            Applied::On
        );
        interaction(&dispatch);
        flush(&export, &runtime);
        let status = export.status().expect("exporting");
        assert_eq!(
            (status.last_export_at.is_some(), status.last_error),
            (true, None)
        );
    }

    #[test]
    fn a_collector_that_takes_the_test_span_passes() {
        let (export, _dispatch, runtime) = export();
        let collector = runtime.block_on(Collector::http());
        assert_eq!(
            runtime.block_on(export.test(to(&collector), Vec::new())),
            Ok(())
        );
    }

    /// Nothing listens where the test is sent.
    #[test]
    fn a_collector_not_there_is_refused() {
        let (export, _dispatch, runtime) = export();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = Config {
            enabled: true,
            endpoint: format!("http://127.0.0.1:{port}"),
            allow_plaintext: true,
            ..Config::default()
        };
        assert_eq!(
            runtime.block_on(export.test(config, Vec::new())),
            Err(Failure::Refused)
        );
    }
}
