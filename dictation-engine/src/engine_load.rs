use std::future::Future;

use anyhow::{Context, Result};
use tokio::task::JoinHandle;

pub struct EngineLoad<Engine>(Option<JoinHandle<Result<Engine>>>);

impl<Engine> Default for EngineLoad<Engine> {
    fn default() -> Self {
        Self(None)
    }
}

impl<Engine: Send + 'static> EngineLoad<Engine> {
    pub async fn finish<Loading>(&mut self, load: impl FnOnce() -> Loading) -> Result<Engine>
    where
        Loading: Future<Output = Result<Engine>> + Send + 'static,
    {
        let loaded = joined(self.0.get_or_insert_with(|| tokio::spawn(load()))).await;
        self.0 = None;
        loaded
    }

    pub async fn finish_running(&mut self) -> Option<Result<Engine>> {
        let loaded = joined(self.0.as_mut()?).await;
        self.0 = None;
        Some(loaded)
    }

    pub async fn wait_finished(&mut self) -> Result<Engine> {
        match self.finish_running().await {
            Some(loaded) => loaded,
            None => std::future::pending().await,
        }
    }
}

async fn joined<Engine>(task: &mut JoinHandle<Result<Engine>>) -> Result<Engine> {
    task.await.context("the engine load task failed")?
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;

    async fn unexpected_load() -> Result<&'static str> {
        panic!("a second load was started")
    }

    #[tokio::test]
    async fn an_abandoned_load_is_reused_instead_of_started_again() {
        let (release, released) = oneshot::channel::<()>();
        let mut load = EngineLoad::default();
        let abandoned = load.finish(|| async {
            released.await?;
            Ok("engine")
        });
        assert!(tokio::time::timeout(Duration::from_millis(20), abandoned).await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(20), load.wait_finished())
            .await
            .is_err());

        release.send(()).unwrap();
        assert_eq!(load.finish(unexpected_load).await.unwrap(), "engine");
        assert!(load.finish_running().await.is_none());
    }

    #[tokio::test]
    async fn a_failed_load_is_reported_once_and_can_be_repeated() {
        let mut load = EngineLoad::default();
        let failed = load.finish(|| async { anyhow::bail!("no model") }).await;
        assert_eq!(failed.unwrap_err().to_string(), "no model");
        assert_eq!(load.finish(|| async { Ok("engine") }).await.unwrap(), "engine");
    }
}
