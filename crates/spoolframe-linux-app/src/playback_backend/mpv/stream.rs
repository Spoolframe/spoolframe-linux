//! `spoolframe://` for mpv: a stream protocol (stream_cb.h) that reads a
//! reader published by the backend (`gst_common::source::Published`,
//! whose table and URIs both engines share).
//!
//! mpv's demuxer thread calls these callbacks. A read waits on the reader
//! and may wait on the server; mpv's `cancel_fn`, from another thread when
//! a load is stopped or replaced, flushes the reader, which ends any read
//! waiting and every one after. What the reader says in place of bytes (a
//! buffering's progress, the server's notice, a failure) goes to the main
//! loop through [`Wake`] with the URI it is about: mpv itself only sees a
//! failed read, which it takes as the end of the stream.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spoolframe_client_sdk::SdkError;
use spoolframe_linux_core::reader::{ByteSource, ReadError};

use super::ffi;
use crate::playback_backend::SourceNotice;
use crate::playback_backend::gst_common::source;

pub const PROTOCOL: &CStr = c"spoolframe";

/// What a reader said, other than bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum ReaderNote {
    /// How far it has read ahead through an underrun.
    Buffering(u8),
    /// The server's notice: the playback goes on otherwise.
    Notice(SourceNotice),
    /// The read failed.
    Failed(String),
}

/// What wakes the main loop, from mpv's threads.
#[derive(Debug)]
pub enum Woken {
    /// Events are queued on the core.
    Events,
    /// The render context has something to draw.
    Render,
    /// The reader of `uri` said `note`.
    Reader(String, ReaderNote),
}

/// The main loop's end of mpv's callbacks: shared by the core's wakeup,
/// the render context's update callback and every stream. Kept alive until
/// the core is destroyed.
pub struct Wake {
    send: tokio::sync::mpsc::UnboundedSender<Woken>,
    events: AtomicBool,
    render: AtomicBool,
    /// What failed reads said (a notice, a failure): mpv takes a failed
    /// read as the stream's end, and the main loop must know why first.
    failed_reads: std::sync::Mutex<Vec<(String, ReaderNote)>>,
}

