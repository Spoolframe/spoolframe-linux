//! Artwork, fetched through the session (P1-05), kept in the device's
//! artwork cache, and drawn over the coloured placeholder tiles. The
//! placeholder stays when an item has no artwork or the fetch fails, so a
//! missing image never leaves a hole.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib};
use spoolframe_linux_core::artcache::ArtworkCache;
use spoolframe_linux_core::backend::{
    ArtworkFace, ArtworkSize, Backdrop, BackendError, ServerKey, Session,
};
use spoolframe_types::{Artwork, ArtworkId, ArtworkKind};

use crate::perf;

/// The most pixels an image from the server may have: 8192 × 8192, 256 MB
/// decoded. A hostile server could send a few bytes that claim far more
/// (PX-11, C-14).
pub const MAX_PIXELS: u64 = 8192 * 8192;

/// An image's width and height, read from its header; nothing is
/// decoded. None for bytes that are no image format it knows.
pub fn image_size(bytes: &[u8]) -> Option<(u64, u64)> {
    let size = imagesize::blob_size(bytes).ok()?;
    Some((size.width as u64, size.height as u64))
}

/// The server's image bytes as a texture, refused unread when the header
/// says it is larger than [`MAX_PIXELS`].
pub fn decode(bytes: &[u8]) -> Result<gdk::Texture, String> {
    let (width, height) = image_size(bytes).ok_or("not an image")?;
    if width.saturating_mul(height) > MAX_PIXELS {
        return Err(format!("{width}×{height} is too large"));
    }
    gdk::Texture::from_bytes(&glib::Bytes::from(bytes)).map_err(|e| e.to_string())
}

/// `texture`'s pixels in `format`, and the bytes from one row to the
/// next.
pub fn pixels(texture: &gdk::Texture, format: gdk::MemoryFormat) -> (glib::Bytes, usize) {
    let mut downloader = gdk::TextureDownloader::new(texture);
    downloader.set_format(format);
    downloader.download_bytes()
}

/// Loads one session's artwork.
pub struct Art {
    session: Arc<dyn Session>,
    server: ServerKey,
    /// The device's cache of the server's image bytes; without one (it
    /// could not be opened), every image is fetched.
    cache: Option<Arc<ArtworkCache>>,
}

impl Art {
    pub fn new(
        session: Arc<dyn Session>,
        server: ServerKey,
        cache: Option<Arc<ArtworkCache>>,
    ) -> Rc<Self> {
        Rc::new(Self {
            session,
            server,
            cache,
        })
    }

    /// Draws the first of `kinds` the item has over `tile`, once it loads.
    pub fn show(
        self: &Rc<Self>,
        tile: &gtk::Overlay,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) {
        let Some(id) = first_of(artwork, kinds) else {
            return;
        };
        self.show_id(tile, &id, size);
    }

    /// Draws the first of `kinds` the item has over `tile` as a wide hero
    /// (PX-64): cropped to keep the faces in it. Faces not known yet are
    /// cropped centred and asked for again a few times, as the server
    /// finds them after an image's first fetch.
    pub fn show_backdrop(
        self: &Rc<Self>,
        tile: &gtk::Overlay,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) {
        let Some(id) = first_of(artwork, kinds) else {
            return;
        };
        let (session, server, cache) = (
            self.session.clone(),
            self.server.clone(),
            self.cache.clone(),
        );
        let fetch = {
            let (session, id) = (session.clone(), id.clone());
            relm4::spawn(async move { fetch_backdrop(session, server, cache, id, size).await })
        };
        let (tile, art) = (tile.downgrade(), self.clone());
        glib::spawn_future_local(async move {
            let backdrop = match fetch.await {
                Ok(Ok(backdrop)) => backdrop,
                Ok(Err(e)) => return tracing::debug!(error = %e, "no backdrop"),
                Err(e) => return tracing::warn!(error = %e, "backdrop fetch panicked"),
            };
            let texture = match decode(&backdrop.bytes) {
                Ok(texture) => texture,
                Err(e) => return tracing::warn!(error = %e, "backdrop is not an image to show"),
            };
            let Some(shown) = tile.upgrade() else { return };
            let painted = paint(&shown, &texture);
            drop(shown);
            let known = backdrop.faces.is_some();
            painted.set_faces(backdrop.faces);
            if !known && session.smart_crop() {
                art.learn_faces(painted.downgrade(), id, size).await;
            }
        });
    }

