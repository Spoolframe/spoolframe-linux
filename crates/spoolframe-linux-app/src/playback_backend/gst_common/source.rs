//! `spoolframesrc`: a GStreamer source for `spoolframe://` URIs, so GstPlay
//! plays a server's file like any other URI (P1-16). Registered in-process;
//! not a system plugin.
//!
//! The player publishes a reader and gets a URI for it; playbin makes this
//! element for the URI, and the element reads through the reader. It is a
//! byte-oriented BaseSrc. For direct play it knows the file's size and is
//! seekable, so demuxers seek in it as in a local file. For a converted
//! playback (P2-06) the size is unknown and it reads in order only, as a
//! stream: a seek there is a new encode and a new URI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_base::prelude::*;
use gst_base::subclass::prelude::*;
use spoolframe_linux_core::reader::{ByteSource, ReadError};

use crate::playback_backend::SourceNotice;

/// The details of the error a read posts when the server's admin stopped
/// the playback (P3-15). GstPlay passes an element's error on in its own
/// error domain, so the code alone does not survive; the details do.
pub const STOPPED: &str = "spoolframe-playback-stopped";

/// The same, when the session is gone (signed out elsewhere, or its
/// password changed): the app goes back to "Who's watching".
pub const SIGNED_OUT: &str = "spoolframe-signed-out";

/// The same, when the SDK started an expired playback again: the reader's
/// bytes were the old encode's, so the app builds a new reader from the
/// new one's start. The details carry where it starts, as [`RESUMED_AT`].
pub const RESUMED: &str = "spoolframe-playback-resumed";

/// The same, when the playback was planned again under the reader: a
/// direct play the link was too slow for became a conversion (P6-06).
/// The app builds a new reader for the new plan, where the viewer is.
pub const REPLANNED: &str = "spoolframe-playback-replanned";

/// The same, when the server could not be reached: the item waits for it
/// and starts again once the connection is back.
pub const UNREACHABLE: &str = "spoolframe-server-unreachable";

/// Where the resumed playback starts, in milliseconds (a `u64`).
pub const RESUMED_AT: &str = "at-ms";

/// The details a read's error carries for `notice`: its name, and for a
/// resume where it starts.
fn marked(notice: SourceNotice) -> gst::Structure {
    let name = match notice {
        SourceNotice::Stopped => STOPPED,
        SourceNotice::SignedOut => SIGNED_OUT,
        SourceNotice::Resumed(_) => RESUMED,
        SourceNotice::Replanned => REPLANNED,
        SourceNotice::Unreachable => UNREACHABLE,
    };
    let mut details = gst::Structure::new_empty(name);
    if let SourceNotice::Resumed(at) = notice {
        details.set(
            RESUMED_AT,
            u64::try_from(at.as_millis()).unwrap_or(u64::MAX),
        );
    }
    details
}

/// The notice an error's details named `name` (and, for a resume, where
/// it starts) mark it as; `None` for any other error.
pub fn notice(name: &str, at: Option<Duration>) -> Option<SourceNotice> {
    match (name, at) {
        (STOPPED, _) => Some(SourceNotice::Stopped),
        (SIGNED_OUT, _) => Some(SourceNotice::SignedOut),
        (RESUMED, Some(at)) => Some(SourceNotice::Resumed(at)),
        (REPLANNED, _) => Some(SourceNotice::Replanned),
        (UNREACHABLE, _) => Some(SourceNotice::Unreachable),
        _ => None,
    }
}

const SCHEME: &str = "spoolframe";

/// Published readers, by the number in their URI.
static READERS: LazyLock<Mutex<HashMap<u64, Arc<Retirable>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT: AtomicU64 = AtomicU64::new(1);

/// A reader playbin can reach by [`Published::uri`]. Unpublished when
/// dropped; an element already reading keeps its own reference.
pub struct Published {
    id: u64,
    /// Its URI, formed once: compared on every message heard of it.
    uri: String,
    reader: Arc<Retirable>,
}

impl Published {
    #[cfg(test)]
    pub fn new(reader: impl ByteSource + 'static) -> Self {
        Self::publish(Arc::new(reader))
    }

    pub fn boxed(reader: Box<dyn ByteSource>) -> Self {
        Self::publish(Arc::from(reader))
    }

    fn publish(reader: Arc<dyn ByteSource>) -> Self {
        let reader = Arc::new(Retirable {
            source: reader,
            retired: Mutex::new(false),
        });
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        readers().insert(id, reader.clone());
        Self {
            id,
            uri: format!("{SCHEME}://media/{id}"),
            reader,
        }
    }

