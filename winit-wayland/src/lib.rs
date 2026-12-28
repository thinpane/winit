//! # Winit's Wayland backend.
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.
//! * `wayland-csd-adwaita-notitlebar`.

#![allow(clippy::mutable_key_type)]
#![warn(clippy::exhaustive_enums)]

use std::ffi::c_void;
use std::hash::BuildHasher;
use std::ptr::NonNull;

use dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::DataTransferId;
use winit_core::event_loop::ActiveEventLoop as CoreActiveEventLoop;
use winit_core::window::{
    ActivationToken, PlatformWindowAttributes, Window as CoreWindow, WindowId,
};

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

mod data_transfer;
mod dialog;
mod event_loop;
mod output;
mod popup;
mod seat;
mod state;
mod types;
mod window;

pub use self::data_transfer::{DataOffer, DragSource, MimeData, MimeType};
pub use self::event_loop::{ActiveEventLoop, EventLoop};
pub use self::popup::Popup;
pub use self::window::Window;
use crate::dialog::Dialog;

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

/// Additional methods when building event loop that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

/// Which of a window's edges the compositor has tiled against something.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TiledEdges {
    /// The window's left edge is tiled against the screen or another window.
    pub left: bool,
    /// The window's right edge is tiled against the screen or another window.
    pub right: bool,
    /// The window's top edge is tiled against the screen or another window.
    pub top: bool,
    /// The window's bottom edge is tiled against the screen or another window.
    pub bottom: bool,
}

impl TiledEdges {
    /// No edge is tiled. The window floats free.
    pub const NONE: Self = Self { left: false, right: false, top: false, bottom: false };

    /// Whether any edge is tiled.
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;

    /// Gets the window's tiled state, that is which of its edges the compositor
    /// has snapped against the screen or other windows (GNOME Super+Left /
    /// Super+Right / drag to a screen edge) without maximizing it.
    ///
    /// Client-side decorations need this per edge. A tiled edge goes edge to edge
    /// like a maximized one, so the shadow margin must go, while the free edges
    /// keep their resize handles, which the compositor still honors.
    ///
    /// Returns [`None`] on X11, which exposes no tiling state.
    fn tiled_edges(&self) -> Option<TiledEdges>;

    /// Sets the window's content margin, that is how far the app's own content
    /// sits inside the window's surface, the space where it draws decorations of
    /// its own, like the shadow margin around a client-side-decorated window.
    ///
    /// The margin becomes the xdg-shell window geometry, in logical points, so the
    /// compositor positions, snaps and tiles against the content instead of the
    /// whole surface. Applied on every resize, taking effect at the next configure
    /// ack.
    ///
    /// A no-op on X11.
    fn set_content_margin(&self, left: u32, top: u32, right: u32, bottom: u32);

    /// Sets the part of the window's surface that takes the mouse and touches, in logical points.
    /// Elsewhere, like in a shadow, they go to what's behind the window. [`None`] is all of it.
    ///
    /// It replaces what [`Window::set_cursor_hittest`] did, takes effect with the next frame, and
    /// doesn't follow the window's size. A no-op on X11.
    ///
    /// [`Window::set_cursor_hittest`]: CoreWindow::set_cursor_hittest
    fn set_input_region(&self, region: Option<(LogicalPosition<i32>, LogicalSize<i32>)>);
}

