//! The user's preferences, in `settings.ini` in the app's config
//! directory (`paths::config_dir`: `~/.config/spoolframe-relm4` on Linux).
//! A GLib key file rather than GSettings: GSettings needs a schema
//! installed system-wide, which a `cargo run` does not have.

use std::path::PathBuf;

use gtk::glib;
use spoolframe_linux_core::paths;
use spoolframe_linux_core::theme::Theme;

use crate::downloads::Holder;
use crate::telemetry_config::Config as TelemetryConfig;

const APPEARANCE: &str = "appearance";
const THEME: &str = "theme";
const CONNECTION: &str = "connection";
const SERVER: &str = "server";
const PROFILE_SERVER: &str = "profile-server";
const PROFILE_USER: &str = "profile-user";
const PROFILE_NAME: &str = "profile-name";
const RELAYS: &str = "relays";
const STREAMING: &str = "streaming";
/// The bitrate limit the Quality limit row kept, before Preferred
/// quality replaced it: no longer read, and removed when that is saved.
const MAX_BITRATE: &str = "max-bitrate";
const QUALITY: &str = "quality";
const SHOW_HDR: &str = "show-hdr";
const PLAYBACK: &str = "playback";
const SKIP_INTROS: &str = "skip-intros";
const VOLUME: &str = "volume";
/// The playback engine, by its name ([`crate::playback_backend::Engine`]).
const ENGINE: &str = "engine";
const DIAGNOSTICS: &str = "show-diagnostics";
const LIBRARY: &str = "library";
const PAGE_SIZE: &str = "page-size";
const TEXTURE_CACHE: &str = "texture-cache-mib";
const TELEMETRY: &str = "telemetry";
const TELEMETRY_ENABLED: &str = "enabled";
/// Only `http` (OTLP/HTTP with protobuf) is read; kept so a later
/// transport is told apart, never guessed from the port.
const TELEMETRY_PROTOCOL: &str = "protocol";
const TELEMETRY_ENDPOINT: &str = "endpoint";
const TELEMETRY_TRACES: &str = "traces";
const TELEMETRY_METRICS: &str = "metrics";
const TELEMETRY_LOGS: &str = "logs";
const TELEMETRY_SAMPLE_RATIO: &str = "sample-ratio";
const TELEMETRY_PLAINTEXT: &str = "allow-plaintext";

/// The page sizes a library may ask for: the server's largest is 500.
pub const PAGE_SIZES: std::ops::RangeInclusive<u32> = 25..=500;
pub const DEFAULT_PAGE_SIZE: u32 = 100;
/// The decoded artwork kept, in MiB.
pub const TEXTURE_CACHE_MIBS: std::ops::RangeInclusive<u32> = 32..=1024;
pub const DEFAULT_TEXTURE_CACHE_MIB: u32 = 192;

pub struct Settings {
    /// `None` without a home directory: settings then last for this run.
    path: Option<PathBuf>,
    file: glib::KeyFile,
}

impl Settings {
    /// Reads the settings file. A missing file means every setting is at
    /// its default.
    pub fn load() -> Self {
        let path = paths::config_dir().map(|dir| dir.join("settings.ini"));
        let file = glib::KeyFile::new();
        match &path {
            Some(path) => {
                if let Err(e) = file.load_from_file(path, glib::KeyFileFlags::KEEP_COMMENTS)
                    && !e.matches(glib::FileError::Noent)
                {
                    tracing::warn!(path = %path.display(), error = %e, "settings file unreadable; using defaults");
                }
            }
            None => tracing::warn!("no home directory; settings last for this run only"),
        }
        Self { path, file }
    }

    /// The settings in the file at `path`, for tests.
    #[cfg(test)]
    pub fn at(path: &std::path::Path) -> Self {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(path, glib::KeyFileFlags::KEEP_COMMENTS);
        Self {
            path: Some(path.to_owned()),
            file,
        }
    }