    /// The reader, for its read-ahead status.
    pub fn reader(&self) -> &dyn ByteSource {
        &*self.reader
    }

    pub fn retire(&self) {
        let mut retired = self.reader.retired.lock().unwrap();
        *retired = true;
        self.reader.source.set_flushing(true);
    }

    pub fn retired(&self) -> bool {
        *self.reader.retired.lock().unwrap()
    }

    pub fn uri(&self) -> String {
        self.uri.clone()
    }

    /// Whether what came from `uri` is this reader's, not yet retired.
    pub fn reads(&self, uri: &str) -> bool {
        !self.retired() && self.uri == uri
    }
}

struct Retirable {
    source: Arc<dyn ByteSource>,
    retired: Mutex<bool>,
}

impl ByteSource for Retirable {
    fn read_reporting(
        &self,
        offset: u64,
        length: u64,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>, ReadError> {
        if *self.retired.lock().unwrap() {
            return Err(ReadError::Flushing);
        }
        let result = self.source.read_reporting(offset, length, buffering);
        if *self.retired.lock().unwrap() {
            Err(ReadError::Flushing)
        } else {
            result
        }
    }
    fn set_flushing(&self, flushing: bool) {
        let retired = self.retired.lock().unwrap();
        self.source.set_flushing(flushing || *retired);
    }
    fn size(&self) -> Option<u64> {
        self.source.size()
    }
    fn status(&self) -> spoolframe_linux_core::reader::Status {
        self.source.status()
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        readers().remove(&self.id);
    }
}

/// The reader published at `uri`, for an engine that reads it by itself
/// (mpv's stream callbacks); none once it is unpublished.
#[cfg(feature = "mpv")]
pub fn find(uri: &str) -> Option<Arc<dyn ByteSource>> {
    let id = uri
        .strip_prefix(&format!("{SCHEME}://media/"))?
        .parse::<u64>()
        .ok()?;
    let reader: Arc<dyn ByteSource> = readers().get(&id)?.clone();
    Some(reader)
}

fn readers() -> std::sync::MutexGuard<'static, HashMap<u64, Arc<Retirable>>> {
    READERS.lock().expect("the reader table is never poisoned")
}

/// Makes `spoolframesrc` available to playbin. Call once, after gst::init.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(
        None,
        "spoolframesrc",
        gst::Rank::PRIMARY,
        SpoolframeSrc::static_type(),
    )
}