    /// Asks for backdrop `id` again until the server knows its faces, a
    /// few times while it is drawn, and crops `painted` to them then.
    async fn learn_faces(&self, painted: glib::WeakRef<Unsized>, id: ArtworkId, size: ArtworkSize) {
        for _ in 0..FACE_ASKS {
            glib::timeout_future(FACE_WAIT).await;
            if painted.upgrade().is_none() {
                return;
            }
            let ask = {
                let (session, id) = (self.session.clone(), id.clone());
                relm4::spawn(async move { session.backdrop(&id, size).await })
            };
            let faces = match ask.await {
                Ok(Ok(backdrop)) => backdrop.faces,
                Ok(Err(e)) => return tracing::debug!(error = %e, "backdrop faces not asked again"),
                Err(e) => return tracing::warn!(error = %e, "backdrop fetch panicked"),
            };
            let Some(faces) = faces else { continue };
            tracing::debug!(%id, faces = faces.len(), "backdrop faces learned");
            if let Some(cache) = &self.cache {
                cache.keep_faces(&self.server, &id, &faces);
            }
            if let Some(painted) = painted.upgrade() {
                painted.set_faces(Some(faces));
            }
            return;
        }
    }

    /// Draws the artwork `id` names over `tile`, once it loads: a
    /// playlist's cover (PX-53), which is not one of an item's kinds.
    /// Paints the first of `kinds` the item has over `tile` now, if it was
    /// decoded before and is kept; true when it was.
    pub fn kept(
        &self,
        tile: &gtk::Overlay,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) -> bool {
        let Some(id) = first_of(artwork, kinds) else {
            return true;
        };
        match textures().get(&texture_key(&self.server, &id, size)) {
            Some(texture) => {
                perf::count(|c| {
                    c.art_requested += 1;
                    c.art_texture_hit += 1;
                });
                painted(tile, texture.value());
                true
            }
            None => false,
        }
    }

    pub fn show_id(self: &Rc<Self>, tile: &gtk::Overlay, id: &ArtworkId, size: ArtworkSize) {
        self.show_id_while(tile, id, size, None);
    }

    /// [`Self::show`] onto a tile that is used again for another item (a
    /// library grid's card): drawn only while `wanted` holds. Whoever
    /// fills the tile again clears it, so artwork that comes late for the
    /// item before is neither decoded nor drawn.
    pub fn show_while(
        self: &Rc<Self>,
        tile: &gtk::Overlay,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
        wanted: Wanted,
    ) {
        let Some(id) = first_of(artwork, kinds) else {
            return;
        };
        self.show_id_while(tile, &id, size, Some(wanted));
    }

    /// [`Self::show_id`], drawn only while `wanted` holds; without it,
    /// while the tile lives.
    fn show_id_while(
        self: &Rc<Self>,
        tile: &gtk::Overlay,
        id: &ArtworkId,
        size: ArtworkSize,
        wanted: Option<Wanted>,
    ) {
        let key = texture_key(&self.server, id, size);
        perf::count(|c| c.art_requested += 1);
        // Decoded before, and kept: painted now, the same texture, so the
        // renderer keeps its upload too.
        if let Some(texture) = textures().get(&key) {
            perf::count(|c| c.art_texture_hit += 1);
            painted(tile, texture.value());
            return;
        }
        let (session, server, cache, id) = (
            self.session.clone(),
            self.server.clone(),
            self.cache.clone(),
            id.clone(),
        );
        load(tile, key, wanted, move |network| async move {
            fetch(session, server, cache, id, size, network).await
        });
    }

    /// The first of `kinds` the item has, as image bytes with the
    /// artwork's id; `None` when it has none or the fetch fails. For uses
    /// other than a tile, such as the cover MPRIS points to.
    pub async fn bytes(
        &self,
        artwork: &[Artwork],
        kinds: &[ArtworkKind],
        size: ArtworkSize,
    ) -> Option<(ArtworkId, Vec<u8>)> {
        let id = first_of(artwork, kinds)?;
        let (session, server, cache) = (
            self.session.clone(),
            self.server.clone(),
            self.cache.clone(),
        );
        let fetch = {
            let id = id.clone();
            relm4::spawn(async move { fetch(session, server, cache, id, size, None).await })
        };
        match fetch.await {
            Ok(Ok(bytes)) => Some((id, bytes)),
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "no artwork");
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "artwork fetch panicked");
                None
            }
        }
    }
}

