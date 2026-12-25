use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info};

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
    Retry { retranscribe: bool, model: Option<String>, back: u32, reply: RetryReply },
    StartCommand(String),
}

pub type RetryResult = Result<String, String>;

#[derive(Debug, Clone)]
pub struct RetryReply(Arc<std::sync::Mutex<Option<oneshot::Sender<RetryResult>>>>);

impl RetryReply {
    pub fn new() -> (Self, oneshot::Receiver<RetryResult>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(std::sync::Mutex::new(Some(tx)))), rx)
    }

    pub fn send(&self, result: RetryResult) {
        if let Some(tx) = self.0.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = tx.send(result);
        }
    }
}

impl PartialEq for RetryReply {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RetryReply {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlRequest {
    Toggle,
    StartRecording,
    StopRecording,
    Confirm,
    Status,
    HealthCheck,
    SnapshotCorrection,
    Shutdown,
    Retry { retranscribe: bool, model: Option<String>, back: u32 },
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlReply {
    Ok,
    Retried { text: String },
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
    pub command_mode: CommandModeHooks,
}

pub type SelectionReader =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;

pub type WindowProbe = Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;

pub struct CommandModeHooks {
    pub problem: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub window_problem: WindowProbe,
    pub read_selection: SelectionReader,
    pub max_selection_chars: usize,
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
        ControlRequest::Toggle => {
            let from = *ctx.state.borrow();
            let reply = match from {
                DaemonState::Idle => start(ctx).await,
                DaemonState::Recording => forward(ctx, DaemonCommand::Confirm).await,
                DaemonState::Processing => {
                    ControlReply::Error("still processing the last dictation".into())
                }
            };
            match reply {
                ControlReply::Ok => ControlReply::Toggled { from },
                other => other,
            }
        }
        ControlRequest::StartRecording => {
            let state = *ctx.state.borrow();
            match state {
                DaemonState::Idle => start(ctx).await,
                _ => ControlReply::Ok,
            }
        }
        ControlRequest::StopRecording => forward(ctx, DaemonCommand::StopRecording).await,
        ControlRequest::Confirm => forward(ctx, DaemonCommand::Confirm).await,
        ControlRequest::SnapshotCorrection => forward(ctx, DaemonCommand::SnapshotCorrection).await,
        ControlRequest::Shutdown => forward(ctx, DaemonCommand::Shutdown).await,
        ControlRequest::Status => {
            let state = *ctx.state.borrow();
            ControlReply::Status { state, session_active: state != DaemonState::Idle }
        }
        ControlRequest::HealthCheck => health(ctx),
        ControlRequest::Retry { retranscribe, model, back } => {
            let (reply, answer) = RetryReply::new();
            retry(ctx, DaemonCommand::Retry { retranscribe, model, back, reply }, answer).await
        }
        ControlRequest::Command => {
            let from = *ctx.state.borrow();
            let reply = match from {
                DaemonState::Idle => start_command(ctx).await,
                DaemonState::Recording => forward(ctx, DaemonCommand::Confirm).await,
                DaemonState::Processing => {
                    ControlReply::Error("still processing the last request".into())
                }
            };
            match reply {
                ControlReply::Ok => ControlReply::Toggled { from },
                other => other,
            }
        }
    }
}

async fn retry(
    ctx: &ControlContext,
    command: DaemonCommand,
    answer: oneshot::Receiver<RetryResult>,
) -> ControlReply {
    let state = *ctx.state.borrow();
    if state != DaemonState::Idle {
        return ControlReply::Error(format!("the daemon is {state}; retry once it is idle"));
    }
    if let ControlReply::Error(message) = forward(ctx, command).await {
        return ControlReply::Error(message);
    }
    match answer.await {
        Ok(Ok(text)) => ControlReply::Retried { text },
        Ok(Err(message)) => ControlReply::Error(message),
        Err(_) => ControlReply::Error("the daemon was busy and dropped the retry".into()),
    }
}

async fn start_command(ctx: &ControlContext) -> ControlReply {
    let hooks = &ctx.command_mode;
    if let Some(problem) = (hooks.problem)() {
        return ControlReply::Error(problem);
    }
    if let Some(message) = start_blocker(ctx) {
        return ControlReply::Error(message);
    }
    if let Some(problem) = (hooks.window_problem)().await {
        return ControlReply::Error(problem);
    }
    if !ctx.health.gui_healthy.load(Ordering::Relaxed) {
        return ControlReply::Error(
            "command mode shows the selected text in the overlay before it is sent, and the \
             overlay is not running"
                .into(),
        );
    }
    let selection = match (hooks.read_selection)().await {
        Ok(selection) => selection,
        Err(e) => return ControlReply::Error(format!("cannot read the selected text: {e:#}")),
    };
    if let Err(message) =
        crate::command_mode::check_selection(&selection, hooks.max_selection_chars)
    {
        return ControlReply::Error(message);
    }
    info!("Command mode: captured a selection of {} characters", selection.chars().count());
    forward(ctx, DaemonCommand::StartCommand(selection)).await
}

async fn start(ctx: &ControlContext) -> ControlReply {
    match start_blocker(ctx) {
        None => forward(ctx, DaemonCommand::StartRecording).await,
        Some(message) => {
            error!("Cannot start recording: {}", message);
            ControlReply::Error(message)
        }
    }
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
    use std::sync::atomic::AtomicUsize;

    pub(crate) fn command_mode_off() -> CommandModeHooks {
        CommandModeHooks {
            problem: Arc::new(|| Some("command mode is off".into())),
            window_problem: Arc::new(|| Box::pin(async { None })),
            read_selection: Arc::new(|| {
                Box::pin(async { anyhow::bail!("tests never read a real selection") })
            }),
            max_selection_chars: 4000,
        }
    }

    fn fake_selection(text: &'static str, reads: Arc<AtomicUsize>) -> SelectionReader {
        Arc::new(move || {
            reads.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(text.to_string()) })
        })
    }