impl Wake {
    pub fn new(send: tokio::sync::mpsc::UnboundedSender<Woken>) -> Self {
        Self {
            send,
            events: AtomicBool::new(false),
            render: AtomicBool::new(false),
            failed_reads: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The main loop is about to take every queued event: a wakeup after
    /// this wakes it again.
    pub fn taking_events(&self) {
        self.events.store(false, Ordering::SeqCst);
    }

    pub fn taking_render(&self) {
        self.render.store(false, Ordering::SeqCst);
    }

    fn reader(&self, uri: &str, note: ReaderNote) {
        if !matches!(note, ReaderNote::Buffering(_)) {
            // Kept where the main loop finds it before mpv's end of the
            // stream, which may already be queued ahead of this wakeup.
            self.failed_reads
                .lock()
                .unwrap()
                .push((uri.to_owned(), note.clone()));
        }
        let _ = self.send.send(Woken::Reader(uri.to_owned(), note));
    }

    /// The failed reads' notes not yet taken, oldest first.
    pub fn take_failed_reads(&self) -> Vec<(String, ReaderNote)> {
        std::mem::take(&mut *self.failed_reads.lock().unwrap())
    }
}

/// mpv's wakeup callback: `data` is a [`Wake`].
pub unsafe extern "C" fn wake_events(data: *mut c_void) {
    // SAFETY: the backend passes its Wake, alive until the core is gone.
    let wake = unsafe { &*(data as *const Wake) };
    if !wake.events.swap(true, Ordering::SeqCst) {
        let _ = wake.send.send(Woken::Events);
    }
}

/// The render context's update callback: `data` is a [`Wake`].
pub unsafe extern "C" fn wake_render(data: *mut c_void) {
    // SAFETY: as for `wake_events`.
    let wake = unsafe { &*(data as *const Wake) };
    if !wake.render.swap(true, Ordering::SeqCst) {
        let _ = wake.send.send(Woken::Render);
    }
}

/// Registers the protocol on `core`; `wake` hears its readers.
///
/// # Safety
/// `core` is a live handle, and `wake` stays valid until it is destroyed.
pub unsafe fn register(core: *mut ffi::mpv_handle, wake: *const Wake) -> anyhow::Result<()> {
    // SAFETY: the caller's; the open callback reads `wake` only while the
    // core lives.
    let code = unsafe {
        ffi::mpv_stream_cb_add_ro(core, PROTOCOL.as_ptr(), wake.cast_mut().cast(), Some(open))
    };
    if code < 0 {
        anyhow::bail!(
            "mpv: the spoolframe protocol: {}",
            super::core::error_string(code)
        );
    }
    Ok(())
}

/// One open stream: its reader and where mpv reads.
struct Stream {
    uri: String,
    reader: Arc<dyn ByteSource>,
    position: AtomicU64,
    wake: *const Wake,
}

impl Stream {
    fn wake(&self) -> &Wake {
        // SAFETY: the Wake outlives the core, and so every stream.
        unsafe { &*self.wake }
    }
}

/// What a failed read is, for the main loop: the server's notices as the
/// GStreamer source tells them apart (`source::imp::fill`).
pub fn note_of(error: &SdkError) -> ReaderNote {
    match SourceNotice::of(error) {
        Some(notice) => ReaderNote::Notice(notice),
        None => ReaderNote::Failed(error.to_string()),
    }
}

unsafe extern "C" fn open(
    user_data: *mut c_void,
    uri: *mut c_char,
    info: *mut ffi::mpv_stream_cb_info,
) -> c_int {
    // SAFETY: mpv passes the URI it opens and an info to fill, both valid
    // for this call.
    let (uri, info) = unsafe { (CStr::from_ptr(uri).to_string_lossy(), &mut *info) };
    let Some(reader) = source::find(&uri) else {
        tracing::debug!(%uri, "mpv opened a reader that is not published");
        return ffi::MPV_ERROR_LOADING_FAILED;
    };
    let stream = Box::new(Stream {
        uri: uri.into_owned(),
        reader,
        position: AtomicU64::new(0),
        wake: user_data as *const Wake,
    });
    info.cookie = Box::into_raw(stream).cast();
    info.read_fn = Some(read);
    info.seek_fn = Some(seek);
    info.size_fn = Some(size);
    info.close_fn = Some(close);
    info.cancel_fn = Some(cancel);
    0
}

/// # Safety
/// `cookie` is a [`Stream`] that `open` made and `close` has not freed.
unsafe fn stream<'a>(cookie: *mut c_void) -> &'a Stream {
    // SAFETY: the caller's.
    unsafe { &*(cookie as *const Stream) }
}

unsafe extern "C" fn read(cookie: *mut c_void, buf: *mut c_char, nbytes: u64) -> i64 {
    // SAFETY: mpv passes the cookie `open` set.
    let stream = unsafe { stream(cookie) };
    let at = stream.position.load(Ordering::SeqCst);
    let mut buffering = |percent: u8| {
        stream
            .wake()
            .reader(&stream.uri, ReaderNote::Buffering(percent))
    };
    match stream.reader.read_reporting(at, nbytes, &mut buffering) {
        Ok(bytes) => {
            let n = bytes
                .len()
                .min(usize::try_from(nbytes).unwrap_or(usize::MAX));
            // SAFETY: mpv's buffer holds `nbytes`, and `n` is no more.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast(), n) };
            stream.position.fetch_add(n as u64, Ordering::SeqCst);
            n as i64
        }
        Err(ReadError::Flushing) => -1,
        Err(ReadError::Backend(error)) => {
            stream.wake().reader(&stream.uri, note_of(&error));
            -1
        }
    }
}

/// A reader of a known size seeks; a converted encode's (no size) reads
/// in order only, which mpv learns from its first seek, to 0, failing.
unsafe extern "C" fn seek(cookie: *mut c_void, offset: i64) -> i64 {
    // SAFETY: as for `read`.
    let stream = unsafe { stream(cookie) };
    match (stream.reader.size(), u64::try_from(offset)) {
        (Some(_), Ok(to)) => {
            stream.position.store(to, Ordering::SeqCst);
            offset
        }
        (Some(_), Err(_)) => i64::from(ffi::MPV_ERROR_GENERIC),
        (None, _) => i64::from(ffi::MPV_ERROR_UNSUPPORTED),
    }
}

unsafe extern "C" fn size(cookie: *mut c_void) -> i64 {
    // SAFETY: as for `read`.
    let stream = unsafe { stream(cookie) };
    stream
        .reader
        .size()
        .and_then(|s| i64::try_from(s).ok())
        .unwrap_or(i64::from(ffi::MPV_ERROR_UNSUPPORTED))
}

/// From another thread, never blocking: ends the read waiting and every
/// one after, as GStreamer's `unlock` does for the source.
unsafe extern "C" fn cancel(cookie: *mut c_void) {
    // SAFETY: as for `read`; the reader is Sync.
    let stream = unsafe { stream(cookie) };
    stream.reader.set_flushing(true);
}

unsafe extern "C" fn close(cookie: *mut c_void) {
    // SAFETY: `open` boxed it; mpv calls this once, last.
    drop(unsafe { Box::from_raw(cookie as *mut Stream) });
}

/// Readers for the engine's tests: the bytes of a file, read as the
/// server's would be, and failing or waiting on cue.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    use spoolframe_client_sdk::SdkError;
    use spoolframe_linux_core::reader::{ByteSource, ReadError, Status};

    #[derive(Default)]
    pub struct TestSource {
        pub bytes: Vec<u8>,
        /// Whether its size is known: a direct play's, not a converted
        /// encode's.
        pub sized: bool,
        /// A read reaching this offset fails with the error made.
        pub fail_at: Option<(u64, fn() -> SdkError)>,
        /// Every read waits, as on a server that sends nothing, until
        /// flushed.
        pub stalls: bool,
        pub flushing: Mutex<bool>,
        pub flushed: Condvar,
        /// A read has begun.
        pub entered: AtomicBool,
    }

    impl TestSource {
        pub fn flushing(&self) -> bool {
            *self.flushing.lock().unwrap()
        }
    }

    /// One the test keeps a hold of too.
    pub struct Shared(pub Arc<TestSource>);

    impl ByteSource for Shared {
        fn read_reporting(
            &self,
            offset: u64,
            length: u64,
            _buffering: &mut dyn FnMut(u8),
        ) -> Result<Vec<u8>, ReadError> {
            let source = &self.0;
            source.entered.store(true, Ordering::SeqCst);
            let mut flushing = source.flushing.lock().unwrap();
            if source.stalls {
                while !*flushing {
                    flushing = source.flushed.wait(flushing).unwrap();
                }
            }
            if *flushing {
                return Err(ReadError::Flushing);
            }
            if let Some((at, error)) = source.fail_at
                && offset + length >= at
            {
                return Err(ReadError::Backend(error()));
            }
            let start = (offset as usize).min(source.bytes.len());
            let end = (start + length as usize).min(source.bytes.len());
            Ok(source.bytes[start..end].to_vec())
        }

        fn set_flushing(&self, flushing: bool) {
            *self.0.flushing.lock().unwrap() = flushing;
            self.0.flushed.notify_all();
        }

        fn size(&self) -> Option<u64> {
            self.0.sized.then_some(self.0.bytes.len() as u64)
        }

        fn status(&self) -> Status {
            Status {
                ready_bytes: 0,
                ready: None,
                target: None,
                in_flight: 0,
                throughput: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::testing::{Shared, TestSource};
    use super::*;
    use crate::playback_backend::gst_common::source::Published;
    use crate::playback_backend::mpv::core::Core;

    fn until(limit: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while !done() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// A stop ends a read waiting on a server that sends nothing, through
    /// mpv's cancel callback alone: the reader is never retired here.
    #[test]
    fn mpv_cancels_a_read_waiting_on_the_server() {
        let source = Arc::new(TestSource {
            stalls: true,
            sized: true,
            bytes: vec![0; 4096],
            ..Default::default()
        });
        let published = Published::new(Shared(source.clone()));
        let core = Core::create().unwrap();
        core.set_option("vo", "null").unwrap();
        core.set_option("ao", "null").unwrap();
        core.initialize().unwrap();
        let (send, _receive) = tokio::sync::mpsc::unbounded_channel();
        let wake = Arc::new(Wake::new(send));
        // SAFETY: `wake` outlives the core, dropped first below.
        unsafe { register(core.raw(), Arc::as_ptr(&wake)).unwrap() };
        core.command_async(0, &["loadfile", &published.uri()])
            .unwrap();
        assert!(
            until(Duration::from_secs(10), || source
                .entered
                .load(Ordering::SeqCst)),
            "mpv never read"
        );
        core.command_async(0, &["stop"]).unwrap();
        let cancelled = until(Duration::from_secs(10), || source.flushing());
        // Uncancelled, the read would hold the core's end forever.
        Shared(source.clone()).set_flushing(true);
        drop(core);
        drop(wake);
        assert!(cancelled, "the read waiting was never cancelled");
    }

    #[test]
    fn the_servers_notices_are_told_apart_from_a_failure() {
        assert_eq!(
            [
                note_of(&SdkError::PlaybackStopped),
                note_of(&SdkError::SignInRequired),
                note_of(&SdkError::PlaybackResumed {
                    at: Duration::from_secs(7)
                }),
                note_of(&SdkError::Replanned),
                note_of(&SdkError::Unreachable("s: not back within 10s".into())),
            ],
            [
                ReaderNote::Notice(SourceNotice::Stopped),
                ReaderNote::Notice(SourceNotice::SignedOut),
                ReaderNote::Notice(SourceNotice::Resumed(Duration::from_secs(7))),
                ReaderNote::Notice(SourceNotice::Replanned),
                ReaderNote::Notice(SourceNotice::Unreachable),
            ]
        );
    }
}
