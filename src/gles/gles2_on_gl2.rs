/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Implementation of OpenGL ES 2.0 on top of OpenGL 2.1 compatibility profile
//! or OpenGL 3.3 Core profile.
//!
//! On desktop, a GL 3.3 Core context is preferred. Core profile matches the
//! ES 2.0 feature set more closely than the compatibility profile. Guest GLSL
//! ES 1.00 shaders are translated to GLSL 3.30 (see [crate::gles::gles2_glsl]),
//! and a default vertex array object is bound because core profile has no
//! implicit VAO 0. The GL 2.1 backend stays available as a fallback, or when
//! `TOUCHHLE_FORCE_GL21_CONTEXT=1` is set.
//!
//! OpenGL ES 2.0 is a shader-based API that shares most of its entry points
//! and semantics with desktop OpenGL 2.0+. Rather than re-implementing a
//! driver, we forward guest calls to the host's OpenGL implementation:
//!
//! - Almost all OpenGL ES 2.0 functions exist in desktop OpenGL 2.1 (via
//!   `EXT_framebuffer_object`) with the same names and semantics.
//! - Guest GLSL ES 1.00 shaders are preprocessed (see
//!   the `translate_shader_source` function in
//!   `frameworks::opengles::gles2_guest`) so that desktop GLSL accepts
//!   them.
//! - Texture uploads are routed through [GLES2Active::tex_image_2d],
//!   [GLES2Active::tex_sub_image_2d] and
//!   [GLES2Active::compressed_tex_image_2d], which handle guest texture
//!   formats that desktop GL doesn't understand (BGRA8888, sized ES internal
//!   formats, PVRTC compressed textures, paletted textures) the same way the
//!   GLES 1.1 layer does.
//! - The handful of ES 2.0-specific functions that have no desktop
//!   equivalent (`glGetShaderPrecisionFormat` etc.) are implemented in the
//!   guest-facing wrapper (the `frameworks::opengles::gles2_guest` module).
//! - In EAGL, framebuffer object 0 *is* the renderbuffer that the app
//!   attached to its `CAEAGLLayer`. On desktop GL, framebuffer 0 is the
//!   window surface, which we can't read back from. We therefore give the
//!   guest an offscreen framebuffer ("the default framebuffer") whenever it
//!   binds 0, and blit it into the real renderbuffer on
//!   `presentRenderbuffer:`. See [Gles2DefaultFramebuffer].
//!
//! The shared GL context is wrapped by a [GLES1OnGL2Context] (see
//! [GLES2OnGL2Context::inner]), which is used to implement the
//! [crate::gles::GLESContext] trait. On the GL 2.1 backend this gives us, for
//! free, the fixed-function blit used to present frames, which is safe to run
//! in the same context because the adapter saves and restores the guest's
//! shader state. A GL 3.3 Core context has no fixed-function pipeline, so the
//! core backend disables that adapter and presents through RAM with the
//! window's internal GL 2.1 context instead.

use super::gles1_on_gl2::GLES1OnGL2Context;
use super::gles_generic::GLESContext;
use super::GLES;
use crate::gles::gl21compat_raw::types::{GLenum, GLint, GLsizei, GLuint};
use crate::gles::gles11_raw as gles11; // constants only
use crate::gles::gles11_raw::types::{GLboolean, GLvoid};
use crate::gles::util::PalettedTextureFormat;
use crate::mem::{ConstPtr, GuestUSize, Mem};
use crate::window::{GLContext, GLVersion, Window};
use touchHLE_gl_bindings::gl21compat as gl21;
use touchHLE_gl_bindings::gl30;

/// `GL_RGB565`: an ES-era sized internal format that some apps pass to
/// `glTexImage2D`. It doesn't exist in desktop GL 2.1.
const GL_RGB565: GLenum = 0x8d62;

/// `GL_PROGRAM_POINT_SIZE`/`GL_VERTEX_PROGRAM_POINT_SIZE`: lets a vertex
/// shader set the point size, as on ES 2.0.
const GL_PROGRAM_POINT_SIZE: GLenum = 0x8642;

/// Emulated ES2 "default framebuffer" (framebuffer object 0).
///
/// In EAGL, when an app binds framebuffer 0 and renders, the rendering goes
/// to the renderbuffer it attached to its `CAEAGLLayer`. Desktop GL has no
/// such concept (framebuffer 0 is the on-screen window surface, which we
/// cannot read back from for compositing). We therefore allocate an offscreen
/// color renderbuffer (plus a depth/stencil renderbuffer, which the default
/// framebuffer always has in ES) whenever the guest binds framebuffer 0, and
/// blit from it into the real drawable renderbuffer on present.
#[derive(Default)]
pub struct Gles2DefaultFramebuffer {
    /// Host framebuffer object standing in for "framebuffer 0".
    /// Zero means it has not been created yet.
    fbo: GLuint,
    color_renderbuffer: GLuint,
    depth_stencil_renderbuffer: GLuint,
    /// Size the default framebuffer was last allocated at.
    size: (GuestUSize, GuestUSize),
    /// The guest-visible framebuffer binding (what the guest last passed to
    /// `glBindFramebuffer` for `GL_FRAMEBUFFER`/`GL_DRAW_FRAMEBUFFER`).
    /// Zero means the guest is rendering to the (emulated) default
    /// framebuffer.
    current_guest_framebuffer: GLuint,
    /// Wrapper FBOs for renderbuffers that the guest binds as framebuffers
    /// (the EAGL idiom: the drawable renderbuffer *is* the framebuffer).
    framebuffer_wrappers: std::collections::HashMap<GLuint, GLuint>,
    /// The guest's color<->depth/stencil renderbuffer pairing, as recorded
    /// from `glFramebufferRenderbuffer` calls (EAGL idiom: the color
    /// renderbuffer's name is used as the framebuffer).
    color_stencil_pairs: std::collections::HashMap<GLuint, GLuint>,
    /// Framebuffer names the guest created via `glGenFramebuffers`. Used to
    /// distinguish guest FBO binds from EAGL-idiom binds of renderbuffer
    /// names (desktop GL keeps FBO and RBO names in separate namespaces, so
    /// a guest FBO and a host renderbuffer can share the same numeric name).
    guest_fbo_names: std::collections::HashSet<GLuint>,
    /// Drawable size in pixels, captured when the context is made current.
    /// Used as a fallback size for the emulated default framebuffer when the
    /// guest binds framebuffer 0 with no renderbuffer bound.
    drawable_size: (GuestUSize, GuestUSize),
}

