//! Settings › This computer › Telemetry (Proposal 3): sending this app's
//! performance traces to an OpenTelemetry collector, off unless turned on.
//!
//! The page edits a draft. Nothing changes as it is typed: Apply checks it,
//! applies it to the running export and keeps it; Test sends one span to
//! the collector it names and says what came of it, without touching the
//! export. The collector's headers (an API key, a tenant) are kept in the
//! keyring and shown masked; never in the settings file.
//!
//! It needs no server and no sign-in: export is this computer's, for every
//! server and profile.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::glib;
use spoolframe_telemetry::{ExportStatus, Failure, Signal};

use crate::telemetry_config::Config;
use crate::telemetry_export::{Applied, Export};

/// What the page works with: the export, the settings kept, and how to
/// keep new ones (in the app's settings file).
pub struct Telemetry {
    pub export: Arc<Export>,
    pub config: Config,
    pub keep: Rc<dyn Fn(Config)>,
}

/// How often the status is read again while the page shows.
const STATUS_EVERY: u32 = 5;

/// The page; with no export (none in this run), a page that says so.
pub(crate) fn page(telemetry: Option<&Telemetry>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Telemetry")
        .description(
            "On this computer, for every server and profile. Off unless you turn it on, and sent \
             only to the collector you set.",
        )
        .icon_name(crate::icons::TELEMETRY)
        .build();
    let Some(telemetry) = telemetry else {
        let group = adw::PreferencesGroup::builder()
            .title("Not available")
            .description("Telemetry export did not start in this run.")
            .build();
        page.add(&group);
        return page;
    };
    let form = Form::new(&telemetry.config);
    page.add(&form.export_group);
    page.add(&form.signals_group);
    page.add(&form.headers_group);
    if let Some(env) = environment_group(&form) {
        page.add(&env);
    }
    page.add(&form.status_group);
    form.connect(telemetry);
    page
}

/// One header's two rows: its name, and its value masked.
#[derive(Clone)]
struct HeaderRows {
    name: adw::EntryRow,
    value: adw::PasswordEntryRow,
}

/// The page's widgets: the draft, and where it says how things went.
#[derive(Clone)]
struct Form {
    export_group: adw::PreferencesGroup,
    enabled: adw::SwitchRow,
    endpoint: adw::EntryRow,
    /// Where each signal goes, from the address as typed.
    targets: adw::ActionRow,
    plaintext: adw::SwitchRow,
    signals_group: adw::PreferencesGroup,
    traces: adw::SwitchRow,
    metrics: adw::SwitchRow,
    logs: adw::SwitchRow,
    /// The share of traces sent, in percent.
    ratio: adw::SpinRow,
    headers_group: adw::PreferencesGroup,
    headers: Rc<RefCell<Vec<HeaderRows>>>,
    status_group: adw::PreferencesGroup,
    status: adw::ActionRow,
    /// The last Apply's or Test's word, over the export's own status.
    said: adw::ActionRow,
    test: gtk::Button,
    apply: gtk::Button,
}

