use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tracing::{debug, error, info, warn};

use crate::platform::Permission;
use crate::HealthState;

const CANCELLED_START: &str = "cancelled before the recording started";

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
    StartHeld(PressTicket),
    StopRecording,
    Confirm,
    Shutdown,
    Restart,
    SwitchDevice(Option<String>),
    SnapshotCorrection,
    Retry { retranscribe: bool, model: Option<String>, back: u32, reply: RetryReply },
    StartCommand { selection: Selection, reply: CommandReply },
    ConfirmCommand(CommandReply),
}

impl DaemonCommand {
    pub fn confirms_recording(self, is_command_session: bool) -> bool {
        match self {
            DaemonCommand::Confirm => true,
            DaemonCommand::ConfirmCommand(reply) => {
                reply.send(if is_command_session {
                    Ok(())
                } else {
                    Err("a dictation is being recorded, not a command. Finish it with \
                         `voice-dictation confirm` or cancel it with `voice-dictation stop`"
                        .into())
                });
                is_command_session
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PressTicket(Arc<()>);

impl PressTicket {
    fn watch(&self) -> Weak<()> {
        Arc::downgrade(&self.0)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Selection(String);

impl Selection {
    pub fn into_text(self) -> String {
        self.0
    }
}

impl From<String> for Selection {
    fn from(text: String) -> Self {
        Self(text)
    }
}

impl fmt::Debug for Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} characters>", self.0.chars().count())
    }
}

pub type RetryResult = Result<String, String>;
pub type RetryReply = Reply<RetryResult>;
pub type CommandReply = Reply<Result<(), String>>;

#[derive(Debug)]
pub struct Reply<T>(Arc<std::sync::Mutex<Option<oneshot::Sender<T>>>>);

impl<T> Reply<T> {
    pub fn new() -> (Self, oneshot::Receiver<T>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(std::sync::Mutex::new(Some(tx)))), rx)
    }

    pub fn send(&self, result: T) {
        if let Some(tx) = self.0.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = tx.send(result);
        }
    }
}

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> PartialEq for Reply<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for Reply<T> {}

#[derive(Debug, Clone)]
pub struct StopSignal(watch::Receiver<bool>);

impl StopSignal {
    pub fn new() -> (watch::Sender<bool>, Self) {
        let (request, requested) = watch::channel(false);
        (request, Self(requested))
    }