impl Gles2DefaultFramebuffer {
    /// Make sure the backing storage exists and matches `size`.
    fn allocate(&mut self, size: (GuestUSize, GuestUSize)) {
        let (width, height) = size;
        if self.fbo != 0 && self.size == size {
            return;
        }
        unsafe {
            if self.fbo == 0 {
                let mut fbo = 0;
                gl30::GenFramebuffers(1, &mut fbo);
                let mut rb = 0;
                gl30::GenRenderbuffers(1, &mut rb);
                let mut ds = 0;
                gl30::GenRenderbuffers(1, &mut ds);
                self.fbo = fbo;
                self.color_renderbuffer = rb;
                self.depth_stencil_renderbuffer = ds;
            }
            // The guest may have a renderbuffer and both framebuffer
            // bindings in use. Internal calls must not disturb them, or
            // `presentRenderbuffer:` cannot find the drawable's renderbuffer.
            let old_draw_binding = self.get_binding(gl30::DRAW_FRAMEBUFFER_BINDING);
            let old_read_binding = self.get_binding(gl30::READ_FRAMEBUFFER_BINDING);
            let old_renderbuffer_binding = self.get_binding(gl21::RENDERBUFFER_BINDING_EXT);
            gl30::BindFramebuffer(gl30::FRAMEBUFFER, self.fbo);
            gl30::BindRenderbuffer(gl30::RENDERBUFFER, self.color_renderbuffer);
            gl30::RenderbufferStorage(
                gl30::RENDERBUFFER,
                gl21::RGBA8,
                width as GLsizei,
                height as GLsizei,
            );
            gl30::BindRenderbuffer(gl30::RENDERBUFFER, self.depth_stencil_renderbuffer);
            gl30::RenderbufferStorage(
                gl30::RENDERBUFFER,
                gl30::DEPTH24_STENCIL8,
                width as GLsizei,
                height as GLsizei,
            );
            gl30::BindRenderbuffer(gl30::RENDERBUFFER, 0);
            gl30::FramebufferRenderbuffer(
                gl30::FRAMEBUFFER,
                gl30::COLOR_ATTACHMENT0,
                gl30::RENDERBUFFER,
                self.color_renderbuffer,
            );
            gl30::FramebufferRenderbuffer(
                gl30::FRAMEBUFFER,
                gl30::DEPTH_STENCIL_ATTACHMENT,
                gl30::RENDERBUFFER,
                self.depth_stencil_renderbuffer,
            );
            let status = gl30::CheckFramebufferStatus(gl30::FRAMEBUFFER);
            if status != gl30::FRAMEBUFFER_COMPLETE {
                log!(
                    "Warning: GLES2 default framebuffer is incomplete (status {:#x}, {}x{})",
                    status,
                    width,
                    height
                );
            }
            gl30::BindRenderbuffer(gl21::RENDERBUFFER_EXT, old_renderbuffer_binding as GLuint);
            gl30::BindFramebuffer(gl30::READ_FRAMEBUFFER, old_read_binding as GLuint);
            gl30::BindFramebuffer(gl30::DRAW_FRAMEBUFFER, old_draw_binding as GLuint);
        }
        self.size = size;
    }

    /// Handle a guest `glBindFramebuffer` call for `target`.
    ///
    /// Framebuffer 0 is remapped to the emulated default framebuffer; other
    /// names pass through unchanged. The guest-visible binding is tracked so
    /// that it survives context activation switches.
    fn bind(&mut self, target: GLenum, framebuffer: GLuint) {
        match target {
            x if x == gl30::FRAMEBUFFER || x == gl30::DRAW_FRAMEBUFFER => {
                self.current_guest_framebuffer = framebuffer;
            }
            _ => {}
        }
        let mut size = unsafe {
            let rb = self.get_binding(gl21::RENDERBUFFER_BINDING_EXT);
            if rb == 0 {
                (0, 0)
            } else {
                (
                    self.get_renderbuffer_parameter(rb as GLuint, gl21::RENDERBUFFER_WIDTH_EXT)
                        as _,
                    self.get_renderbuffer_parameter(rb as GLuint, gl21::RENDERBUFFER_HEIGHT_EXT)
                        as _,
                )
            }
        };
        if size == (0, 0) {
            // No renderbuffer bound: keep the current size, or use the
            // drawable's size. Otherwise framebuffer 0 would map to the real
            // window framebuffer, whose content we cannot composite.
            size = if self.size != (0, 0) {
                self.size
            } else {
                self.drawable_size
            };
        }
        if framebuffer == 0 && size != (0, 0) {
            self.allocate(size);
        }
        let host_framebuffer = if framebuffer == 0 && self.fbo != 0 {
            self.fbo
        } else {
            framebuffer
        };
        unsafe {
            gl30::BindFramebuffer(target, host_framebuffer);
        }
    }

    /// Get (or lazily create) a framebuffer object with `renderbuffer`
    /// attached, for EAGL-style "bind the drawable renderbuffer as the
    /// framebuffer" usage. Depth-format renderbuffers are attached as the
    /// depth attachment instead of the color attachment.
    fn wrapper_fbo_for_renderbuffer(&mut self, renderbuffer: GLuint) -> GLuint {
        if let Some(&fbo) = self.framebuffer_wrappers.get(&renderbuffer) {
            return fbo;
        }
        let fbo = unsafe {
            let mut fbo = 0;
            gl30::GenFramebuffers(1, &mut fbo);
            // Determine whether this renderbuffer holds color or depth data.
            gl30::BindRenderbuffer(gl21::RENDERBUFFER_EXT, renderbuffer);
            let mut internal_format = 0;
            gl30::GetRenderbufferParameteriv(
                gl21::RENDERBUFFER_EXT,
                0x8D44, /* GL_RENDERBUFFER_INTERNAL_FORMAT_OES */
                &mut internal_format,
            );
            let is_depth = internal_format == gl21::DEPTH_COMPONENT as GLint
                || internal_format == gl21::DEPTH_COMPONENT16 as GLint
                || internal_format == 0x81a5 /* GL_DEPTH_COMPONENT24 */
                || internal_format == 0x81a6 /* GL_DEPTH_COMPONENT32 */
                || internal_format == gl30::DEPTH_COMPONENT16 as GLint;
            gl30::BindFramebuffer(gl21::FRAMEBUFFER_EXT, fbo);
            if is_depth {
                gl30::FramebufferRenderbuffer(
                    gl21::FRAMEBUFFER_EXT,
                    gl30::DEPTH_ATTACHMENT,
                    gl21::RENDERBUFFER_EXT,
                    renderbuffer,
                );
            } else {
                gl30::FramebufferRenderbuffer(
                    gl21::FRAMEBUFFER_EXT,
                    gl30::COLOR_ATTACHMENT0,
                    gl21::RENDERBUFFER_EXT,
                    renderbuffer,
                );
            }
            let stencil_rb = self
                .color_stencil_pairs
                .get(&renderbuffer)
                .copied()
                .unwrap_or(0);
            if stencil_rb != 0 {
                gl30::FramebufferRenderbuffer(
                    gl21::FRAMEBUFFER_EXT,
                    gl30::STENCIL_ATTACHMENT,
                    gl21::RENDERBUFFER_EXT,
                    stencil_rb,
                );
            }
            gl30::BindFramebuffer(gl21::FRAMEBUFFER_EXT, 0);
            fbo
        };
        self.framebuffer_wrappers.insert(renderbuffer, fbo);
        fbo
    }

