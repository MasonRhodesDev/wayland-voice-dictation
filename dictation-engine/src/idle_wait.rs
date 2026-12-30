use std::time::Duration;

use anyhow::Result;

use crate::control::{CommandQueue, DaemonCommand};
use crate::engine_load::EngineLoad;

pub enum IdleEvent<Engine> {
    Command(Option<DaemonCommand>),
    EngineLoaded(Result<Engine>),
    ReleaseDue,
}

pub fn time_until_release(
    is_held: bool,
    idle_for: Option<Duration>,
    timeout: Duration,
) -> Option<Duration> {
    idle_for.filter(|_| is_held).map(|idle_for| timeout.saturating_sub(idle_for))
}

pub async fn next_event<Engine: Send + 'static>(
    commands: &mut CommandQueue,
    engine_load: &mut EngineLoad<Engine>,
    next_release: Option<Duration>,
) -> IdleEvent<Engine> {
    tokio::select! {
        biased;
        loaded = engine_load.wait_finished() => IdleEvent::EngineLoaded(loaded),
        () = tokio::time::sleep(next_release.unwrap_or_default()), if next_release.is_some() => {
            IdleEvent::ReleaseDue
        }
        command = commands.recv() => IdleEvent::Command(command),
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::{timeout, Instant};

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const TIMEOUT: Duration = Duration::from_secs(30);

    fn queue() -> (mpsc::Sender<DaemonCommand>, CommandQueue) {
        let (tx, rx) = mpsc::channel(4);
        (tx, CommandQueue::new(rx))
    }

    async fn event_within_an_hour<Engine: Send + 'static>(
        commands: &mut CommandQueue,
        load: &mut EngineLoad<Engine>,
        next_release: Option<Duration>,
    ) -> Option<IdleEvent<Engine>> {
        timeout(HOUR, next_event(commands, load, next_release)).await.ok()
    }

    async fn abandoned_load() -> (oneshot::Sender<Result<&'static str>>, EngineLoad<&'static str>) {
        let (finish, finished) = oneshot::channel();
        let mut load = EngineLoad::default();
        let start = load.finish(|| async { finished.await? });
        assert!(timeout(Duration::from_millis(1), start).await.is_err());
        (finish, load)
    }

    #[test]
    fn nothing_is_due_without_a_held_resource_that_went_idle() {
        assert_eq!(time_until_release(true, None, TIMEOUT), None);
        assert_eq!(time_until_release(false, Some(HOUR), TIMEOUT), None);
    }

    #[test]
    fn a_release_is_due_once_the_timeout_has_passed() {
        for (idle_secs, remaining_secs) in [(0, 30), (10, 20), (30, 0), (90, 0)] {
            assert_eq!(
                time_until_release(true, Some(Duration::from_secs(idle_secs)), TIMEOUT),
                Some(Duration::from_secs(remaining_secs)),
                "idle for {idle_secs}s"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_daemon_sleeps_until_a_command_arrives() {
        let (tx, mut commands) = queue();
        let mut load = EngineLoad::<()>::default();
        assert!(event_within_an_hour(&mut commands, &mut load, None).await.is_none());

        tx.send(DaemonCommand::Shutdown).await.unwrap();
        assert!(matches!(
            event_within_an_hour(&mut commands, &mut load, None).await,
            Some(IdleEvent::Command(Some(DaemonCommand::Shutdown)))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_wakes_the_daemon_when_it_is_due() {
        let (_tx, mut commands) = queue();
        let mut load = EngineLoad::<()>::default();
        let started = Instant::now();
        let event = event_within_an_hour(&mut commands, &mut load, Some(TIMEOUT)).await;
        assert!(matches!(event, Some(IdleEvent::ReleaseDue)));
        assert!((TIMEOUT..TIMEOUT + Duration::from_millis(100)).contains(&started.elapsed()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_that_finishes_wakes_the_daemon_without_a_deadline() {
        for outcome in [Ok("engine"), Err("no model")] {
            let (_tx, mut commands) = queue();
            let (finish, mut load) = abandoned_load().await;
            assert!(event_within_an_hour(&mut commands, &mut load, None).await.is_none());

            finish.send(outcome.map_err(anyhow::Error::msg)).unwrap();
            let event = event_within_an_hour(&mut commands, &mut load, None).await;
            let Some(IdleEvent::EngineLoaded(loaded)) = event else {
                panic!("the finished load did not wake the daemon")
            };
            assert_eq!(loaded.map_err(|e| e.to_string()), outcome.map_err(str::to_string));
            assert!(event_within_an_hour(&mut commands, &mut load, None).await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_during_a_load_leaves_the_load_running() {
        let (tx, mut commands) = queue();
        let (finish, mut load) = abandoned_load().await;
        tx.send(DaemonCommand::StopRecording).await.unwrap();
        assert!(matches!(
            event_within_an_hour(&mut commands, &mut load, None).await,
            Some(IdleEvent::Command(Some(DaemonCommand::StopRecording)))
        ));

        finish.send(Ok("engine")).unwrap();
        assert!(matches!(
            event_within_an_hour(&mut commands, &mut load, None).await,
            Some(IdleEvent::EngineLoaded(Ok("engine")))
        ));
    }
}
