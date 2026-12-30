use crate::errors::Result;
use crate::rendering::femtovg::renderable_window::{RenderState, RenderableWindow};
use crate::wayland::managed_proxies::{
    ManagedWlSurface, ManagedZwlrLayerSurfaceV1, ManagedWpFractionalScaleV1, ManagedWpViewport,
};
use crate::wayland::surfaces::dimensions::SurfaceDimensionsExt;
use layer_shika_domain::surface_dimensions::SurfaceDimensions;
use log::{error, info};
use slint::PhysicalSize;
use smithay_client_toolkit::reexports::protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wayland_client::backend::{protocol::Message, Backend, ObjectData, ObjectId};
use wayland_client::protocol::{wl_callback::WlCallback, wl_surface};
use wayland_client::Proxy;
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1::{ZwpLinuxDmabufFeedbackV1, EVT_DONE_OPCODE},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};

struct FrameCallback {
    pending: Arc<AtomicBool>,
}

impl ObjectData for FrameCallback {
    fn event(
        self: Arc<Self>,
        _backend: &Backend,
        _msg: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        self.pending.store(false, Ordering::Release);
        None
    }

    fn destroyed(&self, _object_id: ObjectId) {}
}

struct FeedbackDone {
    changed: Arc<AtomicBool>,
}

impl ObjectData for FeedbackDone {
    fn event(
        self: Arc<Self>,
        _backend: &Backend,
        msg: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        if msg.opcode == EVT_DONE_OPCODE {
            self.changed.store(true, Ordering::Release);
        }
        None
    }

    fn destroyed(&self, _object_id: ObjectId) {}
}

struct BufferFeedback {
    proxy: ZwpLinuxDmabufFeedbackV1,
    changed: Arc<AtomicBool>,
}

impl BufferFeedback {
    fn subscribe(dmabuf: &ZwpLinuxDmabufV1, surface: &wl_surface::WlSurface) -> Option<Self> {
        let changed = Arc::new(AtomicBool::new(false));
        let done = Arc::new(FeedbackDone {
            changed: Arc::clone(&changed),
        });
        dmabuf
            .send_constructor(
                zwp_linux_dmabuf_v1::Request::GetSurfaceFeedback {
                    surface: surface.clone(),
                },
                done,
            )
            .inspect_err(|e| error!("Failed to subscribe to buffer feedback: {e}"))
            .ok()
            .map(|proxy| Self { proxy, changed })
    }