    /// Re-apply the guest-visible framebuffer binding after a context
    /// activation (the real GL binding may have been changed by internal
    /// code or by another context).
    fn sync_on_activate(&mut self) {
        // The guest shares this GL context with touchHLE's host-side GLES
        // machinery (the framebuffer-0 blit, the GLES1 wrapper's shader-state
        // save/restore, the compositor). Those calls can record GL errors,
        // which would otherwise leak into the guest's sticky error state and
        // get misattributed to guest calls (on real iOS, ES1 and ES2 lived in
        // separate contexts, so this couldn't happen). Drain the error flags
        // here so each guest call starts clean.
        unsafe {
            let mut i = 0;
            while gl21::GetError() != 0 && i < 16 {
                i += 1;
            }
        }
        let guest = self.current_guest_framebuffer;
        if guest == 0 && self.fbo == 0 {
            // Fresh context: desktop framebuffer 0 is bound, which matches
            // the guest's view of things (until the emulated default
            // framebuffer is created).
            return;
        }
        if guest != 0 && !self.guest_fbo_names.contains(&guest) {
            // EAGL idiom: re-bind the wrapper FBO for the renderbuffer.
            let fbo = self.wrapper_fbo_for_renderbuffer(guest);
            unsafe {
                gl30::BindFramebuffer(gl30::FRAMEBUFFER, fbo);
            }
        } else {
            self.bind(gl30::FRAMEBUFFER, guest);
        }
    }

    unsafe fn get_binding(&self, pname: GLenum) -> GLint {
        let mut value = 0;
        gl21::GetIntegerv(pname, &mut value);
        value
    }

    unsafe fn get_renderbuffer_parameter(&self, renderbuffer: GLuint, pname: GLenum) -> GLint {
        // Save and restore the binding: the guest's binding is read later to
        // find the drawable on present.
        let old_binding = self.get_binding(gl21::RENDERBUFFER_BINDING_EXT);
        let mut value = 0;
        gl30::BindRenderbuffer(gl21::RENDERBUFFER_EXT, renderbuffer);
        gl30::GetRenderbufferParameteriv(gl21::RENDERBUFFER_EXT, pname, &mut value);
        gl30::BindRenderbuffer(gl21::RENDERBUFFER_EXT, old_binding as GLuint);
        value
    }

    /// Blit the emulated default framebuffer into `renderbuffer`, which
    /// should be the renderbuffer currently bound to `GL_RENDERBUFFER`
    /// (i.e. the drawable's renderbuffer, as far as the guest is concerned).
    fn blit_to_renderbuffer(&mut self, renderbuffer: GLuint) {
        if renderbuffer != 0 && self.current_guest_framebuffer == renderbuffer {
            // EAGL idiom: the drawable's renderbuffer *is* the guest's draw
            // target, so the frame content is already in it. (The zero check
            // matters: guest framebuffer 0 with no renderbuffer bound must
            // not match this case.)
            return;
        }
        if self.fbo == 0 {
            // The guest never rendered to the default framebuffer.
            return;
        }
        let (width, height) = unsafe {
            (
                self.get_renderbuffer_parameter(renderbuffer, gl21::RENDERBUFFER_WIDTH_EXT)
                    as GuestUSize,
                self.get_renderbuffer_parameter(renderbuffer, gl21::RENDERBUFFER_HEIGHT_EXT)
                    as GuestUSize,
            )
        };
        if width == 0 || height == 0 {
            return;
        }
        // Do not reallocate the default framebuffer here: it holds the frame
        // we are about to present, and resizing destroys the contents. If
        // the sizes differ (e.g. right after a resize), the blit scales.
        let (src_width, src_height) = self.size;
        if src_width == 0 || src_height == 0 {
            return;
        }
        unsafe {
            let old_draw = self.get_binding(gl30::DRAW_FRAMEBUFFER_BINDING);
            let old_read = self.get_binding(gl30::READ_FRAMEBUFFER_BINDING);
            // Attach the drawable's renderbuffer to a temporary framebuffer
            // and blit into it. Reuse the emulated default framebuffer's
            // sibling FBO trick: attach to a fresh FBO each present, it's
            // cheap (the renderbuffer itself is untouched).
            let mut dst_fbo = 0;
            gl30::GenFramebuffers(1, &mut dst_fbo);
            gl30::BindFramebuffer(gl30::DRAW_FRAMEBUFFER, dst_fbo);
            gl30::FramebufferRenderbuffer(
                gl30::DRAW_FRAMEBUFFER,
                gl30::COLOR_ATTACHMENT0,
                gl30::RENDERBUFFER,
                renderbuffer,
            );
            gl30::BindFramebuffer(gl30::READ_FRAMEBUFFER, self.fbo);
            gl30::BlitFramebuffer(
                0,
                0,
                src_width as GLint,
                src_height as GLint,
                0,
                0,
                width as GLint,
                height as GLint,
                gl30::COLOR_BUFFER_BIT,
                gl30::LINEAR,
            );
            gl30::DeleteFramebuffers(1, &dst_fbo);
            // Restore the guest's binding state ("framebuffer 0").
            gl30::BindFramebuffer(gl30::READ_FRAMEBUFFER, old_read as GLuint);
            gl30::BindFramebuffer(gl30::DRAW_FRAMEBUFFER, old_draw as GLuint);
        }
    }
}

pub struct GLES2OnGL2Context {
    /// Runs the fixed-function presentation blit (and any other
    /// [GLES]-trait consumers) in the same GL context as the guest.
    pub(crate) inner: GLES1OnGL2Context,
    /// State for the emulated ES2 default framebuffer (framebuffer 0).
    default_framebuffer: Gles2DefaultFramebuffer,
    /// Whether the context is a GL 3.3 Core context. Core profile has no
    /// fixed-function pipeline and no implicit VAO 0.
    core_profile: bool,
    /// Default vertex array object for core profile. Zero until the context
    /// first becomes current.
    default_vao: GLuint,
    /// Guest client-side vertex/index array state and streaming buffers
    /// (core profile only).
    client_arrays: ClientArrayState,
}

