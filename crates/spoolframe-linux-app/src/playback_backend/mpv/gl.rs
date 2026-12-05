//! mpv's GL renderer into textures GTK shows as they are: no copy through
//! memory, and a hardware decoder's frames stay on the GPU (hwdec
//! interop), as gtk4paintablesink keeps GStreamer's.
//!
//! The backend has a GL context of its own from GDK's display, which
//! shares its objects with GTK's renderer. mpv draws each frame into a
//! texture of a small pool through one framebuffer; the texture goes to
//! GTK with a fence GTK waits on, and comes back to the pool when GTK lets
//! go of it. All of it on the main thread, with the backend's context
//! current only while mpv draws.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::{Arc, Mutex};

use gtk::gdk;
use gtk::prelude::*;

use super::core::Core;
use super::ffi;

/// A GL context's loader: EGL's or GLX's `GetProcAddress`.
pub type GlLoader = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type GetProc = GlLoader;

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA8: i32 = 0x8058;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_LINEAR: i32 = 0x2601;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;

/// Declares the GL calls this module makes, and their loader.
macro_rules! gl_fns {
    ($($field:ident = $name:literal: $ty:ty;)*) => {
        /// The GL calls this module makes, looked up as mpv's are.
        #[derive(Clone, Copy)]
        struct Fns {
            $($field: $ty,)*
        }

        impl Fns {
            /// # Safety
            /// A GL context is current, and `get` is its loader.
            unsafe fn load(get: GetProc) -> anyhow::Result<Self> {
                Ok(Self {
                    $($field: {
                        // SAFETY: the caller's.
                        let f = unsafe { get(concat!($name, "\0").as_ptr().cast()) };
                        anyhow::ensure!(!f.is_null(), "GL has no {}", $name);
                        // SAFETY: the loader's pointer for this name is the
                        // GL call of this signature.
                        unsafe { std::mem::transmute::<*mut c_void, $ty>(f) }
                    },)*
                })
            }
        }
    };
}

gl_fns! {
    gen_textures = "glGenTextures": unsafe extern "C" fn(c_int, *mut u32);
    delete_textures = "glDeleteTextures": unsafe extern "C" fn(c_int, *const u32);
    bind_texture = "glBindTexture": unsafe extern "C" fn(u32, u32);
    tex_image_2d = "glTexImage2D":
        unsafe extern "C" fn(u32, c_int, i32, c_int, c_int, c_int, u32, u32, *const c_void);
    tex_parameteri = "glTexParameteri": unsafe extern "C" fn(u32, u32, i32);
    gen_framebuffers = "glGenFramebuffers": unsafe extern "C" fn(c_int, *mut u32);
    delete_framebuffers = "glDeleteFramebuffers": unsafe extern "C" fn(c_int, *const u32);
    bind_framebuffer = "glBindFramebuffer": unsafe extern "C" fn(u32, u32);
    framebuffer_texture_2d = "glFramebufferTexture2D":
        unsafe extern "C" fn(u32, u32, u32, u32, c_int);
    check_framebuffer_status = "glCheckFramebufferStatus": unsafe extern "C" fn(u32) -> u32;
    fence_sync = "glFenceSync": unsafe extern "C" fn(u32, u32) -> *const c_void;
    delete_sync = "glDeleteSync": unsafe extern "C" fn(*const c_void);
    flush = "glFlush": unsafe extern "C" fn();
}

/// The loader of the context current now: EGL's where GDK made an EGL
/// context (Wayland, and X11 since GTK 4.16), else GLX's. GDK has loaded
/// both libraries' symbols into the process.
fn loader() -> Option<GetProc> {
    let symbol = |name: &CStr| {
        // SAFETY: dlsym of a name in the process's global scope.
        let f = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!f.is_null()).then_some(f)
    };
    if let (Some(current), Some(get)) = (
        symbol(c"eglGetCurrentContext"),
        symbol(c"eglGetProcAddress"),
    ) {
        // SAFETY: EGL's own signature for each.
        unsafe {
            let current: unsafe extern "C" fn() -> *mut c_void = std::mem::transmute(current);
            if !current().is_null() {
                return Some(std::mem::transmute::<*mut c_void, GetProc>(get));
            }
        }
    }
    // SAFETY: GLX's signature.
    symbol(c"glXGetProcAddressARB")
        .map(|get| unsafe { std::mem::transmute::<*mut c_void, GetProc>(get) })
}