    pub fn theme(&self) -> Theme {
        let Ok(key) = self.file.string(APPEARANCE, THEME) else {
            return Theme::default();
        };
        Theme::from_key(&key).unwrap_or_else(|| {
            tracing::warn!(path = ?self.path, theme = %key, "unknown theme in settings; using the default");
            Theme::default()
        })
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.file.set_string(APPEARANCE, THEME, theme.key());
        self.save();
    }

    /// The key of the server used last, which the app opens to.
    pub fn server(&self) -> Option<String> {
        self.file
            .string(CONNECTION, SERVER)
            .ok()
            .map(|s| s.to_string())
    }

    pub fn set_server(&mut self, key: &str) {
        self.file.set_string(CONNECTION, SERVER, key);
        self.save();
    }

    /// The profile shown last (PX-60): whose downloads the Downloads page
    /// shows with no server.
    pub fn download_profile(&self) -> Option<Holder> {
        let read = |key| {
            self.file
                .string(CONNECTION, key)
                .ok()
                .map(|s| s.to_string())
        };
        Some(Holder {
            server: read(PROFILE_SERVER)?,
            user_id: read(PROFILE_USER)?,
            username: read(PROFILE_NAME)?,
        })
    }

    pub fn set_download_profile(&mut self, holder: &Holder) {
        if self.download_profile().as_ref() == Some(holder) {
            return;
        }
        self.file
            .set_string(CONNECTION, PROFILE_SERVER, &holder.server);
        self.file
            .set_string(CONNECTION, PROFILE_USER, &holder.user_id);
        self.file
            .set_string(CONNECTION, PROFILE_NAME, &holder.username);
        self.save();
    }

    /// Whether a server is reached through the relays it told this device
    /// of, when it cannot be dialled directly (P6-03); on by default. Off,
    /// no relay is ever contacted. Read once at start-up: the SDK's
    /// endpoint has or lacks its relay transport for as long as it runs.
    pub fn use_relays(&self) -> bool {
        self.file.boolean(CONNECTION, RELAYS).unwrap_or(true)
    }

    pub fn set_use_relays(&mut self, on: bool) {
        self.file.set_boolean(CONNECTION, RELAYS, on);
        self.save();
    }

    /// The quality a playback starts at (P6-06), unless the item page or
    /// the player chose another: Original, the file as it is, by default.
    pub fn preferred_quality(&self) -> spoolframe_client_sdk::PlaybackQuality {
        self.file
            .string(STREAMING, QUALITY)
            .ok()
            .and_then(|q| q.parse().ok())
            .unwrap_or(spoolframe_client_sdk::PlaybackQuality::Original)
    }

    pub fn set_preferred_quality(&mut self, quality: spoolframe_client_sdk::PlaybackQuality) {
        self.file
            .set_string(STREAMING, QUALITY, &quality.to_string());
        let _ = self.file.remove_key(STREAMING, MAX_BITRATE);
        self.save();
    }

    /// Whether HDR films come as HDR, for GTK and the compositor to show on
    /// each monitor; on by default. Off, the server tone-maps them to SDR.
    /// Read once at start-up: it is part of what this device tells the
    /// server it can take.
    pub fn show_hdr(&self) -> bool {
        self.file.boolean(STREAMING, SHOW_HDR).unwrap_or(true)
    }

    pub fn set_show_hdr(&mut self, on: bool) {
        self.file.set_boolean(STREAMING, SHOW_HDR, on);
        self.save();
    }

    /// The engine that plays music and video alike; the build's default
    /// ([`crate::playback_backend::Engine::default`], Clapper when built
    /// in) unless the file names another. One this build lacks is an
    /// error to show, not another engine in its place. Read at startup: a
    /// change takes a restart.
    pub fn engine(&self) -> anyhow::Result<crate::playback_backend::Engine> {
        match self.file.string(PLAYBACK, ENGINE) {
            Ok(name) => crate::playback_backend::Engine::from_name(&name),
            Err(_) => Ok(Default::default()),
        }
    }