impl GLES2OnGL2Context {
    /// Whether the GLES2-on-GL2 layer runs on an ES 3.0 context rather than a
    /// desktop GL 2.1 compatibility context. True on Android (where no
    /// desktop GL exists), or when forced via
    /// `TOUCHHLE_FORCE_GLES3_CONTEXT=1` (useful for testing the ES 3.0 code
    /// path on desktop).
    pub fn uses_gles3_context() -> bool {
        cfg!(target_os = "android") || std::env::var_os("TOUCHHLE_FORCE_GLES3_CONTEXT").is_some()
    }

    /// Whether a new context should be a GL 3.3 Core context. False on
    /// Android and when `TOUCHHLE_FORCE_GL21_CONTEXT=1` is set.
    pub fn prefers_core_context() -> bool {
        !Self::uses_gles3_context() && std::env::var_os("TOUCHHLE_FORCE_GL21_CONTEXT").is_none()
    }

    pub fn new(window: &mut Window) -> Result<Self, String> {
        if Self::uses_gles3_context() {
            return Self::new_with_version(window, GLVersion::GLES30);
        }
        if Self::prefers_core_context() {
            match Self::new_with_version(window, GLVersion::GL33Core) {
                Ok(ctx) => return Ok(ctx),
                Err(err) => {
                    log!(
                        "Warning: could not create a GL 3.3 Core context ({}), falling back to GL 2.1",
                        err
                    );
                }
            }
        }
        Self::new_with_version(window, GLVersion::GL21Compat)
    }

    fn new_with_version(window: &mut Window, version: GLVersion) -> Result<Self, String> {
        let core_profile = matches!(version, GLVersion::GL33Core);
        let gl_ctx: GLContext = window.create_gl_context(version)?;
        let mut inner = GLES1OnGL2Context::new_with_context(gl_ctx);
        if core_profile {
            // The fixed-function adapter saves and restores vertex-array
            // state, which needs a bound VAO on core profile, and it can only
            // draw with the fixed-function pipeline. Do not use it.
            inner.save_shader_state = false;
        }
        Ok(Self {
            inner,
            default_framebuffer: Gles2DefaultFramebuffer::default(),
            core_profile,
            default_vao: 0,
            client_arrays: ClientArrayState::default(),
        })
    }

    /// Bind the default vertex array object and enable programmable point
    /// size, as an ES 2.0 driver does. Required before any draw on core
    /// profile, which has no implicit VAO 0.
    fn ensure_core_state(&mut self) {
        if !self.core_profile {
            return;
        }
        unsafe {
            if self.default_vao == 0 {
                gl30::GenVertexArrays(1, &mut self.default_vao);
            }
            gl30::BindVertexArray(self.default_vao);
            gl30::Enable(GL_PROGRAM_POINT_SIZE);
        }
    }

    /// Whether this context is a GL 3.3 Core context.
    pub fn is_core_profile(&self) -> bool {
        self.core_profile
    }

    /// Make the shared GL context current for guest-facing GLES2 calls.
    ///
    /// Unlike [GLESContext::make_current] (which prepares the context for a
    /// fixed-function blit and saves shader state), this leaves the guest's
    /// shader state untouched, since the guest is about to make its own GL
    /// calls.
    pub fn make_current_gles2<'gl_ctx, 'win: 'gl_ctx>(
        &'gl_ctx mut self,
        window: &'win mut Window,
    ) -> GLES2Active<'gl_ctx> {
        self.inner.make_gl_current(window);
        self.ensure_core_state();
        let (_, _, width, height) = window.viewport();
        self.default_framebuffer.drawable_size = (width, height);
        self.default_framebuffer.sync_on_activate();
        GLES2Active {
            default_framebuffer: &mut self.default_framebuffer,
            core_profile: self.core_profile,
            client_arrays: &mut self.client_arrays,
        }
    }

    /// Blit the emulated default framebuffer into the drawable renderbuffer
    /// (the renderbuffer currently bound to `GL_RENDERBUFFER`), then read it
    /// back as RGBA for the RAM presentation path. Returns
    /// `(pixels, width, height)`, or `None` if the default framebuffer has
    /// never been used. Part of `presentRenderbuffer:`.
    pub fn present_and_read_default_framebuffer(
        &mut self,
        window: &mut Window,
    ) -> Option<(Vec<u8>, u32, u32)> {
        self.present_default_framebuffer(window);
        self.fb0_read_rgba(window)
    }

    pub fn fb0_read_rgba(&mut self, window: &mut Window) -> Option<(Vec<u8>, u32, u32)> {
        if self.default_framebuffer.fbo == 0 {
            return None;
        }
        let mut active = self.make_current_gles2(window);
        active.fb0_read_rgba()
    }

    pub fn present_default_framebuffer(&mut self, window: &mut Window) {
        let active = self.make_current_gles2(window);
        unsafe {
            let renderbuffer = active.get_binding(gl21::RENDERBUFFER_BINDING_EXT) as GLuint;
            active
                .default_framebuffer
                .blit_to_renderbuffer(renderbuffer);
        }
    }
}

impl GLESContext for GLES2OnGL2Context {
    fn description() -> &'static str {
        "OpenGL ES 2.0 via touchHLE GLES2-on-GL2 layer"
    }

    fn new(window: &mut Window) -> Result<Self, String> {
        Self::new(window)
    }

    fn make_current<'gl_ctx, 'win: 'gl_ctx>(
        &'gl_ctx mut self,
        window: &'win mut Window,
    ) -> Box<dyn GLES + 'gl_ctx> {
        self.inner.make_gl_current(window);
        self.ensure_core_state();
        self.inner.make_current(window)
    }

    unsafe fn make_current_unchecked_for_window<'gl_ctx>(
        &'gl_ctx mut self,
        make_current_fn: &mut dyn FnMut(&GLContext),
        loader_fn: &mut dyn FnMut(&'static str) -> *const std::ffi::c_void,
    ) -> Box<dyn GLES + 'gl_ctx> {
        self.inner
            .make_current_unchecked_for_window(make_current_fn, loader_fn)
    }

    fn as_gles2_on_gl2_mut(&mut self) -> Option<&mut GLES2OnGL2Context> {
        Some(self)
    }
}

/// An active GLES2 context. GL calls are made directly through the global
/// `gl21compat` bindings, which are loaded by
/// [GLES2OnGL2Context::make_current_gles2] and remain valid across contexts
/// from the same driver.
pub struct GLES2Active<'a> {
    pub(crate) default_framebuffer: &'a mut Gles2DefaultFramebuffer,
    pub(crate) core_profile: bool,
    client_arrays: &'a mut ClientArrayState,
}

impl<'a> GLES2Active<'a> {
    /// Whether the active context is a GL 3.3 Core context.
    pub fn is_core_profile(&self) -> bool {
        self.core_profile
    }
    /// Access to the guest's color<->depth/stencil renderbuffer pairing map
    /// (used by `glFramebufferRenderbuffer` under the EAGL idiom).
    pub fn default_framebuffer_pairing_mut(
        &mut self,
    ) -> Option<&mut std::collections::HashMap<GLuint, GLuint>> {
        Some(&mut self.default_framebuffer.color_stencil_pairs)
    }