    pub fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn requested(&self) {
        if self.0.clone().wait_for(|requested| *requested).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirms {
    Keep,
    Refuse,
}

pub struct CommandQueue {
    incoming: mpsc::Receiver<DaemonCommand>,
    deferred: VecDeque<DaemonCommand>,
}

impl CommandQueue {
    pub fn new(incoming: mpsc::Receiver<DaemonCommand>) -> Self {
        Self { incoming, deferred: VecDeque::new() }
    }

    pub async fn recv(&mut self) -> Option<DaemonCommand> {
        match self.deferred.pop_front() {
            Some(command) => Some(command),
            None => self.incoming.recv().await,
        }
    }

    pub async fn begin_session<Ready>(
        &mut self,
        state: &watch::Sender<DaemonState>,
        press: Option<PressTicket>,
        reply: Option<CommandReply>,
        prepare: impl Future<Output = anyhow::Result<Ready>>,
    ) -> Option<Ready> {
        state.send_replace(DaemonState::Recording);
        drop(press);
        let outcome = match self.run_until_stopped(Confirms::Keep, prepare).await {
            Some(Ok(ready)) => Ok(ready),
            Some(Err(e)) => {
                error!("Cannot start recording: {:#}", e);
                Err(format!("{e:#}"))
            }
            None => {
                info!("The recording was cancelled before it started");
                Err(CANCELLED_START.to_string())
            }
        };
        if outcome.is_err() {
            state.send_replace(DaemonState::Idle);
        }
        if let Some(reply) = reply {
            reply.send(outcome.as_ref().map(|_| ()).map_err(Clone::clone));
        }
        outcome.ok()
    }

    pub async fn run_until_stopped<Work: Future>(
        &mut self,
        confirms: Confirms,
        work: Work,
    ) -> Option<Work::Output> {
        self.run(confirms, |stop| async move {
            tokio::select! {
                biased;
                () = stop.requested() => None,
                done = work => Some(done),
            }
        })
        .await
    }

    pub async fn run_with_stop<Work: Future>(
        &mut self,
        start: impl FnOnce(StopSignal) -> Work,
    ) -> Work::Output {
        self.run(Confirms::Refuse, start).await
    }

    fn defer_exit(&mut self, exit: DaemonCommand) {
        let earlier_exits = self
            .deferred
            .iter()
            .take_while(|command| {
                matches!(command, DaemonCommand::Shutdown | DaemonCommand::Restart)
            })
            .count();
        self.deferred.insert(earlier_exits, exit);
    }

    fn drop_deferred_recordings(&mut self) {
        self.deferred.retain(|command| {
            !matches!(
                command,
                DaemonCommand::StartRecording
                    | DaemonCommand::StartHeld(_)
                    | DaemonCommand::Confirm
                    | DaemonCommand::ConfirmCommand(_)
            )
        });
    }

    async fn run<Work: Future>(
        &mut self,
        confirms: Confirms,
        start: impl FnOnce(StopSignal) -> Work,
    ) -> Work::Output {
        let (stop, stop_signal) = StopSignal::new();
        let work = start(stop_signal);
        tokio::pin!(work);
        loop {
            let command = tokio::select! {
                biased;
                Some(command) = self.incoming.recv() => command,
                done = &mut work => return done,
            };
            match command {
                DaemonCommand::StopRecording => {
                    self.drop_deferred_recordings();
                    stop.send_replace(true);
                }
                DaemonCommand::Shutdown | DaemonCommand::Restart => {
                    self.defer_exit(command);
                    stop.send_replace(true);
                }
                DaemonCommand::StartCommand { .. } => {
                    warn!("Refusing to start command mode while a session is running");
                }
                DaemonCommand::ConfirmCommand(_) if confirms == Confirms::Refuse => {
                    warn!("Refusing to confirm a command that is already being applied");
                }
                other => self.deferred.push_back(other),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    Retry { retranscribe: bool, model: Option<String>, back: u32 },
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlReply {
    Ok,
    Retried { text: String },
    Status { state: DaemonState, session_active: bool },
    Toggled { from: DaemonState },
    HandsFree,
    Health { gui: String, engine: String, audio: String },
    Error(String),
}

pub struct ControlContext {
    pub commands: mpsc::Sender<DaemonCommand>,
    pub stops: watch::Sender<()>,
    pub state: watch::Receiver<DaemonState>,
    pub health: Arc<HealthState>,
    pub missing_permissions: fn() -> Vec<Permission>,
    pub model_problem: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub command_mode: CommandModeHooks,
    pub hold: Arc<HoldTimer>,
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

#[derive(Debug)]
enum Hold {
    Released,
    Pressed { at: Instant, queued: Weak<()> },
    HandsFree { queued: Weak<()> },
    CancellingTap,
}

impl Hold {
    fn is_waiting_for_its_start(&self) -> bool {
        match self {
            Hold::Pressed { queued, .. } | Hold::HandsFree { queued } => queued.strong_count() > 0,
            Hold::Released | Hold::CancellingTap => false,
        }
    }

    fn session_state(&self, daemon: &watch::Receiver<DaemonState>) -> DaemonState {
        let is_starting = self.is_waiting_for_its_start();
        let reported = *daemon.borrow();
        match reported {
            DaemonState::Idle if is_starting => DaemonState::Recording,
            _ => reported,
        }
    }
}

pub struct HoldTimer {
    min_hold: Duration,
    current: Mutex<Hold>,
}

impl HoldTimer {
    pub fn new(min_hold: Duration) -> Self {
        Self { min_hold, current: Mutex::new(Hold::Released) }
    }
}

pub fn relay_unheld(
    timer: Arc<HoldTimer>,
    mut from: mpsc::Receiver<DaemonCommand>,
    to: mpsc::Sender<DaemonCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(command) = from.recv().await {
            let mut hold = timer.current.lock().await;
            if matches!(
                command,
                DaemonCommand::StartRecording
                    | DaemonCommand::StopRecording
                    | DaemonCommand::Confirm
            ) {
                *hold = Hold::Released;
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
        ControlRequest::StopRecording => {
            ctx.stops.send_replace(());
            end_session(ctx, DaemonCommand::StopRecording).await
        }
        ControlRequest::Confirm => end_session(ctx, DaemonCommand::Confirm).await,
        ControlRequest::Release => release(ctx).await,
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
                DaemonState::Recording => ask(ctx, DaemonCommand::ConfirmCommand).await,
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
    let mut stops = ctx.stops.subscribe();
    let selection = tokio::select! {
        biased;
        _ = stops.changed() => return ControlReply::Error(CANCELLED_START.into()),
        selection = read_command_selection(ctx) => selection,
    };
    let selection = match selection {
        Ok(selection) => selection,
        Err(message) => return ControlReply::Error(message),
    };
    let state = *ctx.state.borrow();
    if state != DaemonState::Idle {
        return ControlReply::Error(format!(
            "the daemon is {state}, so command mode did not start. Try again once it is idle"
        ));
    }
    {
        let mut hold = ctx.hold.current.lock().await;
        let session = hold.session_state(&ctx.state);
        if session == DaemonState::Idle || matches!(*hold, Hold::CancellingTap) {
            *hold = Hold::Released;
        }
    }
    info!("Command mode: captured a selection of {} characters", selection.chars().count());
    let reply =
        ask(ctx, |reply| DaemonCommand::StartCommand { selection: selection.into(), reply }).await;
    if reply == ControlReply::Ok {
        *ctx.hold.current.lock().await = Hold::Released;
    }
    reply
}

async fn read_command_selection(ctx: &ControlContext) -> Result<String, String> {
    let hooks = &ctx.command_mode;
    if let Some(problem) = (hooks.problem)() {
        return Err(problem);
    }
    if let Some(message) = start_blocker(ctx) {
        return Err(message);
    }
    if let Some(problem) = (hooks.window_problem)().await {
        return Err(problem);
    }
    if !ctx.health.gui_healthy.load(Ordering::Relaxed) {
        return Err(
            "command mode shows the selected text in the overlay before it is sent, and the \
             overlay is not running"
                .into(),
        );
    }
    let selection = (hooks.read_selection)()
        .await
        .map_err(|e| format!("cannot read the selected text: {e:#}"))?;
    crate::command_mode::check_selection(&selection, hooks.max_selection_chars)?;
    Ok(selection)
}

async fn ask(
    ctx: &ControlContext,
    command: impl FnOnce(CommandReply) -> DaemonCommand,
) -> ControlReply {
    let (reply, answer) = CommandReply::new();
    if let ControlReply::Error(message) = forward(ctx, command(reply)).await {
        return ControlReply::Error(message);
    }
    match answer.await {
        Ok(Ok(())) => ControlReply::Ok,
        Ok(Err(message)) => ControlReply::Error(message),
        Err(_) => ControlReply::Error("the daemon was busy and refused the command".into()),
    }
}

async fn toggle(ctx: &ControlContext) -> ControlReply {
    let mut hold = ctx.hold.current.lock().await;
    let from = hold.session_state(&ctx.state);
    let reply = match (from, &*hold) {
        (DaemonState::Idle, _) => {
            start(ctx, &mut hold, DaemonCommand::StartRecording, Hold::Released).await
        }
        (DaemonState::Recording, Hold::Pressed { queued, .. }) => {
            info!("Keeping the held recording going after its release");
            *hold = Hold::HandsFree { queued: queued.clone() };
            ControlReply::HandsFree
        }
        (DaemonState::Recording, _) => {
            *hold = Hold::Released;
            forward(ctx, DaemonCommand::Confirm).await
        }
        (DaemonState::Processing, _) => {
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
    let mut hold = ctx.hold.current.lock().await;
    let state = hold.session_state(&ctx.state);
    match (state, &*hold) {
        (DaemonState::Idle, _) | (DaemonState::Recording, Hold::CancellingTap) => {
            let ticket = PressTicket::default();
            let pressed = Hold::Pressed { at: pressed_at, queued: ticket.watch() };
            start(ctx, &mut hold, DaemonCommand::StartHeld(ticket), pressed).await
        }
        (DaemonState::Recording, Hold::HandsFree { .. }) => {
            *hold = Hold::Released;
            forward(ctx, DaemonCommand::Confirm).await
        }
        _ => {
            debug!("Ignoring a press because the session is {}", state);
            ControlReply::Ok
        }
    }
}

async fn start(
    ctx: &ControlContext,
    hold: &mut Hold,
    command: DaemonCommand,
    started: Hold,
) -> ControlReply {
    if let Some(message) = start_blocker(ctx) {
        error!("Cannot start recording: {}", message);
        return ControlReply::Error(message);
    }
    let reply = forward(ctx, command).await;
    *hold = if reply == ControlReply::Ok { started } else { Hold::Released };
    reply
}

async fn end_session(ctx: &ControlContext, command: DaemonCommand) -> ControlReply {
    let mut hold = ctx.hold.current.lock().await;
    *hold = Hold::Released;
    forward(ctx, command).await
}

async fn release(ctx: &ControlContext) -> ControlReply {
    let mut hold = ctx.hold.current.lock().await;
    let Hold::Pressed { at: pressed_at, .. } = *hold else {
        debug!("Ignoring a release because no press is pending");
        return ControlReply::Ok;
    };
    let held = pressed_at.elapsed();
    let command = release_command(held, ctx.hold.min_hold);
    *hold = if command == DaemonCommand::StopRecording {
        info!(
            "Released after {} ms, under the {} ms minimum hold, so the tap is cancelled",
            held.as_millis(),
            ctx.hold.min_hold.as_millis()
        );
        Hold::CancellingTap
    } else {
        Hold::Released
    };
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
            stops: watch::channel(()).0,
            state,
            health: Arc::new(health),
            missing_permissions,
            model_problem: Arc::new(|| None),
            command_mode: command_mode_off(),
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
        assert!(matches!(rx.try_recv(), Ok(DaemonCommand::StartHeld(_))));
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
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartHeld(PressTicket::default())));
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
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartHeld(PressTicket::default())));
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
                DaemonCommand::StartHeld(PressTicket::default()),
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
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartHeld(PressTicket::default())));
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
        assert_eq!(
            drain(&mut rx),
            vec![DaemonCommand::StartHeld(PressTicket::default()), DaemonCommand::Confirm]
        );
    }

    async fn press_and_take(
        ctx: &ControlContext,
        rx: &mut mpsc::Receiver<DaemonCommand>,
    ) -> PressTicket {
        assert_eq!(handle(ControlRequest::StartRecording, ctx).await, ControlReply::Ok);
        match rx.try_recv() {
            Ok(DaemonCommand::StartHeld(ticket)) => ticket,
            other => panic!("expected a held start, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_press_after_a_start_that_failed_in_the_daemon_tries_again() {
        let (ctx, mut rx, state) = context(granted);
        let (_tx, mut commands) = queue();

        let device_failed = press_and_take(&ctx, &mut rx).await;
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err(), "the first press is still starting");
        drop(device_failed);

        let engine_failed = press_and_take(&ctx, &mut rx).await;
        let failing = async { anyhow::bail!("no model") };
        let started =
            commands.begin_session::<()>(&state, Some(engine_failed), None, failing).await;
        assert_eq!(started, None);

        let audio_crashed = press_and_take(&ctx, &mut rx).await;
        let ready = async { Ok(()) };
        let started = commands.begin_session(&state, Some(audio_crashed), None, ready).await;
        assert_eq!(started, Some(()));
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert!(rx.try_recv().is_err(), "a press during its own recording is a repeat");
        state.send(DaemonState::Idle).unwrap();

        let _retried = press_and_take(&ctx, &mut rx).await;
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::Confirm));
    }

    #[tokio::test]
    async fn a_failed_start_does_not_forget_a_later_press() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.hold = Arc::new(HoldTimer::new(Duration::from_millis(100)));
        let tapped = press_and_take(&ctx, &mut rx).await;
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StopRecording));

        let _held = press_and_take(&ctx, &mut rx).await;
        drop(tapped);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::Confirm));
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
                DaemonCommand::StartHeld(PressTicket::default()),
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
        assert_eq!(
            drain(&mut rx),
            vec![DaemonCommand::StartHeld(PressTicket::default()), DaemonCommand::Confirm]
        );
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
        assert_eq!(
            drain(&mut rx),
            vec![DaemonCommand::StartHeld(PressTicket::default()), DaemonCommand::Confirm]
        );
    }

    #[tokio::test]
    async fn a_press_while_a_tap_is_still_being_cancelled_starts_a_new_recording() {
        let (mut ctx, mut rx, state) = context(granted);
        ctx.hold = Arc::new(HoldTimer::new(Duration::from_millis(100)));
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        state.send(DaemonState::Recording).unwrap();
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(
            drain(&mut rx),
            vec![DaemonCommand::StartHeld(PressTicket::default()), DaemonCommand::StopRecording]
        );

        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(
            drain(&mut rx),
            vec![DaemonCommand::StartHeld(PressTicket::default()), DaemonCommand::Confirm]
        );
    }

    #[tokio::test]
    async fn a_press_during_a_toggle_or_command_session_after_a_tap_queues_nothing() {
        for session in [ControlRequest::Toggle, ControlRequest::Command] {
            let (mut ctx, mut rx, state) = context(granted);
            ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
            ctx.hold = Arc::new(HoldTimer::new(NEVER_LONG_ENOUGH));
            handle(ControlRequest::StartRecording, &ctx).await;
            handle(ControlRequest::Release, &ctx).await;
            drain(&mut rx);

            let (_, queued) = tokio::join!(handle(session, &ctx), async {
                let started = rx.recv().await;
                state.send(DaemonState::Recording).unwrap();
                handle(ControlRequest::StartRecording, &ctx).await;
                handle(ControlRequest::Release, &ctx).await;
                if let Some(DaemonCommand::StartCommand { reply, .. }) = started {
                    reply.send(Ok(()));
                }
                drain(&mut rx)
            });
            assert!(queued.is_empty(), "{queued:?}");
        }
    }

    #[tokio::test]
    async fn a_stop_is_queued_while_a_command_start_is_still_loading() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
        let ctx = Arc::new(ctx);
        let command_ctx = Arc::clone(&ctx);
        let command =
            tokio::spawn(async move { handle(ControlRequest::Command, &command_ctx).await });
        let loading = within_seconds(rx.recv()).await;
        assert!(matches!(loading, Some(DaemonCommand::StartCommand { .. })));
        assert_eq!(
            within_seconds(handle(ControlRequest::StopRecording, &ctx)).await,
            ControlReply::Ok
        );
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StopRecording));
        drop(loading);
        assert!(matches!(within_seconds(command).await.unwrap(), ControlReply::Error(_)));
    }

    #[tokio::test]
    async fn a_command_the_daemon_refuses_leaves_the_held_dictation_to_its_release() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
        let _starting = press_and_take(&ctx, &mut rx).await;
        let (reply, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            assert!(matches!(rx.recv().await, Some(DaemonCommand::StartCommand { .. })));
        });
        assert!(matches!(reply, ControlReply::Error(_)));
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert_eq!(drain(&mut rx), vec![DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn toggle_confirms_a_loading_command_session_after_a_held_start_that_failed() {
        let (mut ctx, mut rx, state) = context(granted);
        ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
        drop(press_and_take(&ctx, &mut rx).await);

        let (_, while_loading) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            let Some(DaemonCommand::StartCommand { reply, .. }) = rx.recv().await else {
                panic!("expected a command start");
            };
            state.send(DaemonState::Recording).unwrap();
            handle(ControlRequest::Toggle, &ctx).await;
            reply.send(Ok(()));
            drain(&mut rx)
        });
        assert_eq!(while_loading, [DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn a_release_cannot_end_a_command_session_started_after_its_press() {
        let (mut ctx, mut rx, state) = context(granted);
        ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
        assert_eq!(handle(ControlRequest::StartRecording, &ctx).await, ControlReply::Ok);
        assert_eq!(rx.try_recv().ok(), Some(DaemonCommand::StartHeld(PressTicket::default())));
        let (reply, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            let Some(DaemonCommand::StartCommand { reply, .. }) = rx.recv().await else {
                panic!("expected a command start");
            };
            state.send(DaemonState::Recording).unwrap();
            reply.send(Ok(()));
        });
        assert_eq!(reply, ControlReply::Toggled { from: DaemonState::Idle });
        assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
        assert!(drain(&mut rx).is_empty());
    }

    const BOTH_KEYS: [ControlRequest; 2] = [ControlRequest::StartRecording, ControlRequest::Toggle];

    async fn record_hands_free(
        ctx: &ControlContext,
        rx: &mut mpsc::Receiver<DaemonCommand>,
        state: &watch::Sender<DaemonState>,
    ) {
        let _ticket = press_and_take(ctx, rx).await;
        state.send(DaemonState::Recording).unwrap();
        handle(ControlRequest::Toggle, ctx).await;
        assert!(drain(rx).is_empty(), "toggle during a hold queues nothing");
    }

    async fn assert_the_next_press_types_once(
        key: ControlRequest,
        ctx: &ControlContext,
        rx: &mut mpsc::Receiver<DaemonCommand>,
    ) {
        handle(key.clone(), ctx).await;
        assert_eq!(drain(rx), [DaemonCommand::Confirm], "{key:?}");
        handle(ControlRequest::Release, ctx).await;
        assert!(drain(rx).is_empty(), "the release after {key:?} queues nothing");
    }

    #[tokio::test]
    async fn toggle_during_a_hold_keeps_recording_until_the_next_press_of_either_key() {
        for key in BOTH_KEYS {
            let (ctx, mut rx, state) = context(granted);
            record_hands_free(&ctx, &mut rx, &state).await;
            assert_eq!(handle(ControlRequest::Release, &ctx).await, ControlReply::Ok);
            assert!(drain(&mut rx).is_empty());
            assert_the_next_press_types_once(key, &ctx, &mut rx).await;
        }
    }

    #[tokio::test]
    async fn a_hands_free_recording_whose_release_never_arrives_ends_on_the_next_press() {
        for key in BOTH_KEYS {
            let (ctx, mut rx, state) = context(granted);
            record_hands_free(&ctx, &mut rx, &state).await;
            assert_the_next_press_types_once(key, &ctx, &mut rx).await;
        }
    }

    #[tokio::test]
    async fn toggle_during_a_hold_that_is_still_starting_queues_no_start_and_no_confirm() {
        for key in BOTH_KEYS {
            let (ctx, mut rx, _state) = context(granted);
            let _starting = press_and_take(&ctx, &mut rx).await;
            handle(ControlRequest::Toggle, &ctx).await;
            assert!(drain(&mut rx).is_empty());
            handle(ControlRequest::Release, &ctx).await;
            assert!(drain(&mut rx).is_empty());
            assert_the_next_press_types_once(key, &ctx, &mut rx).await;
        }
    }

    #[tokio::test]
    async fn toggle_within_the_minimum_hold_keeps_the_release_from_cancelling() {
        for key in BOTH_KEYS {
            let (mut ctx, mut rx, state) = context(granted);
            ctx.hold = Arc::new(HoldTimer::new(NEVER_LONG_ENOUGH));
            record_hands_free(&ctx, &mut rx, &state).await;
            handle(ControlRequest::Release, &ctx).await;
            assert!(drain(&mut rx).is_empty());
            assert_the_next_press_types_once(key, &ctx, &mut rx).await;
        }
    }

    #[tokio::test]
    async fn toggle_after_a_held_start_that_failed_starts_a_recording() {
        let (ctx, mut rx, _state) = context(granted);
        drop(press_and_take(&ctx, &mut rx).await);
        assert_eq!(
            handle(ControlRequest::Toggle, &ctx).await,
            ControlReply::Toggled { from: DaemonState::Idle }
        );
        assert_eq!(drain(&mut rx), [DaemonCommand::StartRecording]);
        handle(ControlRequest::Release, &ctx).await;
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn a_press_after_a_hands_free_start_that_failed_tries_again() {
        let (ctx, mut rx, _state) = context(granted);
        let failed = press_and_take(&ctx, &mut rx).await;
        handle(ControlRequest::Toggle, &ctx).await;
        assert!(drain(&mut rx).is_empty());
        drop(failed);

        let _retried = press_and_take(&ctx, &mut rx).await;
        handle(ControlRequest::Release, &ctx).await;
        assert_eq!(drain(&mut rx), [DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn either_key_starts_anew_after_a_hands_free_recording_ended_by_itself() {
        let held = DaemonCommand::StartHeld(PressTicket::default());
        for (key, started, released) in [
            (ControlRequest::StartRecording, held, vec![DaemonCommand::Confirm]),
            (ControlRequest::Toggle, DaemonCommand::StartRecording, vec![]),
        ] {
            let (ctx, mut rx, state) = context(granted);
            record_hands_free(&ctx, &mut rx, &state).await;
            state.send(DaemonState::Idle).unwrap();
            handle(key, &ctx).await;
            assert_eq!(drain(&mut rx), [started]);
            state.send(DaemonState::Recording).unwrap();
            handle(ControlRequest::Release, &ctx).await;
            assert_eq!(drain(&mut rx), released);
        }
    }

    #[tokio::test]
    async fn stop_and_confirm_forget_a_hands_free_recording() {
        for (request, queued) in [
            (ControlRequest::StopRecording, DaemonCommand::StopRecording),
            (ControlRequest::Confirm, DaemonCommand::Confirm),
        ] {
            let (ctx, mut rx, state) = context(granted);
            record_hands_free(&ctx, &mut rx, &state).await;
            handle(request, &ctx).await;
            assert_eq!(drain(&mut rx), [queued]);
            handle(ControlRequest::StartRecording, &ctx).await;
            handle(ControlRequest::Release, &ctx).await;
            assert!(drain(&mut rx).is_empty());
        }
    }

    #[tokio::test]
    async fn a_tray_confirm_forgets_a_hands_free_recording() {
        let (ctx, mut rx, state) = context(granted);
        let (tray_tx, tray_rx) = mpsc::channel(4);
        let relay = relay_unheld(Arc::clone(&ctx.hold), tray_rx, ctx.commands.clone());
        record_hands_free(&ctx, &mut rx, &state).await;
        tray_tx.send(DaemonCommand::Confirm).await.unwrap();
        drop(tray_tx);
        relay.await.unwrap();
        handle(ControlRequest::StartRecording, &ctx).await;
        handle(ControlRequest::Release, &ctx).await;
        assert_eq!(drain(&mut rx), [DaemonCommand::Confirm]);
    }

    #[tokio::test]
    async fn a_press_cannot_end_a_command_session_started_after_a_hands_free_recording() {
        let (mut ctx, mut rx, state) = context(granted);
        ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
        record_hands_free(&ctx, &mut rx, &state).await;
        state.send(DaemonState::Idle).unwrap();

        let (answer, while_loading) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            let Some(DaemonCommand::StartCommand { reply, .. }) = rx.recv().await else {
                panic!("expected a command start");
            };
            state.send(DaemonState::Recording).unwrap();
            handle(ControlRequest::StartRecording, &ctx).await;
            handle(ControlRequest::Release, &ctx).await;
            reply.send(Ok(()));
            drain(&mut rx)
        });
        assert_eq!(answer, ControlReply::Toggled { from: DaemonState::Idle });
        assert!(while_loading.is_empty(), "{while_loading:?}");

        handle(ControlRequest::StartRecording, &ctx).await;
        handle(ControlRequest::Release, &ctx).await;
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn a_command_the_daemon_refuses_leaves_a_starting_hands_free_recording_to_either_key() {
        for key in BOTH_KEYS {
            let (mut ctx, mut rx, _state) = context(granted);
            ctx.command_mode = command_mode_on("some text", Arc::new(AtomicUsize::new(0)));
            let _starting = press_and_take(&ctx, &mut rx).await;
            handle(ControlRequest::Toggle, &ctx).await;
            assert!(drain(&mut rx).is_empty());
            let (answer, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
                assert!(matches!(rx.recv().await, Some(DaemonCommand::StartCommand { .. })));
            });
            assert!(matches!(answer, ControlReply::Error(_)), "{answer:?}");
            assert_the_next_press_types_once(key, &ctx, &mut rx).await;
        }
    }

    #[tokio::test]
    async fn after_a_hands_free_recording_a_tap_still_cancels_and_a_long_hold_still_confirms() {
        for (min_hold, ended) in [
            (NEVER_LONG_ENOUGH, DaemonCommand::StopRecording),
            (Duration::ZERO, DaemonCommand::Confirm),
        ] {
            for key in BOTH_KEYS {
                let (mut ctx, mut rx, state) = context(granted);
                ctx.hold = Arc::new(HoldTimer::new(min_hold));
                record_hands_free(&ctx, &mut rx, &state).await;
                handle(ControlRequest::Release, &ctx).await;
                assert_the_next_press_types_once(key, &ctx, &mut rx).await;
                state.send(DaemonState::Idle).unwrap();

                let _held = press_and_take(&ctx, &mut rx).await;
                state.send(DaemonState::Recording).unwrap();
                handle(ControlRequest::Release, &ctx).await;
                assert_eq!(drain(&mut rx), std::slice::from_ref(&ended));
            }
        }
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

        let (answer, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            let Some(DaemonCommand::StartCommand { selection, reply }) = rx.recv().await else {
                panic!("expected a command start");
            };
            assert_eq!(format!("{selection:?}"), "<8 characters>");
            assert_eq!(selection.into_text(), "hey guys");
            reply.send(Ok(()));
        });
        assert_eq!(answer, ControlReply::Toggled { from: DaemonState::Idle });

        state.send(DaemonState::Recording).unwrap();
        let (answer, confirmed) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            rx.recv().await.unwrap().confirms_recording(true)
        });
        assert_eq!(answer, ControlReply::Toggled { from: DaemonState::Recording });
        assert!(confirmed);

        state.send(DaemonState::Processing).unwrap();
        assert!(matches!(handle(ControlRequest::Command, &ctx).await, ControlReply::Error(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn command_during_a_plain_dictation_is_refused_and_leaves_it_recording() {
        let (ctx, mut rx, state) = context(granted);
        state.send(DaemonState::Recording).unwrap();
        let (answer, confirmed) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            rx.recv().await.unwrap().confirms_recording(false)
        });
        assert!(matches!(answer, ControlReply::Error(_)), "{answer:?}");
        assert!(!confirmed);
        assert!(DaemonCommand::Confirm.confirms_recording(false));
    }

    #[tokio::test]
    async fn a_command_start_is_refused_when_a_dictation_starts_during_the_selection_read() {
        let (mut ctx, mut rx, state) = context(granted);
        let (release, released) = oneshot::channel::<()>();
        let released = Arc::new(tokio::sync::Mutex::new(Some(released)));
        ctx.command_mode = command_mode_on("", Arc::new(AtomicUsize::new(0)));
        ctx.command_mode.read_selection = Arc::new(move || {
            let released = Arc::clone(&released);
            Box::pin(async move {
                released.lock().await.take().unwrap().await?;
                Ok("hey guys".to_string())
            })
        });

        let (answer, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            assert_eq!(
                handle(ControlRequest::Toggle, &ctx).await,
                ControlReply::Toggled { from: DaemonState::Idle }
            );
            state.send(DaemonState::Recording).unwrap();
            release.send(()).unwrap();
        });
        assert!(matches!(answer, ControlReply::Error(_)), "{answer:?}");
        assert_eq!(rx.try_recv().unwrap(), DaemonCommand::StartRecording);
        assert!(rx.try_recv().is_err(), "the command may not be queued");
    }

    #[tokio::test]
    async fn a_stop_during_the_selection_read_cancels_that_start_and_no_later_one() {
        let (mut ctx, mut rx, _state) = context(granted);
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.command_mode = command_mode_on("hey guys", Arc::clone(&reads));
        handle(ControlRequest::StopRecording, &ctx).await;
        assert_eq!(rx.recv().await, Some(DaemonCommand::StopRecording));

        let read_at_once = Arc::clone(&ctx.command_mode.read_selection);
        ctx.command_mode.read_selection = Arc::new(|| Box::pin(std::future::pending()));
        let start_and_stop = async {
            tokio::join!(
                handle(ControlRequest::Command, &ctx),
                handle(ControlRequest::StopRecording, &ctx)
            )
        };
        let (answer, stopped) = within_seconds(start_and_stop).await;
        assert_eq!(answer, ControlReply::Error(CANCELLED_START.into()));
        assert_eq!(stopped, ControlReply::Ok);
        assert_eq!(rx.recv().await, Some(DaemonCommand::StopRecording));
        assert!(rx.try_recv().is_err(), "the command may not be queued");

        ctx.command_mode.read_selection = read_at_once;
        let (answer, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            let Some(DaemonCommand::StartCommand { reply, .. }) = rx.recv().await else {
                panic!("the next command must start");
            };
            reply.send(Ok(()));
        });
        assert_eq!(answer, ControlReply::Toggled { from: DaemonState::Idle });
    }

    #[tokio::test]
    async fn a_command_the_daemon_drops_or_cannot_start_is_an_error() {
        let (mut ctx, mut rx, _state) = context(granted);
        ctx.command_mode = command_mode_on("hey guys", Arc::new(AtomicUsize::new(0)));
        let (answer, _) =
            tokio::join!(handle(ControlRequest::Command, &ctx), async { drop(rx.recv().await) });
        assert!(matches!(answer, ControlReply::Error(_)), "{answer:?}");

        let (answer, ()) = tokio::join!(handle(ControlRequest::Command, &ctx), async {
            if let Some(DaemonCommand::StartCommand { reply, .. }) = rx.recv().await {
                reply.send(Err("no microphone".into()));
            }
        });
        assert_eq!(answer, ControlReply::Error("no microphone".into()));
    }

    async fn within_seconds<Work: Future>(work: Work) -> Work::Output {
        tokio::time::timeout(std::time::Duration::from_secs(5), work)
            .await
            .expect("the work did not end")
    }

    fn queue() -> (mpsc::Sender<DaemonCommand>, CommandQueue) {
        let (tx, rx) = mpsc::channel(10);
        (tx, CommandQueue::new(rx))
    }

    #[tokio::test]
    async fn a_stop_reaches_running_work_and_the_work_is_awaited() {
        let (tx, mut commands) = queue();
        let (started, has_started) = oneshot::channel();
        let mut finished = false;
        let has_finished = &mut finished;
        tokio::join!(
            commands.run_with_stop(|stop| async move {
                started.send(()).unwrap();
                stop.requested().await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                *has_finished = true;
            }),
            async {
                has_started.await.unwrap();
                tx.send(DaemonCommand::StopRecording).await.unwrap();
            }
        );
        assert!(finished);
        drop(tx);
        assert_eq!(commands.recv().await, None);
    }

    #[tokio::test]
    async fn work_sees_a_stop_that_was_queued_before_it_started() {
        let (tx, mut commands) = queue();
        tx.send(DaemonCommand::StopRecording).await.unwrap();
        assert!(commands.run_with_stop(|stop| async move { stop.is_requested() }).await);
    }

    #[tokio::test]
    async fn work_finishes_and_other_commands_wait_for_it_in_order() {
        let (tx, mut commands) = queue();
        let later = [
            DaemonCommand::SwitchDevice(Some("mic".into())),
            DaemonCommand::SnapshotCorrection,
            DaemonCommand::StartRecording,
        ];
        for command in later.clone() {
            tx.send(command).await.unwrap();
        }
        assert_eq!(commands.run_with_stop(|_| async { "typed" }).await, "typed");
        tx.send(DaemonCommand::Confirm).await.unwrap();
        for command in later {
            assert_eq!(commands.recv().await, Some(command));
        }
        assert_eq!(commands.recv().await, Some(DaemonCommand::Confirm));
    }

    #[tokio::test]
    async fn shutdown_and_restart_end_the_work_and_still_reach_the_daemon() {
        for command in [DaemonCommand::Shutdown, DaemonCommand::Restart] {
            let (tx, mut commands) = queue();
            tx.send(command.clone()).await.unwrap();
            commands.run_with_stop(|stop| async move { stop.requested().await }).await;
            assert_eq!(commands.recv().await, Some(command));
        }
    }

    #[tokio::test]
    async fn an_exit_runs_before_commands_that_were_deferred_earlier() {
        let (tx, mut commands) = queue();
        let sent = [
            DaemonCommand::SnapshotCorrection,
            DaemonCommand::Restart,
            DaemonCommand::StartRecording,
            DaemonCommand::Shutdown,
        ];
        for command in sent {
            tx.send(command).await.unwrap();
        }
        commands.run_with_stop(|_| async {}).await;
        for expected in [
            DaemonCommand::Restart,
            DaemonCommand::Shutdown,
            DaemonCommand::SnapshotCorrection,
            DaemonCommand::StartRecording,
        ] {
            assert_eq!(commands.recv().await, Some(expected));
        }
    }

    #[tokio::test]
    async fn a_stop_shutdown_or_restart_cancels_a_start_that_is_still_loading() {
        for command in
            [DaemonCommand::StopRecording, DaemonCommand::Shutdown, DaemonCommand::Restart]
        {
            let (tx, mut commands) = queue();
            let (reply, answer) = CommandReply::new();
            tx.send(command.clone()).await.unwrap();
            let state = watch::channel(DaemonState::Idle).0;
            let loading = std::future::pending::<anyhow::Result<()>>();
            let start = commands.begin_session(&state, None, Some(reply), loading);
            let started = within_seconds(start).await;
            assert_eq!(*state.borrow(), DaemonState::Idle);
            assert!(started.is_none(), "{command:?}");
            assert_eq!(answer.await.unwrap(), Err(CANCELLED_START.to_string()));
            drop(tx);
            let kept = Some(command).filter(|command| *command != DaemonCommand::StopRecording);
            assert_eq!(commands.recv().await, kept);
        }
    }

    async fn left_after_a_cancelled_start(sent: Vec<DaemonCommand>) -> Vec<DaemonCommand> {
        let (tx, mut commands) = queue();
        for command in sent {
            tx.send(command).await.unwrap();
        }
        drop(tx);
        let state = watch::channel(DaemonState::Idle).0;
        let loading = std::future::pending::<anyhow::Result<()>>();
        let started = within_seconds(commands.begin_session(&state, None, None, loading)).await;
        assert!(started.is_none());
        let mut left = Vec::new();
        while let Some(command) = commands.recv().await {
            left.push(command);
        }
        left
    }

    #[tokio::test]
    async fn a_second_start_sent_before_a_stop_does_not_start_again_after_it() {
        let sent = vec![
            DaemonCommand::StartRecording,
            DaemonCommand::StartHeld(PressTicket::default()),
            DaemonCommand::SnapshotCorrection,
            DaemonCommand::StopRecording,
        ];
        assert_eq!(left_after_a_cancelled_start(sent).await, [DaemonCommand::SnapshotCorrection]);
    }

    #[tokio::test]
    async fn a_confirm_sent_before_a_stop_does_not_act_on_a_later_session() {
        let (reply, answer) = CommandReply::new();
        let sent = vec![
            DaemonCommand::Confirm,
            DaemonCommand::ConfirmCommand(reply),
            DaemonCommand::StopRecording,
            DaemonCommand::StartRecording,
        ];
        assert_eq!(left_after_a_cancelled_start(sent).await, [DaemonCommand::StartRecording]);
        assert!(answer.await.is_err());
    }

    #[tokio::test]
    async fn a_start_and_confirm_sent_after_a_stop_are_kept() {
        let later = [DaemonCommand::StartRecording, DaemonCommand::Confirm];
        let sent = [vec![DaemonCommand::StopRecording], later.to_vec()].concat();
        assert_eq!(left_after_a_cancelled_start(sent).await, later);
    }

    #[tokio::test]
    async fn a_command_start_is_answered_once_it_is_ready_or_has_failed() {
        let (_tx, mut commands) = queue();
        let (reply, answer) = CommandReply::new();
        let state = watch::channel(DaemonState::Idle).0;
        let loading = async { Ok(*state.borrow()) };
        let state_while_loading = commands.begin_session(&state, None, Some(reply), loading).await;
        assert_eq!(state_while_loading, Some(DaemonState::Recording));
        assert_eq!(*state.borrow(), DaemonState::Recording);
        assert_eq!(answer.await.unwrap(), Ok(()));

        let (reply, answer) = CommandReply::new();
        let failing = async { anyhow::bail!("no model") };
        assert_eq!(commands.begin_session::<()>(&state, None, Some(reply), failing).await, None);
        assert_eq!(answer.await.unwrap(), Err("no model".to_string()));
        assert_eq!(*state.borrow(), DaemonState::Idle);
    }

    #[tokio::test]
    async fn a_confirm_while_the_start_is_loading_waits_for_the_recording() {
        let (tx, mut commands) = queue();
        let (reply, _answer) = CommandReply::new();
        let state = watch::channel(DaemonState::Idle).0;
        let confirms = [DaemonCommand::Confirm, DaemonCommand::ConfirmCommand(reply)];
        for confirm in confirms.clone() {
            tx.send(confirm).await.unwrap();
        }
        assert_eq!(commands.begin_session(&state, None, None, async { Ok(()) }).await, Some(()));
        for confirm in confirms {
            assert_eq!(within_seconds(commands.recv()).await, Some(confirm));
        }
    }

    #[tokio::test]
    async fn work_finishes_after_every_command_sender_is_gone() {
        let (tx, mut commands) = queue();
        drop(tx);
        let work = tokio::time::sleep(std::time::Duration::from_millis(5));
        assert!(
            !commands
                .run_with_stop(|stop| async move {
                    work.await;
                    stop.is_requested()
                })
                .await
        );
    }

    #[tokio::test]
    async fn a_command_start_or_confirm_during_a_rewrite_is_refused_and_not_kept() {
        let requests: [fn(CommandReply) -> DaemonCommand; 2] = [
            |reply| DaemonCommand::StartCommand { selection: "text".to_string().into(), reply },
            DaemonCommand::ConfirmCommand,
        ];
        for request in requests {
            let (tx, mut commands) = queue();
            let (reply, answer) = CommandReply::new();
            tx.send(request(reply)).await.unwrap();
            let refused = commands.run_with_stop(|_| async { answer.await.is_err() });
            assert!(within_seconds(refused).await);
            drop(tx);
            assert_eq!(commands.recv().await, None);
        }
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