    fn command_mode_on(text: &'static str, reads: Arc<AtomicUsize>) -> CommandModeHooks {
        CommandModeHooks {
            problem: Arc::new(|| None),
            window_problem: Arc::new(|| Box::pin(async { None })),
            read_selection: fake_selection(text, reads),
            max_selection_chars: 20,
        }
    }

    pub(crate) fn context(
        missing_permissions: fn() -> Vec<Permission>,
    ) -> (ControlContext, mpsc::Receiver<DaemonCommand>, watch::Sender<DaemonState>) {
        let (commands, command_rx) = mpsc::channel(4);
        let (state_tx, state) = watch::channel(DaemonState::Idle);
        let health = HealthState::new();
        health.gui_healthy.store(true, Ordering::Relaxed);
        let ctx = ControlContext {
            commands,
            state,
            health: Arc::new(health),
            missing_permissions,
            model_problem: Arc::new(|| None),
            command_mode: command_mode_off(),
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

    pub(crate) fn answer_retry(
        mut commands: mpsc::Receiver<DaemonCommand>,
        result: RetryResult,
    ) -> tokio::task::JoinHandle<(bool, Option<String>, u32)> {
        tokio::spawn(async move {
            match commands.recv().await {
                Some(DaemonCommand::Retry { retranscribe, model, back, reply }) => {
                    reply.send(result);
                    (retranscribe, model, back)
                }
                other => panic!("expected a retry command, got {other:?}"),
            }
        })
    }

    #[tokio::test]
    async fn retry_is_forwarded_and_answers_with_the_typed_text() {
        let (ctx, commands, _state) = context(granted);
        let daemon = answer_retry(commands, Ok("hello there".into()));
        let request =
            ControlRequest::Retry { retranscribe: true, model: Some("openai:x".into()), back: 3 };
        assert_eq!(
            handle(request, &ctx).await,
            ControlReply::Retried { text: "hello there".into() }
        );
        assert_eq!(daemon.await.unwrap(), (true, Some("openai:x".into()), 3));
    }

    #[tokio::test]
    async fn a_failed_retry_comes_back_as_an_error() {
        let (ctx, commands, _state) = context(granted);
        let _daemon = answer_retry(commands, Err("nothing to retry".into()));
        let request = ControlRequest::Retry { retranscribe: false, model: None, back: 1 };
        assert_eq!(handle(request, &ctx).await, ControlReply::Error("nothing to retry".into()));
    }

    #[tokio::test]
    async fn retry_is_refused_unless_idle() {
        let (ctx, mut rx, state) = context(granted);
        for busy in [DaemonState::Recording, DaemonState::Processing] {
            state.send(busy).unwrap();
            let request = ControlRequest::Retry { retranscribe: false, model: None, back: 1 };
            let ControlReply::Error(message) = handle(request, &ctx).await else {
                panic!("expected an error reply");
            };
            assert!(message.contains(&busy.to_string()), "{message}");
        }
        assert!(rx.try_recv().is_err(), "nothing may be queued");
    }

    #[tokio::test]
    async fn a_retry_the_daemon_drops_is_an_error() {
        let (ctx, mut commands, _state) = context(granted);
        let daemon = tokio::spawn(async move {
            drop(commands.recv().await);
        });
        let request = ControlRequest::Retry { retranscribe: false, model: None, back: 1 };
        assert!(matches!(handle(request, &ctx).await, ControlReply::Error(_)));
        daemon.await.unwrap();
    }

    #[test]
    fn retry_requests_round_trip_through_json() {
        let request =
            ControlRequest::Retry { retranscribe: true, model: Some("parakeet:x".into()), back: 2 };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<ControlRequest>(&json).unwrap(), request);
        let reply = ControlReply::Retried { text: "typed".into() };
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<ControlReply>(&json).unwrap(), reply);
    }