    /// The guest-visible framebuffer binding (renderbuffer name under the
    /// EAGL idiom, or a guest-created FBO name, or 0).
    pub fn current_guest_framebuffer(&self) -> GLuint {
        self.default_framebuffer.current_guest_framebuffer
    }

    /// Handle a guest `glBindFramebuffer`/`glBindFramebufferOES` call.
    ///
    /// Framebuffer 0 is remapped to the emulated default framebuffer, and
    /// renderbuffer names bound as framebuffers (the EAGL idiom, where the
    /// drawable renderbuffer *is* the framebuffer) are wrapped in a generated
    /// framebuffer object that has the renderbuffer attached.
    pub fn bind_framebuffer(&mut self, target: GLenum, framebuffer: GLuint) {
        unsafe {
            if framebuffer != 0
                && !self
                    .default_framebuffer
                    .guest_fbo_names
                    .contains(&framebuffer)
                && gl30::IsRenderbuffer(framebuffer) != 0
            {
                // EAGL idiom: the guest bound a renderbuffer name (the
                // drawable's storage) as a framebuffer.
                let fbo = self
                    .default_framebuffer
                    .wrapper_fbo_for_renderbuffer(framebuffer);
                if target == gl30::FRAMEBUFFER || target == gl30::DRAW_FRAMEBUFFER {
                    self.default_framebuffer.current_guest_framebuffer = framebuffer;
                }
                gl30::BindFramebuffer(target, fbo);
            } else {
                self.default_framebuffer.bind(target, framebuffer);
            }
        }
    }

    /// Record a framebuffer name the guest created via `glGenFramebuffers`.
    pub fn record_guest_fbo_name(&mut self, framebuffer: GLuint) {
        self.default_framebuffer.guest_fbo_names.insert(framebuffer);
    }

    /// Forget a framebuffer name the guest deleted with
    /// `glDeleteFramebuffers`. If the name is not forgotten, a renderbuffer
    /// that later reuses the same numeric name is misrouted as a guest FBO.
    pub fn forget_guest_fbo_name(&mut self, framebuffer: GLuint) {
        let dfb = &mut self.default_framebuffer;
        dfb.guest_fbo_names.remove(&framebuffer);
        if dfb.current_guest_framebuffer == framebuffer {
            // Deleting the bound framebuffer reverts the binding to the
            // default framebuffer, as on a real driver.
            dfb.bind(gl30::FRAMEBUFFER, 0);
        }
    }

    /// Forget a renderbuffer the guest deleted with `glDeleteRenderbuffers`,
    /// so the wrapper framebuffer and the recorded color/stencil pairing do
    /// not outlive it. The host framebuffer object is deleted, which prevents
    /// a leak.
    pub fn forget_renderbuffer(&mut self, renderbuffer: GLuint) {
        let dfb = &mut self.default_framebuffer;
        if let Some(fbo) = dfb.framebuffer_wrappers.remove(&renderbuffer) {
            unsafe {
                gl30::DeleteFramebuffers(1, &fbo);
            }
        }
        dfb.color_stencil_pairs.remove(&renderbuffer);
        dfb.color_stencil_pairs
            .retain(|_, stencil| *stencil != renderbuffer);
        if dfb.current_guest_framebuffer == renderbuffer {
            dfb.bind(gl30::FRAMEBUFFER, 0);
        }
    }

    /// Read the emulated default framebuffer's pixels as RGBA (converts from
    /// the internal BGRA layout), for the layer-compositing present path.
    /// Returns `(pixels, width, height)`, or `None` if nothing was ever bound.
    pub fn fb0_read_rgba(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        let fb = &self.default_framebuffer;
        if fb.fbo == 0 {
            return None;
        }
        let (width, height) = fb.size;
        if width == 0 || height == 0 {
            return None;
        }
        let old_draw = unsafe {
            let mut v: GLint = 0;
            gl21::GetIntegerv(gl30::DRAW_FRAMEBUFFER_BINDING, &mut v);
            v
        };
        unsafe {
            gl30::BindFramebuffer(gl30::FRAMEBUFFER, fb.fbo);
            gl30::ReadBuffer(gl30::COLOR_ATTACHMENT0);
        }
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        unsafe {
            gl30::ReadPixels(
                0,
                0,
                width as GLsizei,
                height as GLsizei,
                gl30::BGRA,
                gl30::UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut _,
            );
        }
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        unsafe { gl30::BindFramebuffer(gl30::FRAMEBUFFER, old_draw as GLuint) };
        Some((pixels, width, height))
    }

    unsafe fn get_binding(&self, pname: GLenum) -> GLint {
        let mut value = 0;
        gl21::GetIntegerv(pname, &mut value);
        value
    }
}
impl<'a> GLES2Active<'a> {
    /// Handle a guest `glTexImage2D` call, papering over differences between
    /// the guest's view of OpenGL ES 2.0 and the host's desktop GL 2.1, in
    /// the same spirit as the GLES 1.1 layer (see
    /// `GLES1OnGL2Context::TexImage2D`).
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn tex_image_2d(
        &mut self,
        target: GLenum,
        level: GLint,
        internalformat: GLint,
        width: GLsizei,
        height: GLsizei,
        border: GLint,
        format: GLenum,
        type_: GLenum,
        pixels: *const GLvoid,
    ) {
        // GL_IMG_texture_format_BGRA8888 doesn't exist on desktop GL, so
        // swizzle the data to RGBA and upload that instead.
        if format == gles11::BGRA_EXT && type_ == gles11::UNSIGNED_BYTE {
            let internalformat = if internalformat as GLenum == gles11::BGRA_EXT {
                gles11::RGBA as GLint
            } else {
                map_es2_internal_format(internalformat)
            };
            if pixels.is_null() {
                gl21::TexImage2D(
                    target,
                    level,
                    internalformat,
                    width,
                    height,
                    border,
                    gles11::RGBA,
                    gles11::UNSIGNED_BYTE,
                    std::ptr::null(),
                );
            } else {
                let count = width as usize * height as usize * 4;
                let rgba: Vec<u8> =
                    unsafe { std::slice::from_raw_parts(pixels.cast::<u8>(), count) }
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
                        .collect();
                gl21::TexImage2D(
                    target,
                    level,
                    internalformat,
                    width,
                    height,
                    border,
                    gles11::RGBA,
                    gles11::UNSIGNED_BYTE,
                    rgba.as_ptr() as *const GLvoid,
                );
            }
            return;
        }
        // Core profile has no GL_ALPHA/GL_LUMINANCE internal formats, but ES
        // 2.0 apps use them for alpha masks and font atlases. Expand the
        // pixels to RGBA so those textures keep working.
        if self.core_profile
            && type_ == gles11::UNSIGNED_BYTE
            && matches!(
                format,
                gles11::ALPHA | gles11::LUMINANCE | gles11::LUMINANCE_ALPHA
            )
        {
            if pixels.is_null() {
                gl21::TexImage2D(
                    target,
                    level,
                    gles11::RGBA as GLint,
                    width,
                    height,
                    border,
                    gles11::RGBA,
                    gles11::UNSIGNED_BYTE,
                    std::ptr::null(),
                );
            } else {
                let rgba = expand_to_rgba(pixels.cast(), format, width, height);
                gl21::TexImage2D(
                    target,
                    level,
                    gles11::RGBA as GLint,
                    width,
                    height,
                    border,
                    gles11::RGBA,
                    gles11::UNSIGNED_BYTE,
                    rgba.as_ptr() as *const GLvoid,
                );
            }
            return;
        }
        let internalformat = map_es2_internal_format(internalformat);
        gl21::TexImage2D(
            target,
            level,
            internalformat,
            width,
            height,
            border,
            format,
            type_,
            pixels,
        );
    }

