use dictation_types::{GuiControl, GuiState, GuiStatus};
use hypr_slint_runtime::WakeHandle;
use layer_shika::prelude::*;
use slint_interpreter::CompilationResult;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info};

use crate::{
    apply_state, load_overlay, monitor, note_desktop_appearance, portal_appearance,
    spawn_channel_listener, spawn_ui_clock, spawn_ui_file_watcher, user_ui_file,
    AppearancePreference, CompiledOverlay, GuiResult, SharedState, Spinner, UiClock,
    EXIT_CODE_RELOAD, OVERLAY_COMPONENT,
};

const EXIT_CODE_SURFACES_LOST: i32 = 1;

const SURFACE_LOSS_GRACE: Duration = Duration::from_secs(10);

const COMPOSITOR_SETTLE: Duration = Duration::from_secs(3);

impl UiClock {
    fn note_surface_count(&self, count: usize) {
        let mut empty_since = self.empty_since.lock().expect("surface deadline poisoned");
        match (count, empty_since.is_some()) {
            (0, false) => *empty_since = Some(Instant::now()),
            (1.., true) => *empty_since = None,
            _ => {}
        }
    }

    fn finish_wake(&self) {
        let mut generation = self.generation.lock().expect("UI clock poisoned");
        *generation = generation.wrapping_add(1);
        self.changed.notify_one();
    }

    pub(crate) fn next_maintenance(&self, now: Instant) -> Option<Duration> {
        if self.wake.is_pending() {
            return None;
        }
        let topology = monitor::pending_compositor_change()
            .map(|changed| changed + COMPOSITOR_SETTLE)
            .map(|deadline| deadline.saturating_duration_since(now));
        let surfaces = *self.empty_since.lock().expect("surface deadline poisoned");
        let surfaces = surfaces
            .map(|empty| empty + SURFACE_LOSS_GRACE)
            .map(|deadline| deadline.saturating_duration_since(now));
        [topology, surfaces].into_iter().flatten().min()
    }
}