/// The first artwork of `kinds`, in the order of `kinds`.
pub fn first_of(artwork: &[Artwork], kinds: &[ArtworkKind]) -> Option<ArtworkId> {
    kinds
        .iter()
        .find_map(|kind| artwork.iter().find(|a| a.kind == *kind))
        .map(|a| a.id.clone())
}

/// The image's bytes, from the device's cache or the server.
async fn fetch(
    session: Arc<dyn Session>,
    server: ServerKey,
    cache: Option<Arc<ArtworkCache>>,
    id: ArtworkId,
    size: ArtworkSize,
    network_used: Option<Arc<AtomicBool>>,
) -> Result<Vec<u8>, BackendError> {
    let network = {
        let id = id.clone();
        async move {
            if let Some(used) = network_used {
                used.store(true, Ordering::Relaxed);
            }
            session.artwork(&id, size).await
        }
    };
    match cache {
        Some(cache) => cache.get_or_fetch(&server, &id, size, network).await,
        None => network.await,
    }
}

/// A backdrop and its faces, from the device's cache or the server.
async fn fetch_backdrop(
    session: Arc<dyn Session>,
    server: ServerKey,
    cache: Option<Arc<ArtworkCache>>,
    id: ArtworkId,
    size: ArtworkSize,
) -> Result<Backdrop, BackendError> {
    let network = {
        let id = id.clone();
        async move { session.backdrop(&id, size).await }
    };
    match cache {
        Some(cache) => {
            cache
                .get_or_fetch_backdrop(&server, &id, size, network)
                .await
        }
        None => network.await,
    }
}

/// How many times a backdrop with no faces known is asked for again, and
/// how long apart: the server finds them after its first fetch.
const FACE_ASKS: u32 = 4;
const FACE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The decoded artwork kept for every session, by memory: textures the
/// size of [`TEXTURE_BUDGET`] at most, the least used going first. A grid
/// made again (another scope, a filter) shows mostly the posters it showed:
/// kept, they are neither decoded nor uploaded to the GPU again, as the
/// renderer keeps the upload of a texture it is handed again. Keyed as the
/// device's cache keys the bytes ([`ArtworkCache`]): per server, as those
/// are.
fn textures() -> &'static foyer::Cache<String, gdk::Texture> {
    static TEXTURES: std::sync::OnceLock<foyer::Cache<String, gdk::Texture>> =
        std::sync::OnceLock::new();
    TEXTURES.get_or_init(|| {
        foyer::Cache::builder(TEXTURE_BUDGET.load(Ordering::Relaxed))
            .with_weighter(|key: &String, texture: &gdk::Texture| {
                key.len() + texture_bytes(texture)
            })
            .build()
    })
}

/// How much decoded artwork is kept, in bytes: the setting read at
/// start-up ([`set_texture_budget`], Settings › Connection › Library).
static TEXTURE_BUDGET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(
    crate::settings::DEFAULT_TEXTURE_CACHE_MIB as usize * 1024 * 1024,
);

/// What the decoded artwork kept weighs, in bytes.
pub fn texture_usage() -> usize {
    textures().usage()
}

/// Sets how much decoded artwork is kept, in MiB, for this run: once, at
/// start-up, before the first artwork is drawn (the cache is made then).
pub fn set_texture_budget(mib: u32) {
    TEXTURE_BUDGET.store(mib as usize * 1024 * 1024, Ordering::Relaxed);
}

/// A texture's pixels in memory, four bytes each.
fn texture_bytes(texture: &gdk::Texture) -> usize {
    let pixels = texture.width().max(0) as usize * texture.height().max(0) as usize;
    pixels * 4
}

/// The key artwork `id` at `size` from `server` is kept under.
fn texture_key(server: &ServerKey, id: &ArtworkId, size: ArtworkSize) -> String {
    format!("{}/{}/{}", server.0, size.as_str(), id)
}