/// The native display of GDK's `display`, as mpv's render parameter for
/// it: Wayland's `wl_display` or X11's `Display`, which mpv's hardware
/// decoders' interop opens VA-API on (without it, a VA-API decoder's
/// frames cannot reach GL as they are). Looked up by name, as GDK's
/// backend libraries are part of GTK's, not bound here; `None` on any
/// other display. It lives as long as `display`.
fn native_display(display: &gdk::Display) -> Option<(ffi::mpv_render_param_type, *mut c_void)> {
    let (param, getter) = match display.type_().name() {
        "GdkWaylandDisplay" => (
            ffi::MPV_RENDER_PARAM_WL_DISPLAY,
            c"gdk_wayland_display_get_wl_display",
        ),
        "GdkX11Display" => (
            ffi::MPV_RENDER_PARAM_X11_DISPLAY,
            c"gdk_x11_display_get_xdisplay",
        ),
        _ => return None,
    };
    // SAFETY: dlsym of a name in the process's global scope.
    let getter = unsafe { libc::dlsym(libc::RTLD_DEFAULT, getter.as_ptr()) };
    if getter.is_null() {
        return None;
    }
    // SAFETY: GDK's signature for both: the display's native one, owned
    // by it.
    let native = unsafe {
        let getter: unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay) -> *mut c_void =
            std::mem::transmute(getter);
        getter(gtk::glib::translate::ToGlibPtr::to_glib_none(display).0)
    };
    (!native.is_null()).then_some((param, native))
}

/// mpv's `get_proc_address`: `ctx` is the loader.
unsafe extern "C" fn proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: the renderer passes its loader as `ctx`.
    unsafe {
        let get: GetProc = std::mem::transmute(ctx);
        get(name)
    }
}

/// A texture handed to GTK, or ready for the next frame.
#[derive(Debug, Clone, Copy)]
struct Slot {
    texture: u32,
    size: (i32, i32),
}

/// What GTK gave back, from whichever thread lets go of a texture.
#[derive(Default)]
struct Returned {
    slots: Vec<Slot>,
    /// Fences, as addresses (GLsync is a pointer).
    syncs: Vec<usize>,
    /// The renderer is gone: what comes back is the next one's to delete.
    closed: bool,
}

/// Textures and fences given back after their renderer went: any context
/// of GDK's shares them (a framebuffer it would not), so the last
/// renderer's context deletes them as they come back ([`JANITOR`]), or
/// the next renderer does.
static ORPHANS: Mutex<Returned> = Mutex::new(Returned {
    slots: Vec::new(),
    syncs: Vec::new(),
    closed: false,
});

thread_local! {
    /// The context and calls of the last renderer freed while GTK still
    /// held its textures, on the main thread: they delete the orphans as
    /// GTK gives them back, rather than leaving them until the next
    /// renderer, which may never come. Gone once a renderer is made.
    static JANITOR: std::cell::RefCell<Option<(gdk::GLContext, Fns)>> =
        const { std::cell::RefCell::new(None) };
}

/// Deletes the orphans, on the main thread, with [`JANITOR`]'s context
/// current; from an idle callback, never inside GTK's own drawing (whose
/// context this would replace).
fn sweep_orphans() {
    JANITOR.with_borrow(|janitor| {
        let Some((context, fns)) = janitor else {
            return;
        };
        let (slots, syncs) = {
            let mut orphans = ORPHANS.lock().unwrap();
            (
                std::mem::take(&mut orphans.slots),
                std::mem::take(&mut orphans.syncs),
            )
        };
        if slots.is_empty() && syncs.is_empty() {
            return;
        }
        let textures: Vec<u32> = slots.iter().map(|s| s.texture).collect();
        context.make_current();
        // SAFETY: the context is current and shares these names; GTK
        // holds none of them any more.
        unsafe {
            for sync in syncs {
                (fns.delete_sync)(sync as *const c_void);
            }
            if !textures.is_empty() {
                (fns.delete_textures)(textures.len() as c_int, textures.as_ptr());
            }
        }
        gdk::GLContext::clear_current();
    });
}

/// Textures in flight at most: a frame on screen in each view, one GTK
/// is drawing, and the one mpv draws next.
const POOL: usize = 4;

pub struct GlRenderer {
    /// Held: its native display is mpv's render context's, for as long
    /// as it lives.
    _display: Option<gdk::Display>,
    context: gdk::GLContext,
    fns: Fns,
    framebuffer: u32,
    free: Vec<Slot>,
    returned: Arc<Mutex<Returned>>,
    /// Textures made and not yet deleted.
    live: usize,
}