impl WindowExtWayland for dyn CoreWindow + '_ {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        if let Some(window) = self.cast_ref::<Window>() {
            return window.xdg_toplevel();
        }
        self.cast_ref::<Dialog>()?.xdg_toplevel()
    }

    #[inline]
    fn tiled_edges(&self) -> Option<TiledEdges> {
        if let Some(window) = self.cast_ref::<Window>() {
            return Some(window.common.tiled_edges());
        }
        Some(self.cast_ref::<Dialog>()?.common.tiled_edges())
    }

    #[inline]
    fn set_content_margin(&self, left: u32, top: u32, right: u32, bottom: u32) {
        if let Some(window) = self.cast_ref::<Window>() {
            window.common.set_content_margin(left, top, right, bottom);
        } else if let Some(dialog) = self.cast_ref::<Dialog>() {
            dialog.common.set_content_margin(left, top, right, bottom);
        }
    }

    #[inline]
    fn set_input_region(&self, region: Option<(LogicalPosition<i32>, LogicalSize<i32>)>) {
        if let Some(window) = self.cast_ref::<Window>() {
            window.common.set_input_region(region);
        } else if let Some(dialog) = self.cast_ref::<Dialog>() {
            dialog.common.set_input_region(region);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationName {
    pub(crate) general: String,
    pub(crate) instance: String,
}

/// Window attributes methods specific to Wayland.
#[derive(Debug, Clone)]
pub struct WindowAttributesWayland {
    pub(crate) name: Option<ApplicationName>,
    pub(crate) activation_token: Option<ActivationToken>,
    pub(crate) prefer_csd: bool,
    pub(crate) client_side_decorations: bool,
}

impl Default for WindowAttributesWayland {
    fn default() -> Self {
        Self {
            name: None,
            activation_token: None,
            prefer_csd: false,
            client_side_decorations: true,
        }
    }
}

impl WindowAttributesWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    #[inline]
    pub fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.name = Some(ApplicationName { general: general.into(), instance: instance.into() });
        self
    }

    /// Sets an activation token to use when creating the window.
    ///
    /// The activation token allows the compositor to grant focus to the new window,
    /// overriding focus-stealing prevention. Obtain a token via
    /// [`Window::request_activation_token`].
    #[inline]
    pub fn with_activation_token(mut self, token: ActivationToken) -> Self {
        self.activation_token = Some(token);
        self
    }

    /// Builds the window with a given preference for client-side decorations.
    ///
    /// When set to `true`, the window will tell the compositor that it prefers
    /// client-side decorations, even if server-side decorations are available.
    /// When set to `false` (the default), the window will indicate a preference
    /// for server-side decorations.
    #[inline]
    pub fn with_prefer_csd(mut self, prefer_csd: bool) -> Self {
        self.prefer_csd = prefer_csd;
        self
    }

    /// Sets whether winit draws decorations itself when the compositor doesn't.
    ///
    /// Without them, [`Window::is_decorated`] says whether the compositor does, so that the app can
    /// draw its own otherwise. It's known once the window has been created, and may change with
    /// any redraw.
    ///
    /// The default is `true`.
    ///
    /// [`Window::is_decorated`]: CoreWindow::is_decorated
    #[inline]
    pub fn with_client_side_decorations(mut self, client_side_decorations: bool) -> Self {
        self.client_side_decorations = client_side_decorations;
        self
    }
}

impl PlatformWindowAttributes for WindowAttributesWayland {
    fn box_clone(&self) -> Box<dyn PlatformWindowAttributes> {
        Box::from(self.clone())
    }
}

/// Get the WindowId out of the surface.
#[inline]
fn make_wid(surface: &WlSurface) -> WindowId {
    WindowId::from_raw(surface.id().as_ptr() as usize)
}

/// Create a `DataTransferId` for the given data device and serial.
///
/// It's currently unclear if this will result in the same ID when transferring to the same
/// application.
#[inline]
fn make_data_transfer_id(data_device_id: ObjectId, serial: u32) -> DataTransferId {
    const BUILD_HASHER: foldhash::fast::FixedState = foldhash::fast::FixedState::with_seed(0);

    DataTransferId::from_raw(BUILD_HASHER.hash_one((data_device_id, serial)) as i64)
}

/// The default routine does floor, but we need round on Wayland.
fn logical_to_physical_rounded(size: LogicalSize<u32>, scale_factor: f64) -> PhysicalSize<u32> {
    let width = size.width as f64 * scale_factor;
    let height = size.height as f64 * scale_factor;
    (width.round(), height.round()).into()
}

/// Converts an image buffer to a Wayland buffer (`wl_buffer`)
fn image_to_buffer(
    width: i32,
    height: i32,
    data: &[u8],
    format: Format,
    pool: &mut SlotPool,
) -> Result<Buffer, CreateBufferError> {
    let (buffer, canvas) = pool.create_buffer(width, height, 4 * width, format)?;

    let data_chunks = data.as_chunks::<4>();
    let canvas_chunks = canvas.as_chunks_mut::<4>();
    for (canvas_chunk, rgba) in canvas_chunks.0.iter_mut().zip(data_chunks.0.iter()) {
        // Alpha in buffer is premultiplied.
        let alpha = rgba[3] as f32 / 255.;
        let r = (rgba[0] as f32 * alpha) as u32;
        let g = (rgba[1] as f32 * alpha) as u32;
        let b = (rgba[2] as f32 * alpha) as u32;
        let color = ((rgba[3] as u32) << 24) + (r << 16) + (g << 8) + b;
        *canvas_chunk = color.to_le_bytes();
    }

    Ok(buffer)
}
