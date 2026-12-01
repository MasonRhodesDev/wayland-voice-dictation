use std::collections::VecDeque;

pub const MAX_AUDIO_SECS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Utterance {
    pub audio: Vec<i16>,
    pub sample_rate: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotKept {
    NothingRecorded,
    OutOfRange { back: usize, kept: usize },
    Disabled,
    TooLong { secs: usize },
}

impl std::fmt::Display for NotKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotKept::NothingRecorded => {
                write!(f, "nothing to retry: no dictation since the daemon started")
            }
            NotKept::OutOfRange { back, kept: 1 } => {
                write!(f, "--back {back} is out of range because the daemon holds 1 dictation")
            }
            NotKept::OutOfRange { back, kept } => {
                write!(
                    f,
                    "--back {back} is out of range because the daemon holds {kept} dictations"
                )
            }
            NotKept::Disabled => write!(f, "no audio is kept because recent_utterances is 0"),
            NotKept::TooLong { secs } => {
                write!(f, "that dictation was longer than {secs}s, so its audio was not kept")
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

    pub fn text(&self, back: usize) -> Result<&str, NotKept> {
        Ok(&self.entries[self.index(back)?].text)
    }

    pub fn audio(&self, back: usize) -> Result<(&[i16], u32), NotKept> {
        let entry = &self.entries[self.index(back)?];
        if !self.keeps_audio() {
            return Err(NotKept::Disabled);
        }
        if entry.audio.is_empty() {
            return Err(NotKept::TooLong { secs: self.max_audio_secs });
        }
        Ok((&entry.audio, entry.sample_rate))
    }

    pub fn replace_text(&mut self, back: usize, text: String) -> Result<(), NotKept> {
        let index = self.index(back)?;
        self.entries[index].text = text;
        Ok(())
    }

    fn index(&self, back: usize) -> Result<usize, NotKept> {
        let kept = self.entries.len();
        if kept == 0 {
            return Err(NotKept::NothingRecorded);
        }
        if back == 0 || back > kept {
            return Err(NotKept::OutOfRange { back, kept });
        }
        Ok(kept - back)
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
        assert_eq!(ring.text(1), Ok("utterance 4"));
        assert_eq!(ring.total_samples(), 3 * RATE as usize);
    }

    #[test]
    fn zero_capacity_keeps_the_last_text_and_no_audio() {
        let mut ring = RecentUtterances::new(0);
        assert!(!ring.keeps_audio());
        ring.record(audio(2), RATE, "first".into());
        ring.record(audio(2), RATE, "second".into());
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.text(1), Ok("second"));
        assert_eq!(ring.total_samples(), 0);
        assert_eq!(ring.audio(1), Err(NotKept::Disabled));
    }

    #[test]
    fn an_empty_ring_has_nothing_to_retry() {
        let ring = RecentUtterances::new(5);
        assert!(ring.is_empty());
        assert_eq!(ring.text(1), Err(NotKept::NothingRecorded));
        assert_eq!(ring.audio(1), Err(NotKept::NothingRecorded));
    }

    #[test]
    fn the_latest_audio_comes_back_with_its_sample_rate() {
        let mut ring = RecentUtterances::new(5);
        ring.record(vec![1, 2, 3], 16_000, "old".into());
        ring.record(vec![4, 5], 16_000, "new".into());
        assert_eq!(ring.audio(1), Ok((&[4i16, 5][..], 16_000)));
    }

    #[test]
    fn older_audio_is_dropped_to_stay_inside_the_total_budget() {
        let mut ring = RecentUtterances::with_max_audio_secs(5, 10);
        ring.record(audio(4), RATE, "a".into());
        ring.record(audio(4), RATE, "b".into());
        ring.record(audio(4), RATE, "c".into());
        assert_eq!(ring.len(), 2);
        assert!(ring.total_samples() <= 10 * RATE as usize);
        assert_eq!(ring.text(1), Ok("c"));
    }

    #[test]
    fn an_utterance_over_the_budget_keeps_its_text_but_not_its_audio() {
        let mut ring = RecentUtterances::with_max_audio_secs(5, 10);
        ring.record(audio(3), RATE, "short".into());
        ring.record(audio(11), RATE, "long".into());
        assert_eq!(ring.text(1), Ok("long"));
        assert_eq!(ring.audio(1), Err(NotKept::TooLong { secs: 10 }));
        assert!(ring.total_samples() <= 10 * RATE as usize);
    }

    #[test]
    fn replacing_the_latest_text_keeps_its_audio() {
        let mut ring = RecentUtterances::new(5);
        ring.record(vec![7; 4], RATE, "wrong words".into());
        ring.replace_text(1, "right words".into()).unwrap();
        assert_eq!(ring.text(1), Ok("right words"));
        assert_eq!(ring.audio(1), Ok((&[7i16; 4][..], RATE)));
    }

    #[test]
    fn back_counts_from_the_newest_entry() {
        let mut ring = RecentUtterances::new(3);
        ring.record(vec![1], RATE, "first".into());
        ring.record(vec![2, 2], RATE, "second".into());
        ring.record(vec![3, 3, 3], RATE, "third".into());
        assert_eq!(ring.text(1), Ok("third"));
        assert_eq!(ring.text(3), Ok("first"));
        assert_eq!(ring.audio(2), Ok((&[2i16, 2][..], RATE)));
        ring.replace_text(2, "middle".into()).unwrap();
        assert_eq!(ring.text(2), Ok("middle"));
        assert_eq!(ring.text(1), Ok("third"));
    }

    #[test]
    fn back_outside_the_ring_is_out_of_range() {
        let mut ring = RecentUtterances::new(3);
        ring.record(vec![1], RATE, "only".into());
        assert_eq!(ring.text(2), Err(NotKept::OutOfRange { back: 2, kept: 1 }));
        assert_eq!(ring.audio(0), Err(NotKept::OutOfRange { back: 0, kept: 1 }));
        assert_eq!(ring.replace_text(4, "x".into()), Err(NotKept::OutOfRange { back: 4, kept: 1 }));
        assert_eq!(
            NotKept::OutOfRange { back: 2, kept: 1 }.to_string(),
            "--back 2 is out of range because the daemon holds 1 dictation"
        );
    }

    #[test]
    fn the_default_budget_is_ten_minutes_of_audio() {
        let ring = RecentUtterances::new(5);
        assert_eq!(ring.budget(16_000), 16_000 * 600);
    }
}
