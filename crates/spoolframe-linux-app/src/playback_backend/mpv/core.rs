//! A libmpv core, through [`super::ffi`]: its calls with Rust types, and
//! its events and property values copied out of mpv's memory.
//!
//! The main thread renders mpv's picture ([`super::render`]), and render.h
//! forbids a render thread from waiting on the core: the backend therefore
//! uses only the asynchronous calls once a render context exists, and reads
//! properties by observing them. The synchronous ones here are for a core
//! without one (setting options before it starts, the decoders' probe),
//! or for a thread that does not render (the teardown's stop).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::Arc;

use super::ffi;

/// mpv's words for an error code.
pub fn error_string(code: c_int) -> String {
    // SAFETY: mpv returns a static string for any code.
    unsafe { CStr::from_ptr(ffi::mpv_error_string(code)) }
        .to_string_lossy()
        .into_owned()
}

fn check(code: c_int, what: &str) -> anyhow::Result<()> {
    if code >= 0 {
        Ok(())
    } else {
        Err(anyhow::anyhow!("mpv: {what}: {}", error_string(code)))
    }
}

fn cstring(s: &str) -> CString {
    // A NUL can only come from a path or a name the app made; cut there.
    CString::new(s.split('\0').next().unwrap_or_default()).expect("no NUL left")
}