    /// Handle a guest `glTexSubImage2D` call.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn tex_sub_image_2d(
        &mut self,
        target: GLenum,
        level: GLint,
        xoffset: GLint,
        yoffset: GLint,
        width: GLsizei,
        height: GLsizei,
        format: GLenum,
        type_: GLenum,
        pixels: *const GLvoid,
    ) {
        // GL_IMG_texture_format_BGRA8888 doesn't exist on desktop GL, so
        // swizzle the data to RGBA and upload that instead.
        if format == gles11::BGRA_EXT && type_ == gles11::UNSIGNED_BYTE && !pixels.is_null() {
            let count = width as usize * height as usize * 4;
            let rgba: Vec<u8> = unsafe { std::slice::from_raw_parts(pixels.cast::<u8>(), count) }
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
                .collect();
            gl21::TexSubImage2D(
                target,
                level,
                xoffset,
                yoffset,
                width,
                height,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                rgba.as_ptr() as *const GLvoid,
            );
            return;
        }
        // See tex_image_2d: core profile has no GL_ALPHA/GL_LUMINANCE, so
        // expand those pixels to RGBA.
        if self.core_profile
            && type_ == gles11::UNSIGNED_BYTE
            && !pixels.is_null()
            && matches!(
                format,
                gles11::ALPHA | gles11::LUMINANCE | gles11::LUMINANCE_ALPHA
            )
        {
            let rgba = expand_to_rgba(pixels.cast(), format, width, height);
            gl21::TexSubImage2D(
                target,
                level,
                xoffset,
                yoffset,
                width,
                height,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                rgba.as_ptr() as *const GLvoid,
            );
            return;
        }
        gl21::TexSubImage2D(
            target, level, xoffset, yoffset, width, height, format, type_, pixels,
        );
    }

    /// Handle a guest `glCompressedTexImage2D` call.
    ///
    /// Like the GLES 1.1 layer, compressed formats that don't exist on
    /// desktop GL (PVRTC, paletted textures) are decoded in software and
    /// uploaded as ordinary uncompressed textures. Unsupported formats are
    /// tolerated with a warning instead of being forwarded (where they'd
    /// fail and leave the texture empty) or aborting emulation.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn compressed_tex_image_2d(
        &mut self,
        target: GLenum,
        level: GLint,
        internalformat: GLenum,
        width: GLsizei,
        height: GLsizei,
        border: GLint,
        image_size: GLsizei,
        data: *const GLvoid,
    ) {
        let data = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), image_size as usize) };

        // IMG_texture_compression_pvrtc (only on Imagination/Apple GPUs):
        // decode to RGBA and upload, like the GLES 1.1 layer does.
        let is_2bit =
            match internalformat {
                gles11::COMPRESSED_RGB_PVRTC_2BPPV1_IMG
                | gles11::COMPRESSED_RGBA_PVRTC_2BPPV1_IMG => Some(true),
                gles11::COMPRESSED_RGB_PVRTC_4BPPV1_IMG
                | gles11::COMPRESSED_RGBA_PVRTC_4BPPV1_IMG => Some(false),
                // Not PVRTC; fall through to the paletted-format handling.
                _ => None,
            };
        if let Some(is_2bit) = is_2bit {
            let pixels = crate::image::decode_pvrtc(data, is_2bit, width as u32, height as u32);
            gl21::TexImage2D(
                target,
                level,
                gles11::RGBA as GLint,
                width,
                height,
                border,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                pixels.as_ptr() as *const GLvoid,
            );
            return;
        }

        // OES_compressed_paletted_texture: decompress and upload the palette
        // entries, like the GLES 1.1 layer does.
        if let Some(PalettedTextureFormat {
            index_is_nibble,
            palette_entry_format,
            palette_entry_type,
        }) = PalettedTextureFormat::get_info(internalformat)
        {
            let palette_entry_size = match palette_entry_type {
                gl21::UNSIGNED_BYTE => match palette_entry_format {
                    gl21::RGB => 3,
                    gl21::RGBA => 4,
                    _ => unreachable!(),
                },
                gl21::UNSIGNED_SHORT_5_6_5
                | gl21::UNSIGNED_SHORT_4_4_4_4
                | gl21::UNSIGNED_SHORT_5_5_5_1 => 2,
                _ => unreachable!(),
            };
            let palette_entry_count = if index_is_nibble { 16 } else { 256 };
            let palette_size = palette_entry_size * palette_entry_count;

            let index_count = width as usize * height as usize;
            let (index_word_size, index_word_count) = if index_is_nibble {
                (1, index_count.div_ceil(2))
            } else {
                (4, index_count.div_ceil(4))
            };
            let indices_size = index_word_size * index_word_count;

            assert!(level == 0);
            assert_eq!(data.len(), palette_size + indices_size);
            let (palette, indices) = data.split_at(palette_size);

            let mut decoded = Vec::<u8>::with_capacity(palette_entry_size * index_count);
            for i in 0..index_count {
                let index = if index_is_nibble {
                    (indices[i / 2] >> ((1 - (i % 2)) * 4)) & 0xf
                } else {
                    indices[i]
                } as usize;
                let palette_entry = &palette[index * palette_entry_size..][..palette_entry_size];
                decoded.extend_from_slice(palette_entry);
            }

            gl21::TexImage2D(
                target,
                level,
                palette_entry_format as _,
                width,
                height,
                border,
                palette_entry_format,
                palette_entry_type,
                decoded.as_ptr() as *const GLvoid,
            );
            return;
        }

        log!(
            "Warning: GLES2 CompressedTexImage2D with unsupported internal format {:#x}; ignoring it",
            internalformat
        );
    }
}