impl Form {
    fn new(config: &Config) -> Self {
        // Titles set once built, with markup off: the rows read text as
        // markup until told not to (see `markup`).
        let switch = |title: &str, subtitle: &str, active: bool| {
            let row = adw::SwitchRow::builder()
                .use_markup(false)
                .active(active)
                .build();
            row.set_title(title);
            row.set_subtitle(subtitle);
            row
        };
        let enabled = switch(
            "Send telemetry",
            "Performance traces of this app, over OpenTelemetry (OTLP/HTTP).",
            config.enabled,
        );
        let endpoint = adw::EntryRow::builder()
            .use_markup(false)
            .title("Collector address")
            .text(&config.endpoint)
            .build();
        let targets = adw::ActionRow::builder()
            .use_markup(false)
            .title("Sent to")
            .css_classes(["property"])
            .build();
        let plaintext = switch(
            "Allow unencrypted http://",
            "Only for a collector on this computer or a network you trust.",
            config.allow_plaintext,
        );
        let export_group = adw::PreferencesGroup::builder().title("Export").build();
        export_group.add(&enabled);
        export_group.add(&endpoint);
        export_group.add(&targets);
        export_group.add(&plaintext);

        let traces = switch(
            "Traces",
            "What the app does and how long it takes: opening a library, a filter, a scope.",
            config.traces,
        );
        let metrics = switch(
            "Metrics",
            "The export's own counts. Not sampled.",
            config.metrics,
        );
        let logs = switch(
            "Logs",
            "This app’s log lines. They can name your servers and libraries.",
            config.logs,
        );
        let ratio = adw::SpinRow::with_range(0.0, 100.0, 1.0);
        ratio.set_title("Traces sent");
        ratio.set_subtitle("Percent of interactions traced; 100 to reproduce one.");
        ratio.set_value(config.sample_ratio * 100.0);
        let signals_group = adw::PreferencesGroup::builder()
            .title("What is sent")
            .build();
        signals_group.add(&traces);
        signals_group.add(&metrics);
        signals_group.add(&logs);
        signals_group.add(&ratio);

        let add = gtk::Button::builder()
            .label("Add header")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let headers_group = adw::PreferencesGroup::builder()
            .title("Headers")
            .description(
                "Sent to the collector with every export, such as an API key. Kept in your \
                 keyring, never in the settings file.",
            )
            .header_suffix(&add)
            .build();

        let test = gtk::Button::builder()
            .label("Test")
            .valign(gtk::Align::Center)
            .build();
        let apply = gtk::Button::builder()
            .label("Apply")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .build();
        let buttons = gtk::Box::builder().spacing(6).build();
        buttons.append(&test);
        buttons.append(&apply);
        let status = adw::ActionRow::builder()
            .use_markup(false)
            .title("Status")
            .css_classes(["property"])
            .build();
        let said = adw::ActionRow::builder()
            .use_markup(false)
            .title("Last change")
            .css_classes(["property"])
            .visible(false)
            .build();
        let status_group = adw::PreferencesGroup::builder()
            .title("Status")
            .description("Apply to use these settings. Test sends one span, and changes nothing.")
            .header_suffix(&buttons)
            .build();
        status_group.add(&status);
        status_group.add(&said);

        let form = Self {
            export_group,
            enabled,
            endpoint,
            targets,
            plaintext,
            signals_group,
            traces,
            metrics,
            logs,
            ratio,
            headers_group,
            headers: Rc::default(),
            status_group,
            status,
            said,
            test,
            apply,
        };
        {
            let form = form.clone();
            add.connect_clicked(move |_| form.add_header("", ""));
        }
        form.show_targets();
        form
    }

    /// A header's rows, at the end, with a button that takes them away.
    fn add_header(&self, name: &str, value: &str) {
        let rows = HeaderRows {
            name: adw::EntryRow::builder()
                .use_markup(false)
                .title("Name")
                .text(name)
                .build(),
            value: adw::PasswordEntryRow::builder()
                .use_markup(false)
                .title("Value")
                .text(value)
                .build(),
        };
        let remove = gtk::Button::builder()
            .icon_name(crate::icons::FORGET)
            .tooltip_text("Remove this header")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        rows.value.add_suffix(&remove);
        self.headers_group.add(&rows.name);
        self.headers_group.add(&rows.value);
        self.headers.borrow_mut().push(rows.clone());
        let form = self.clone();
        remove.connect_clicked(move |_| {
            form.headers_group.remove(&rows.name);
            form.headers_group.remove(&rows.value);
            form.headers.borrow_mut().retain(|r| r.name != rows.name);
        });
    }

    /// The draft: the settings and headers as the page has them now.
    fn draft(&self) -> (Config, Vec<(String, String)>) {
        let config = Config {
            enabled: self.enabled.is_active(),
            endpoint: self.endpoint.text().trim().to_owned(),
            traces: self.traces.is_active(),
            metrics: self.metrics.is_active(),
            logs: self.logs.is_active(),
            sample_ratio: ratio_of(self.ratio.value()),
            allow_plaintext: self.plaintext.is_active(),
        };
        let headers = self
            .headers
            .borrow()
            .iter()
            .map(|r| (r.name.text().trim().to_owned(), r.value.text().to_string()))
            .filter(|(name, value)| !(name.is_empty() && value.is_empty()))
            .collect();
        (config, headers)
    }

    /// Where each signal sent would go, from the address as typed.
    fn show_targets(&self) {
        let (config, _) = self.draft();
        self.targets.set_subtitle(&targets_text(&config));
    }

