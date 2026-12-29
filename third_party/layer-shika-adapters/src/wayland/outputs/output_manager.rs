use crate::{
    errors::{LayerShikaError, Result},
    rendering::egl::context_factory::RenderContextFactory,
    rendering::slint_integration::platform::CustomSlintPlatform,
    wayland::{
        config::{LayerSurfaceConfig, WaylandSurfaceConfig},
        shell_adapter::WaylandShellSystem,
        surfaces::{
            app_state::AppState,
            event_context::SharedPointerSerial,
            layer_surface::{SurfaceCtx, SurfaceSetupParams},
            popup_manager::{PopupContext, PopupManager},
            surface_builder::SurfaceStateBuilder,
            surface_state::SurfaceState,
        },
    },
};
use layer_shika_domain::value_objects::{
    output_handle::OutputHandle,
    output_info::OutputInfo,
};
use log::{info, warn};
use slint::PhysicalSize;
use smithay_client_toolkit::reexports::protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::ZwlrLayerShellV1;
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use wayland_client::{
    backend::ObjectId,
    protocol::{wl_compositor::WlCompositor, wl_output::WlOutput, wl_pointer::WlPointer},
    Connection, Proxy, QueueHandle,
};
use wayland_protocols::{
    wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    wp::viewporter::client::wp_viewporter::WpViewporter,
};

use super::OutputMapping;

pub struct OutputManagerContext {
    pub compositor: WlCompositor,
    pub layer_shell: ZwlrLayerShellV1,
    pub fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    pub viewporter: Option<WpViewporter>,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    pub render_factory: Rc<RenderContextFactory>,
    pub popup_context: PopupContext,
    pub pointer: Rc<WlPointer>,
    pub shared_serial: Rc<SharedPointerSerial>,
    pub connection: Rc<Connection>,
    /// Needed to hand hotplug-created windows to Slint: `ComponentDefinition::create()`
    /// obtains its window adapter from the platform's pending-window queue, so any
    /// window built after startup must be pushed there first.
    pub platform: Rc<CustomSlintPlatform>,
}

impl OutputManagerContext {
    pub const fn connection(&self) -> &Rc<Connection> {
        &self.connection
    }
}

struct PendingOutput {
    proxy: WlOutput,
    #[allow(dead_code)]
    output_id: ObjectId,
    info: OutputInfo,
    size: PhysicalSize,
}

pub struct OutputManager {
    context: OutputManagerContext,
    config: WaylandSurfaceConfig,
    pub(crate) layer_surface_config: LayerSurfaceConfig,
    output_mapping: OutputMapping,
    pending_outputs: RefCell<HashMap<ObjectId, PendingOutput>>,
}

impl OutputManager {
    pub(crate) fn new(
        context: OutputManagerContext,
        config: WaylandSurfaceConfig,
        layer_surface_config: LayerSurfaceConfig,
    ) -> Self {
        Self {
            context,
            config,
            layer_surface_config,
            output_mapping: OutputMapping::new(),
            pending_outputs: RefCell::new(HashMap::new()),
        }
    }

    pub fn register_output(
        &mut self,
        output: WlOutput,
        _queue_handle: &QueueHandle<AppState>,
    ) -> OutputHandle {
        let output_id = output.id();
        let handle = self.output_mapping.insert(output_id.clone());

        info!(
            "Registered new output with handle {handle:?}, id {:?}",
            output_id
        );

        let info = OutputInfo::new(handle);

        self.pending_outputs.borrow_mut().insert(
            output_id.clone(),
            PendingOutput {
                proxy: output,
                output_id,
                info,
                size: PhysicalSize::default(),
            },
        );

        handle
    }

    pub fn set_pending_output_size(&self, output_id: &ObjectId, size: PhysicalSize) {
        if let Some(pending) = self.pending_outputs.borrow_mut().get_mut(output_id) {
            pending.size = size;
        }
    }

    pub fn finalize_output(
        &self,
        output_id: &ObjectId,
        app_state: &mut AppState,
        queue_handle: &QueueHandle<AppState>,
    ) -> Result<()> {
        let mut pending = self.pending_outputs.borrow_mut();

        let Some(pending_output) = pending.remove(output_id) else {
            return Err(LayerShikaError::InvalidInput {
                message: format!("No pending output found for id {output_id:?}"),
            });
        };

        let handle = pending_output.info.handle();
        let mut info = pending_output.info.clone();

        let is_primary = app_state
            .get_output_info(handle)
            .map_or_else(|| app_state.output_registry().is_empty(), OutputInfo::is_primary);
        info.set_primary(is_primary);

        // Prefer the live registry entry (populated by wl_output events since the
        // Global event) over the bare pending info, so policies that look at
        // name/primary see real data.
        let policy_allows = app_state
            .get_output_info(handle)
            .map_or_else(
                || self.config.output_policy.should_render(&info),
                |live| self.config.output_policy.should_render(live),
            );
        if !policy_allows {
            info!(
                "Skipping output {:?} due to output policy (primary: {})",
                output_id, is_primary
            );
            return Ok(());
        }

        info!(
            "Finalizing output {:?} (handle: {handle:?}, primary: {})",
            output_id, is_primary
        );

        let (surface, main_surface_id) =
            self.create_window_for_output(&pending_output, queue_handle)?;

        app_state.add_output(
            output_id,
            self.config.surface_handle,
            &self.config.surface_name,
            main_surface_id,
            surface,
        );

        Ok(())
    }