/// Whether a tile still wants the artwork asked for it: true until the
/// tile goes or shows another item. Read off the main thread, before a
/// decode, and on it, before the paint.
pub type Wanted = Arc<AtomicBool>;

/// What became of a tile's artwork off the main thread.
#[derive(Debug)]
enum Prepared {
    /// Its texture, with how long the bytes took to come, and the decode
    /// when this request made it (`None`: another request decoded it, or
    /// it was kept).
    Texture {
        texture: gdk::Texture,
        fetch: Duration,
        decode: Option<Duration>,
    },
    /// The bytes did not come.
    NoBytes(BackendError, Duration),
    /// The bytes are no image to show.
    NotImage(String, Duration),
    /// The tile went before its turn to be decoded: nothing was decoded.
    TileGone(Duration),
}

/// How many artworks are decoded at once: half the processors, two to
/// four. A grid asks for a few hundred at a time; unbounded, they would
/// start as many threads and starve playback.
fn decoders() -> &'static tokio::sync::Semaphore {
    static DECODERS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    DECODERS.get_or_init(|| {
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        tokio::sync::Semaphore::new((processors / 2).clamp(2, 4))
    })
}

/// Fetches `bytes` and decodes them off the main thread, in turn with the
/// other artworks ([`decoders`]), unless `wanted` turns false first (the
/// tile was dropped). Decoding there is what keeps a grid's few hundred
/// posters from stalling the main loop: a texture is safe to make on any
/// thread (`gdk_texture_new_from_bytes` is documented thread-safe, and
/// `gdk::Texture` is `Send`); only painting it needs the main thread.
/// The texture is kept ([`textures`]) under `key`, and two requests for
/// one key at once decode it once. Runs on the tokio runtime, where the
/// cache spawns its decode.
async fn prepare(
    key: String,
    bytes: impl std::future::Future<Output = Result<Vec<u8>, BackendError>>,
    wanted: Arc<AtomicBool>,
) -> Prepared {
    let started = Instant::now();
    let bytes = bytes.await;
    let fetch = started.elapsed();
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(e) => return Prepared::NoBytes(e, fetch),
    };
    let gone = || !wanted.load(Ordering::Relaxed);
    if gone() {
        return Prepared::TileGone(fetch);
    }
    let Ok(_turn) = decoders().acquire().await else {
        unreachable!("the decoders' semaphore is never closed")
    };
    if gone() {
        return Prepared::TileGone(fetch);
    }
    // Set by the decode, when this request is the one that runs it.
    let took = Arc::new(std::sync::Mutex::new(None));
    let decoded = {
        let took = took.clone();
        textures()
            .get_or_fetch(&key, move || async move {
                let (texture, decode) = tokio::task::spawn_blocking(move || {
                    let started = Instant::now();
                    (decode(&bytes), started.elapsed())
                })
                .await
                .map_err(|e| anyhow::anyhow!("the decode did not finish: {e}"))?;
                *took
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(decode);
                texture.map_err(anyhow::Error::msg)
            })
            .await
    };
    let decode = *took
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match decoded {
        Ok(entry) => Prepared::Texture {
            texture: entry.value().clone(),
            fetch,
            decode,
        },
        Err(e) => Prepared::NotImage(e.to_string(), fetch),
    }
}

