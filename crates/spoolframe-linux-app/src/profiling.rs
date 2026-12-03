//! CPU profiles sent to a Pyroscope server, for finding what the main
//! thread is doing while it stalls (Proposal 5A). Off unless
//! `SPOOLFRAME_LINUX_PYROSCOPE` names the server's base URL, e.g.
//! `SPOOLFRAME_LINUX_PYROSCOPE=https://pyroscope.example`. A developer's
//! tool: there is no setting for it.
//!
//! Stacks are sampled 100 times a second by a `SIGPROF` timer and sent
//! every 10 s, each tagged with its thread's name (the main thread is
//! `spoolframe-linux`), so the GTK thread's stacks can be looked at alone.
//! A profile holds function names and counts, never data.

use pyroscope::PyroscopeAgent;
use pyroscope::backend::{BackendConfig, PprofConfig, pprof_backend};
use pyroscope::pyroscope::{PyroscopeAgentBuilder, PyroscopeAgentRunning};

/// The variable that turns profiling on.
pub const ENV: &str = "SPOOLFRAME_LINUX_PYROSCOPE";

/// Samples a second.
const SAMPLE_RATE: u32 = 100;

/// The application name profiles are kept under.
const NAME: &str = "spoolframe-linux";

/// A running profiler; stopped when the app is done ([`Profiler::stop`]).
pub struct Profiler(PyroscopeAgent<PyroscopeAgentRunning>);

/// Starts profiling when [`ENV`] asks for it. A failure is logged and the
/// app runs on unprofiled. To be started once the app is confined: the
/// confinement wants the process to have one thread, and the profiler
/// starts its own.
pub fn start() -> Option<Profiler> {
    let url = std::env::var(ENV).ok().filter(|u| !u.trim().is_empty())?;
    let backend = pprof_backend(
        PprofConfig {
            sample_rate: SAMPLE_RATE,
        },
        BackendConfig {
            report_thread_id: false,
            report_thread_name: true,
            report_pid: false,
        },
    );
    let started = PyroscopeAgentBuilder::new(
        url.as_str(),
        NAME,
        SAMPLE_RATE,
        "pyroscope-rs",
        env!("CARGO_PKG_VERSION"),
        backend,
    )
    .tags(vec![("version", env!("CARGO_PKG_VERSION"))])
    .build()
    .and_then(PyroscopeAgent::start);
    match started {
        Ok(agent) => {
            tracing::info!(%url, "profiling to Pyroscope");
            Some(Profiler(agent))
        }
        Err(e) => {
            tracing::warn!(error = %e, "profiling not started");
            None
        }
    }
}

impl Profiler {
    /// Sends the last profile and stops sampling.
    pub fn stop(self) {
        match self.0.stop() {
            Ok(ready) => ready.shutdown(),
            Err(e) => tracing::warn!(error = %e, "profiling not stopped cleanly"),
        }
    }
}