    fn create_window_for_output(
        &self,
        pending_output: &PendingOutput,
        queue_handle: &QueueHandle<AppState>,
    ) -> Result<(SurfaceState, ObjectId)> {
        let setup_params = SurfaceSetupParams {
            compositor: &self.context.compositor,
            output: &pending_output.proxy,
            layer_shell: &self.context.layer_shell,
            fractional_scale_manager: self.context.fractional_scale_manager.as_ref(),
            viewporter: self.context.viewporter.as_ref(),
            queue_handle,
            layer: self.config.layer,
            namespace: self.config.namespace.clone(),
        };

        let surface_ctx = SurfaceCtx::setup(&setup_params, &self.layer_surface_config);
        let main_surface_id = surface_ctx.surface.id();

        let window = WaylandShellSystem::initialize_renderer(
            &surface_ctx.surface,
            &self.config,
            &self.context.render_factory,
        )?;

        // Queue the window with the Slint platform BEFORE creating the component:
        // ComponentDefinition::create() pulls its window adapter from this queue.
        // Without this, hotplug surface creation fails with "no pending popup".
        self.context.platform.add_window(Rc::clone(&window));

        let mut builder = SurfaceStateBuilder::new()
            .with_component_definition(self.config.component_definition.clone())
            .with_compilation_result(self.config.compilation_result.clone())
            .with_surface(Rc::clone(&surface_ctx.surface))
            .with_layer_surface(Rc::clone(&surface_ctx.layer_surface))
            .with_scale_factor(self.config.scale_factor)
            .with_height(self.config.height)
            .with_width(self.config.width)
            .with_output_size(pending_output.size)
            .with_exclusive_zone(self.config.exclusive_zone)
            .with_connection(Rc::clone(self.context.connection()))
            .with_pointer(Rc::clone(&self.context.pointer))
            .with_window(Rc::clone(&window))
            .with_dmabuf(self.context.dmabuf.clone());

        if let Some(fs) = &surface_ctx.fractional_scale {
            builder = builder.with_fractional_scale(Rc::clone(fs));
        }

        if let Some(vp) = &surface_ctx.viewport {
            builder = builder.with_viewport(Rc::clone(vp));
        }

        let mut window_state =
            SurfaceState::new(builder).map_err(|e| LayerShikaError::WindowConfiguration {
                message: e.to_string(),
            })?;

        let popup_manager = Rc::new(PopupManager::new(
            self.context.popup_context.clone(),
            Rc::clone(window_state.display_metrics()),
        ));

        window_state.set_popup_manager(Rc::clone(&popup_manager));
        window_state.set_shared_pointer_serial(Rc::clone(&self.context.shared_serial));

        Ok((window_state, main_surface_id))
    }

    pub fn remove_output(&mut self, output_id: &ObjectId, app_state: &mut AppState) {
        // Outputs bound at startup only exist in the app-level mapping, so fall
        // back to it when this manager never registered the output itself.
        let handle = self
            .output_mapping
            .remove(output_id)
            .or_else(|| app_state.get_handle_by_output_id(output_id));

        if let Some(handle) = handle {
            info!("Removing output {handle:?} (id: {output_id:?})");

            let removed_windows = app_state.remove_output(handle);
            if removed_windows.is_empty() {
                warn!("No window found for output handle {handle:?}");
            } else {
                info!(
                    "Cleaned up {} window(s) for output {handle:?}",
                    removed_windows.len()
                );
            }
        }

        if self.pending_outputs.borrow_mut().remove(output_id).is_some() {
            info!("Removed pending output {output_id:?}");
        }
    }

    pub fn get_handle_by_output_id(&self, output_id: &ObjectId) -> Option<OutputHandle> {
        self.output_mapping.get(output_id)
    }

    pub fn has_pending_output(&self, output_id: &ObjectId) -> bool {
        self.pending_outputs.borrow().contains_key(output_id)
    }

    pub fn pending_output_count(&self) -> usize {
        self.pending_outputs.borrow().len()
    }
}