/// Maximum number of vertex attributes (the ES 2.0 minimum; desktop GL 3.3
/// Core guarantees at least 16).
const MAX_VERTEX_ATTRIBS: usize = 16;

/// Size in bytes of one component of a `glVertexAttribPointer` type, or
/// `None` if the type is not a valid vertex attribute type.
fn attrib_component_size(type_: GLenum) -> Option<usize> {
    match type_ {
        gl21::BYTE | gl21::UNSIGNED_BYTE => Some(1),
        gl21::SHORT | gl21::UNSIGNED_SHORT => Some(2),
        gl21::FLOAT => Some(4),
        // GL_FIXED: not part of ES 2.0, but accepted by desktop GL.
        0x140c => Some(4),
        _ => None,
    }
}

/// Size in bytes of one index for `glDrawElements`.
fn index_component_size(type_: GLenum) -> Option<usize> {
    match type_ {
        gl21::UNSIGNED_BYTE => Some(1),
        gl21::UNSIGNED_SHORT => Some(2),
        gl21::UNSIGNED_INT => Some(4),
        _ => None,
    }
}

/// The guest's state for one vertex attribute array that points into guest
/// memory (a "client-side" array, with no buffer object bound).
#[derive(Clone, Copy)]
struct ClientAttrib {
    size: GLint,
    type_: GLenum,
    normalized: GLboolean,
    stride: GLsizei,
    /// Guest virtual address of the first vertex.
    guest_addr: GuestUSize,
}

impl ClientAttrib {
    fn element_size(&self) -> usize {
        attrib_component_size(self.type_).unwrap() * self.size as usize
    }
    fn effective_stride(&self) -> usize {
        if self.stride == 0 {
            self.element_size()
        } else {
            self.stride as usize
        }
    }
    /// Guest address and length in bytes of the data for vertices
    /// `0..vertex_count`. Returns `None` on arithmetic overflow.
    fn byte_range(&self, vertex_count: usize) -> Option<(GuestUSize, usize)> {
        let len = (vertex_count - 1)
            .checked_mul(self.effective_stride())?
            .checked_add(self.element_size())?;
        Some((self.guest_addr, len))
    }
}

/// Per-context state for emulating client-side vertex and index arrays on
/// GL 3.3 Core, where `glVertexAttribPointer` and `glDrawElements` require
/// buffer objects. The guest's client arrays are copied into streaming
/// buffers at draw time.
#[derive(Default)]
struct ClientArrayState {
    attribs: [Option<ClientAttrib>; MAX_VERTEX_ATTRIBS],
    stream_vbo: GLuint,
    stream_ebo: GLuint,
}

impl<'a> GLES2Active<'a> {
    /// Handle a guest `glVertexAttribPointer` call on core profile.
    ///
    /// With a buffer object bound, the pointer is an offset and passes
    /// straight through. With no buffer object bound, the pointer refers to
    /// guest memory; core profile rejects that, so remember the state and
    /// copy the data into a streaming buffer at draw time instead.
    pub unsafe fn core_vertex_attrib_pointer(
        &mut self,
        index: GLuint,
        size: GLint,
        type_: GLenum,
        normalized: GLboolean,
        stride: GLsizei,
        pointer: GuestUSize,
    ) {
        let idx = index as usize;
        if idx >= MAX_VERTEX_ATTRIBS {
            // Out-of-range attribute index: a real ES 2.0 implementation
            // records GL_INVALID_VALUE and ignores the call.
            return;
        }
        let mut buffer_binding: GLint = 0;
        gl21::GetIntegerv(gl21::ARRAY_BUFFER_BINDING, &mut buffer_binding);
        if buffer_binding != 0 {
            self.client_arrays.attribs[idx] = None;
            gl21::VertexAttribPointer(
                index,
                size,
                type_,
                normalized,
                stride,
                pointer as usize as *const GLvoid,
            );
            return;
        }
        let Some(component_size) = attrib_component_size(type_) else {
            return;
        };
        if !(1..=4).contains(&size) || stride < 0 {
            return;
        }
        let element_size = component_size * size as usize;
        if stride != 0 && (stride as usize) < element_size {
            return;
        }
        self.client_arrays.attribs[idx] = Some(ClientAttrib {
            size,
            type_,
            normalized,
            stride,
            guest_addr: pointer,
        });
    }

    /// Bitmask of enabled vertex attributes that use client-side arrays.
    unsafe fn client_attrib_mask(&self) -> u32 {
        let mut mask = 0;
        for (i, attrib) in self.client_arrays.attribs.iter().enumerate() {
            if attrib.is_none() {
                continue;
            }
            let mut enabled: GLint = 0;
            gl21::GetVertexAttribiv(
                i as GLuint,
                gl21::VERTEX_ATTRIB_ARRAY_ENABLED,
                &mut enabled,
            );
            if enabled != 0 {
                mask |= 1 << i;
            }
        }
        mask
    }

    /// Get (or lazily create) the streaming buffer object for client-side
    /// vertex or index arrays.
    unsafe fn stream_buffer(&mut self, vertex: bool) -> GLuint {
        let slot = if vertex {
            &mut self.client_arrays.stream_vbo
        } else {
            &mut self.client_arrays.stream_ebo
        };
        if *slot == 0 {
            gl21::GenBuffers(1, slot);
        }
        *slot
    }

    /// Copy the client-side vertex arrays in `mask` (vertices
    /// `0..vertex_count`) into the streaming vertex buffer and point the
    /// host attributes at it. Restores the ARRAY_BUFFER binding.
    unsafe fn upload_client_attribs(
        &mut self,
        mem: &Mem,
        mask: u32,
        vertex_count: usize,
    ) -> bool {
        let stream_vbo = self.stream_buffer(true);
        if stream_vbo == 0 {
            return false;
        }
        let mut old_array_buffer: GLint = 0;
        gl21::GetIntegerv(gl21::ARRAY_BUFFER_BINDING, &mut old_array_buffer);
        // Assemble all arrays into one tightly packed upload, each starting
        // at a 4-byte aligned offset.
        let mut data: Vec<u8> = Vec::new();
        let mut offsets = [0usize; MAX_VERTEX_ATTRIBS];
        for i in 0..MAX_VERTEX_ATTRIBS {
            if mask & (1 << i) == 0 {
                continue;
            }
            let Some(attrib) = self.client_arrays.attribs[i] else {
                continue;
            };
            let Some((guest_addr, len)) = attrib.byte_range(vertex_count) else {
                return false;
            };
            let bytes = mem.bytes_at(ConstPtr::<u8>::from_bits(guest_addr), len as GuestUSize);
            while data.len() % 4 != 0 {
                data.push(0);
            }
            offsets[i] = data.len();
            data.extend_from_slice(bytes);
        }
        gl21::BindBuffer(gl21::ARRAY_BUFFER, stream_vbo);
        gl21::BufferData(
            gl21::ARRAY_BUFFER,
            data.len() as isize,
            data.as_ptr() as *const GLvoid,
            gl21::STREAM_DRAW,
        );
        for i in 0..MAX_VERTEX_ATTRIBS {
            if mask & (1 << i) == 0 {
                continue;
            }
            let Some(attrib) = self.client_arrays.attribs[i] else {
                continue;
            };
            gl21::VertexAttribPointer(
                i as GLuint,
                attrib.size,
                attrib.type_,
                attrib.normalized,
                attrib.stride,
                offsets[i] as *const GLvoid,
            );
        }
        gl21::BindBuffer(gl21::ARRAY_BUFFER, old_array_buffer as GLuint);
        true
    }