/// Runs `bytes` on Relm4's tokio runtime, where the SDK's networking lives,
/// decodes them there too ([`prepare`]), and paints the image over `tile`
/// on the main loop. `bytes` is told where to mark that it went to the
/// server; each step is counted ([`perf::Counts`]). Painted only while
/// `wanted` holds; without one, while the tile lives. A tile used again
/// passes its own: a handler on its `destroy` for each load would pile up.
fn load<B, F>(tile: &gtk::Overlay, key: String, wanted: Option<Wanted>, bytes: B)
where
    B: FnOnce(Option<Arc<AtomicBool>>) -> F,
    F: std::future::Future<Output = Result<Vec<u8>, BackendError>> + Send + 'static,
{
    let network = Arc::new(AtomicBool::new(false));
    let wanted = wanted.unwrap_or_else(|| {
        let wanted = Arc::new(AtomicBool::new(true));
        let gone = wanted.clone();
        tile.connect_destroy(move |_| gone.store(false, Ordering::Relaxed));
        wanted
    });
    let bytes = bytes(Some(network.clone()));
    let work = relm4::spawn(prepare(key, bytes, wanted.clone()));
    let tile = tile.downgrade();
    glib::spawn_future_local(async move {
        let prepared = work.await;
        if !network.load(Ordering::Relaxed) {
            perf::count(|c| c.art_cached += 1);
        }
        let texture = match prepared {
            Ok(Prepared::Texture {
                texture,
                fetch,
                decode,
            }) => {
                perf::count(|c| {
                    c.art_fetch_us += perf::micros(fetch);
                    if let Some(decode) = decode {
                        c.art_decoded += 1;
                        c.art_decode_us += perf::micros(decode);
                        c.art_slow_decodes += u64::from(decode > perf::SLOW_DECODE);
                    }
                });
                texture
            }
            Ok(Prepared::TileGone(fetch)) => {
                perf::count(|c| {
                    c.art_fetch_us += perf::micros(fetch);
                    c.art_dropped += 1;
                });
                return;
            }
            Ok(Prepared::NoBytes(e, fetch)) => {
                perf::count(|c| {
                    c.art_fetch_us += perf::micros(fetch);
                    c.art_failed += 1;
                });
                return tracing::debug!(error = %e, "no artwork");
            }
            Ok(Prepared::NotImage(e, fetch)) => {
                perf::count(|c| {
                    c.art_fetch_us += perf::micros(fetch);
                    c.art_failed += 1;
                });
                return tracing::warn!(error = %e, "artwork is not an image to show");
            }
            Err(e) => {
                perf::count(|c| c.art_failed += 1);
                return tracing::warn!(error = %e, "artwork fetch panicked");
            }
        };
        // A tile filled again since shows another item: not this one's.
        match tile.upgrade().filter(|_| wanted.load(Ordering::Relaxed)) {
            Some(tile) => painted(&tile, &texture),
            None => perf::count(|c| c.art_dropped += 1),
        }
    });
}

/// [`paint`], counted.
fn painted(tile: &gtk::Overlay, texture: &gdk::Texture) {
    let started = Instant::now();
    paint(tile, texture);
    perf::count(|c| {
        c.art_painted += 1;
        c.art_paint_us += perf::micros(started.elapsed());
    });
}

/// Replaces the tile's placeholder with the image, at the placeholder's
/// size, and hides the placeholder's title. Overlays on the tile (progress,
/// watched badge) stay on top. What draws the image, for its faces.
/// A tile that has its picture already (painted before, or a reused card's
/// kept for it) has the image put in that one: a new widget each time
/// is styled and later disposed of, which a grid's cards did by the
/// hundred.
fn paint(tile: &gtk::Overlay, texture: &gdk::Texture) -> Unsized {
    let paintable = Unsized::new(texture);
    if let Some(picture) = tile_image(tile) {
        picture.set_paintable(Some(&paintable));
        picture.set_visible(true);
    } else {
        let (width, height) = tile
            .child()
            .map_or((-1, -1), |c| (c.width_request(), c.height_request()));
        let picture = gtk::Picture::builder()
            .paintable(&paintable)
            .content_fit(gtk::ContentFit::Fill)
            .width_request(width)
            .height_request(height)
            .css_classes(["tile-image"])
            .build();
        tile.set_child(Some(&picture));
    }
    // The tile's own colour no longer shows: not at the rounded corners
    // round the picture either.
    tile.add_css_class(PAINTED);
    let mut child = tile.first_child();
    while let Some(widget) = child {
        if widget.has_css_class("tile-title") {
            widget.set_visible(false);
        }
        child = widget.next_sibling();
    }
    paintable
}

/// A tile's class once its image is drawn ([`paint`]).
pub const PAINTED: &str = "tile-painted";

/// The picture among `tile`'s children that draws its image, if it has one.
fn tile_image(tile: &gtk::Overlay) -> Option<gtk::Picture> {
    let mut child = tile.first_child();
    while let Some(widget) = child {
        if widget.has_css_class("tile-image")
            && let Ok(picture) = widget.clone().downcast::<gtk::Picture>()
        {
            return Some(picture);
        }
        child = widget.next_sibling();
    }
    None
}