pub fn run_integrated(
    gui_control_tx: broadcast::Sender<GuiControl>,
    spectrum_tx: broadcast::Sender<Vec<f32>>,
    gui_status_tx: mpsc::Sender<GuiStatus>,
    runtime_handle: tokio::runtime::Handle,
    appearance: AppearancePreference,
) -> GuiResult<()> {
    info!("Starting slint-gui (integrated mode)");

    let shared_state = Arc::new(RwLock::new(SharedState::new(appearance)));

    let (wake_sender, wake_receiver) = layer_shika::calloop::channel::channel();
    let wake = WakeHandle::new(move || {
        let _ = wake_sender.send(());
    });
    let clock = UiClock::new(wake);
    let mut wake_receiver = Some(wake_receiver);

    let reload_flag = Arc::new(AtomicBool::new(false));

    let gui_control_rx = gui_control_tx.subscribe();
    let spectrum_rx = spectrum_tx.subscribe();

    spawn_channel_listener(
        gui_control_rx,
        spectrum_rx,
        shared_state.clone(),
        gui_status_tx.clone(),
        runtime_handle.clone(),
        clock.clone(),
    );

    let appearance_state = shared_state.clone();
    let appearance_clock = clock.clone();
    portal_appearance::spawn_listener(&runtime_handle, move |desktop| {
        note_desktop_appearance(&appearance_state, desktop);
        appearance_clock.signal();
    });

    let monitor_clock = clock.clone();
    monitor::spawn_active_monitor_listener(Arc::new(move || monitor_clock.signal()));

    spawn_ui_file_watcher(reload_flag.clone(), clock.clone());

    spawn_ui_clock(shared_state.clone(), clock.clone());

    info!("Creating Wayland layer shell (this may take a few seconds)...");
    let (compilation, themed) = match load_overlay(user_ui_file().as_deref()) {
        Ok(CompiledOverlay { compilation, themed, .. }) => (Rc::new(compilation), themed),
        Err(msg) => {
            error!("Failed to load the overlay UI: {msg}");
            let _ = gui_status_tx
                .blocking_send(GuiStatus::Error(format!("Overlay UI failed to load: {msg}")));
            return Err(msg.into());
        }
    };

    let mut backoff = Duration::from_secs(1);
    loop {
        match run_shell(
            compilation.clone(),
            themed,
            shared_state.clone(),
            reload_flag.clone(),
            gui_status_tx.clone(),
            clock.clone(),
            &mut wake_receiver,
        ) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.to_lowercase().contains("platform") {
                    error!(
                        "Shell creation failed after Slint platform init ({msg}); \
                         exiting for systemd restart"
                    );
                    std::process::exit(EXIT_CODE_SURFACES_LOST);
                }

                error!("Failed to create shell: {msg}; retrying in {}s", backoff.as_secs());
                let _ = gui_status_tx.blocking_send(GuiStatus::Error(format!(
                    "Wayland layer shell initialization failed: {msg}. Retrying in {}s.",
                    backoff.as_secs()
                )));
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

fn run_shell(
    compilation: Rc<CompilationResult>,
    themed: bool,
    shared_state: Arc<RwLock<SharedState>>,
    reload_flag: Arc<AtomicBool>,
    gui_status_tx: mpsc::Sender<GuiStatus>,
    clock: Arc<UiClock>,
    wake_receiver: &mut Option<layer_shika::calloop::channel::Channel<()>>,
) -> GuiResult<()> {
    info!("Creating Shell from the compiled UI...");
    let mut runtime = Shell::from_compilation(compilation)
        .surface(OVERLAY_COMPONENT)
        .width(380)
        .height(90)
        .anchor(AnchorEdges::empty().with_bottom())
        .margin((0, 0, 50, 0))
        .layer(Layer::Overlay)
        .keyboard_interactivity(KeyboardInteractivity::None)
        .output_policy(OutputPolicy::AllOutputs)
        .build()
        .map_err(|e| format!("Failed to create shell: {}", e))?;

    info!("Shell created successfully");

    if let Err(e) = gui_status_tx.blocking_send(GuiStatus::Ready) {
        error!("Failed to send ready status: {}", e);
    } else {
        info!("Sent Ready status to daemon - GUI is operational");
    }

    info!("Getting event loop handle...");
    let event_loop = runtime.event_loop_handle();
    info!("Got event loop handle");

    let mut gui_initialized = false;
    let mut last_logged_state: Option<GuiState> = None;
    let mut spinner = Spinner::new(Instant::now());

    let wake_for_callback = clock.wake.clone();
    let clock_for_callback = clock.clone();
    let wake_receiver = wake_receiver.take().ok_or("UI wake source was already consumed")?;
    event_loop
        .insert_source(wake_receiver, move |event, (), app_state| {
            if !matches!(event, layer_shika::calloop::channel::Event::Msg(())) {
                return;
            }
            wake_for_callback.acknowledge();

            if reload_flag.load(Ordering::SeqCst) {
                info!("UI file changed, reloading shell...");
                reload_flag.store(false, Ordering::SeqCst);
                std::process::exit(EXIT_CODE_RELOAD);
            }

            if let Some(changed_at) = monitor::pending_compositor_change() {
                if changed_at.elapsed() >= COMPOSITOR_SETTLE {
                    monitor::clear_compositor_change();
                    if let Some(expected) = monitor::get_monitor_names_sync() {
                        let present: std::collections::HashSet<String> = app_state
                            .surfaces_with_keys()
                            .filter_map(|(key, _)| {
                                app_state
                                    .get_output_info(key.output_handle)
                                    .and_then(|info| info.name().map(|n| n.to_string()))
                            })
                            .collect();
                        let missing: Vec<&String> =
                            expected.iter().filter(|n| !present.contains(*n)).collect();
                        if missing.is_empty() {
                            info!(
                                "Compositor change reconciled in place ({} surfaces, monitors {:?})",
                                present.len(),
                                expected
                            );
                        } else {
                            error!(
                                "Monitors {:?} have no overlay surface after compositor change, \
                                 exiting for systemd restart",
                                missing
                            );
                            std::process::exit(EXIT_CODE_SURFACES_LOST);
                        }
                    } else {
                        debug!("Hyprland IPC unavailable, skipping surface verification");
                    }
                }
            }

            let surface_count = app_state.surfaces_with_keys().count();
            if surface_count > 0 {
                gui_initialized = true;
                clock_for_callback.note_surface_count(surface_count);
            } else if gui_initialized {
                clock_for_callback.note_surface_count(0);
                let expired = clock_for_callback
                    .empty_since
                    .lock()
                    .expect("surface deadline poisoned")
                    .is_some_and(|since| since.elapsed() >= SURFACE_LOSS_GRACE);
                if expired {
                    error!(
                        "All layer surfaces lost for ~{}s after init, exiting for systemd restart",
                        SURFACE_LOSS_GRACE.as_secs()
                    );
                    std::process::exit(EXIT_CODE_SURFACES_LOST);
                }
            }

            let active_monitor = monitor::get_active_monitor();

            if let Ok(state) = shared_state.read() {
                let spinner_angle = spinner.advance(state.gui_state, Instant::now());
                if last_logged_state != Some(state.gui_state) {
                    if state.gui_state != GuiState::Hidden {
                        info!("GUI state -> {:?} (active_monitor={:?})", state.gui_state, active_monitor);
                    } else {
                        debug!("GUI state -> Hidden");
                    }
                    last_logged_state = Some(state.gui_state);
                }

                let use_all_monitors = active_monitor.is_none()
                    || active_monitor.as_ref().is_some_and(|s| s.is_empty());
                if use_all_monitors && state.gui_state != GuiState::Hidden {
                    debug!("Monitor detection unavailable, showing GUI on all monitors");
                }

                for (key, surface_state) in app_state.surfaces_with_keys() {
                    let component = surface_state.component_instance();

                    let output_name = app_state.get_output_info(key.output_handle)
                        .and_then(|info| info.name().map(|n| n.to_string()));

                    let is_active = if use_all_monitors {
                        state.gui_state != GuiState::Hidden
                    } else if let Some(ref active_name) = active_monitor {
                        output_name.as_ref()
                            .map(|name| name == active_name)
                            .unwrap_or(false)
                    } else {
                        app_state.get_output_info(key.output_handle)
                            .map(|info| info.is_primary())
                            .unwrap_or(false)
                    };

                    apply_state(component, &state, themed, is_active, spinner_angle);
                }
            }

            clock_for_callback.finish_wake();
        })
        .map_err(|e| format!("Failed to add UI wake source: {}", e))?;
    clock.signal();

    info!("Event-driven UI wake source ready; starting shell event loop");
    info!("Starting shell event loop");
    runtime.run().map_err(|e| format!("Shell run error: {}", e))?;

    error!("Shell event loop exited unexpectedly, exiting for systemd restart");
    std::process::exit(EXIT_CODE_SURFACES_LOST);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_deadlines_do_not_become_hidden_polling() {
        let clock = UiClock::new(WakeHandle::new(|| {}));
        assert_eq!(clock.next_maintenance(Instant::now()), None);

        clock.note_surface_count(0);
        let remaining = clock.next_maintenance(Instant::now()).expect("surface deadline");
        assert!(remaining <= SURFACE_LOSS_GRACE);
        assert!(remaining > Duration::from_secs(9));

        clock.note_surface_count(1);
        assert_eq!(clock.next_maintenance(Instant::now()), None);
    }

    #[test]
    fn an_overdue_deadline_does_not_spin_the_clock_while_the_ui_thread_is_busy() {
        let clock = UiClock::new(WakeHandle::new(|| {}));
        *clock.empty_since.lock().unwrap() =
            Instant::now().checked_sub(SURFACE_LOSS_GRACE + Duration::from_secs(1));
        assert_eq!(clock.next_maintenance(Instant::now()), Some(Duration::ZERO));

        spawn_ui_clock(Arc::new(RwLock::new(SharedState::default())), clock.clone());
        std::thread::sleep(Duration::from_millis(300));

        let signals = *clock.generation.lock().unwrap();
        assert!((1..=3).contains(&signals), "the clock signalled {signals} times in 300 ms");
    }

    #[test]
    fn a_deadline_still_due_after_the_ui_thread_ran_wakes_it_again() {
        let (wakes, woken) = std::sync::mpsc::channel();
        let clock = UiClock::new(WakeHandle::new(move || wakes.send(()).unwrap()));
        *clock.empty_since.lock().unwrap() =
            Instant::now().checked_sub(SURFACE_LOSS_GRACE + Duration::from_secs(1));
        spawn_ui_clock(Arc::new(RwLock::new(SharedState::default())), clock.clone());

        for _ in 0..3 {
            woken.recv_timeout(Duration::from_secs(5)).expect("the clock stopped waking the UI");
            clock.wake.acknowledge();
            clock.finish_wake();
        }
    }
}