    /// Handle a guest `glDrawArrays` call on core profile, bridging
    /// client-side vertex arrays through the streaming vertex buffer.
    pub unsafe fn core_draw_arrays(
        &mut self,
        mem: &Mem,
        mode: GLenum,
        first: GLint,
        count: GLsizei,
    ) {
        let mask = self.client_attrib_mask();
        if mask == 0 || first < 0 || count <= 0 {
            gl21::DrawArrays(mode, first, count);
            return;
        }
        let Some(vertex_count) = (first as usize).checked_add(count as usize) else {
            return;
        };
        if !self.upload_client_attribs(mem, mask, vertex_count) {
            return;
        }
        gl21::DrawArrays(mode, first, count);
    }

    /// Handle a guest `glDrawElements` call on core profile, bridging
    /// client-side vertex arrays and client-side index arrays through
    /// streaming buffers.
    pub unsafe fn core_draw_elements(
        &mut self,
        mem: &Mem,
        mode: GLenum,
        count: GLsizei,
        type_: GLenum,
        indices: GuestUSize,
    ) {
        let pointer = indices as usize as *const GLvoid;
        let mask = self.client_attrib_mask();
        let mut element_buffer: GLint = 0;
        gl21::GetIntegerv(gl21::ELEMENT_ARRAY_BUFFER_BINDING, &mut element_buffer);
        if mask == 0 && element_buffer != 0 {
            // All arrays and the index array are in buffer objects already.
            gl21::DrawElements(mode, count, type_, pointer);
            return;
        }
        let Some(index_size) = index_component_size(type_) else {
            gl21::DrawElements(mode, count, type_, pointer);
            return;
        };
        if count <= 0 {
            gl21::DrawElements(mode, count, type_, pointer);
            return;
        }
        let Some(index_bytes_len) = (count as usize).checked_mul(index_size) else {
            return;
        };

        // Get the index data, either from guest memory or from the buffer
        // object the guest bound.
        let index_bytes: Vec<u8> = if element_buffer == 0 {
            mem.bytes_at(
                ConstPtr::<u8>::from_bits(indices),
                index_bytes_len as GuestUSize,
            )
            .to_vec()
        } else {
            let mut bytes = vec![0u8; index_bytes_len];
            gl21::GetBufferSubData(
                gl21::ELEMENT_ARRAY_BUFFER,
                indices as isize,
                index_bytes_len as isize,
                bytes.as_mut_ptr() as *mut GLvoid,
            );
            bytes
        };
        // The attribute upload must cover every vertex the indices can
        // address, i.e. vertices 0..=max_index.
        let max_index = match type_ {
            gl21::UNSIGNED_BYTE => index_bytes.iter().map(|&b| b as usize).max().unwrap_or(0),
            gl21::UNSIGNED_SHORT => index_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_ne_bytes(*c) as usize)
                .max()
                .unwrap_or(0),
            gl21::UNSIGNED_INT => index_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_ne_bytes(*c) as usize)
                .max()
                .unwrap_or(0),
            _ => 0,
        };
        let Some(vertex_count) = max_index.checked_add(1) else {
            return;
        };
        if mask != 0 && !self.upload_client_attribs(mem, mask, vertex_count) {
            return;
        }
        if element_buffer == 0 {
            // Client-side index array: upload it to the streaming element
            // buffer and draw from there.
            let stream_ebo = self.stream_buffer(false);
            if stream_ebo == 0 {
                return;
            }
            gl21::BindBuffer(gl21::ELEMENT_ARRAY_BUFFER, stream_ebo);
            gl21::BufferData(
                gl21::ELEMENT_ARRAY_BUFFER,
                index_bytes_len as isize,
                index_bytes.as_ptr() as *const GLvoid,
                gl21::STREAM_DRAW,
            );
            gl21::DrawElements(mode, count, type_, std::ptr::null());
            gl21::BindBuffer(gl21::ELEMENT_ARRAY_BUFFER, 0);
        } else {
            gl21::DrawElements(mode, count, type_, pointer);
        }
    }
}

/// Expand ES 2.0 `GL_ALPHA`, `GL_LUMINANCE` and `GL_LUMINANCE_ALPHA` pixels
/// to RGBA, which is the closest format that a GL 3.3 Core profile accepts.
///
/// # Safety
/// `pixels` must point to `width * height` pixels of `format` (two bytes per
/// pixel for `GL_LUMINANCE_ALPHA`).
unsafe fn expand_to_rgba(
    pixels: *const u8,
    format: GLenum,
    width: GLsizei,
    height: GLsizei,
) -> Vec<u8> {
    let count = width.max(0) as usize * height.max(0) as usize;
    match format {
        gles11::ALPHA => {
            let src = std::slice::from_raw_parts(pixels, count);
            let mut out = Vec::with_capacity(count * 4);
            for &a in src {
                out.extend_from_slice(&[0, 0, 0, a]);
            }
            out
        }
        gles11::LUMINANCE => {
            let src = std::slice::from_raw_parts(pixels, count);
            let mut out = Vec::with_capacity(count * 4);
            for &l in src {
                out.extend_from_slice(&[l, l, l, 255]);
            }
            out
        }
        gles11::LUMINANCE_ALPHA => {
            let src = std::slice::from_raw_parts(pixels, count * 2);
            let mut out = Vec::with_capacity(count * 4);
            for &[lum, alpha] in src.as_chunks::<2>().0 {
                out.extend_from_slice(&[lum, lum, lum, alpha]);
            }
            out
        }
        _ => unreachable!(),
    }
}

/// Map an ES 2.0 internal format to an equivalent that desktop GL 2.1
/// accepts. Desktop GL 2.1 lacks some sized internal formats that apps may
/// (sometimes wrongly) pass.
fn map_es2_internal_format(internalformat: GLint) -> GLint {
    match internalformat as GLenum {
        GL_RGB565 => gles11::RGB as GLint,
        gles11::BGRA_EXT => gles11::RGBA as GLint,
        _ => internalformat,
    }
}
