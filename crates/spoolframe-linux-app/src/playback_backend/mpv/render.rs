//! mpv's picture as one `GdkPaintable`, for every view.
//!
//! mpv draws through its render API into textures this module owns, on
//! the main thread, when the render context says a frame is due (its
//! update callback wakes the main loop). Each frame becomes the
//! paintable's texture, and every `GtkPicture` showing the paintable
//! draws it: one render per frame, however many views.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_int, c_void};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;

use super::core::Core;
use super::ffi;
use super::gl::{GlLoader, GlRenderer};

glib::wrapper! {
    /// The picture: the last frame mpv drew, at its own size.
    pub struct MpvPaintable(ObjectSubclass<imp::MpvPaintable>)
        @implements gdk::Paintable;
}

impl Default for MpvPaintable {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl MpvPaintable {
    /// Shows `texture` from now on.
    pub fn show(&self, texture: gdk::Texture) {
        let resized = self
            .imp()
            .texture
            .borrow()
            .as_ref()
            .is_none_or(|t| (t.width(), t.height()) != (texture.width(), texture.height()));
        self.imp().texture.replace(Some(texture));
        if resized {
            self.invalidate_size();
        }
        self.invalidate_contents();
    }

    #[cfg(test)]
    pub fn texture(&self) -> Option<gdk::Texture> {
        self.imp().texture.borrow().clone()
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MpvPaintable {
        pub texture: RefCell<Option<gdk::Texture>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MpvPaintable {
        const NAME: &'static str = "SpoolframeMpvPaintable";
        type Type = super::MpvPaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for MpvPaintable {}

    impl PaintableImpl for MpvPaintable {
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let Some(texture) = self.texture.borrow().as_ref() {
                texture.snapshot(snapshot, width, height);
            }
        }

        fn intrinsic_width(&self) -> i32 {
            self.texture.borrow().as_ref().map_or(0, |t| t.width())
        }

        fn intrinsic_height(&self) -> i32 {
            self.texture.borrow().as_ref().map_or(0, |t| t.height())
        }
    }
}

/// How frames reach GTK, for the diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// mpv's GL renderer into GL textures GTK shows as they are.
    Gl,
    /// mpv's software renderer into memory, copied into a texture: where
    /// there is no GL (Broadway).
    Software,
}

/// The largest picture the software renderer draws: it scales and
/// converts on one CPU core, which a film's own size outruns.
const SOFTWARE_MAX: (i32, i32) = (1280, 720);

/// mpv's software format, as GTK's `R8g8b8x8`.
const SOFTWARE_FORMAT: &CStr = c"rgb0";

/// A size within `max`, of the same shape as `w`×`h`.
pub fn fit(w: i32, h: i32, max: (i32, i32)) -> (i32, i32) {
    if w <= max.0 && h <= max.1 {
        return (w, h);
    }
    let scale = f64::min(
        f64::from(max.0) / f64::from(w),
        f64::from(max.1) / f64::from(h),
    );
    let even = |n: f64| ((n.round() as i32) / 2 * 2).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

/// mpv's render context for a core, and what it draws into.
pub struct Renderer {
    context: *mut ffi::mpv_render_context,
    gl: RefCell<Option<GlRenderer>>,
    /// Frames drawn, for the diagnostics.
    drawn: Cell<u64>,
}

impl Renderer {
    /// mpv's renderer for `core`: the GL one on `gl` (a context from
    /// [`GlRenderer::context`]), else the software one. Its update callback
    /// calls `update` with `data`.
    ///
    /// # Safety
    /// `data` stays valid until the renderer is freed.
    pub unsafe fn new(
        core: &Core,
        gl: Option<(gdk::GLContext, GlLoader)>,
        update: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> anyhow::Result<Self> {
        if let Some((context, get)) = gl {
            // SAFETY: the caller's.
            match unsafe { GlRenderer::new(core, context, get, update, data) } {
                Ok((gl, context)) => {
                    return Ok(Self {
                        context,
                        gl: RefCell::new(Some(gl)),
                        drawn: Cell::new(0),
                    });
                }
                Err(error) => tracing::warn!(%error, "mpv draws in software"),
            }
        }
        // SAFETY: the caller's.
        unsafe { Self::software(core, update, data) }
    }

    /// The software renderer.
    ///
    /// # Safety
    /// As for [`Self::new`].
    unsafe fn software(
        core: &Core,
        update: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> anyhow::Result<Self> {
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_API_TYPE,
                data: ffi::MPV_RENDER_API_TYPE_SW.as_ptr().cast_mut().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut context = std::ptr::null_mut();
        // SAFETY: a live core and a terminated parameter list; the update
        // callback's data is the caller's.
        unsafe {
            let code =
                ffi::mpv_render_context_create(&mut context, core.raw(), params.as_mut_ptr());
            if code < 0 {
                anyhow::bail!(
                    "mpv: the software renderer: {}",
                    super::core::error_string(code)
                );
            }
            ffi::mpv_render_context_set_update_callback(context, Some(update), data);
        }
        Ok(Self {
            context,
            gl: RefCell::new(None),
            drawn: Cell::new(0),
        })
    }

    pub fn path(&self) -> Path {
        match self.gl.borrow().is_some() {
            true => Path::Gl,
            false => Path::Software,
        }
    }

    pub fn drawn(&self) -> u64 {
        self.drawn.get()
    }

    /// GL textures made and not yet deleted.
    #[cfg(test)]
    pub fn textures_made(&self) -> usize {
        self.gl.borrow().as_ref().map_or(0, GlRenderer::live)
    }

    /// Whether a new frame is due (the update callback's question).
    pub fn frame_due(&self) -> bool {
        // SAFETY: a live context, on the thread that renders. mpv's GL
        // renderer may touch GL here, so its context is current.
        let flags = match self.gl.borrow().as_ref() {
            Some(gl) => gl.with_current(|| unsafe { ffi::mpv_render_context_update(self.context) }),
            None => unsafe { ffi::mpv_render_context_update(self.context) },
        };
        flags & ffi::MPV_RENDER_UPDATE_FRAME != 0
    }

    /// The current frame, drawn at `size` (the video's own; within a
    /// limit in software); `None` before the size is known.
    pub fn draw(&self, size: (i32, i32)) -> Option<gdk::Texture> {
        if size.0 <= 0 || size.1 <= 0 {
            return None;
        }
        let texture = match self.gl.borrow_mut().as_mut() {
            Some(gl) => gl.draw(self.context, size)?,
            None => self.draw_software(fit(size.0, size.1, SOFTWARE_MAX), SOFTWARE_FORMAT)?,
        };
        // No mpv_render_context_report_swap: the frame is not on screen
        // yet (GTK shows it when it next paints), GL's renderer would need
        // its context current for it, and mpv times frames without it.
        self.drawn.set(self.drawn.get() + 1);
        Some(texture)
    }

    /// The frame, drawn in software as `format` (mpv's name; GTK's
    /// memory format is [`SOFTWARE_FORMAT`]'s); `None` where mpv drew
    /// none, so a blank buffer is never shown or counted as a frame.
    pub fn draw_software(&self, (w, h): (i32, i32), format: &CStr) -> Option<gdk::Texture> {
        let stride = w as usize * 4;
        let mut pixels = vec![0_u8; stride * h as usize];
        let mut size: [c_int; 2] = [w, h];
        let mut stride_param = stride;
        let mut block: c_int = 0;
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_FORMAT,
                data: format.as_ptr().cast_mut().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_STRIDE,
                data: (&raw mut stride_param).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_SW_POINTER,
                data: pixels.as_mut_ptr().cast(),
            },
            // The main thread never waits for a frame's time: mpv hands the
            // frame over at its time (video-timing-offset=0).
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&raw mut block).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        // SAFETY: a live context; the buffer holds `h` rows of `stride`.
        let code = unsafe { ffi::mpv_render_context_render(self.context, params.as_mut_ptr()) };
        if code < 0 {
            tracing::debug!(error = %super::core::error_string(code), "mpv drew no frame");
            return None;
        }
        let texture = gdk::MemoryTexture::new(
            w,
            h,
            gdk::MemoryFormat::R8g8b8x8,
            &glib::Bytes::from_owned(pixels),
            stride,
        )
        .upcast();
        Some(texture)
    }
}

impl Drop for Renderer {
    /// Before the core is destroyed (render.h), on the thread that renders.
    fn drop(&mut self) {
        match self.gl.borrow_mut().as_mut() {
            Some(gl) => gl.free(self.context),
            // SAFETY: the context is not used again.
            None => unsafe { ffi::mpv_render_context_free(self.context) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_picture_is_fitted_in_its_shape() {
        assert_eq!(
            (
                fit(320, 240, SOFTWARE_MAX),
                fit(3840, 2160, SOFTWARE_MAX),
                fit(1920, 800, SOFTWARE_MAX)
            ),
            ((320, 240), (1280, 720), (1280, 532))
        );
    }
}