    /// Keeps `engine` for the next start (Settings › Playback): this run
    /// plays through the one it started with. One that could not be
    /// written is an error, and the one kept before stays: the change
    /// applies only at a start, so there is no run for it to apply to.
    pub fn set_engine(&mut self, engine: crate::playback_backend::Engine) -> anyhow::Result<()> {
        let before = self.file.string(PLAYBACK, ENGINE).ok();
        self.file.set_string(PLAYBACK, ENGINE, engine.name());
        let written = self.write();
        if written.is_err() {
            match before {
                Some(name) => self.file.set_string(PLAYBACK, ENGINE, &name),
                None => {
                    let _ = self.file.remove_key(PLAYBACK, ENGINE);
                }
            }
        }
        written
    }

    /// Whether intros are skipped without asking (P2-10); off by default.
    pub fn skip_intros(&self) -> bool {
        self.file.boolean(PLAYBACK, SKIP_INTROS).unwrap_or(false)
    }

    pub fn set_skip_intros(&mut self, on: bool) {
        self.file.set_boolean(PLAYBACK, SKIP_INTROS, on);
        self.save();
    }

    /// The volume last chosen, 0 to 1 as the player's slider has it; full
    /// until one is chosen. Kept on this device, not on the server: it is
    /// this computer's speakers', as the engine is. A value past 0 to 1
    /// (edited by hand) reads as the nearer end.
    pub fn volume(&self) -> f64 {
        self.file
            .double(PLAYBACK, VOLUME)
            .ok()
            .filter(|volume| !volume.is_nan())
            .map_or(1.0, |volume| volume.clamp(0.0, 1.0))
    }

    /// Keeps `volume` for the next playback and the next start. Written
    /// only when it changed: a slider's drag chooses many in a row.
    pub fn set_volume(&mut self, volume: f64) {
        let volume = volume.clamp(0.0, 1.0);
        if self.file.double(PLAYBACK, VOLUME).ok() == Some(volume) {
            return;
        }
        self.file.set_double(PLAYBACK, VOLUME, volume);
        self.save();
    }

    /// Whether the player opens with its diagnostics showing; off by
    /// default. The player's own button still toggles them while it plays.
    pub fn show_diagnostics(&self) -> bool {
        self.file.boolean(PLAYBACK, DIAGNOSTICS).unwrap_or(false)
    }

    pub fn set_show_diagnostics(&mut self, on: bool) {
        self.file.set_boolean(PLAYBACK, DIAGNOSTICS, on);
        self.save();
    }

    /// How many items a library asks the server for at once (Settings ›
    /// Connection › Library); [`PAGE_SIZES`], 100 by default. Fewer come
    /// sooner: the server reads every item of a page before it answers.
    /// Read once at start-up: pages already fetched are kept by it.
    pub fn page_size(&self) -> u32 {
        self.ranged(LIBRARY, PAGE_SIZE, &PAGE_SIZES, DEFAULT_PAGE_SIZE)
    }

    pub fn set_page_size(&mut self, size: u32) {
        self.set_ranged(LIBRARY, PAGE_SIZE, &PAGE_SIZES, size);
    }

    /// How much decoded artwork is kept in memory, in MiB (Settings ›
    /// Connection › Library); [`TEXTURE_CACHE_MIBS`], 192 by default. More
    /// keeps more posters drawn at once when a grid is made again. Read
    /// once at start-up.
    pub fn texture_cache_mib(&self) -> u32 {
        self.ranged(
            LIBRARY,
            TEXTURE_CACHE,
            &TEXTURE_CACHE_MIBS,
            DEFAULT_TEXTURE_CACHE_MIB,
        )
    }

    pub fn set_texture_cache_mib(&mut self, mib: u32) {
        self.set_ranged(LIBRARY, TEXTURE_CACHE, &TEXTURE_CACHE_MIBS, mib);
    }