glib::wrapper! {
    pub struct SpoolframeSrc(ObjectSubclass<imp::SpoolframeSrc>)
        @extends gst_base::BaseSrc, gst::Element, gst::Object,
        @implements gst::URIHandler;
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct SpoolframeSrc {
        uri: Mutex<Option<String>>,
        reader: Mutex<Option<Arc<Retirable>>>,
    }

    impl SpoolframeSrc {
        fn reader(&self) -> Option<Arc<Retirable>> {
            self.reader.lock().expect("never poisoned").clone()
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SpoolframeSrc {
        const NAME: &'static str = "SpoolframeSrc";
        type Type = super::SpoolframeSrc;
        type ParentType = gst_base::BaseSrc;
        type Interfaces = (gst::URIHandler,);
    }

    impl ObjectImpl for SpoolframeSrc {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_format(gst::Format::Bytes);
        }
    }

    impl GstObjectImpl for SpoolframeSrc {}

    impl ElementImpl for SpoolframeSrc {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "Spoolframe source",
                    "Source/Network",
                    "Reads a Spoolframe server's media through its range reads",
                    "Spoolframe",
                )
            });
            Some(&*METADATA)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                vec![
                    gst::PadTemplate::new(
                        "src",
                        gst::PadDirection::Src,
                        gst::PadPresence::Always,
                        &gst::Caps::new_any(),
                    )
                    .expect("a valid template"),
                ]
            });
            TEMPLATES.as_ref()
        }
    }

    impl BaseSrcImpl for SpoolframeSrc {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            match self.reader() {
                Some(_) => Ok(()),
                None => Err(gst::error_msg!(
                    gst::ResourceError::NotFound,
                    [
                        "no Spoolframe playback at {:?}",
                        self.uri.lock().expect("never poisoned")
                    ]
                )),
            }
        }

        /// Seekable in bytes only with a fixed size: a converted output
        /// grows, and is read in order.
        fn is_seekable(&self) -> bool {
            self.reader().is_some_and(|r| r.size().is_some())
        }

        fn size(&self) -> Option<u64> {
            self.reader().and_then(|r| r.size())
        }

        fn unlock(&self) -> Result<(), gst::ErrorMessage> {
            if let Some(reader) = self.reader() {
                reader.set_flushing(true);
            }
            Ok(())
        }

        fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
            if let Some(reader) = self.reader() {
                reader.set_flushing(false);
            }
            Ok(())
        }

        fn fill(
            &self,
            offset: u64,
            length: u32,
            buffer: &mut gst::BufferRef,
        ) -> Result<gst::FlowSuccess, gst::FlowError> {
            let reader = self.reader().ok_or(gst::FlowError::NotNegotiated)?;
            // Through an underrun the reader reports how far it got;
            // GstPlay pauses on a buffering message under 100 and plays
            // again at 100, and shows the percentage through its signal.
            let element = self.obj();
            let mut buffering = |percent: u8| {
                let message = gst::message::Buffering::builder(percent.into())
                    .src(&*element)
                    .build();
                let _ = element.post_message(message);
            };
            let bytes = match reader.read_reporting(offset, length.into(), &mut buffering) {
                Ok(bytes) => bytes,
                Err(ReadError::Flushing) => return Err(gst::FlowError::Flushing),
                Err(ReadError::Backend(e)) => {
                    match SourceNotice::of(&e) {
                        // An admin stopped it (P3-15) or the session
                        // ended: their own code, so the player closes
                        // instead of offering it again.
                        Some(notice) => {
                            let (code, text) = match notice {
                                SourceNotice::Stopped => (
                                    gst::ResourceError::NotAuthorized,
                                    "the playback was stopped on the server",
                                ),
                                SourceNotice::SignedOut => (
                                    gst::ResourceError::NotAuthorized,
                                    "the session ended; sign in again",
                                ),
                                SourceNotice::Resumed(_) => {
                                    (gst::ResourceError::Read, "the playback was started again")
                                }
                                SourceNotice::Replanned => {
                                    (gst::ResourceError::Read, "the playback was planned again")
                                }
                                SourceNotice::Unreachable => {
                                    (gst::ResourceError::Read, "the server cannot be reached")
                                }
                            };
                            gst::element_imp_error!(self, code, ["{text}"], details: marked(notice));
                        }
                        None => gst::element_imp_error!(self, gst::ResourceError::Read, ["{e}"]),
                    }
                    return Err(gst::FlowError::Error);
                }
            };
            if bytes.is_empty() {
                return Err(gst::FlowError::Eos);
            }
            buffer.set_size(bytes.len());
            buffer
                .copy_from_slice(0, &bytes)
                .map_err(|_| gst::FlowError::Error)?;
            Ok(gst::FlowSuccess::Ok)
        }
    }

    impl URIHandlerImpl for SpoolframeSrc {
        const URI_TYPE: gst::URIType = gst::URIType::Src;

        fn protocols() -> &'static [&'static str] {
            &[SCHEME]
        }

        fn uri(&self) -> Option<String> {
            self.uri.lock().expect("never poisoned").clone()
        }

        fn set_uri(&self, uri: &str) -> Result<(), glib::Error> {
            let id = uri
                .strip_prefix(&format!("{SCHEME}://media/"))
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| {
                    glib::Error::new(
                        gst::URIError::BadUri,
                        &format!("not a Spoolframe URI: {uri}"),
                    )
                })?;
            let reader = readers().get(&id).cloned().ok_or_else(|| {
                glib::Error::new(
                    gst::URIError::BadReference,
                    &format!("no playback at {uri}"),
                )
            })?;
            *self.reader.lock().expect("never poisoned") = Some(reader);
            *self.uri.lock().expect("never poisoned") = Some(uri.to_owned());
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use spoolframe_linux_core::testing::{TestDir, ready, thread_spawn};

    use spoolframe_linux_core::backend::{Client, PlaybackStart, Selection, ServerKey, Session};
    use spoolframe_linux_core::mock::{self, playback::MockPlayback};
    use spoolframe_linux_core::reader::{MediaReader, Spawn};
    use spoolframe_types::{MediaId, MediaKind};

    use super::*;

    /// Runs `pipeline` until end of stream; panics on an error or after
    /// `limit`.
    fn run_to_eos(pipeline: &gst::Element, limit: Duration) {
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = bus
            .timed_pop_filtered(
                gst::ClockTime::from_nseconds(limit.as_nanos() as u64),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("the pipeline neither ended nor failed in time");
        pipeline.set_state(gst::State::Null).unwrap();
        if let gst::MessageView::Error(e) = message.view() {
            panic!("{} ({:?})", e.error(), e.debug());
        }
    }

    /// Two seconds of H.264 in Matroska.
    fn clip(path: &Path) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=60 ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! videoconvert ! video/x-raw,format=I420 ! x264enc ! h264parse \
             ! matroskamux ! filesink location={}",
            path.display()
        ))
        .unwrap();
        run_to_eos(&pipeline, Duration::from_secs(30));
    }

    /// A film's playback on `server`, as it started.
    fn started(server: MockPlayback) -> (Arc<dyn Session>, MediaId, PlaybackStart) {
        let session: Arc<dyn Session> = Arc::new(server);
        let item = mock::media(MediaKind::Movie, "1");
        let start = ready(session.start_playback(&item, None, Default::default())).unwrap();
        (session, item, start)
    }

    /// `path` played direct, as the server's file.
    pub(crate) fn published(path: PathBuf) -> Published {
        let server = MockPlayback::new(Some(path), [mock::movie("1", "Arrival")]);
        let (session, item, start) = started(server);
        Published::new(MediaReader::new(
            spoolframe_linux_core::testing::managed(session, item, Selection::default(), start),
            thread_spawn(),
            None,
        ))
    }

    #[test]
    fn a_retired_reader_cannot_be_unflushed() {
        let dir = TestDir::new_blocking("spoolframe-retired-reader");
        let path = dir.join("media");
        std::fs::write(&path, [0_u8; 100]).unwrap();
        let published = published(path);
        published.retire();
        published.reader().set_flushing(false);
        assert!(matches!(
            published.reader().read_reporting(0, 10, &mut |_| {}),
            Err(ReadError::Flushing)
        ));
    }

    /// A reader reads its own URI until retired, and never another's.
    #[test]
    fn a_reader_reads_its_own_uri_until_retired() {
        let dir = TestDir::new_blocking("spoolframe-reads-uri");
        let path = dir.join("media");
        std::fs::write(&path, [0_u8; 10]).unwrap();
        let (one, other) = (published(path.clone()), published(path));
        let before = (one.reads(&one.uri()), one.reads(&other.uri()));
        one.retire();
        assert_eq!(
            (before, one.reads(&one.uri())),
            ((true, false), false),
            "((its own, another's), its own once retired)"
        );
    }

    /// What the reader marks an error with reads back as the same notice,
    /// as the engines read it off the bus.
    #[test]
    fn a_marked_notice_reads_back_as_itself() {
        gst::init().unwrap();
        let notices = [
            SourceNotice::Stopped,
            SourceNotice::SignedOut,
            SourceNotice::Resumed(Duration::from_millis(7250)),
            SourceNotice::Replanned,
            SourceNotice::Unreachable,
        ];
        let read = notices.map(|n| {
            let details = marked(n);
            let at = details.get::<u64>(RESUMED_AT).ok();
            notice(details.name(), at.map(Duration::from_millis))
        });
        assert_eq!(read, notices.map(Some));
    }

    #[test]
    fn playbin_plays_a_spoolframe_uri_to_the_end() {
        gst::init().unwrap();
        register().unwrap();
        let dir = TestDir::new_blocking("spoolframe-src");
        let path = dir.join("clip.mkv");
        clip(&path);
        let published = published(path);
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", published.uri())
            .property(
                "video-sink",
                gst::ElementFactory::make("fakesink").build().unwrap(),
            )
            .property(
                "audio-sink",
                gst::ElementFactory::make("fakesink").build().unwrap(),
            )
            .build()
            .unwrap();
        run_to_eos(&playbin, Duration::from_secs(30));
    }

    #[test]
    fn a_seek_into_the_middle_continues_to_the_end() {
        gst::init().unwrap();
        register().unwrap();
        let dir = TestDir::new_blocking("spoolframe-seek");
        let path = dir.join("clip.mkv");
        clip(&path);
        let published = published(path);
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", published.uri())
            .property(
                "video-sink",
                gst::ElementFactory::make("fakesink")
                    .property("sync", false)
                    .build()
                    .unwrap(),
            )
            .property(
                "audio-sink",
                gst::ElementFactory::make("fakesink").build().unwrap(),
            )
            .build()
            .unwrap();
        playbin.set_state(gst::State::Paused).unwrap();
        let (changed, _, _) = playbin.state(gst::ClockTime::from_seconds(20));
        changed.expect("the file prerolls");
        playbin
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                gst::ClockTime::from_seconds(1),
            )
            .unwrap();
        run_to_eos(&playbin, Duration::from_secs(30));
    }

    /// A converted playback (P2-06): the output grows as it is read, its
    /// size is unknown and the source cannot seek in it, and playbin still
    /// plays it to the end.
    #[test]
    fn playbin_plays_a_growing_converted_output_to_the_end() {
        use spoolframe_linux_core::progressive::ProgressiveReader;

        gst::init().unwrap();
        register().unwrap();
        let dir = TestDir::new_blocking("spoolframe-grow");
        let path = dir.join("clip.mkv");
        clip(&path);
        let server = MockPlayback::new(Some(path), [mock::movie("1", "Arrival")]);
        let (session, item, start) = started(server.converting(16 * 1024));
        let published = Published::new(ProgressiveReader::new(
            spoolframe_linux_core::testing::managed(session, item, Selection::default(), start),
            thread_spawn(),
            None,
        ));
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", published.uri())
            .property(
                "video-sink",
                gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()
                    .unwrap(),
            )
            .property(
                "audio-sink",
                gst::ElementFactory::make("fakesink").build().unwrap(),
            )
            .build()
            .unwrap();
        run_to_eos(&playbin, Duration::from_secs(30));
    }

    /// Plays a few seconds of the first movie of a running server through
    /// playbin: the whole playback path but the window. Set the same
    /// variables as spoolframe-linux-core's live test and run with
    /// `--ignored`.
    #[test]
    #[ignore = "needs a running Spoolframe server"]
    fn a_live_servers_movie_plays_through_playbin() {
        use spoolframe_client_sdk as sdk;
        use spoolframe_linux_core::sdk::SdkClient;

        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        gst::init().unwrap();
        register().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let device = sdk::Device {
            platform: sdk::types::Platform::Linux,
            name: "spoolframe-linux playbin test".into(),
            client_name: "spoolframe-linux".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: crate::capabilities::capabilities(
                crate::playback_backend::Engine::SpoolframeGst,
                false,
            ),
        };
        let client = runtime
            .block_on(sdk::Client::open(
                Arc::new(sdk::MemoryStorage::default()),
                device,
            ))
            .unwrap();
        let client = SdkClient::new(client, runtime.handle().clone());
        let key = ServerKey(env("SPOOLFRAME_TEST_KEY"));
        runtime
            .block_on(client.add_address(&key, &env("SPOOLFRAME_TEST_ADDR")))
            .unwrap();
        // Signing in needs the key pinned first (P1-21).
        runtime.block_on(client.pin(&key, false)).unwrap();
        let profile = runtime
            .block_on(client.sign_in(
                &key,
                &env("SPOOLFRAME_TEST_USER"),
                &env("SPOOLFRAME_TEST_PASSWORD"),
                false,
            ))
            .unwrap();
        let session = client.session(&profile).unwrap();
        let libraries = runtime.block_on(session.libraries()).unwrap();
        let movies = libraries
            .iter()
            .find(|l| l.kind == spoolframe_types::LibraryKind::Movies)
            .expect("a movie library");
        let items = runtime
            .block_on(session.items(&movies.id, 0, 1))
            .unwrap()
            .items;
        let item = items.into_iter().next().expect("a movie");
        let start = runtime
            .block_on(session.start_playback(item.id(), None, Default::default()))
            .unwrap();
        eprintln!(
            "playing {} ({} bytes, {:?})",
            item.id(),
            start.size,
            start.plan
        );
        let selection = start.chosen.map(|c| c.selection).unwrap_or_default();
        let handle = runtime.handle().clone();
        let spawn: Spawn = Arc::new(move |future| {
            handle.spawn(future);
        });
        let published = Published::new(MediaReader::new(
            spoolframe_linux_core::testing::managed(session, item.id().clone(), selection, start),
            spawn,
            None,
        ));
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", published.uri())
            .property(
                "video-sink",
                gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()
                    .unwrap(),
            )
            .property(
                "audio-sink",
                gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap();
        let bus = playbin.bus().unwrap();
        playbin.set_state(gst::State::Playing).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut played = gst::ClockTime::ZERO;
        while std::time::Instant::now() < deadline && played < gst::ClockTime::from_seconds(3) {
            if let Some(message) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(200),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                playbin.set_state(gst::State::Null).unwrap();
                match message.view() {
                    gst::MessageView::Error(e) => panic!("{} ({:?})", e.error(), e.debug()),
                    _ => panic!("the movie ended before three seconds"),
                }
            }
            played = playbin
                .query_position::<gst::ClockTime>()
                .unwrap_or_default();
        }
        playbin.set_state(gst::State::Null).unwrap();
        eprintln!("played {played}");
        assert!(
            played >= gst::ClockTime::from_seconds(3),
            "only {played} played"
        );
    }
}