impl GlRenderer {
    /// A GL context of GDK's display, current, and its calls; an error
    /// where the display has no GL (Broadway).
    pub fn context() -> anyhow::Result<(gdk::GLContext, GetProc)> {
        let display = gdk::Display::default().ok_or_else(|| anyhow::anyhow!("no display"))?;
        let context = display.create_gl_context()?;
        context.realize()?;
        context.make_current();
        let get = loader().ok_or_else(|| anyhow::anyhow!("no GL loader (EGL or GLX)"))?;
        Ok((context, get))
    }

    /// mpv's GL render context for `core`, on `context` (current, from
    /// [`Self::context`]), and this renderer's framebuffer.
    ///
    /// # Safety
    /// `update`'s `data` stays valid until the render context is freed.
    pub unsafe fn new(
        core: &Core,
        context: gdk::GLContext,
        get: GetProc,
        update: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> anyhow::Result<(Self, *mut ffi::mpv_render_context)> {
        context.make_current();
        // SAFETY: the context is current and `get` is its loader.
        let fns = match unsafe { Fns::load(get) } {
            Ok(fns) => fns,
            // The backend's context is not left current on the main
            // thread, as on every other way out.
            Err(error) => {
                gdk::GLContext::clear_current();
                return Err(error);
            }
        };
        let mut init = ffi::mpv_opengl_init_params {
            get_proc_address: Some(proc_address),
            get_proc_address_ctx: get as *mut c_void,
        };
        let display = gdk::prelude::GLContextExt::display(&context);
        let native = display.as_ref().and_then(native_display);
        let (native_type, native_data) =
            native.unwrap_or((ffi::MPV_RENDER_PARAM_INVALID, std::ptr::null_mut()));
        // The native display last, or the list's end where there is none.
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_API_TYPE,
                data: ffi::MPV_RENDER_API_TYPE_OPENGL.as_ptr().cast_mut().cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&raw mut init).cast(),
            },
            ffi::mpv_render_param {
                type_: native_type,
                data: native_data,
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        tracing::debug!(native = native.is_some(), "mpv's GL renderer");
        let mut render = std::ptr::null_mut();
        let mut framebuffer = 0;
        // SAFETY: the context is current; the parameters are terminated
        // and live through the call; the callback's data is the caller's.
        unsafe {
            let code = ffi::mpv_render_context_create(&mut render, core.raw(), params.as_mut_ptr());
            if code < 0 {
                gdk::GLContext::clear_current();
                anyhow::bail!("mpv: the GL renderer: {}", super::core::error_string(code));
            }
            ffi::mpv_render_context_set_update_callback(render, Some(update), data);
            (fns.gen_framebuffers)(1, &mut framebuffer);
        }
        gdk::GLContext::clear_current();
        // This renderer deletes what comes back from now on.
        JANITOR.set(None);
        let renderer = Self {
            _display: display,
            context,
            fns,
            framebuffer,
            free: Vec::new(),
            returned: Arc::default(),
            live: 0,
        };
        Ok((renderer, render))
    }

    /// Deletes what GTK gave back that is not wanted again: fences, and
    /// textures of another size or past the pool's. The context is
    /// current.
    fn collect(&mut self, size: (i32, i32)) {
        let mut doomed = Vec::new();
        let mut syncs = Vec::new();
        {
            let mut returned = self.returned.lock().unwrap();
            syncs.append(&mut returned.syncs);
            for slot in returned.slots.drain(..) {
                if slot.size == size && self.free.len() < POOL {
                    self.free.push(slot);
                } else {
                    doomed.push(slot.texture);
                }
            }
        }
        {
            let mut orphans = ORPHANS.lock().unwrap();
            syncs.append(&mut orphans.syncs);
            doomed.extend(orphans.slots.drain(..).map(|s| s.texture));
        }
        self.free.retain(|slot| {
            let keep = slot.size == size;
            if !keep {
                doomed.push(slot.texture);
            }
            keep
        });
        // SAFETY: the context is current; the names are this share
        // group's, and GTK holds none of them any more.
        unsafe {
            for sync in syncs {
                (self.fns.delete_sync)(sync as *const c_void);
            }
            if !doomed.is_empty() {
                (self.fns.delete_textures)(doomed.len() as c_int, doomed.as_ptr());
            }
        }
        self.live = self.live.saturating_sub(doomed.len());
    }