    fn take_change(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for BufferFeedback {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalingMode {
    FractionalWithViewport,
    FractionalOnly,
    Integer,
}

pub struct SurfaceRendererParams<W: RenderableWindow> {
    pub window: Rc<W>,
    pub surface: ManagedWlSurface,
    pub layer_surface: ManagedZwlrLayerSurfaceV1,
    pub viewport: Option<ManagedWpViewport>,
    pub fractional_scale: Option<ManagedWpFractionalScaleV1>,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    pub height: u32,
    pub size: PhysicalSize,
}

pub struct SurfaceRenderer<W: RenderableWindow> {
    // Field order is drop order, and the order matters on the wire. Every
    // object that hangs off the wl_surface (the layer-surface role, the
    // viewport, the fractional-scale object) has to be destroyed before the
    // wl_surface itself. Hyprland destroys the layer-surface resource when
    // its wl_surface goes, so a `zwlr_layer_surface_v1.destroy` sent after
    // `wl_surface.destroy` targets an object the compositor no longer has.
    // That is a fatal `invalid object` protocol error, and it kills the
    // connection. This struct is dropped whenever an output is removed, so
    // keep `surface` last.
    window: Rc<W>,
    layer_surface: ManagedZwlrLayerSurfaceV1,
    viewport: Option<ManagedWpViewport>,
    fractional_scale: Option<ManagedWpFractionalScaleV1>,
    buffer_feedback: Option<BufferFeedback>,
    surface: ManagedWlSurface,
    frame_pending: Arc<AtomicBool>,
    height: u32,
    size: PhysicalSize,
    logical_size: PhysicalSize,
}

impl<W: RenderableWindow> SurfaceRenderer<W> {
    #[must_use]
    pub fn new(params: SurfaceRendererParams<W>) -> Self {
        let buffer_feedback = params
            .dmabuf
            .and_then(|dmabuf| BufferFeedback::subscribe(&dmabuf, &params.surface));
        Self {
            window: params.window,
            buffer_feedback,
            surface: params.surface,
            frame_pending: Arc::new(AtomicBool::new(false)),
            layer_surface: params.layer_surface,
            viewport: params.viewport,
            fractional_scale: params.fractional_scale,
            height: params.height,
            size: params.size,
            logical_size: PhysicalSize::default(),
        }
    }

    pub fn render_frame_if_dirty(&self) -> Result<()> {
        let egl_has_unread_feedback = self
            .buffer_feedback
            .as_ref()
            .is_some_and(BufferFeedback::take_change);
        if egl_has_unread_feedback {
            RenderableWindow::request_redraw(self.window.as_ref());
        }
        let frame_pending = self.frame_pending.load(Ordering::Acquire);
        if matches!(self.window.render_state().get(), RenderState::Clean)
            || (frame_pending && !egl_has_unread_feedback)
        {
            return Ok(());
        }
        if !frame_pending {
            self.request_frame_callback();
        }
        self.window
            .render_frame_if_dirty()
            .inspect_err(|_| self.frame_pending.store(false, Ordering::Release))
    }

    fn request_frame_callback(&self) {
        let callback = Arc::new(FrameCallback {
            pending: Arc::clone(&self.frame_pending),
        });
        self.frame_pending.store(true, Ordering::Release);
        if let Err(e) = self
            .surface
            .send_constructor::<WlCallback>(wl_surface::Request::Frame {}, callback)
        {
            self.frame_pending.store(false, Ordering::Release);
            error!("Failed to request a frame callback: {e}");
        }
    }

    pub const fn window(&self) -> &Rc<W> {
        &self.window
    }

    pub fn layer_surface(&self) -> Rc<ZwlrLayerSurfaceV1> {
        Rc::clone(self.layer_surface.inner())
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub const fn size(&self) -> PhysicalSize {
        self.size
    }

    const fn determine_scaling_mode(&self) -> ScalingMode {
        if self.fractional_scale.is_some() && self.viewport.is_some() {
            ScalingMode::FractionalWithViewport
        } else if self.fractional_scale.is_some() {
            ScalingMode::FractionalOnly
        } else {
            ScalingMode::Integer
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn configure_slint_window(
        &self,
        dimensions: &SurfaceDimensions,
        mode: ScalingMode,
        scale_factor: f32,
    ) {
        match mode {
            ScalingMode::FractionalWithViewport => {
                self.window.set_scale_factor(scale_factor);
                self.window
                    .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                        dimensions.logical_width() as f32,
                        dimensions.logical_height() as f32,
                    )));
            }
            ScalingMode::FractionalOnly => {
                self.window
                    .set_scale_factor(dimensions.buffer_scale() as f32);
                self.window
                    .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                        dimensions.logical_width() as f32,
                        dimensions.logical_height() as f32,
                    )));
            }
            ScalingMode::Integer => {
                self.window.set_scale_factor(scale_factor);
                self.window.set_size(slint::WindowSize::Physical(
                    dimensions.to_slint_physical_size(),
                ));
            }
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn configure_wayland_surface(&self, dimensions: &SurfaceDimensions, mode: ScalingMode) {
        match mode {
            ScalingMode::FractionalWithViewport => {
                self.surface.set_buffer_scale(1);
                if let Some(viewport) = &self.viewport {
                    viewport.set_destination(
                        dimensions.logical_width() as i32,
                        dimensions.logical_height() as i32,
                    );
                }
            }
            ScalingMode::FractionalOnly | ScalingMode::Integer => {
                self.surface.set_buffer_scale(dimensions.buffer_scale());
            }
        }

        self.surface.commit();
    }

    pub fn update_size(&mut self, width: u32, height: u32, scale_factor: f32) {
        if width == 0 || height == 0 {
            info!("Skipping update_size with zero dimension: {width}x{height}");
            return;
        }

        let dimensions = match SurfaceDimensions::calculate(width, height, scale_factor) {
            Ok(d) => d,
            Err(e) => {
                error!("Failed to calculate surface dimensions: {e}");
                return;
            }
        };

        self.apply_surface_dimensions(dimensions, scale_factor);
    }

    pub fn apply_surface_dimensions(&mut self, dimensions: SurfaceDimensions, scale_factor: f32) {
        let scaling_mode = self.determine_scaling_mode();

        info!(
            "Updating window size: logical {}x{}, physical {}x{}, scale {}, buffer_scale {}, mode {:?}",
            dimensions.logical_width(),
            dimensions.logical_height(),
            dimensions.physical_width(),
            dimensions.physical_height(),
            scale_factor,
            dimensions.buffer_scale(),
            scaling_mode
        );

        self.configure_slint_window(&dimensions, scaling_mode, scale_factor);
        self.configure_wayland_surface(&dimensions, scaling_mode);

        info!("Window physical size: {:?}", self.window.size());

        self.size = dimensions.to_slint_physical_size();
        self.logical_size = dimensions.to_slint_logical_size();
        RenderableWindow::request_redraw(self.window.as_ref());
    }

    pub const fn logical_size(&self) -> PhysicalSize {
        self.logical_size
    }

    pub const fn fractional_scale(&self) -> Option<&ManagedWpFractionalScaleV1> {
        self.fractional_scale.as_ref()
    }

    pub fn commit_surface(&self) {
        self.surface.commit();
    }
}
