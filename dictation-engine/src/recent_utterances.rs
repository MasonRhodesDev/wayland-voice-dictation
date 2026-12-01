use std::collections::VecDeque;

pub const MAX_AUDIO_SECS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Utterance {
    pub audio: Vec<i16>,
    pub sample_rate: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAudio {
    NothingRecorded,
    Disabled,
    TooLong { secs: usize },
}

impl std::fmt::Display for NoAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoAudio::NothingRecorded => {
                write!(f, "nothing to retry: no dictation since the daemon started")
            }
            NoAudio::Disabled => write!(f, "no audio is kept because recent_utterances is 0"),
            NoAudio::TooLong { secs } => {
                write!(f, "the last dictation was longer than {secs}s, so its audio was not kept")
            }
        }
    }
}

pub struct RecentUtterances {
    capacity: usize,
    max_audio_secs: usize,
    entries: VecDeque<Utterance>,
}

impl RecentUtterances {
    pub fn new(capacity: usize) -> Self {
        Self::with_max_audio_secs(capacity, MAX_AUDIO_SECS)
    }

    fn with_max_audio_secs(capacity: usize, secs: usize) -> Self {
        Self { capacity, max_audio_secs: secs, entries: VecDeque::new() }
    }

    pub fn keeps_audio(&self) -> bool {
        self.capacity > 0
    }

    pub fn record(&mut self, audio: Vec<i16>, sample_rate: u32, text: String) {
        let budget = self.budget(sample_rate);
        let audio = if self.keeps_audio() && audio.len() <= budget { audio } else { Vec::new() };
        self.entries.push_back(Utterance { audio, sample_rate, text });
        while self.entries.len() > self.capacity.max(1) {
            self.entries.pop_front();
        }
        while self.entries.len() > 1 && self.total_samples() > budget {
            self.entries.pop_front();
        }
    }

    pub fn latest_text(&self) -> Option<&str> {
        self.entries.back().map(|u| u.text.as_str())
    }

    pub fn latest_audio(&self) -> Result<(&[i16], u32), NoAudio> {
        let latest = self.entries.back().ok_or(NoAudio::NothingRecorded)?;
        if !self.keeps_audio() {
            return Err(NoAudio::Disabled);
        }
        if latest.audio.is_empty() {
            return Err(NoAudio::TooLong { secs: self.max_audio_secs });
        }
        Ok((&latest.audio, latest.sample_rate))
    }

    pub fn replace_latest_text(&mut self, text: String) {
        if let Some(latest) = self.entries.back_mut() {
            latest.text = text;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_samples(&self) -> usize {
        self.entries.iter().map(|u| u.audio.len()).sum()
    }

    fn budget(&self, sample_rate: u32) -> usize {
        self.max_audio_secs.saturating_mul(sample_rate as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 10;

    fn audio(secs: usize) -> Vec<i16> {
        vec![1; secs * RATE as usize]
    }

    #[test]
    fn keeps_only_the_newest_entries_up_to_the_capacity() {
        let mut ring = RecentUtterances::with_max_audio_secs(3, 1_000);
        for i in 0..5 {
            ring.record(audio(1), RATE, format!("utterance {i}"));
        }
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.latest_text(), Some("utterance 4"));
        assert_eq!(ring.total_samples(), 3 * RATE as usize);
    }

    #[test]
    fn zero_capacity_keeps_the_last_text_and_no_audio() {
        let mut ring = RecentUtterances::new(0);
        assert!(!ring.keeps_audio());
        ring.record(audio(2), RATE, "first".into());
        ring.record(audio(2), RATE, "second".into());
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.latest_text(), Some("second"));
        assert_eq!(ring.total_samples(), 0);
        assert_eq!(ring.latest_audio(), Err(NoAudio::Disabled));
    }

    #[test]
    fn an_empty_ring_has_nothing_to_retry() {
        let ring = RecentUtterances::new(5);
        assert!(ring.is_empty());
        assert_eq!(ring.latest_text(), None);
        assert_eq!(ring.latest_audio(), Err(NoAudio::NothingRecorded));
    }

    #[test]
    fn the_latest_audio_comes_back_with_its_sample_rate() {
        let mut ring = RecentUtterances::new(5);
        ring.record(vec![1, 2, 3], 16_000, "old".into());
        ring.record(vec![4, 5], 16_000, "new".into());
        assert_eq!(ring.latest_audio(), Ok((&[4i16, 5][..], 16_000)));
    }

    #[test]
    fn older_audio_is_dropped_to_stay_inside_the_total_budget() {
        let mut ring = RecentUtterances::with_max_audio_secs(5, 10);
        ring.record(audio(4), RATE, "a".into());
        ring.record(audio(4), RATE, "b".into());
        ring.record(audio(4), RATE, "c".into());
        assert_eq!(ring.len(), 2);
        assert!(ring.total_samples() <= 10 * RATE as usize);
        assert_eq!(ring.latest_text(), Some("c"));
    }

    #[test]
    fn an_utterance_over_the_budget_keeps_its_text_but_not_its_audio() {
        let mut ring = RecentUtterances::with_max_audio_secs(5, 10);
        ring.record(audio(3), RATE, "short".into());
        ring.record(audio(11), RATE, "long".into());
        assert_eq!(ring.latest_text(), Some("long"));
        assert_eq!(ring.latest_audio(), Err(NoAudio::TooLong { secs: 10 }));
        assert!(ring.total_samples() <= 10 * RATE as usize);
    }

    #[test]
    fn replacing_the_latest_text_keeps_its_audio() {
        let mut ring = RecentUtterances::new(5);
        ring.record(vec![7; 4], RATE, "wrong words".into());
        ring.replace_latest_text("right words".into());
        assert_eq!(ring.latest_text(), Some("right words"));
        assert_eq!(ring.latest_audio(), Ok((&[7i16; 4][..], RATE)));
    }

    #[test]
    fn the_default_budget_is_ten_minutes_of_audio() {
        let ring = RecentUtterances::new(5);
        assert_eq!(ring.budget(16_000), 16_000 * 600);
    }
}