/// A property's value, or a command's result, as mpv's node had it.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    None,
    Str(String),
    Flag(bool),
    Int(i64),
    Double(f64),
    Array(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Self::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Double(d) if d.fract() == 0.0 => Some(*d as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Double(d) => Some(*d),
            Self::Int(n) => Some(*n as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Flag(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> &[Value] {
        match self {
            Self::Array(values) => values,
            _ => &[],
        }
    }

    /// A copy of `node`.
    ///
    /// # Safety
    /// `node` points to a valid mpv_node for the duration of the call.
    unsafe fn from_node(node: *const ffi::mpv_node) -> Self {
        // SAFETY: the caller's; each arm reads the union member the format
        // names, and lists hold `num` values (and keys, for a map).
        unsafe {
            let node = &*node;
            match node.format {
                ffi::MPV_FORMAT_STRING => Self::Str(string(node.u.string)),
                ffi::MPV_FORMAT_FLAG => Self::Flag(node.u.flag != 0),
                ffi::MPV_FORMAT_INT64 => Self::Int(node.u.int64),
                ffi::MPV_FORMAT_DOUBLE => Self::Double(node.u.double_),
                ffi::MPV_FORMAT_NODE_ARRAY | ffi::MPV_FORMAT_NODE_MAP => {
                    let list = &*node.u.list;
                    let count = usize::try_from(list.num).unwrap_or(0);
                    let values = (0..count).map(|i| Self::from_node(list.values.add(i)));
                    if node.format == ffi::MPV_FORMAT_NODE_ARRAY {
                        Self::Array(values.collect())
                    } else {
                        let keys = (0..count).map(|i| string(*list.keys.add(i)));
                        Self::Map(keys.zip(values).collect())
                    }
                }
                _ => Self::None,
            }
        }
    }

    /// A copy of a value mpv gives as `format` at `data`.
    ///
    /// # Safety
    /// `data` points to a value of `format`, as an event's property does.
    unsafe fn from_data(format: ffi::mpv_format, data: *const c_void) -> Self {
        if data.is_null() {
            return Self::None;
        }
        // SAFETY: the caller's: mpv's property data is of its format.
        unsafe {
            match format {
                ffi::MPV_FORMAT_STRING => Self::Str(string(*(data as *const *const c_char))),
                ffi::MPV_FORMAT_FLAG => Self::Flag(*(data as *const c_int) != 0),
                ffi::MPV_FORMAT_INT64 => Self::Int(*(data as *const i64)),
                ffi::MPV_FORMAT_DOUBLE => Self::Double(*(data as *const f64)),
                ffi::MPV_FORMAT_NODE => Self::from_node(data as *const ffi::mpv_node),
                _ => Self::None,
            }
        }
    }
}

/// # Safety
/// `s` is null or a NUL-terminated string.
unsafe fn string(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: the caller's.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

/// What a core tells, copied out of mpv's event.
#[derive(Debug, Clone)]
pub enum Event {
    Shutdown,
    Log {
        prefix: String,
        level: String,
        text: String,
    },
    CommandReply {
        userdata: u64,
        error: c_int,
        result: Value,
    },
    PropertyReply {
        userdata: u64,
        error: c_int,
        value: Value,
    },
    /// mpv's answer to a [`Core::set_async`].
    SetReply {
        userdata: u64,
        error: c_int,
    },
    StartFile {
        entry: i64,
    },
    EndFile {
        entry: i64,
        reason: ffi::mpv_end_file_reason,
        error: c_int,
    },
    FileLoaded,
    PlaybackRestart,
    /// mpv's queue was full, and events were dropped: which, it does not
    /// say (replies and property changes are never among them).
    QueueOverflow,
    Property {
        userdata: u64,
        value: Value,
    },
    Other,
}

/// A value to set a property to.
pub enum Set<'a> {
    Flag(bool),
    Double(f64),
    Str(&'a str),
}

/// An mpv core and its one client handle. libmpv's client API may be
/// called from any thread; its events are taken through [`Events`] alone.
pub struct Core(NonNull<ffi::mpv_handle>);

// SAFETY: libmpv's client API is thread-safe (client.h, "Thread safety").
unsafe impl Send for Core {}
// SAFETY: as above, for every call through `&Core`. The one that is not
// (mpv_wait_event, whose event the next call frees) is not one of them:
// it is [`Events::next`], through the one `&mut Events` of the core.
unsafe impl Sync for Core {}

/// The taker of a core's events: one per core ([`Core::share`]), and
/// `&mut` to take one, so no two callers wait on the handle at once and
/// none frees an event another is still copying.
pub struct Events(Arc<Core>);

impl Core {
    /// A new core, not yet started: options are set, then
    /// [`Core::initialize`]. libmpv refuses any LC_NUMERIC but "C": the
    /// app sets it as it starts (`set_locale` in main), and a core never
    /// changes the process's locale, which other threads read.
    pub fn create() -> anyhow::Result<Self> {
        numbers_in_c()?;
        // SAFETY: takes nothing; null on failure.
        let handle = unsafe { ffi::mpv_create() };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| anyhow::anyhow!("mpv: the core could not be created"))
    }

    pub fn raw(&self) -> *mut ffi::mpv_handle {
        self.0.as_ptr()
    }

    pub fn set_option(&self, name: &str, value: &str) -> anyhow::Result<()> {
        let (n, v) = (cstring(name), cstring(value));
        // SAFETY: a live handle and two C strings mpv copies.
        let code = unsafe { ffi::mpv_set_option_string(self.raw(), n.as_ptr(), v.as_ptr()) };
        check(code, &format!("option {name}={value}"))
    }

    pub fn initialize(&self) -> anyhow::Result<()> {
        // SAFETY: a live handle, not yet started.
        check(unsafe { ffi::mpv_initialize(self.raw()) }, "start")
    }

    /// Runs `args` on the core, waiting for it: only off the thread that
    /// renders (see the module docs).
    pub fn command(&self, args: &[&str]) -> anyhow::Result<()> {
        let owned: Vec<CString> = args.iter().map(|a| cstring(a)).collect();
        let mut pointers: Vec<*const c_char> = owned.iter().map(|a| a.as_ptr()).collect();
        pointers.push(std::ptr::null());
        // SAFETY: a NULL-terminated array of C strings that outlive the
        // call.
        let code = unsafe { ffi::mpv_command(self.raw(), pointers.as_mut_ptr()) };
        check(code, args.first().unwrap_or(&"command"))
    }

    /// Runs `args` on the core; its reply comes as an event with
    /// `userdata`.
    pub fn command_async(&self, userdata: u64, args: &[&str]) -> anyhow::Result<()> {
        let owned: Vec<CString> = args.iter().map(|a| cstring(a)).collect();
        let mut pointers: Vec<*const c_char> = owned.iter().map(|a| a.as_ptr()).collect();
        pointers.push(std::ptr::null());
        // SAFETY: a NULL-terminated array of C strings mpv copies before
        // returning.
        let code = unsafe { ffi::mpv_command_async(self.raw(), userdata, pointers.as_mut_ptr()) };
        check(code, args.first().unwrap_or(&"command"))
    }

    /// Sets `name`; mpv's answer comes as an event with `userdata`.
    pub fn set_async(&self, userdata: u64, name: &str, value: Set<'_>) -> anyhow::Result<()> {
        let n = cstring(name);
        let code = match value {
            Set::Flag(flag) => {
                let mut flag = c_int::from(flag);
                // SAFETY: mpv copies the value before returning.
                unsafe {
                    ffi::mpv_set_property_async(
                        self.raw(),
                        userdata,
                        n.as_ptr(),
                        ffi::MPV_FORMAT_FLAG,
                        (&raw mut flag).cast(),
                    )
                }
            }
            Set::Double(mut value) => {
                // SAFETY: as above.
                unsafe {
                    ffi::mpv_set_property_async(
                        self.raw(),
                        userdata,
                        n.as_ptr(),
                        ffi::MPV_FORMAT_DOUBLE,
                        (&raw mut value).cast(),
                    )
                }
            }
            Set::Str(s) => {
                let s = cstring(s);
                let mut pointer = s.as_ptr();
                // SAFETY: as above.
                unsafe {
                    ffi::mpv_set_property_async(
                        self.raw(),
                        userdata,
                        n.as_ptr(),
                        ffi::MPV_FORMAT_STRING,
                        (&raw mut pointer).cast(),
                    )
                }
            }
        };
        check(code, &format!("set {name}"))
    }

    /// Asks for `name`; the answer comes as an event with `userdata`.
    pub fn get_async(&self, userdata: u64, name: &str) -> anyhow::Result<()> {
        let n = cstring(name);
        // SAFETY: a C string mpv copies.
        let code = unsafe {
            ffi::mpv_get_property_async(self.raw(), userdata, n.as_ptr(), ffi::MPV_FORMAT_NODE)
        };
        check(code, &format!("get {name}"))
    }

    pub fn observe(
        &self,
        userdata: u64,
        name: &str,
        format: ffi::mpv_format,
    ) -> anyhow::Result<()> {
        let n = cstring(name);
        // SAFETY: a C string mpv copies.
        let code = unsafe { ffi::mpv_observe_property(self.raw(), userdata, n.as_ptr(), format) };
        check(code, &format!("observe {name}"))
    }

    /// `name` now, waiting on the core: only for a core with no render
    /// context (see the module docs).
    pub fn get(&self, name: &str) -> Option<Value> {
        let n = cstring(name);
        let mut node = std::mem::MaybeUninit::<ffi::mpv_node>::uninit();
        // SAFETY: mpv fills the node on success, and it is freed with
        // mpv's own call after it is copied.
        unsafe {
            let code = ffi::mpv_get_property(
                self.raw(),
                n.as_ptr(),
                ffi::MPV_FORMAT_NODE,
                node.as_mut_ptr().cast(),
            );
            if code < 0 {
                return None;
            }
            let value = Value::from_node(node.as_ptr());
            ffi::mpv_free_node_contents(node.as_mut_ptr());
            Some(value)
        }
    }

    pub fn request_log_messages(&self, level: &str) -> anyhow::Result<()> {
        let l = cstring(level);
        // SAFETY: a C string mpv copies.
        check(
            unsafe { ffi::mpv_request_log_messages(self.raw(), l.as_ptr()) },
            "log messages",
        )
    }

    /// The core, to be shared, and the one taker of its events.
    pub fn share(self) -> (Arc<Self>, Events) {
        let core = Arc::new(self);
        (core.clone(), Events(core))
    }

    /// Calls `callback` with `data`, on any of mpv's threads, whenever an
    /// event is queued. It must not call mpv.
    ///
    /// # Safety
    /// `data` stays valid until the core is destroyed.
    pub unsafe fn set_wakeup(
        &self,
        callback: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) {
        // SAFETY: the caller's.
        unsafe { ffi::mpv_set_wakeup_callback(self.raw(), Some(callback), data) }
    }
}

impl Events {
    pub fn core(&self) -> &Arc<Core> {
        &self.0
    }

    /// The next event, if one is queued: never waits.
    pub fn next(&mut self) -> Option<Event> {
        // SAFETY: the event and what it points to stay valid until the
        // next mpv_wait_event on this handle, which only this taker makes,
        // and only after this one's copy (`&mut self`).
        unsafe {
            let event = &*ffi::mpv_wait_event(self.0.raw(), 0.0);
            let data = event.data;
            Some(match event.event_id {
                ffi::MPV_EVENT_NONE => return None,
                ffi::MPV_EVENT_SHUTDOWN => Event::Shutdown,
                ffi::MPV_EVENT_LOG_MESSAGE => {
                    let log = &*(data as *const ffi::mpv_event_log_message);
                    Event::Log {
                        prefix: string(log.prefix),
                        level: string(log.level),
                        text: string(log.text),
                    }
                }
                ffi::MPV_EVENT_COMMAND_REPLY => Event::CommandReply {
                    userdata: event.reply_userdata,
                    error: event.error,
                    result: if data.is_null() {
                        Value::None
                    } else {
                        Value::from_node(&(*(data as *const ffi::mpv_event_command)).result)
                    },
                },
                ffi::MPV_EVENT_GET_PROPERTY_REPLY => {
                    let property = data as *const ffi::mpv_event_property;
                    Event::PropertyReply {
                        userdata: event.reply_userdata,
                        error: event.error,
                        value: if property.is_null() {
                            Value::None
                        } else {
                            Value::from_data((*property).format, (*property).data)
                        },
                    }
                }
                ffi::MPV_EVENT_SET_PROPERTY_REPLY => Event::SetReply {
                    userdata: event.reply_userdata,
                    error: event.error,
                },
                ffi::MPV_EVENT_START_FILE => Event::StartFile {
                    entry: (*(data as *const ffi::mpv_event_start_file)).playlist_entry_id,
                },
                ffi::MPV_EVENT_END_FILE => {
                    let end = &*(data as *const ffi::mpv_event_end_file);
                    Event::EndFile {
                        entry: end.playlist_entry_id,
                        reason: end.reason,
                        error: end.error,
                    }
                }
                ffi::MPV_EVENT_FILE_LOADED => Event::FileLoaded,
                ffi::MPV_EVENT_PLAYBACK_RESTART => Event::PlaybackRestart,
                ffi::MPV_EVENT_QUEUE_OVERFLOW => Event::QueueOverflow,
                ffi::MPV_EVENT_PROPERTY_CHANGE => {
                    let property = &*(data as *const ffi::mpv_event_property);
                    Event::Property {
                        userdata: event.reply_userdata,
                        value: Value::from_data(property.format, property.data),
                    }
                }
                _ => Event::Other,
            })
        }
    }
}

/// Whether the numeric locale is "C", as libmpv requires.
#[cfg(not(test))]
fn numbers_in_c() -> anyhow::Result<()> {
    // SAFETY: NULL only reads the locale's name, copied at once.
    let now = unsafe {
        let now = libc::setlocale(libc::LC_NUMERIC, std::ptr::null());
        (!now.is_null()).then(|| CStr::from_ptr(now).to_string_lossy().into_owned())
    };
    match now.as_deref() {
        Some("C") => Ok(()),
        now => anyhow::bail!("mpv: the numeric locale is {now:?}, and libmpv takes only \"C\""),
    }
}

/// Unit tests start GTK on many threads, each time setting the locale
/// from the environment, and nothing here can tell GTK not to before the
/// first: a test's core sets numbers back to "C" itself, racing those
/// threads as the app's start no longer does.
#[cfg(test)]
fn numbers_in_c() -> anyhow::Result<()> {
    // SAFETY: a static string; see above for the race, a test's alone.
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };
    Ok(())
}

impl Drop for Core {
    /// Waits for the core to quit: off the main thread (see the backend's
    /// teardown), and after its render context is freed.
    fn drop(&mut self) {
        #[cfg(test)]
        ENDED_HERE.set(ENDED_HERE.get() + 1);
        // SAFETY: the handle is not used again.
        unsafe { ffi::mpv_terminate_destroy(self.raw()) }
    }
}

#[cfg(test)]
thread_local! {
    /// Cores ended on this thread, for a test to see which thread waited.
    pub static ENDED_HERE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core with no output reads its properties back as mpv types.
    #[test]
    fn a_property_reads_back_as_its_type() {
        let core = Core::create().unwrap();
        core.set_option("vo", "null").unwrap();
        core.set_option("ao", "null").unwrap();
        core.set_option("volume", "37").unwrap();
        core.initialize().unwrap();
        assert_eq!(
            (
                core.get("volume").and_then(|v| v.as_f64()),
                core.get("idle-active").and_then(|v| v.as_bool())
            ),
            (Some(37.0), Some(true))
        );
    }

    /// An option mpv does not know is an error that names it.
    #[test]
    fn an_unknown_option_is_named() {
        let core = Core::create().unwrap();
        let error = core.set_option("no-such-option", "1").unwrap_err();
        assert!(error.to_string().contains("no-such-option"), "{error}");
    }

    #[test]
    fn a_map_is_read_by_its_keys() {
        let map = Value::Map(vec![
            ("id".into(), Value::Int(2)),
            ("type".into(), Value::Str("audio".into())),
        ]);
        assert_eq!(
            (
                map.get("id").and_then(Value::as_i64),
                map.get("type").and_then(Value::as_str),
                map.get("lang")
            ),
            (Some(2), Some("audio"), None)
        );
    }
}