    #[tokio::test]
    async fn command_is_refused_without_reading_the_selection_when_off() {
        let (mut ctx, mut rx, _state) = context(granted);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode.read_selection = fake_selection("secret text", Arc::clone(&reads));
        let ControlReply::Error(message) = handle(ControlRequest::Command, &ctx).await else {
            panic!("expected an error reply");
        };
        assert!(message.contains("command mode is off"), "{message}");
        assert_eq!(reads.load(Ordering::SeqCst), 0, "the selection must not be read");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn command_is_refused_without_reading_the_selection_when_start_is_blocked() {
        let (mut ctx, mut rx, _state) = context(microphone_denied);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode = command_mode_on("text", Arc::clone(&reads));
        assert!(matches!(handle(ControlRequest::Command, &ctx).await, ControlReply::Error(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn command_is_refused_without_reading_the_selection_when_no_window_is_known() {
        let (mut ctx, mut rx, _state) = context(granted);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode = command_mode_on("text", Arc::clone(&reads));
        ctx.command_mode.window_problem = Arc::new(|| Box::pin(async { Some("no window".into()) }));
        assert_eq!(
            handle(ControlRequest::Command, &ctx).await,
            ControlReply::Error("no window".into())
        );
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn command_is_refused_without_reading_the_selection_when_no_overlay_can_show_it() {
        let (mut ctx, mut rx, _state) = context(granted);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode = command_mode_on("text", Arc::clone(&reads));
        ctx.health.gui_healthy.store(false, Ordering::Relaxed);
        assert!(matches!(handle(ControlRequest::Command, &ctx).await, ControlReply::Error(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn command_starts_with_the_selection_then_confirms() {
        let (mut ctx, mut rx, state) = context(granted);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode = command_mode_on("hey guys", Arc::clone(&reads));
        assert_eq!(
            handle(ControlRequest::Command, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Idle }
        );
        assert_eq!(rx.try_recv().unwrap(), DaemonCommand::StartCommand("hey guys".into()));
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(
            handle(ControlRequest::Command, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Recording }
        );
        assert_eq!(rx.try_recv().unwrap(), DaemonCommand::Confirm);
        state.send(DaemonState::Processing).unwrap();
        assert!(matches!(handle(ControlRequest::Command, &ctx).await, ControlReply::Error(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn command_refuses_an_empty_or_oversized_selection() {
        for text in ["   ", "this selection is far too long"] {
            let (mut ctx, mut rx, _state) = context(granted);
            ctx.command_mode = command_mode_on(text, Arc::new(AtomicUsize::new(0)));
            let ControlReply::Error(message) = handle(ControlRequest::Command, &ctx).await else {
                panic!("expected an error reply for {text:?}");
            };
            assert!(message.contains("select") || message.contains("characters"), "{message}");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn daemon_state_round_trips_through_its_wire_name() {
        for state in [DaemonState::Idle, DaemonState::Recording, DaemonState::Processing] {
            assert_eq!(state.to_string().parse::<DaemonState>().unwrap(), state);
            assert_eq!(serde_json::to_string(&state).unwrap(), format!("\"{state}\""));
        }
    }
}
