use std::ops::Range;

use anyhow::Result;
use tracing::{debug, info, warn};

const MAX_CHUNK_SECS: usize = 30;
const CUT_SEARCH_SECS: usize = 10;
const PAUSE_MS: usize = 300;
const PAUSE_STEP_MS: usize = 25;

fn quietest_window(samples: &[i16], window: usize, step: usize) -> usize {
    let energy = |start: usize| -> f64 {
        samples[start..start + window].iter().map(|&s| f64::from(s).powi(2)).sum()
    };
    (0..=samples.len() - window)
        .step_by(step)
        .map(|start| (start, energy(start)))
        .reduce(|best, next| if next.1 <= best.1 { next } else { best })
        .map_or(0, |(start, _)| start)
}

pub fn split_at_pauses(samples: &[i16], sample_rate: u32) -> Vec<Range<usize>> {
    let rate = sample_rate as usize;
    let max_chunk = MAX_CHUNK_SECS * rate;
    let search = CUT_SEARCH_SECS * rate;
    let pause = PAUSE_MS * rate / 1000;
    let step = PAUSE_STEP_MS * rate / 1000;

    let mut chunks = Vec::new();
    let mut start = 0;
    while samples.len() - start > max_chunk {
        let search_start = start + max_chunk - search;
        let searched = &samples[search_start..start + max_chunk];
        let cut = search_start + quietest_window(searched, pause, step) + pause / 2;
        chunks.push(start..cut);
        start = cut;
    }
    chunks.push(start..samples.len());
    chunks
}

pub fn transcribe_in_chunks(
    samples: &[i16],
    sample_rate: u32,
    transcribe: impl Fn(&[i16]) -> Result<String>,
) -> Result<String> {
    let chunks = split_at_pauses(samples, sample_rate);
    if chunks.len() == 1 {
        return transcribe(samples);
    }

    let secs = |position: usize| position as f32 / sample_rate as f32;
    info!("Transcribing {:.1}s of audio in {} chunks", secs(samples.len()), chunks.len());

    let mut texts = Vec::with_capacity(chunks.len());
    for (index, chunk) in chunks.into_iter().enumerate() {
        let (start, end) = (secs(chunk.start), secs(chunk.end));
        match transcribe(&samples[chunk]) {
            Ok(text) => {
                debug!("chunk {index} ({start:.1}s - {end:.1}s) -> {} chars", text.chars().count());
                texts.push(text);
            }
            Err(e) => {
                warn!(
                    "The words from {start:.1}s to {end:.1}s are lost, chunk {index} failed: {e:#}"
                )
            }
        }
    }
    Ok(texts
        .iter()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;
    const SEC: usize = RATE as usize;

    fn speech(secs: usize) -> Vec<i16> {
        vec![1000; secs * SEC]
    }

    fn speech_with_a_pause() -> Vec<i16> {
        let mut samples = speech(40);
        samples[25 * SEC..26 * SEC].fill(3);
        samples
    }

    #[test]
    fn every_sample_is_transcribed_exactly_once() {
        let samples: Vec<i16> = (0..75 * SEC).map(|i| (i % 30_011) as i16).collect();
        let heard = std::sync::Mutex::new(Vec::new());
        transcribe_in_chunks(&samples, RATE, |chunk| {
            assert!(chunk.len() <= 30 * SEC);
            heard.lock().unwrap().extend_from_slice(chunk);
            Ok(String::new())
        })
        .unwrap();
        assert!(*heard.lock().unwrap() == samples);
    }

    #[test]
    fn a_long_recording_is_cut_inside_its_pauses() {
        let pauses = [24 * SEC..24 * SEC + SEC / 2, 50 * SEC..50 * SEC + SEC / 2];
        let mut samples = speech(70);
        for pause in &pauses {
            samples[pause.clone()].fill(3);
        }
        let chunks = split_at_pauses(&samples, RATE);
        assert_eq!(chunks.len(), 3);
        for (chunk, pause) in chunks.iter().zip(&pauses) {
            assert!(pause.contains(&chunk.end), "{chunk:?} does not end inside {pause:?}");
        }
    }

    #[test]
    fn a_recording_of_30_seconds_stays_whole() {
        for len in [0, 30 * SEC] {
            let chunks = split_at_pauses(&vec![0; len], RATE);
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0], 0..len);
        }
    }

    #[test]
    fn words_repeated_around_a_cut_are_kept() {
        let samples = speech_with_a_pause();
        let text = transcribe_in_chunks(&samples, RATE, |chunk| {
            Ok(if chunk.len() > 20 * SEC { " it was very" } else { "very good " }.to_string())
        });
        assert_eq!(text.unwrap(), "it was very very good");
    }

    #[test]
    fn a_failed_chunk_does_not_lose_the_others() {
        let samples = speech_with_a_pause();
        let text = transcribe_in_chunks(&samples, RATE, |chunk| {
            anyhow::ensure!(chunk.len() > 20 * SEC, "no memory");
            Ok("first part".to_string())
        });
        assert_eq!(text.unwrap(), "first part");
    }
}