    /// Says `text` under the status, as an error or not.
    fn say(&self, text: &str, error: bool) {
        self.said.set_subtitle(text);
        self.said.set_visible(true);
        if error {
            self.said.add_css_class("error");
        } else {
            self.said.remove_css_class("error");
        }
    }

    fn show_status(&self, status: Option<ExportStatus>) {
        let (text, error) = status_text(status.as_ref());
        self.status.set_subtitle(&text);
        if error {
            self.status.add_css_class("error");
        } else {
            self.status.remove_css_class("error");
        }
    }

    /// The buttons' work, the targets kept up as the address is typed, the
    /// headers read from the keyring, and the status kept fresh.
    fn connect(&self, telemetry: &Telemetry) {
        {
            let form = self.clone();
            self.endpoint.connect_changed(move |_| form.show_targets());
        }
        for switch in [&self.traces, &self.metrics, &self.logs] {
            let form = self.clone();
            switch.connect_active_notify(move |_| form.show_targets());
        }
        {
            let (form, export) = (self.clone(), telemetry.export.clone());
            glib::spawn_future_local(async move {
                for (name, value) in export.headers().await {
                    form.add_header(&name, &value);
                }
            });
        }
        {
            let (form, export, keep) = (
                self.clone(),
                telemetry.export.clone(),
                telemetry.keep.clone(),
            );
            self.apply
                .connect_clicked(move |_| form.apply(export.clone(), keep.clone()));
        }
        {
            let (form, export) = (self.clone(), telemetry.export.clone());
            self.test
                .connect_clicked(move |_| form.test(export.clone()));
        }
        self.show_status(telemetry.export.status());
        let (status, export) = (self.status.downgrade(), telemetry.export.clone());
        let form = self.clone();
        glib::timeout_add_seconds_local(STATUS_EVERY, move || {
            let Some(row) = status.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if row.is_mapped() {
                form.show_status(export.status());
            }
            glib::ControlFlow::Continue
        });
    }

    /// Checks the draft, applies it to the export and keeps it: in the
    /// settings file through `keep`, the headers in the keyring.
    fn apply(&self, export: Arc<Export>, keep: Rc<dyn Fn(Config)>) {
        let (config, headers) = self.draft();
        if let Err(why) = config.check(&headers) {
            self.say(&why.to_string(), true);
            return;
        }
        self.apply.set_sensitive(false);
        self.say("Applying…", false);
        let form = self.clone();
        glib::spawn_future_local(async move {
            let applied = export.apply(config.clone(), headers.clone()).await;
            form.apply.set_sensitive(true);
            match applied {
                Applied::On | Applied::Off => {
                    keep(config.clone());
                    let kept = export.keep_headers(&headers).await;
                    let text = match (&applied, kept) {
                        (_, Err(e)) => {
                            tracing::warn!(error = %e, "the collector's headers were not kept");
                            form.say(
                                "Applied. The headers could not be kept in the keyring: they \
                                 last until Spoolframe quits.",
                                true,
                            );
                            None
                        }
                        (Applied::On, Ok(())) => Some("Applied: sending telemetry."),
                        _ => Some("Applied: telemetry is off, and nothing queued was sent."),
                    };
                    if let Some(text) = text {
                        form.say(text, false);
                    }
                }
                // A later Apply is on its way, and says its own.
                Applied::Superseded => {}
                Applied::Invalid(why) => form.say(&why, true),
            }
            form.show_status(export.status());
        });
    }

    /// Sends one span to the collector the draft names, and says what
    /// came of it. The export goes on as it was.
    fn test(&self, export: Arc<Export>) {
        let (config, headers) = self.draft();
        let config = Config {
            enabled: true,
            ..config
        };
        if let Err(why) = config.check(&headers) {
            self.say(&why.to_string(), true);
            return;
        }
        self.test.set_sensitive(false);
        self.say("Sending a test span…", false);
        let form = self.clone();
        glib::spawn_future_local(async move {
            let result = export.test(config, headers).await;
            form.test.set_sensitive(true);
            match result {
                Ok(()) => form.say("The collector took the test span.", false),
                Err(failure) => form.say(failure_text(failure), true),
            }
        });
    }
}

