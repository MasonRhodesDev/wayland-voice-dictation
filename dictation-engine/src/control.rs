use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info};

use crate::platform::Permission;
use crate::HealthState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonState {
    Idle,
    Recording,
    Processing,
}

impl std::fmt::Display for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonState::Idle => write!(f, "idle"),
            DaemonState::Recording => write!(f, "recording"),
            DaemonState::Processing => write!(f, "processing"),
        }
    }
}

impl std::str::FromStr for DaemonState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "idle" => Ok(DaemonState::Idle),
            "recording" => Ok(DaemonState::Recording),
            "processing" => Ok(DaemonState::Processing),
            other => anyhow::bail!("unknown daemon state '{other}'"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonCommand {
    StartRecording,
    StopRecording,
    Confirm,
    Shutdown,
    Restart,
    SwitchDevice(Option<String>),
    SnapshotCorrection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlRequest {
    Toggle,
    StartRecording,
    StopRecording,
    Confirm,
    Release,
    Status,
    HealthCheck,
    SnapshotCorrection,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlReply {
    Ok,
    Status { state: DaemonState, session_active: bool },
    Toggled { from: DaemonState },
    Health { gui: String, engine: String, audio: String },
    Error(String),
}

pub struct ControlContext {
    pub commands: mpsc::Sender<DaemonCommand>,
    pub state: watch::Receiver<DaemonState>,
    pub health: Arc<HealthState>,
    pub missing_permissions: fn() -> Vec<Permission>,
    pub model_problem: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub hold: Arc<HoldTimer>,
}

pub struct HoldTimer {
    min_hold: Duration,
    order: tokio::sync::Mutex<()>,
    pressed_at: Mutex<Option<Instant>>,
}

impl HoldTimer {
    pub fn new(min_hold: Duration) -> Self {
        Self { min_hold, order: tokio::sync::Mutex::new(()), pressed_at: Mutex::new(None) }
    }

    fn set_press(&self, pressed_at: Option<Instant>) {
        *self.pressed_at.lock().unwrap_or_else(|e| e.into_inner()) = pressed_at;
    }

    fn take_press(&self) -> Option<Instant> {
        self.pressed_at.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn press_pending(&self) -> bool {
        self.pressed_at.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

pub fn relay_unheld(
    hold: Arc<HoldTimer>,
    mut from: mpsc::Receiver<DaemonCommand>,
    to: mpsc::Sender<DaemonCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(command) = from.recv().await {
            let _order = hold.order.lock().await;
            if matches!(
                command,
                DaemonCommand::StartRecording
                    | DaemonCommand::StopRecording
                    | DaemonCommand::Confirm
            ) {
                hold.set_press(None);
            }
            if to.send(command).await.is_err() {
                break;
            }
        }
    })
}

fn release_command(held: Duration, min_hold: Duration) -> DaemonCommand {
    if held < min_hold {
        DaemonCommand::StopRecording
    } else {
        DaemonCommand::Confirm
    }
}

fn start_blocker(ctx: &ControlContext) -> Option<String> {
    let missing = (ctx.missing_permissions)();
    if !missing.is_empty() {
        return Some(missing.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "));
    }
    (ctx.model_problem)()
}

pub async fn handle(req: ControlRequest, ctx: &ControlContext) -> ControlReply {
    info!("Control request: {:?}", req);
    match req {
        ControlRequest::Toggle => toggle(ctx).await,
        ControlRequest::StartRecording => press(ctx).await,
        ControlRequest::StopRecording => end_session(ctx, DaemonCommand::StopRecording).await,
        ControlRequest::Confirm => end_session(ctx, DaemonCommand::Confirm).await,
        ControlRequest::Release => release(ctx).await,
        ControlRequest::SnapshotCorrection => forward(ctx, DaemonCommand::SnapshotCorrection).await,
        ControlRequest::Shutdown => forward(ctx, DaemonCommand::Shutdown).await,
        ControlRequest::Status => {
            let state = *ctx.state.borrow();
            ControlReply::Status { state, session_active: state != DaemonState::Idle }
        }
        ControlRequest::HealthCheck => health(ctx),
    }
}

async fn toggle(ctx: &ControlContext) -> ControlReply {
    let _order = ctx.hold.order.lock().await;
    let from = *ctx.state.borrow();
    let reply = match from {
        DaemonState::Idle => start(ctx, None).await,
        DaemonState::Recording => {
            ctx.hold.set_press(None);
            forward(ctx, DaemonCommand::Confirm).await
        }
        DaemonState::Processing => {
            ControlReply::Error("still processing the last dictation".into())
        }
    };
    match reply {
        ControlReply::Ok => ControlReply::Toggled { from },
        other => other,
    }
}

async fn press(ctx: &ControlContext) -> ControlReply {
    let pressed_at = Instant::now();
    let _order = ctx.hold.order.lock().await;
    let state = *ctx.state.borrow();
    if state != DaemonState::Idle {
        debug!("Press while {}: nothing to start", state);
        return ControlReply::Ok;
    }
    if ctx.hold.press_pending() {
        debug!("Press while an earlier press is still starting: keeping the first press time");
        return ControlReply::Ok;
    }
    start(ctx, Some(pressed_at)).await
}

async fn start(ctx: &ControlContext, pressed_at: Option<Instant>) -> ControlReply {
    if let Some(message) = start_blocker(ctx) {
        error!("Cannot start recording: {}", message);
        return ControlReply::Error(message);
    }
    ctx.hold.set_press(pressed_at);
    let reply = forward(ctx, DaemonCommand::StartRecording).await;
    if reply != ControlReply::Ok {
        ctx.hold.set_press(None);
    }
    reply
}

async fn end_session(ctx: &ControlContext, command: DaemonCommand) -> ControlReply {
    let _order = ctx.hold.order.lock().await;
    ctx.hold.set_press(None);
    forward(ctx, command).await
}

async fn release(ctx: &ControlContext) -> ControlReply {
    let _order = ctx.hold.order.lock().await;
    let Some(pressed_at) = ctx.hold.take_press() else {
        debug!("Release with no held start: nothing to do");
        return ControlReply::Ok;
    };
    let held = pressed_at.elapsed();
    let command = release_command(held, ctx.hold.min_hold);
    if command == DaemonCommand::StopRecording {
        info!(
            "Released after {} ms, under the {} ms minimum hold: cancelling as an accidental tap",
            held.as_millis(),
            ctx.hold.min_hold.as_millis()
        );
    }
    forward(ctx, command).await
}

async fn forward(ctx: &ControlContext, command: DaemonCommand) -> ControlReply {
    match ctx.commands.send(command).await {
        Ok(()) => ControlReply::Ok,
        Err(e) => ControlReply::Error(format!("Failed to send command: {}", e)),
    }
}

fn health(ctx: &ControlContext) -> ControlReply {
    let gui =
        if ctx.health.gui_healthy.load(Ordering::Relaxed) { "healthy" } else { "unavailable" };
    let engine = if let Some(problem) = (ctx.model_problem)() {
        format!("unavailable: {problem}")
    } else if ctx.health.engine_healthy.load(Ordering::Relaxed) {
        "healthy".into()
    } else {
        "not loaded".into()
    };
    let audio = if ctx.health.audio_healthy.load(Ordering::Relaxed) {
        "healthy"
    } else if *ctx.state.borrow() == DaemonState::Recording {
        "unhealthy"
    } else {
        "idle"
    };
    ControlReply::Health { gui: gui.into(), engine, audio: audio.into() }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn context(
        missing_permissions: fn() -> Vec<Permission>,
    ) -> (ControlContext, mpsc::Receiver<DaemonCommand>, watch::Sender<DaemonState>) {
        let (commands, command_rx) = mpsc::channel(4);
        let (state_tx, state) = watch::channel(DaemonState::Idle);
        let ctx = ControlContext {
            commands,
            state,
            health: Arc::new(HealthState::new()),
            missing_permissions,
            model_problem: Arc::new(|| None),
            hold: Arc::new(HoldTimer::new(Duration::ZERO)),
        };
        (ctx, command_rx, state_tx)
    }

    fn granted() -> Vec<Permission> {
        Vec::new()
    }

    fn microphone_denied() -> Vec<Permission> {
        vec![Permission { name: "Microphone", remedy: "allow it".into() }]
    }

    #[tokio::test]
    async fn start_is_queued_when_permissions_are_granted() {
        let (ctx, mut rx, _state) = context(granted);
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert!(matches!(rx.try_recv(), Ok(DaemonCommand::StartRecording)));
    }

    #[tokio::test]
    async fn start_is_refused_with_the_missing_permission() {
        let (ctx, mut rx, _state) = context(microphone_denied);
        let ControlReply::Error(message) = handle(ControlRequest::StartRecording, &ctx).await
        else {
            panic!("expected an error reply");
        };
        assert!(message.contains("Microphone"), "{message}");
        assert!(rx.try_recv().is_err(), "nothing may be queued");
    }

    #[tokio::test]
    async fn start_is_refused_with_the_model_problem_and_health_names_it() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.model_problem = Arc::new(|| Some("needs OPENAI_API_KEY".into()));
        let ControlReply::Error(message) = handle(ControlRequest::StartRecording, &ctx).await
        else {
            panic!("expected an error reply");
        };
        assert!(message.contains("OPENAI_API_KEY"), "{message}");
        assert!(rx.try_recv().is_err(), "nothing may be queued");
        let ControlReply::Health { engine, .. } = handle(ControlRequest::HealthCheck, &ctx).await
        else {
            panic!("expected a health reply");
        };
        assert_eq!(engine, "unavailable: needs OPENAI_API_KEY");
    }

    #[tokio::test]
    async fn toggle_starts_from_idle_and_confirms_while_recording() {
        let (ctx, mut rx, state) = context(granted);
        assert_eq!(
            handle(ControlRequest::Toggle, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Idle }
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonCommand::StartRecording)));
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(
            handle(ControlRequest::Toggle, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Recording }
        );
        assert!(matches!(rx.try_recv(), Ok(DaemonCommand::Confirm)));
        state.send(DaemonState::Processing).unwrap();
        assert!(matches!(handle(ControlRequest::Toggle, &ctx).await, ControlReply::Error(_)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn toggle_from_idle_is_refused_when_start_is_blocked() {
        let (ctx, mut rx, _state) = context(microphone_denied);
        assert!(matches!(handle(ControlRequest::Toggle, &ctx).await, ControlReply::Error(_)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn start_while_recording_queues_nothing() {
        let (ctx, mut rx, state) = context(granted);
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err());
    }

    const NEVER_LONG_ENOUGH: Duration = Duration::from_secs(3600);

    #[test]
    fn a_release_under_the_minimum_hold_cancels_and_one_at_it_confirms() {
        let min_hold = Duration::from_millis(250);
        assert_eq!(
            release_command(Duration::from_millis(249), min_hold),
            DaemonCommand::StopRecording
        );
        assert_eq!(release_command(min_hold, min_hold), DaemonCommand::Confirm);
        assert_eq!(release_command(Duration::ZERO, Duration::ZERO), DaemonCommand::Confirm);
    }

    #[tokio::test]
    async fn a_tap_released_before_the_daemon_reports_recording_cancels() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.hold = Arc::new(HoldTimer::new(NEVER_LONG_ENOUGH));
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartRecording));
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StopRecording));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_held_start_released_after_the_minimum_confirms() {
        let (ctx, mut rx, state) = context(granted);
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartRecording));
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::Confirm));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_release_with_no_held_start_queues_nothing() {
        let (ctx, mut rx, state) = context(granted);
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err());

        assert_eq!(
            handle(ControlRequest::Toggle, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Idle }
        );
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartRecording));
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err(), "a stray release must not end a toggle session");
    }

    #[tokio::test]
    async fn a_toggle_session_forgets_an_earlier_press() {
        let (ctx, mut rx, state) = context(granted);
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::StopRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(
            handle(ControlRequest::Toggle, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Idle }
        );
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        let queued: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            queued,
            vec![
                DaemonCommand::StartRecording,
                DaemonCommand::StopRecording,
                DaemonCommand::StartRecording,
            ]
        );
    }

    #[tokio::test]
    async fn toggle_and_confirm_ignore_the_minimum_hold() {
        let (mut ctx, mut rx, state) = context(granted);
        ctx.hold = Arc::new(HoldTimer::new(NEVER_LONG_ENOUGH));
        handle(ControlRequest::Toggle, &ctx).await;
        state.send(DaemonState::Recording).unwrap();
        handle(ControlRequest::Toggle, &ctx).await;
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartRecording));
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::Confirm));

        state.send(DaemonState::Idle).unwrap();
        handle(ControlRequest::StartRecording, &ctx).await;
        handle(ControlRequest::Confirm, &ctx).await;
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartRecording));
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::Confirm));
    }

    #[tokio::test]
    async fn a_refused_start_leaves_nothing_to_release() {
        let (mut ctx, mut rx, _state) = context(microphone_denied);
        ctx.hold = Arc::new(HoldTimer::new(NEVER_LONG_ENOUGH));
        assert!(matches!(
            handle(ControlRequest::StartRecording, &ctx).await,
            ControlReply::Error(_)
        ));
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err());
    }

    fn drain(rx: &mut mpsc::Receiver<DaemonCommand>) -> Vec<DaemonCommand> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn a_repeat_before_recording_is_reported_keeps_the_first_press() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.hold = Arc::new(HoldTimer::new(Duration::from_millis(100)));
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(drain(&mut rx), vec![DaemonCommand::StartRecording, DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn a_release_after_stop_cannot_end_a_tray_session() {
        let (ctx, mut rx, state) = context(granted);
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::StopRecording, &ctx).await, ControlReply::Ok);
        state.send(DaemonState::Idle).unwrap();
        ctx.commands.send(DaemonCommand::StartRecording).await.unwrap();
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(
            drain(&mut rx),
            vec![
                DaemonCommand::StartRecording,
                DaemonCommand::StopRecording,
                DaemonCommand::StartRecording,
            ]
        );
    }

    #[tokio::test]
    async fn a_tray_command_forgets_a_pending_press() {
        let (ctx, mut rx, state) = context(granted);
        let (tray_tx, tray_rx) = mpsc::channel(4);
        let relay = relay_unheld(Arc::clone(&ctx.hold), tray_rx, ctx.commands.clone());
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        state.send(DaemonState::Recording).unwrap();
        tray_tx.send(DaemonCommand::Confirm).await.unwrap();
        drop(tray_tx);
        relay.await.unwrap();
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(drain(&mut rx), vec![DaemonCommand::StartRecording, DaemonCommand::Confirm]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_release_waits_for_its_press_to_be_queued() {
        let (mut ctx, mut rx, _state) = context(granted);
        let entered = Arc::new(tokio::sync::Notify::new());
        let blocker_entered = Arc::clone(&entered);
        ctx.model_problem = Arc::new(move || {
            blocker_entered.notify_one();
            std::thread::sleep(Duration::from_millis(50));
            None
        });
        let ctx = Arc::new(ctx);
        let press_ctx = Arc::clone(&ctx);
        let press =
            tokio::spawn(async move { handle(ControlRequest::StartRecording, &press_ctx).await });
        entered.notified().await;
        let release_ctx = Arc::clone(&ctx);
        let release =
            tokio::spawn(async move { handle(ControlRequest::Release, &release_ctx).await });
        assert_eq!(press.await.unwrap(), ControlReply::Ok);
        assert_eq!(release.await.unwrap(), ControlReply::Ok);
        assert_eq!(drain(&mut rx), vec![DaemonCommand::StartRecording, DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn status_reflects_the_daemon_state() {
        let (ctx, _rx, state) = context(granted);
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(
            handle(ControlRequest::Status, &ctx).await,
            ControlReply::Status { state: DaemonState::Recording, session_active: true }
        );
    }

    #[tokio::test]
    async fn health_reports_unhealthy_audio_only_while_recording() {
        let (ctx, _rx, state) = context(granted);
        let audio = |reply| match reply {
            ControlReply::Health { audio, .. } => audio,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(audio(handle(ControlRequest::HealthCheck, &ctx).await), "idle");
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(audio(handle(ControlRequest::HealthCheck, &ctx).await), "unhealthy");
    }

    #[test]
    fn daemon_state_round_trips_through_its_wire_name() {
        for state in [DaemonState::Idle, DaemonState::Recording, DaemonState::Processing] {
            assert_eq!(state.to_string().parse::<DaemonState>().unwrap(), state);
            assert_eq!(serde_json::to_string(&state).unwrap(), format!("\"{state}\""));
        }
    }
}