    /// A texture of `size` to draw into. The context is current.
    fn slot(&mut self, (w, h): (i32, i32)) -> Slot {
        if let Some(slot) = self.free.pop() {
            return slot;
        }
        let mut texture = 0;
        // SAFETY: the context is current; a new texture of `w`×`h`.
        unsafe {
            (self.fns.gen_textures)(1, &mut texture);
            (self.fns.bind_texture)(GL_TEXTURE_2D, texture);
            (self.fns.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8,
                w,
                h,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            for (name, value) in [
                (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
                (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                (self.fns.tex_parameteri)(GL_TEXTURE_2D, name, value);
            }
            (self.fns.bind_texture)(GL_TEXTURE_2D, 0);
        }
        self.live += 1;
        if self.live > POOL + 2 {
            tracing::debug!(
                live = self.live,
                "GTK holds more of mpv's frames than the pool"
            );
        }
        Slot {
            texture,
            size: (w, h),
        }
    }

    /// The frame mpv draws now into a texture of `size`, for GTK.
    pub fn draw(
        &mut self,
        render: *mut ffi::mpv_render_context,
        size: (i32, i32),
    ) -> Option<gdk::Texture> {
        self.context.make_current();
        self.collect(size);
        let slot = self.slot(size);
        let mut fbo = ffi::mpv_opengl_fbo {
            fbo: self.framebuffer as c_int,
            w: size.0,
            h: size.1,
            internal_format: 0,
        };
        // Row 0 at the top, as GTK reads a GL texture (a framebuffer's
        // default for mpv; only a window's needs flipping).
        let mut flip: c_int = 0;
        let mut block: c_int = 0;
        let mut params = [
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&raw mut fbo).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_FLIP_Y,
                data: (&raw mut flip).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&raw mut block).cast(),
            },
            ffi::mpv_render_param {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        // SAFETY: the context mpv's renderer was made on is current; the
        // framebuffer is this context's and the texture this share
        // group's.
        let sync = unsafe {
            (self.fns.bind_framebuffer)(GL_FRAMEBUFFER, self.framebuffer);
            (self.fns.framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                slot.texture,
                0,
            );
            let complete =
                (self.fns.check_framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            let code = match complete {
                true => ffi::mpv_render_context_render(render, params.as_mut_ptr()),
                false => ffi::MPV_ERROR_GENERIC,
            };
            (self.fns.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            if code < 0 {
                tracing::debug!(
                    complete,
                    error = %super::core::error_string(code),
                    "mpv drew no frame"
                );
                self.free.push(slot);
                gdk::GLContext::clear_current();
                return None;
            }
            let sync = (self.fns.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (self.fns.flush)();
            sync
        };
        let returned = self.returned.clone();
        let fence = sync as usize;
        // SAFETY: the texture is a complete RGBA texture of `size` in this
        // context's share group, unused by anyone else until GTK gives it
        // back through the release function.
        let texture = unsafe {
            gdk::GLTextureBuilder::new()
                .set_context(Some(&self.context))
                .set_id(slot.texture)
                .set_width(size.0)
                .set_height(size.1)
                .set_sync(Some(sync))
                .build_with_release_func(move || {
                    let mut back = returned.lock().unwrap();
                    if back.closed {
                        drop(back);
                        let mut orphans = ORPHANS.lock().unwrap();
                        orphans.slots.push(slot);
                        orphans.syncs.push(fence);
                        drop(orphans);
                        // Whichever thread GTK lets go on: the main
                        // thread's loop, where the janitor is.
                        gtk::glib::idle_add_once(sweep_orphans);
                    } else {
                        back.slots.push(slot);
                        back.syncs.push(fence);
                    }
                })
        };
        gdk::GLContext::clear_current();
        Some(texture)
    }

    #[cfg(test)]
    pub fn live(&self) -> usize {
        self.live
    }

    /// `f`, with this renderer's context current.
    pub fn with_current<T>(&self, f: impl FnOnce() -> T) -> T {
        self.context.make_current();
        let result = f();
        gdk::GLContext::clear_current();
        result
    }

    /// Frees mpv's render context and this renderer's GL objects, with its
    /// context current (render.h); textures GTK still holds are deleted as
    /// they come back, with this context ([`JANITOR`]) or the next
    /// renderer's.
    pub fn free(&mut self, render: *mut ffi::mpv_render_context) {
        self.context.make_current();
        // SAFETY: the context is current; nothing draws with either again.
        unsafe {
            ffi::mpv_render_context_free(render);
            (self.fns.delete_framebuffers)(1, &self.framebuffer);
        }
        {
            // From now on what GTK gives back is an orphan's, and so is
            // what it gave back already.
            let mut returned = self.returned.lock().unwrap();
            returned.closed = true;
            let mut orphans = ORPHANS.lock().unwrap();
            orphans.slots.append(&mut returned.slots);
            orphans.syncs.append(&mut returned.syncs);
        }
        self.collect((0, 0));
        gdk::GLContext::clear_current();
        if self.live > 0 {
            JANITOR.set(Some((self.context.clone(), self.fns)));
        }
    }
}