/// The settings from the environment's OTLP variables, offered: never
/// used unless chosen, as the page's draft. `None` when none is set.
fn environment_group(form: &Form) -> Option<adw::PreferencesGroup> {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|e| !e.trim().is_empty())?;
    let headers = std::env::var("OTEL_EXPORTER_OTLP_HEADERS")
        .map(|h| env_headers(&h))
        .unwrap_or_default();
    let row = adw::ActionRow::builder()
        .use_markup(false)
        .title("OTEL_EXPORTER_OTLP_ENDPOINT")
        .build();
    row.set_subtitle(&endpoint);
    let use_it = gtk::Button::builder()
        .label("Use")
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&use_it);
    let group = adw::PreferencesGroup::builder()
        .title("From the environment")
        .description("Fills in the settings above; Apply to use them.")
        .build();
    group.add(&row);
    let form = form.clone();
    use_it.connect_clicked(move |_| {
        form.endpoint.set_text(&endpoint);
        for (name, value) in &headers {
            form.add_header(name, value);
        }
    });
    Some(group)
}

/// `OTEL_EXPORTER_OTLP_HEADERS` (`name=value,name2=value2`) as pairs; an
/// entry without `=` is left out.
fn env_headers(headers: &str) -> Vec<(String, String)> {
    headers
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

/// The share of traces sent, from the row's percent.
fn ratio_of(percent: f64) -> f64 {
    (percent / 100.0).clamp(0.0, 1.0)
}

/// Where each signal turned on goes, one line each; or why the address
/// does not say.
fn targets_text(config: &Config) -> String {
    if config.endpoint.trim().is_empty() {
        return "Enter the collector’s address".into();
    }
    let lines: Result<Vec<String>, _> = [
        (config.traces, Signal::Traces, "Traces"),
        (config.metrics, Signal::Metrics, "Metrics"),
        (config.logs, Signal::Logs, "Logs"),
    ]
    .into_iter()
    .filter(|(on, ..)| *on)
    .map(|(_, signal, name)| {
        spoolframe_telemetry::signal_url(config.endpoint.trim(), signal)
            .map(|url| format!("{name}: {url}"))
    })
    .collect();
    match lines {
        Ok(lines) if lines.is_empty() => "Nothing is sent".into(),
        Ok(lines) => lines.join("\n"),
        Err(_) => "The collector’s address is not a URL".into(),
    }
}

/// The export's status in words, and whether it is a problem.
fn status_text(status: Option<&ExportStatus>) -> (String, bool) {
    let Some(status) = status else {
        return ("Off".into(), false);
    };
    let failing = status
        .last_error_at
        .is_some_and(|failed| status.last_export_at.is_none_or(|sent| failed > sent));
    let mut text = match (&status.last_error, failing, status.last_export_at) {
        (Some(error), true, _) => format!("Not reaching the collector: {error}"),
        (_, _, Some(sent)) => format!("Sending · last sent at {}", clock(sent)),
        _ => "On · nothing sent yet".to_owned(),
    };
    if status.dropped > 0 {
        text.push_str(&format!(" · {} dropped", status.dropped));
    }
    (text, failing)
}

/// A Unix time in milliseconds as this computer's clock shows it.
fn clock(unix_ms: i64) -> String {
    glib::DateTime::from_unix_local(unix_ms / 1000)
        .and_then(|t| t.format("%H:%M:%S"))
        .map(|t| t.to_string())
        .unwrap_or_else(|_| "an unknown time".into())
}

/// What a failed test means, to someone who can act on it.
fn failure_text(failure: Failure) -> &'static str {
    match failure {
        Failure::Refused => "Nothing answers at that address: check the host and port.",
        Failure::Tls => {
            "The collector’s certificate was refused, or it does not speak https: check the address."
        }
        Failure::Auth => "The collector refused the credentials: check the headers.",
        Failure::Timeout => "The collector did not answer in time.",
        Failure::NotOtlp => {
            "Something answered, but not an OTLP collector: check the address and path."
        }
        Failure::Other => "The test span could not be sent.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A form on an export with no keyring, and what its page kept.
    struct Page {
        form: Form,
        export: Arc<Export>,
        kept: Rc<RefCell<Option<Config>>>,
        runtime: tokio::runtime::Runtime,
    }

    fn page_on_an_export() -> Page {
        gtk::init().unwrap();
        adw::init().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_subscriber, handle) =
            crate::telemetry::subscriber(tracing_subscriber::layer::Identity::new(), "off");
        let export = Arc::new(Export::new(&handle, runtime.handle().clone(), None));
        let kept: Rc<RefCell<Option<Config>>> = Rc::default();
        let telemetry = Telemetry {
            export: export.clone(),
            config: Config::default(),
            keep: {
                let kept = kept.clone();
                Rc::new(move |config| *kept.borrow_mut() = Some(config))
            },
        };
        let form = Form::new(&telemetry.config);
        form.connect(&telemetry);
        Page {
            form,
            export,
            kept,
            runtime,
        }
    }

    /// Apply puts the draft to work and keeps it for the next start.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn apply_sends_to_the_collector_and_keeps_the_settings() {
        let page = page_on_an_export();
        let collector = page
            .runtime
            .block_on(spoolframe_telemetry::testing::Collector::http());
        page.form.enabled.set_active(true);
        page.form.endpoint.set_text(&collector.endpoint());
        page.form.plaintext.set_active(true);
        page.form.apply.emit_clicked();
        assert!(crate::ui_test::spin_until(
            std::time::Duration::from_secs(5),
            || page.kept.borrow().is_some()
        ));
        let kept = page.kept.borrow().clone().unwrap();
        assert_eq!(
            (kept.endpoint, kept.enabled, page.export.status().is_some()),
            (collector.endpoint(), true, true)
        );
    }

    /// A draft that cannot be used is said, and neither applied nor kept.
    #[test]
    #[ignore = "needs a display; run on its own"]
    fn an_unusable_draft_is_said_and_not_applied() {
        let page = page_on_an_export();
        page.form.enabled.set_active(true);
        page.form.endpoint.set_text("http://collector.example");
        page.form.apply.emit_clicked();
        crate::ui_test::spin_until(std::time::Duration::from_millis(300), || false);
        assert_eq!(
            (
                page.form.said.subtitle().map(|s| s.to_string()),
                page.kept.borrow().is_none(),
                page.export.status().is_none()
            ),
            (
                Some(crate::telemetry_config::Invalid::Plaintext.to_string()),
                true,
                true
            )
        );
    }

    #[test]
    fn the_environment_s_headers_are_read_as_pairs() {
        assert_eq!(
            env_headers("Authorization=Bearer t, X-Scope-OrgID=home,broken"),
            vec![
                ("Authorization".to_owned(), "Bearer t".to_owned()),
                ("X-Scope-OrgID".to_owned(), "home".to_owned()),
            ]
        );
    }

    #[test]
    fn a_percent_past_the_range_is_kept_in_it() {
        assert_eq!((ratio_of(150.0), ratio_of(25.0)), (1.0, 0.25));
    }

    #[test]
    fn off_the_status_is_off() {
        assert_eq!(status_text(None), ("Off".to_owned(), false));
    }

    #[test]
    fn a_failure_after_the_last_export_is_a_problem() {
        let status = ExportStatus {
            last_export_at: Some(1_000),
            last_error: Some("traces: refused: connection refused".into()),
            last_error_at: Some(2_000),
            ..ExportStatus::default()
        };
        let (text, problem) = status_text(Some(&status));
        assert_eq!(
            (
                text.starts_with("Not reaching the collector: traces: refused"),
                problem
            ),
            (true, true)
        );
    }

    /// A failure the export has sent past since is history.
    #[test]
    fn a_failure_before_the_last_export_is_not() {
        let status = ExportStatus {
            last_export_at: Some(2_000),
            last_error: Some("traces: timeout".into()),
            last_error_at: Some(1_000),
            ..ExportStatus::default()
        };
        assert!(!status_text(Some(&status)).1);
    }

    #[test]
    fn dropped_records_are_said() {
        let status = ExportStatus {
            dropped: 12,
            ..ExportStatus::default()
        };
        assert_eq!(
            status_text(Some(&status)).0,
            "On · nothing sent yet · 12 dropped"
        );
    }

    #[test]
    fn each_signal_turned_on_names_where_it_goes() {
        let config = Config {
            endpoint: "https://otlp.example".into(),
            logs: false,
            ..Config::default()
        };
        assert_eq!(
            targets_text(&config),
            "Traces: https://otlp.example/v1/traces\nMetrics: https://otlp.example/v1/metrics"
        );
    }
}
