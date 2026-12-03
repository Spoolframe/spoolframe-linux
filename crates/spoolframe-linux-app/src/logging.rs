//! Where the app's log goes, chosen once at start:
//!
//! - `SPOOLFRAME_LINUX_LOG_FILE=PATH`: that file, whatever else holds.
//! - Wherever stderr goes, if it goes somewhere (a terminal, `2>run.log`,
//!   a pipe): there, as it was.
//! - Else (a launcher's `/dev/null`, or stderr already the journal's
//!   stream): the journal, no unit needed: `journalctl --user -t
//!   spoolframe-linux`.
//! - Else (no journal: a system without systemd): `spoolframe-linux.log`
//!   in the app's state directory ([`paths::state_dir`]).
//!
//! The log is not the app's alone: panics, GLib's and GStreamer's warnings
//! go to stderr itself. So for the journal and for a file, stderr is
//! pointed there too: at a stream of the journal's under the same name,
//! or at the file. A log file grows across runs, appended to; at start,
//! one past [`KEEP_BYTES`] is moved to `.1` (a second launch, which hands
//! itself to the first, only adds a few lines).
//!
//! The file and the journal's stream are opened before the app confines
//! itself (see [`crate::sandbox`]) and stay usable after. The journal's
//! socket for the app's own entries is found by its path at each send;
//! Landlock cannot refuse that today.

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal as _, Write as _};
use std::os::fd::{AsFd, AsRawFd as _, OwnedFd};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use spoolframe_linux_core::paths;
use tracing_subscriber::Layer as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::telemetry;

/// The journal's name for the app (`journalctl -t`), and its log file's.
const IDENTIFIER: &str = "spoolframe-linux";

/// Set to a path, the log goes to that file, whatever else holds.
const FILE_VAR: &str = "SPOOLFRAME_LINUX_LOG_FILE";

/// A log file past this at start is moved to `.1`.
const KEEP_BYTES: u64 = 10 << 20;

/// Where the journal takes streams (systemd-journald.service(8)).
const JOURNAL_STREAMS: &str = "/run/systemd/journal/stdout";

/// Where the log goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sink {
    Stderr,
    Journal,
    File(PathBuf),
}

/// Where stderr goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stderr {
    /// A terminal, a file, a pipe: somewhere someone reads.
    Somewhere,
    /// `/dev/null`, or closed.
    Nowhere,
    /// The journal's stream for this process (`JOURNAL_STREAM`).
    Journal,
}

/// Where the log goes: the file `forced` names ([`FILE_VAR`]); else where
/// stderr goes, if it goes somewhere; else the journal, if `journal` opens
/// it; else a file in `state_dir`; else stderr after all. `journal` is
/// asked only when it is needed.
fn choose(
    forced: Option<PathBuf>,
    stderr: Stderr,
    journal: impl FnOnce() -> bool,
    state_dir: Option<&Path>,
) -> Sink {
    match (forced, stderr) {
        (Some(path), _) => Sink::File(path),
        (None, Stderr::Somewhere) => Sink::Stderr,
        (None, _) if journal() => Sink::Journal,
        // Stderr is the journal's stream: there, without the fields.
        (None, Stderr::Journal) => Sink::Stderr,
        (None, Stderr::Nowhere) => match state_dir {
            Some(dir) => Sink::File(dir.join(format!("{IDENTIFIER}.log"))),
            None => Sink::Stderr,
        },
    }
}

/// Where this process's stderr goes; closed is nowhere.
fn stderr() -> Stderr {
    let meta = std::io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| File::from(fd).metadata());
    match meta {
        Ok(meta) => classify(
            &meta,
            std::env::var("JOURNAL_STREAM").ok().as_deref(),
            std::fs::metadata("/dev/null").ok().as_ref(),
        ),
        Err(_) => Stderr::Nowhere,
    }
}