glib::wrapper! {
    /// A paintable that asks for no size of its own, only its shape. A
    /// picture is as large as its paintable by default, and width and height
    /// requests only set a minimum, so a full-size poster pushed the page
    /// out, and the live video filled the bar. Wrapped, the picture takes
    /// the size it is given and covers it. Changes to the wrapped paintable
    /// (each new video frame) pass through.
    pub struct Unsized(ObjectSubclass<imp::Unsized>) @implements gdk::Paintable;
}

impl Unsized {
    pub fn new(inner: &impl IsA<gdk::Paintable>) -> Self {
        let paintable: Self = glib::Object::new();
        let weak = paintable.downgrade();
        inner.connect_invalidate_contents(move |_| {
            if let Some(outer) = weak.upgrade() {
                outer.invalidate_contents();
            }
        });
        let weak = paintable.downgrade();
        inner.connect_invalidate_size(move |_| {
            if let Some(outer) = weak.upgrade() {
                outer.invalidate_size();
            }
        });
        paintable.imp().inner.replace(Some(inner.clone().upcast()));
        paintable
    }

    /// The faces in the backdrop it draws (PX-64): its crop keeps them.
    pub fn set_faces(&self, faces: Option<Vec<ArtworkFace>>) {
        self.imp().faces.replace(faces);
        self.invalidate_contents();
    }
}

/// Where to draw content of shape `aspect` (width over height) so it
/// covers a `width`×`height` area, centred and cropped: (x, y, w, h).
/// Without a shape, it fills the area.
fn cover(aspect: f64, width: f64, height: f64) -> (f64, f64, f64, f64) {
    if aspect <= 0.0 || height <= 0.0 {
        return (0.0, 0.0, width, height);
    }
    if width / height > aspect {
        let h = width / aspect;
        (0.0, (height - h) / 2.0, width, h)
    } else {
        let w = height * aspect;
        ((width - w) / 2.0, 0.0, w, height)
    }
}

/// [`cover`], keeping `faces` (PX-64): cropped top and bottom, the band the
/// SDK's [`backdrop_crop`](spoolframe_client_sdk::backdrop_crop) chooses
/// for them, so every app crops a backdrop alike. With no faces, or none
/// known yet, centred.
fn cover_keeping(
    aspect: f64,
    width: f64,
    height: f64,
    faces: Option<&[ArtworkFace]>,
) -> (f64, f64, f64, f64) {
    let centred = cover(aspect, width, height);
    let (x, _, w, h) = centred;
    let Some(faces) = faces.filter(|f| !f.is_empty()) else {
        return centred;
    };
    if aspect <= 0.0 || height <= 0.0 || width / height <= aspect {
        return centred;
    }
    let band = spoolframe_client_sdk::backdrop_crop(faces, width / height);
    // The SDK reckons a 16:9 backdrop; another shape keeps its top, held
    // inside the image.
    let y = (-band.top * h).clamp(height - h, 0.0);
    (x, y, w, h)
}

