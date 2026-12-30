use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::{spawn_blocking, JoinHandle};

type Pausing<Paused> = JoinHandle<Option<Paused>>;

struct Resuming<Paused> {
    keep_paused: oneshot::Sender<()>,
    still_paused: JoinHandle<Option<Paused>>,
}

impl<Paused> Resuming<Paused> {
    async fn cancel(self) -> Option<Paused> {
        let _ = self.keep_paused.send(());
        self.still_paused.await.ok().flatten()
    }
}

pub struct SessionMedia<Paused> {
    pause: fn() -> Option<Paused>,
    resume: fn(Paused),
    resume_delay: Duration,
    pausing: Option<Pausing<Paused>>,
    resuming: Option<Resuming<Paused>>,
}

impl<Paused: Send + 'static> SessionMedia<Paused> {
    pub fn new(pause: fn() -> Option<Paused>, resume: fn(Paused), resume_delay: Duration) -> Self {
        Self { pause, resume, resume_delay, pausing: None, resuming: None }
    }

    pub fn session_started(&mut self) {
        let pause = self.pause;
        let resuming = self.resuming.take();
        self.pausing = Some(tokio::spawn(async move {
            if let Some(resuming) = resuming {
                if let Some(paused) = resuming.cancel().await {
                    return Some(paused);
                }
            }
            spawn_blocking(pause).await.ok().flatten()
        }));
    }

    pub fn session_ended(&mut self) {
        let Some(pausing) = self.pausing.take() else {
            return;
        };
        let resume = self.resume;
        let resume_delay = self.resume_delay;
        let (keep_paused, kept) = oneshot::channel();
        let still_paused = tokio::spawn(async move {
            let paused = pausing.await.ok().flatten()?;
            tokio::select! {
                biased;
                Ok(()) = kept => return Some(paused),
                () = tokio::time::sleep(resume_delay) => {}
            }
            let _ = spawn_blocking(move || resume(paused)).await;
            None
        });
        self.resuming = Some(Resuming { keep_paused, still_paused });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct Player {
        playing: AtomicBool,
        resumes: AtomicUsize,
    }

    impl Player {
        const fn playing() -> Self {
            Self { playing: AtomicBool::new(true), resumes: AtomicUsize::new(0) }
        }

        fn pause(&'static self) -> Option<&'static Self> {
            self.playing.swap(false, Ordering::SeqCst).then_some(self)
        }

        fn resume(&'static self) {
            self.playing.store(true, Ordering::SeqCst);
            self.resumes.fetch_add(1, Ordering::SeqCst);
        }

        fn is_playing(&self) -> bool {
            self.playing.load(Ordering::SeqCst)
        }

        fn resumes(&self) -> usize {
            self.resumes.load(Ordering::SeqCst)
        }
    }

    const RESUME_DELAY: Duration = Duration::from_millis(25);

    async fn much_later() {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn media_plays_again_after_the_session() {
        static PLAYER: Player = Player::playing();
        let mut media =
            SessionMedia::new(|| PLAYER.pause(), |player| player.resume(), RESUME_DELAY);
        media.session_started();
        much_later().await;
        assert!(!PLAYER.is_playing());

        media.session_ended();
        much_later().await;
        assert!(PLAYER.is_playing());
        assert_eq!(PLAYER.resumes(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn media_stays_paused_during_a_session_that_directly_follows_a_tap() {
        static PLAYER: Player = Player::playing();
        let mut media =
            SessionMedia::new(|| PLAYER.pause(), |player| player.resume(), RESUME_DELAY);
        media.session_started();
        media.session_ended();
        tokio::time::sleep(RESUME_DELAY / 2).await;
        media.session_started();
        much_later().await;
        assert!(!PLAYER.is_playing());
        assert_eq!(PLAYER.resumes(), 0);

        media.session_ended();
        much_later().await;
        assert!(PLAYER.is_playing());
        assert_eq!(PLAYER.resumes(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn media_that_plays_again_is_paused_by_the_next_session() {
        static PLAYER: Player = Player::playing();
        let mut media =
            SessionMedia::new(|| PLAYER.pause(), |player| player.resume(), RESUME_DELAY);
        media.session_started();
        media.session_ended();
        much_later().await;
        assert!(PLAYER.is_playing());

        media.session_started();
        much_later().await;
        assert!(!PLAYER.is_playing());

        media.session_ended();
        much_later().await;
        assert!(PLAYER.is_playing());
        assert_eq!(PLAYER.resumes(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn media_that_was_not_playing_stays_silent() {
        static PLAYER: Player =
            Player { playing: AtomicBool::new(false), resumes: AtomicUsize::new(0) };
        let mut media =
            SessionMedia::new(|| PLAYER.pause(), |player| player.resume(), RESUME_DELAY);
        media.session_started();
        media.session_ended();
        media.session_started();
        media.session_ended();
        much_later().await;
        assert!(!PLAYER.is_playing());
        assert_eq!(PLAYER.resumes(), 0);
    }
}