/// Where a stream of `meta` goes, given `JOURNAL_STREAM` ("device:inode",
/// systemd.exec(5)) and `/dev/null`'s metadata.
fn classify(
    meta: &std::fs::Metadata,
    journal_stream: Option<&str>,
    null: Option<&std::fs::Metadata>,
) -> Stderr {
    if journal_stream == Some(&format!("{}:{}", meta.dev(), meta.ino())) {
        Stderr::Journal
    } else if null
        .is_some_and(|null| meta.file_type().is_char_device() && meta.rdev() == null.rdev())
    {
        Stderr::Nowhere
    } else {
        Stderr::Somewhere
    }
}

/// The log file at `path`, appended to. A regular file past `keep` bytes
/// is moved to `.1` first; anything else there (a FIFO, a device) is
/// opened as it is.
fn open_log(path: &Path, keep: u64) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > keep) {
        let mut kept = path.as_os_str().to_owned();
        kept.push(".1");
        std::fs::rename(path, kept)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// A stream into the journal, its lines under [`IDENTIFIER`] at warning
/// (what reaches stderr unasked: panics, GLib's and GStreamer's warnings).
fn journal_stream() -> std::io::Result<UnixStream> {
    let mut stream = UnixStream::connect(JOURNAL_STREAMS)?;
    stream.shutdown(std::net::Shutdown::Read)?;
    // Identifier, unit, priority, level prefix, then no syslog, kmsg or
    // console copies (systemd's stream protocol).
    write!(stream, "{IDENTIFIER}\n\n4\n0\n0\n0\n0\n")?;
    Ok(stream)
}

/// Points this process's stderr at `to`.
fn redirect_stderr(to: impl AsFd) -> std::io::Result<()> {
    // SAFETY: dup2 on two descriptors this process holds; fd 2 is
    // replaced atomically, and `to` stays open for its owner.
    if unsafe { libc::dup2(to.as_fd().as_raw_fd(), libc::STDERR_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The journal's layer for the app's own entries, if there is a journal.
fn journal_layer() -> Option<tracing_journald::Layer> {
    tracing_journald::layer()
        .ok()
        .map(|layer| layer.with_syslog_identifier(IDENTIFIER.to_owned()))
}

/// Starts logging what `directives` (an `EnvFilter`'s) keep, and says where
/// it goes. The subscriber also holds telemetry's slot, empty (see
/// [`crate::telemetry`]); `directives` are the local log's alone, and the
/// handle fills the slot.
pub(crate) fn init(directives: &str) -> (Sink, telemetry::Handle) {
    let forced = std::env::var_os(FILE_VAR)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let stderr = stderr();
    let mut journal = None;
    let mut sink = choose(
        forced,
        stderr,
        || {
            journal = journal_layer();
            journal.is_some()
        },
        paths::state_dir().as_deref(),
    );
    // Said once the log goes somewhere.
    let mut failed: Vec<String> = Vec::new();
    if let Sink::File(path) = &sink {
        match open_log(path, KEEP_BYTES).and_then(|file| redirect_stderr(OwnedFd::from(file))) {
            Ok(()) => {}
            Err(e) => {
                failed.push(format!("no log file at {}: {e}", path.display()));
                // The journal before a stderr that goes nowhere.
                journal =
                    journal.or_else(|| (stderr != Stderr::Somewhere).then(journal_layer).flatten());
                sink = if journal.is_some() {
                    Sink::Journal
                } else {
                    Sink::Stderr
                };
            }
        }
    }
    if sink == Sink::Journal
        && let Err(e) = journal_stream().and_then(redirect_stderr)
    {
        failed.push(format!("stderr not sent to the journal: {e}"));
    }
    let layer = match journal {
        Some(journal) if sink == Sink::Journal => journal.boxed(),
        // stderr, not fmt's default stdout: `--self-check` reports there.
        // Colours only for a terminal: a file or a pipe gets plain text.
        _ => tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(std::io::stderr().is_terminal())
            .boxed(),
    };
    let (subscriber, telemetry) = telemetry::subscriber(layer, directives);
    subscriber.init();
    for why in failed {
        tracing::warn!("{why}");
    }
    (sink, telemetry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt as _;

    /// A state directory.
    fn state() -> Option<&'static Path> {
        Some(Path::new("/s"))
    }

    /// A file asked for wins over stderr and the journal.
    #[test]
    fn a_log_file_asked_for_is_used_whatever_else_holds() {
        assert_eq!(
            choose(
                Some("/tmp/sf.log".into()),
                Stderr::Somewhere,
                || true,
                state()
            ),
            Sink::File("/tmp/sf.log".into())
        );
    }

    /// Stderr that goes somewhere (a terminal, `2>run.log`, a pipe) keeps
    /// the log, and the journal is not opened.
    #[test]
    fn stderr_that_goes_somewhere_keeps_the_log() {
        let asked = std::cell::Cell::new(false);
        let sink = choose(
            None,
            Stderr::Somewhere,
            || asked.replace(true) || true,
            state(),
        );
        assert_eq!((sink, asked.get()), (Sink::Stderr, false));
    }

    /// Started from the desktop, stderr on `/dev/null`: the journal.
    #[test]
    fn with_stderr_going_nowhere_the_log_goes_to_the_journal() {
        assert_eq!(
            choose(None, Stderr::Nowhere, || true, state()),
            Sink::Journal
        );
    }

    /// Stderr already the journal's stream: the journal's own entries.
    #[test]
    fn stderr_that_is_the_journal_s_stream_gives_way_to_the_journal() {
        assert_eq!(
            choose(None, Stderr::Journal, || true, state()),
            Sink::Journal
        );
    }

    /// No journal, stderr going nowhere: a file in the state directory.
    #[test]
    fn without_a_journal_the_log_goes_to_the_state_directory() {
        assert_eq!(
            choose(None, Stderr::Nowhere, || false, state()),
            Sink::File("/s/spoolframe-linux.log".into())
        );
    }

    /// `/dev/null` is going nowhere; a file (`2>run.log`) is somewhere.
    #[test]
    fn dev_null_is_told_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let null = std::fs::metadata("/dev/null").unwrap();
        let file = File::create(dir.path().join("err"))
            .unwrap()
            .metadata()
            .unwrap();
        assert_eq!(
            (
                classify(&null, None, Some(&null)),
                classify(&file, None, Some(&null))
            ),
            (Stderr::Nowhere, Stderr::Somewhere)
        );
    }

    /// A stream `JOURNAL_STREAM` names is the journal's.
    #[test]
    fn the_stream_journal_stream_names_is_the_journal_s() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("err"))
            .unwrap()
            .metadata()
            .unwrap();
        let stream = format!("{}:{}", file.dev(), file.ino());
        assert_eq!(classify(&file, Some(&stream), None), Stderr::Journal);
    }

    /// A second launch (handing itself to the first) adds to the log the
    /// running app writes, never moves it away.
    #[test]
    fn a_small_log_is_added_to() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spoolframe-linux.log");
        std::fs::write(&path, "running app\n").unwrap();
        let mut file = open_log(&path, 1024).unwrap();
        file.write_all(b"second launch\n").unwrap();
        assert_eq!(
            (
                std::fs::read_to_string(&path).unwrap(),
                dir.path().join("spoolframe-linux.log.1").exists()
            ),
            ("running app\nsecond launch\n".to_owned(), false)
        );
    }

    /// A log past the limit at start is kept as `.1`; this run's starts
    /// empty.
    #[test]
    fn a_big_log_is_kept_as_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spoolframe-linux.log");
        std::fs::write(&path, "last runs\n").unwrap();
        drop(open_log(&path, 4).unwrap());
        let kept = std::fs::read_to_string(dir.path().join("spoolframe-linux.log.1")).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert_eq!((kept.as_str(), now.as_str()), ("last runs\n", ""));
    }

    /// A FIFO asked for is written to, not moved away.
    #[test]
    fn a_fifo_is_not_moved_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // A reader, so opening it to write does not wait.
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        drop(open_log(&path, 0).unwrap());
        let still = std::fs::metadata(&path).unwrap().file_type().is_fifo();
        assert_eq!((still, dir.path().join("pipe.1").exists()), (true, false));
    }
}