    /// The number kept under `group` and `key`, or `default` when there is
    /// none or it is out of `range`.
    fn ranged(
        &self,
        group: &str,
        key: &str,
        range: &std::ops::RangeInclusive<u32>,
        default: u32,
    ) -> u32 {
        self.file
            .integer(group, key)
            .ok()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| range.contains(n))
            .unwrap_or(default)
    }

    /// Keeps `value` under `group` and `key`, brought into `range`.
    fn set_ranged(
        &mut self,
        group: &str,
        key: &str,
        range: &std::ops::RangeInclusive<u32>,
        value: u32,
    ) {
        let value = value.clamp(*range.start(), *range.end());
        self.file
            .set_integer(group, key, i32::try_from(value).unwrap_or(i32::MAX));
        self.save();
    }

    /// Telemetry export's settings (Settings › This computer ›
    /// Telemetry). What is kept and does not pass [`TelemetryConfig::check`]
    /// (edited by hand, or from a later version) reads as off: export is
    /// never sent anywhere the user did not set.
    pub fn telemetry(&self) -> TelemetryConfig {
        let default = TelemetryConfig::default();
        let flag = |key, or| self.file.boolean(TELEMETRY, key).unwrap_or(or);
        let protocol = self
            .file
            .string(TELEMETRY, TELEMETRY_PROTOCOL)
            .map(|p| p.to_string())
            .unwrap_or_else(|_| "http".into());
        let config = TelemetryConfig {
            enabled: flag(TELEMETRY_ENABLED, default.enabled) && protocol == "http",
            endpoint: self
                .file
                .string(TELEMETRY, TELEMETRY_ENDPOINT)
                .map(|e| e.to_string())
                .unwrap_or_default(),
            traces: flag(TELEMETRY_TRACES, default.traces),
            metrics: flag(TELEMETRY_METRICS, default.metrics),
            logs: flag(TELEMETRY_LOGS, default.logs),
            sample_ratio: self
                .file
                .double(TELEMETRY, TELEMETRY_SAMPLE_RATIO)
                .unwrap_or(default.sample_ratio),
            allow_plaintext: flag(TELEMETRY_PLAINTEXT, default.allow_plaintext),
        };
        // The headers are checked where they are kept, in the keyring.
        match config.check(&[]) {
            Ok(()) => config,
            Err(why) => {
                tracing::warn!(path = ?self.path, %why, "telemetry settings unusable; export is off");
                TelemetryConfig {
                    enabled: false,
                    ..config
                }
            }
        }
    }

    /// Keeps `config`, checked first by the caller; the file is written
    /// once, whatever changed. Whether it was written is said, so the
    /// page can tell the user it applies for this run only.
    pub fn set_telemetry(&mut self, config: &TelemetryConfig) -> anyhow::Result<()> {
        let f = &self.file;
        f.set_boolean(TELEMETRY, TELEMETRY_ENABLED, config.enabled);
        f.set_string(TELEMETRY, TELEMETRY_PROTOCOL, "http");
        f.set_string(TELEMETRY, TELEMETRY_ENDPOINT, config.endpoint.trim());
        f.set_boolean(TELEMETRY, TELEMETRY_TRACES, config.traces);
        f.set_boolean(TELEMETRY, TELEMETRY_METRICS, config.metrics);
        f.set_boolean(TELEMETRY, TELEMETRY_LOGS, config.logs);
        f.set_double(TELEMETRY, TELEMETRY_SAMPLE_RATIO, config.sample_ratio);
        f.set_boolean(TELEMETRY, TELEMETRY_PLAINTEXT, config.allow_plaintext);
        self.write()
    }

    /// Writes the file. A failure is logged, not fatal: the setting
    /// still applies for this run.
    fn save(&self) {
        if let Err(e) = self.write() {
            tracing::warn!(path = ?self.path, error = %e, "could not save settings");
        }
    }

    fn write(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        self.file.save_to_file(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A library asks for 100 items at once, and keeps 192 MiB of decoded
    /// artwork, until changed; a change is kept for the next start.
    #[test]
    fn library_loading_has_its_defaults_until_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        let mut settings = Settings::at(&path);
        let defaults = (settings.page_size(), settings.texture_cache_mib());
        settings.set_page_size(250);
        settings.set_texture_cache_mib(256);
        let kept = Settings::at(&path);
        assert_eq!(
            (defaults, (kept.page_size(), kept.texture_cache_mib())),
            ((100, 192), (250, 256))
        );
    }

    /// A volume chosen is kept for the next start.
    #[test]
    fn a_chosen_volume_is_kept_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        Settings::at(&path).set_volume(0.35);
        assert_eq!(Settings::at(&path).volume(), 0.35);
    }

    /// Silence chosen is kept as silence, not read as no volume chosen.
    #[test]
    fn a_volume_of_zero_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        Settings::at(&path).set_volume(0.0);
        assert_eq!(Settings::at(&path).volume(), 0.0);
    }

    /// A volume past 0 to 1 in the file (edited by hand) reads as the
    /// nearer end.
    #[test]
    fn a_volume_out_of_range_reads_as_the_nearer_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[playback]\nvolume=-2\n").unwrap();
        assert_eq!(Settings::at(&path).volume(), 0.0);
    }

    /// Clapper plays when the file names no engine, in a build that has
    /// it; one named is kept, SpoolframeGst included.
    #[cfg(feature = "clapper")]
    #[test]
    fn the_engine_is_clapper_until_the_file_names_one() {
        use crate::playback_backend::Engine;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        let unset = Settings::at(&path).engine().unwrap();
        std::fs::write(&path, "[playback]\nengine=spoolframe-gst\n").unwrap();
        let named = Settings::at(&path).engine().unwrap();
        assert_eq!((unset, named), (Engine::Clapper, Engine::SpoolframeGst));
    }

    /// Without Clapper in the build, SpoolframeGst plays when the file
    /// names no engine.
    #[cfg(not(feature = "clapper"))]
    #[test]
    fn the_engine_is_spoolframe_gst_until_the_file_names_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        let unset = Settings::at(&path).engine().unwrap();
        assert_eq!(unset, crate::playback_backend::Engine::SpoolframeGst);
    }

    /// An engine this build lacks fails the start with its name, rather
    /// than playing through another one.
    #[test]
    fn an_engine_this_build_lacks_is_not_masked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[playback]\nengine=vlc\n").unwrap();
        assert!(Settings::at(&path).engine().is_err());
    }

    /// An engine that could not be kept says so, and the one kept before
    /// stays: Settings does not show a choice the next start will not read.
    #[cfg(any(feature = "clapper", feature = "mpv"))]
    #[test]
    fn an_engine_that_could_not_be_kept_is_not_taken() {
        use crate::playback_backend::Engine;
        let dir = tempfile::tempdir().unwrap();
        // A file where the settings' folder would be: nothing is written.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        let mut settings = Settings::at(&blocked.join("settings.ini"));
        let before = settings.engine().unwrap();
        let other = *Engine::ALL.iter().find(|e| **e != before).unwrap();
        let kept = settings.set_engine(other);
        assert_eq!((kept.is_err(), settings.engine().unwrap()), (true, before));
    }

    /// The engine chosen in Settings is the one the next start reads.
    #[cfg(feature = "clapper")]
    #[test]
    fn a_chosen_engine_is_kept_for_the_next_start() {
        use crate::playback_backend::Engine;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        Settings::at(&path).set_engine(Engine::Clapper).unwrap();
        let chosen = Settings::at(&path).engine().unwrap();
        Settings::at(&path)
            .set_engine(Engine::SpoolframeGst)
            .unwrap();
        let back = Settings::at(&path).engine().unwrap();
        assert_eq!((chosen, back), (Engine::Clapper, Engine::SpoolframeGst));
    }

    #[cfg(feature = "clapper")]
    #[test]
    fn clapper_is_the_engine_where_the_file_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[playback]\nengine=clapper\n").unwrap();
        assert_eq!(
            Settings::at(&path).engine().unwrap(),
            crate::playback_backend::Engine::Clapper
        );
    }

    #[cfg(feature = "mpv")]
    #[test]
    fn mpv_is_the_engine_where_the_file_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[playback]\nengine=mpv\n").unwrap();
        assert_eq!(
            Settings::at(&path).engine().unwrap(),
            crate::playback_backend::Engine::Mpv
        );
    }

    /// A value out of range (edited by hand) reads as the default.
    #[test]
    fn a_page_size_out_of_range_reads_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[library]\npage-size=5000\ntexture-cache-mib=1\n").unwrap();
        let settings = Settings::at(&path);
        assert_eq!(
            (settings.page_size(), settings.texture_cache_mib()),
            (100, 192)
        );
    }

    /// Relays are used unless the user turned them off, and turning them
    /// off is kept for the next start (P6-03).
    #[test]
    fn relays_are_on_until_turned_off_and_stay_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        let mut settings = Settings::at(&path);
        assert!(settings.use_relays());
        settings.set_use_relays(false);
        assert!(!Settings::at(&path).use_relays());
    }

    /// The profile shown last is kept for the next start, which may have
    /// no server to ask (PX-60).
    #[test]
    fn the_profile_shown_last_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        let alice = Holder {
            server: "k5d2".into(),
            user_id: "u-alice".into(),
            username: "alice".into(),
        };
        Settings::at(&path).set_download_profile(&alice);
        assert_eq!(Settings::at(&path).download_profile(), Some(alice));
    }

    /// Playback starts at Original until the user prefers another quality,
    /// which is kept for the next start; saving it drops the bitrate limit
    /// the old Quality limit row kept.
    #[test]
    fn playback_starts_at_original_until_another_quality_is_preferred() {
        use spoolframe_client_sdk::PlaybackQuality;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(&path, "[streaming]\nmax-bitrate=8000000\n").unwrap();
        let mut settings = Settings::at(&path);
        assert_eq!(settings.preferred_quality(), PlaybackQuality::Original);
        settings.set_preferred_quality(PlaybackQuality::Bitrate(8_000_000));
        assert_eq!(
            (
                Settings::at(&path).preferred_quality(),
                std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("max-bitrate")
            ),
            (PlaybackQuality::Bitrate(8_000_000), false)
        );
    }

    /// Telemetry stays off until turned on, and what was set is kept.
    #[test]
    fn telemetry_set_is_kept_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        assert!(!Settings::at(&path).telemetry().enabled);
        let config = TelemetryConfig {
            enabled: true,
            endpoint: "https://otlp.example".into(),
            logs: true,
            sample_ratio: 1.0,
            ..TelemetryConfig::default()
        };
        Settings::at(&path).set_telemetry(&config).unwrap();
        assert_eq!(Settings::at(&path).telemetry(), config);
    }

    /// A file edited to send in the clear without asking reads as off.
    #[test]
    fn unusable_telemetry_settings_read_as_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(
            &path,
            "[telemetry]\nenabled=true\nendpoint=http://collector.example\n",
        )
        .unwrap();
        assert!(!Settings::at(&path).telemetry().enabled);
    }

    /// A transport this version does not have is not guessed at.
    #[test]
    fn telemetry_with_another_protocol_reads_as_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        std::fs::write(
            &path,
            "[telemetry]\nenabled=true\nprotocol=grpc\nendpoint=https://otlp.example\n",
        )
        .unwrap();
        assert!(!Settings::at(&path).telemetry().enabled);
    }

    /// Headers can hold a token: they are never in the settings file.
    #[test]
    fn the_settings_file_has_no_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.ini");
        Settings::at(&path)
            .set_telemetry(&TelemetryConfig {
                enabled: true,
                endpoint: "https://otlp.example".into(),
                ..TelemetryConfig::default()
            })
            .unwrap();
        let kept = std::fs::read_to_string(&path).unwrap().to_lowercase();
        assert!(!kept.contains("header") && !kept.contains("authorization"));
    }

    /// Spoolframe's own look until the user picks another: the system's
    /// plain Adwaita leaves the app's controls without their styling.
    #[test]
    fn with_no_theme_saved_the_app_opens_in_mocha() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Settings::at(&dir.path().join("settings.ini")).theme(),
            Theme::Mocha
        );
    }
}