mod imp {
    use std::cell::RefCell;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gdk, glib};

    #[derive(Default)]
    pub struct Unsized {
        pub inner: RefCell<Option<gdk::Paintable>>,
        /// A backdrop's faces (PX-64), which its crop keeps.
        pub faces: RefCell<Option<Vec<super::ArtworkFace>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Unsized {
        const NAME: &'static str = "SpoolframeUnsized";
        type Type = super::Unsized;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Unsized {}

    impl PaintableImpl for Unsized {
        // No intrinsic size and no shape: a picture asks the paintable for
        // both, and with a shape alone it still sizes its height from its
        // width (a 970 px backdrop in a wide window). The cover crop is
        // done here instead.

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            let Some(inner) = self.inner.borrow().clone() else {
                return;
            };
            let Some(snapshot) = snapshot.downcast_ref::<gtk::Snapshot>() else {
                return inner.snapshot(snapshot, width, height);
            };
            let (x, y, w, h) = super::cover_keeping(
                inner.intrinsic_aspect_ratio(),
                width,
                height,
                self.faces.borrow().as_deref(),
            );
            snapshot.push_clip(&gtk::graphene::Rect::new(
                0.0,
                0.0,
                width as f32,
                height as f32,
            ));
            snapshot.save();
            snapshot.translate(&gtk::graphene::Point::new(x as f32, y as f32));
            inner.snapshot(snapshot, w, h);
            snapshot.restore();
            snapshot.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1×1 PNG.
    const SMALL_PNG: [u8; 70] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    /// 69 bytes of PNG whose header says 100 000 × 100 000: 40 GB of
    /// pixels once decoded.
    const BOMB_PNG: [u8; 69] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 1, 134, 160, 0, 1, 134,
        160, 8, 6, 0, 0, 0, 168, 82, 11, 200, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 160,
        12, 0, 0, 0, 64, 0, 1, 183, 52, 124, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    #[test]
    fn an_images_size_is_read_from_its_header() {
        assert_eq!(image_size(&BOMB_PNG), Some((100_000, 100_000)));
    }

    #[test]
    fn an_image_too_large_is_refused_before_it_is_decoded() {
        assert!(decode(&BOMB_PNG).is_err_and(|e| e.contains("too large")));
    }

    #[test]
    fn a_small_image_is_decoded() {
        assert!(decode(&SMALL_PNG).is_ok_and(|t| t.width() == 1));
    }
    /// Runs `work` on a runtime of its own, as the app's tokio one runs
    /// [`prepare`].
    fn on_runtime<T>(work: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Runtime::new().unwrap().block_on(work)
    }

    /// Each test its own key: the decoded artwork kept is the process's.
    fn key(test: &str) -> String {
        texture_key(
            &ServerKey(format!("test-{test}")),
            &ArtworkId::new(spoolframe_types::Namespace::Preview, "poster").unwrap(),
            ArtworkSize::Small,
        )
    }

    fn wanted() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
    }

    /// Whether `prepared` decoded its texture itself.
    fn decoded(prepared: &Prepared) -> bool {
        matches!(
            prepared,
            Prepared::Texture {
                decode: Some(_),
                ..
            }
        )
    }

    #[test]
    fn artwork_is_decoded_off_the_main_thread_into_a_texture() {
        let prepared = on_runtime(prepare(
            key("decoded"),
            async { Ok(SMALL_PNG.to_vec()) },
            wanted(),
        ));
        assert!(
            matches!(&prepared, Prepared::Texture { texture, decode: Some(_), .. } if texture.width() == 1),
            "{prepared:?}"
        );
    }

    /// Shown again (a grid made again), artwork decoded before is kept,
    /// the same texture.
    #[test]
    fn artwork_shown_again_is_not_decoded_again() {
        let key = key("again");
        let (first, second) = on_runtime(async {
            let first = prepare(key.clone(), async { Ok(SMALL_PNG.to_vec()) }, wanted()).await;
            let second = prepare(key.clone(), async { Ok(SMALL_PNG.to_vec()) }, wanted()).await;
            (first, second)
        });
        assert_eq!((decoded(&first), decoded(&second)), (true, false));
    }

    /// Two cards with one poster, asked for at once, decode it once.
    #[test]
    fn one_artwork_asked_for_twice_at_once_is_decoded_once() {
        let key = key("twice");
        let (a, b) = on_runtime(async {
            tokio::join!(
                prepare(key.clone(), async { Ok(SMALL_PNG.to_vec()) }, wanted()),
                prepare(key.clone(), async { Ok(SMALL_PNG.to_vec()) }, wanted()),
            )
        });
        assert_eq!(
            u8::from(decoded(&a)) + u8::from(decoded(&b)),
            1,
            "{a:?} {b:?}"
        );
    }

    /// A tile gone before its turn (scrolled past, a grid replaced) has
    /// nothing decoded for it.
    #[test]
    fn artwork_for_a_tile_gone_is_not_decoded() {
        let key = key("gone");
        let prepared = on_runtime(prepare(
            key.clone(),
            async { Ok(SMALL_PNG.to_vec()) },
            Arc::new(AtomicBool::new(false)),
        ));
        assert!(
            matches!(prepared, Prepared::TileGone(_)) && textures().get(&key).is_none(),
            "{prepared:?}"
        );
    }

    #[test]
    fn a_texture_weighs_four_bytes_a_pixel() {
        let texture = decode(&SMALL_PNG).unwrap();
        assert_eq!(texture_bytes(&texture), 4);
    }

    #[test]
    fn bytes_that_are_no_image_are_refused() {
        assert!(decode(b"<html>not found</html>").is_err());
    }

    /// A 200×300 poster, all one colour.
    fn poster() -> gdk::Texture {
        let bytes = glib::Bytes::from_owned(vec![0u8; 200 * 300 * 4]);
        gdk::MemoryTexture::new(200, 300, gdk::MemoryFormat::R8g8b8a8, &bytes, 200 * 4).upcast()
    }

    #[test]
    fn a_wrapped_texture_asks_for_no_size() {
        let paintable = Unsized::new(&poster());
        assert_eq!(
            (paintable.intrinsic_width(), paintable.intrinsic_height()),
            (0, 0)
        );
    }

    #[test]
    fn a_wrapped_texture_has_no_shape_to_size_by() {
        let paintable = Unsized::new(&poster());
        assert_eq!(paintable.intrinsic_aspect_ratio(), 0.0);
    }

    #[test]
    fn a_tall_poster_covers_a_wide_area_cropped_top_and_bottom() {
        // 2:3 into 300×100: 300 wide, 450 tall, centred.
        assert_eq!(cover(2.0 / 3.0, 300.0, 100.0), (0.0, -175.0, 300.0, 450.0));
    }

    #[test]
    fn a_wide_backdrop_covers_a_tall_area_cropped_at_the_sides() {
        // 16:9 into 90×90: 160 wide, centred.
        assert_eq!(cover(16.0 / 9.0, 90.0, 90.0), (-35.0, 0.0, 160.0, 90.0));
    }

    /// A face near the top of a 16:9 backdrop, eyes at 15%.
    fn face_high() -> ArtworkFace {
        ArtworkFace {
            left: 0.4,
            right: 0.6,
            top: 0.05,
            bottom: 0.25,
            eyes: 0.15,
        }
    }

    #[test]
    fn a_backdrop_with_no_faces_known_is_centred() {
        let centred = cover(16.0 / 9.0, 300.0, 100.0);
        assert_eq!(
            (
                cover_keeping(16.0 / 9.0, 300.0, 100.0, None),
                cover_keeping(16.0 / 9.0, 300.0, 100.0, Some(&[])),
            ),
            (centred, centred)
        );
    }

    /// A 3:1 hero keeps the band of a 16:9 backdrop that the SDK's crop
    /// chooses for its faces, not the middle, which cut the head off.
    #[test]
    fn a_wide_hero_keeps_the_band_with_the_faces() {
        let (_, y, _, h) = cover_keeping(16.0 / 9.0, 300.0, 100.0, Some(&[face_high()]));
        let chosen = spoolframe_client_sdk::backdrop_crop(&[face_high()], 3.0);
        assert!(
            (y + chosen.top * h).abs() < 1e-9 && chosen.top < 0.1,
            "y {y}, crop {chosen:?}"
        );
    }

    /// A backdrop that is not 16:9 still covers the hero: the band never
    /// runs past the image's bottom.
    #[test]
    fn a_band_never_leaves_the_image() {
        let low = ArtworkFace {
            top: 0.85,
            bottom: 0.99,
            eyes: 0.9,
            ..face_high()
        };
        // 2:1 into 300×50: 150 tall, so at most 100 of it above the area.
        let (_, y, _, h) = cover_keeping(2.0, 300.0, 50.0, Some(&[low]));
        assert!(y <= 0.0 && y + h >= 50.0, "y {y}, h {h}");
    }

    /// Faces only move a crop top to bottom: a backdrop cropped at its
    /// sides stays centred.
    #[test]
    fn faces_do_not_move_a_crop_at_the_sides() {
        assert_eq!(
            cover_keeping(16.0 / 9.0, 90.0, 90.0, Some(&[face_high()])),
            cover(16.0 / 9.0, 90.0, 90.0)
        );
    }

    #[test]
    fn a_change_to_the_wrapped_paintable_passes_through() {
        let inner = Unsized::new(&poster());
        let outer = Unsized::new(&inner);
        let heard = std::rc::Rc::new(std::cell::Cell::new(false));
        {
            let heard = heard.clone();
            outer.connect_invalidate_contents(move |_| heard.set(true));
        }
        inner.invalidate_contents();
        assert!(heard.get());
    }
}
