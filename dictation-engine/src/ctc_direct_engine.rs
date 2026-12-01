use anyhow::Result;
use ndarray::Array2;
use ort::session::Session;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokenizers::Tokenizer;
use tracing::{debug, info};

use crate::chunking::{transcribe_chunked_with_timestamps, ChunkConfig, TimestampedChunkResult};
use crate::context::ContextBias;
use crate::ctc_features;
use crate::engine::TranscriptionEngine;
use crate::hotword_trie::{self, HotwordEntry, HotwordTrie};

const BLANK_TOKEN_ID: u32 = 1024;
const DEFAULT_BEAM_WIDTH: usize = 10;
const CONTEXT_BOOST_SCORE: f32 = 1.0;

const MIN_AUDIO_SAMPLES: usize = 2400;
const RETRANSCRIBE_THRESHOLD: usize = 4800;

pub struct CtcDirectEngine {
    session: Arc<Mutex<Session>>,
    tokenizer: Arc<Tokenizer>,
    user_hotwords: Vec<(HotwordEntry, Vec<u32>)>,
    base_trie: Arc<HotwordTrie>,
    context: ContextBias,
    context_trie: Mutex<(u64, Arc<HotwordTrie>)>,
    beam_width: usize,
    audio_buffer: Arc<Mutex<Vec<i16>>>,
    sample_rate: u32,
    current_text: Arc<Mutex<String>>,
    last_transcribed_len: Arc<Mutex<usize>>,
    chunk_config: ChunkConfig,
}

impl CtcDirectEngine {
    pub fn new(model_dir: PathBuf, sample_rate: u32, context: ContextBias) -> Result<Self> {
        if sample_rate != 16000 {
            anyhow::bail!("CtcDirectEngine requires 16 kHz audio, got {} Hz", sample_rate);
        }

        info!("Loading CtcDirectEngine from {:?}", model_dir);

        let model_path = model_dir.join("model.onnx");
        if !model_path.exists() {
            anyhow::bail!("ONNX model not found: {:?}", model_path);
        }
        let session = Session::builder()?.commit_from_file(&model_path)?;
        info!("ONNX session loaded from {:?}", model_path);

        let tokenizer_path = model_dir.join("tokenizer.json");
        if !tokenizer_path.exists() {
            anyhow::bail!("Tokenizer not found: {:?}", tokenizer_path);
        }
        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| anyhow::anyhow!("Failed to load tokenizer: {}", e))?;
        info!("Tokenizer loaded from {:?}", tokenizer_path);

        let user_hotwords =
            load_hotword_entries(&hotword_trie::default_hotwords_path(), &tokenizer)?;
        let base_trie = Arc::new(HotwordTrie::from_token_sequences(&user_hotwords));
        info!("Hotword trie loaded ({} entries)", base_trie.len());

        let chunk_config = ChunkConfig::new(30, 2, sample_rate);

        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            tokenizer: Arc::new(tokenizer),
            user_hotwords,
            context_trie: Mutex::new((0, Arc::clone(&base_trie))),
            base_trie,
            context,
            beam_width: DEFAULT_BEAM_WIDTH,
            audio_buffer: Arc::new(Mutex::new(Vec::with_capacity(480_000))),
            sample_rate,
            current_text: Arc::new(Mutex::new(String::new())),
            last_transcribed_len: Arc::new(Mutex::new(0)),
            chunk_config,
        })
    }

    fn active_trie(&self) -> Arc<HotwordTrie> {
        let (version, words) = self.context.snapshot();
        let Ok(mut cached) = self.context_trie.lock() else {
            return Arc::clone(&self.base_trie);
        };
        if cached.0 != version {
            let hotwords = words.hotwords();
            let trie = if hotwords.is_empty() {
                Arc::clone(&self.base_trie)
            } else {
                let context = tokenize_context_hotwords(&self.tokenizer, hotwords);
                Arc::new(merge_hotwords(context, &self.user_hotwords))
            };
            debug!("CtcDirect: hotword trie now has {} entries", trie.len());
            *cached = (version, trie);
        }
        Arc::clone(&cached.1)
    }

    fn transcribe_chunk(&self, samples: &[i16]) -> Result<String> {
        if samples.is_empty() {
            return Ok(String::new());
        }

        let features = ctc_features::extract_features(samples, self.sample_rate)?;
        let num_frames = features.shape()[0];
        if num_frames == 0 {
            return Ok(String::new());
        }

        debug!("CtcDirect: {} samples → {} frames", samples.len(), num_frames);

        let input = features
            .to_shape((1, num_frames, 80))
            .map_err(|e| anyhow::anyhow!("Failed to reshape features: {}", e))?
            .to_owned();

        let attention_mask = ndarray::Array2::<i64>::ones((1, num_frames));

        let input_value = ort::value::Value::from_array(input)?;
        let mask_value = ort::value::Value::from_array(attention_mask)?;

        let logits_2d = {
            let mut session =
                self.session.lock().map_err(|e| anyhow::anyhow!("Session lock poisoned: {}", e))?;
            let outputs = session.run(ort::inputs!(
                "input_features" => input_value,
                "attention_mask" => mask_value
            ))?;

            let (shape, data) = outputs["logits"]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("Failed to extract logits: {}", e))?;
            if shape.len() != 3 {
                anyhow::bail!("Expected 3D logits, got {} dims", shape.len());
            }
            let time_out = shape[1] as usize;
            let vocab = shape[2] as usize;
            Array2::from_shape_vec((time_out, vocab), data.to_vec())
                .map_err(|e| anyhow::anyhow!("Failed to create logits array: {}", e))?
        };

        let token_ids = ctc_beam_search_decode(&logits_2d, &self.active_trie(), self.beam_width)?;

        if token_ids.is_empty() {
            return Ok(String::new());
        }

        let text = self
            .tokenizer
            .decode(&token_ids, true)
            .map_err(|e| anyhow::anyhow!("Tokenizer decode failed: {}", e))?;

        Ok(text.trim().to_string())
    }

    fn transcribe_chunk_with_timestamps(&self, samples: &[i16]) -> Result<TimestampedChunkResult> {
        let text = self.transcribe_chunk(samples)?;
        Ok(TimestampedChunkResult { text, words: Vec::new() })
    }

    fn transcribe_buffer(&self, samples: &[i16]) -> Result<String> {
        if samples.is_empty() {
            debug!("CtcDirect transcribe_buffer: empty");
            return Ok(String::new());
        }

        let duration_secs = samples.len() as f32 / self.sample_rate as f32;
        debug!("CtcDirect transcribe_buffer: {} samples ({:.2}s)", samples.len(), duration_secs);

        if self.chunk_config.needs_chunking(samples) {
            return transcribe_chunked_with_timestamps(samples, &self.chunk_config, |chunk| {
                self.transcribe_chunk_with_timestamps(chunk)
            });
        }

        self.transcribe_chunk(samples)
    }
}

impl crate::stream_engine::LocalModel for CtcDirectEngine {
    fn transcribe(&self, samples: &[i16]) -> anyhow::Result<String> {
        self.transcribe_buffer(samples)
    }
}

impl TranscriptionEngine for CtcDirectEngine {
    fn process_audio(&self, samples: &[i16]) -> Result<()> {
        let mut buffer = self
            .audio_buffer
            .lock()
            .map_err(|e| anyhow::anyhow!("Audio buffer lock poisoned: {}", e))?;
        buffer.extend_from_slice(samples);
        Ok(())
    }

    fn get_current_text(&self) -> Result<String> {
        let buffer = self
            .audio_buffer
            .lock()
            .map_err(|e| anyhow::anyhow!("Audio buffer lock poisoned: {}", e))?;

        if buffer.is_empty() || buffer.len() < MIN_AUDIO_SAMPLES {
            return Ok(String::new());
        }

        let current_len = buffer.len();
        let last_len_val = {
            let last_len = self
                .last_transcribed_len
                .lock()
                .map_err(|e| anyhow::anyhow!("Lock poisoned: {}", e))?;
            *last_len
        };

        if current_len <= last_len_val + RETRANSCRIBE_THRESHOLD {
            let cached =
                self.current_text.lock().map_err(|e| anyhow::anyhow!("Lock poisoned: {}", e))?;
            return Ok(cached.clone());
        }

        let full_audio = buffer.clone();
        drop(buffer);

        debug!(
            "CtcDirect preview: {} samples ({:.2}s)",
            full_audio.len(),
            full_audio.len() as f32 / 16000.0
        );

        let full_text = self.transcribe_buffer(&full_audio)?;

        {
            let mut cached =
                self.current_text.lock().map_err(|e| anyhow::anyhow!("Lock poisoned: {}", e))?;
            *cached = full_text.clone();
        }
        {
            let mut last_len = self
                .last_transcribed_len
                .lock()
                .map_err(|e| anyhow::anyhow!("Lock poisoned: {}", e))?;
            *last_len = current_len;
        }

        Ok(full_text)
    }

    fn get_final_result(&self) -> Result<String> {
        let buffer = self
            .audio_buffer
            .lock()
            .map_err(|e| anyhow::anyhow!("Audio buffer lock poisoned: {}", e))?;
        let samples = buffer.clone();
        drop(buffer);
        self.transcribe_buffer(&samples)
    }

    fn get_cached_text(&self) -> String {
        self.current_text.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn get_audio_buffer(&self) -> Vec<i16> {
        self.audio_buffer.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn reset(&self) {
        if let Ok(mut buffer) = self.audio_buffer.lock() {
            buffer.clear();
        }
        if let Ok(mut text) = self.current_text.lock() {
            text.clear();
        }
        if let Ok(mut last_len) = self.last_transcribed_len.lock() {
            *last_len = 0;
        }
    }
}

#[derive(Debug, Clone)]
struct BeamHypothesis {
    tokens: Vec<u32>,
    blank_score: f32,
    non_blank_score: f32,
    hotword_context: Vec<u32>,
}

impl BeamHypothesis {
    fn total_score(&self) -> f32 {
        log_add(self.blank_score, self.non_blank_score)
    }
}

fn ctc_beam_search_decode(
    logits: &Array2<f32>,
    hotword_trie: &HotwordTrie,
    beam_width: usize,
) -> Result<Vec<u32>> {
    let time_steps = logits.shape()[0];
    let blank_id = BLANK_TOKEN_ID;

    let log_probs = log_softmax(logits);

    let initial = BeamHypothesis {
        tokens: Vec::new(),
        blank_score: 0.0,
        non_blank_score: f32::NEG_INFINITY,
        hotword_context: Vec::new(),
    };

    let mut beam = vec![initial];

    for t in 0..time_steps {
        let frame_log_probs = log_probs.row(t);

        let mut next_beam: std::collections::HashMap<Vec<u32>, BeamHypothesis> =
            std::collections::HashMap::new();

        for hyp in &beam {
            {
                let blank_log_prob = frame_log_probs[blank_id as usize];
                let new_blank_score =
                    log_add(hyp.blank_score, hyp.non_blank_score) + blank_log_prob;

                let entry = next_beam.entry(hyp.tokens.clone()).or_insert_with(|| BeamHypothesis {
                    tokens: hyp.tokens.clone(),
                    blank_score: f32::NEG_INFINITY,
                    non_blank_score: f32::NEG_INFINITY,
                    hotword_context: hyp.hotword_context.clone(),
                });
                entry.blank_score = log_add(entry.blank_score, new_blank_score);
            }

            let top_tokens =
                top_k_tokens(frame_log_probs.as_slice().unwrap(), beam_width * 3, blank_id);

            for &(token_id, token_log_prob) in &top_tokens {
                let last_token = hyp.tokens.last().copied();

                if Some(token_id) == last_token {
                    let new_non_blank_score = hyp.blank_score + token_log_prob;

                    let boost = if !hotword_trie.is_empty() {
                        hotword_trie.boost_for_token(&hyp.hotword_context, token_id)
                    } else {
                        0.0
                    };

                    let entry =
                        next_beam.entry(hyp.tokens.clone()).or_insert_with(|| BeamHypothesis {
                            tokens: hyp.tokens.clone(),
                            blank_score: f32::NEG_INFINITY,
                            non_blank_score: f32::NEG_INFINITY,
                            hotword_context: hyp.hotword_context.clone(),
                        });
                    entry.non_blank_score =
                        log_add(entry.non_blank_score, new_non_blank_score + boost);
                } else {
                    let new_non_blank_score =
                        log_add(hyp.blank_score, hyp.non_blank_score) + token_log_prob;

                    let mut new_tokens = hyp.tokens.clone();
                    new_tokens.push(token_id);

                    let mut new_context = hyp.hotword_context.clone();
                    new_context.push(token_id);

                    let boost = if !hotword_trie.is_empty() {
                        hotword_trie.boost_for_token(&hyp.hotword_context, token_id)
                    } else {
                        0.0
                    };

                    let trie_match = hotword_trie.query(&new_context);
                    if !trie_match.is_prefix && !trie_match.is_complete {
                        let single = hotword_trie.query(&[token_id]);
                        new_context = if single.is_prefix || single.is_complete {
                            vec![token_id]
                        } else {
                            Vec::new()
                        };
                    }

                    let entry =
                        next_beam.entry(new_tokens.clone()).or_insert_with(|| BeamHypothesis {
                            tokens: new_tokens,
                            blank_score: f32::NEG_INFINITY,
                            non_blank_score: f32::NEG_INFINITY,
                            hotword_context: new_context.clone(),
                        });
                    entry.non_blank_score =
                        log_add(entry.non_blank_score, new_non_blank_score + boost);
                }
            }
        }

        beam = next_beam.into_values().collect();
        beam.sort_by(|a, b| {
            b.total_score().partial_cmp(&a.total_score()).unwrap_or(std::cmp::Ordering::Equal)
        });
        beam.truncate(beam_width);
    }

    let best = beam
        .into_iter()
        .max_by(|a, b| {
            a.total_score().partial_cmp(&b.total_score()).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(BeamHypothesis {
            tokens: Vec::new(),
            blank_score: f32::NEG_INFINITY,
            non_blank_score: f32::NEG_INFINITY,
            hotword_context: Vec::new(),
        });

    Ok(best.tokens)
}

fn log_softmax(logits: &Array2<f32>) -> Array2<f32> {
    let time_steps = logits.shape()[0];
    let vocab_size = logits.shape()[1];
    let mut result = Array2::<f32>::zeros((time_steps, vocab_size));

    for t in 0..time_steps {
        let row = logits.row(t);
        let max_val = row.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        let log_sum_exp: f32 = row.iter().map(|&x| (x - max_val).exp()).sum::<f32>().ln() + max_val;
        for v in 0..vocab_size {
            result[[t, v]] = logits[[t, v]] - log_sum_exp;
        }
    }

    result
}

fn log_add(a: f32, b: f32) -> f32 {
    if a == f32::NEG_INFINITY {
        return b;
    }
    if b == f32::NEG_INFINITY {
        return a;
    }
    let max = a.max(b);
    max + ((a - max).exp() + (b - max).exp()).ln()
}

fn top_k_tokens(log_probs: &[f32], k: usize, blank_id: u32) -> Vec<(u32, f32)> {
    let mut indexed: Vec<(u32, f32)> = log_probs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != blank_id as usize)
        .map(|(i, &p)| (i as u32, p))
        .collect();
    indexed.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    indexed.truncate(k);
    indexed
}

fn load_hotword_entries(
    path: &std::path::Path,
    tokenizer: &Tokenizer,
) -> Result<Vec<(HotwordEntry, Vec<u32>)>> {
    if !path.exists() {
        info!("No hotwords file at {}, hotword boosting disabled", path.display());
        return Ok(Vec::new());
    }
    let entries = hotword_trie::parse_hotwords_file(path)?;
    Ok(tokenize_hotwords(tokenizer, entries))
}

fn tokenize_hotwords(
    tokenizer: &Tokenizer,
    entries: impl IntoIterator<Item = HotwordEntry>,
) -> Vec<(HotwordEntry, Vec<u32>)> {
    let mut token_sequences = Vec::new();
    for entry in entries {
        match tokenizer.encode(entry.text.as_str(), false) {
            Ok(encoding) if encoding.get_ids().is_empty() => {
                tracing::warn!("Hotword '{}' produced no tokens, skipping", entry.text);
            }
            Ok(encoding) => {
                let ids: Vec<u32> = encoding.get_ids().to_vec();
                debug!("Hotword '{}' -> {} tokens: {:?}", entry.text, ids.len(), ids);
                token_sequences.push((entry, ids));
            }
            Err(e) => {
                tracing::warn!("Failed to tokenize hotword '{}': {}", entry.text, e);
            }
        }
    }
    token_sequences
}

fn tokenize_context_hotwords(
    tokenizer: &Tokenizer,
    words: Vec<String>,
) -> Vec<(HotwordEntry, Vec<u32>)> {
    let offered = words.len();
    let token_sequences: Vec<_> = words
        .into_iter()
        .filter_map(|text| {
            let ids = tokenizer.encode(text.as_str(), false).ok()?.get_ids().to_vec();
            (!ids.is_empty())
                .then_some((HotwordEntry { text, boost_score: CONTEXT_BOOST_SCORE }, ids))
        })
        .collect();
    let skipped = offered - token_sequences.len();
    if skipped > 0 {
        debug!("CtcDirect: {} context hotwords produced no tokens", skipped);
    }
    token_sequences
}

fn merge_hotwords(
    mut context: Vec<(HotwordEntry, Vec<u32>)>,
    user: &[(HotwordEntry, Vec<u32>)],
) -> HotwordTrie {
    context.extend_from_slice(user);
    HotwordTrie::from_token_sequences(&context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_beam_search_synthetic() {
        let vocab_size = 5;
        let blank_id = 4u32;
        let mut logits = Array2::<f32>::from_elem((5, vocab_size), -10.0);
        logits[[0, 0]] = 10.0;
        logits[[1, blank_id as usize]] = 10.0;
        logits[[2, 2]] = 10.0;
        logits[[3, blank_id as usize]] = 10.0;
        logits[[4, blank_id as usize]] = 10.0;

        let trie = HotwordTrie::empty();
        let result = beam_search_with_blank(logits, &trie, 5, blank_id);
        assert!(result.is_ok());
        let tokens = result.unwrap();
        assert_eq!(tokens, vec![0u32, 2u32]);
    }

    fn beam_search_with_blank(
        logits: Array2<f32>,
        hotword_trie: &HotwordTrie,
        beam_width: usize,
        blank_id: u32,
    ) -> Result<Vec<u32>> {
        let time_steps = logits.shape()[0];
        let log_probs = log_softmax(&logits);

        let initial = BeamHypothesis {
            tokens: Vec::new(),
            blank_score: 0.0,
            non_blank_score: f32::NEG_INFINITY,
            hotword_context: Vec::new(),
        };
        let mut beam = vec![initial];

        for t in 0..time_steps {
            let frame_log_probs = log_probs.row(t);
            let mut next_beam: std::collections::HashMap<Vec<u32>, BeamHypothesis> =
                std::collections::HashMap::new();

            for hyp in &beam {
                {
                    let blank_log_prob = frame_log_probs[blank_id as usize];
                    let new_blank_score =
                        log_add(hyp.blank_score, hyp.non_blank_score) + blank_log_prob;
                    let entry =
                        next_beam.entry(hyp.tokens.clone()).or_insert_with(|| BeamHypothesis {
                            tokens: hyp.tokens.clone(),
                            blank_score: f32::NEG_INFINITY,
                            non_blank_score: f32::NEG_INFINITY,
                            hotword_context: hyp.hotword_context.clone(),
                        });
                    entry.blank_score = log_add(entry.blank_score, new_blank_score);
                }

                let mut indexed: Vec<(u32, f32)> = frame_log_probs
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != blank_id as usize)
                    .map(|(i, &p)| (i as u32, p))
                    .collect();
                indexed.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                indexed.truncate(beam_width * 3);

                for &(token_id, token_log_prob) in &indexed {
                    let last_token = hyp.tokens.last().copied();
                    if Some(token_id) == last_token {
                        let new_non_blank_score = hyp.blank_score + token_log_prob;
                        let boost = if !hotword_trie.is_empty() {
                            hotword_trie.boost_for_token(&hyp.hotword_context, token_id)
                        } else {
                            0.0
                        };
                        let entry =
                            next_beam.entry(hyp.tokens.clone()).or_insert_with(|| BeamHypothesis {
                                tokens: hyp.tokens.clone(),
                                blank_score: f32::NEG_INFINITY,
                                non_blank_score: f32::NEG_INFINITY,
                                hotword_context: hyp.hotword_context.clone(),
                            });
                        entry.non_blank_score =
                            log_add(entry.non_blank_score, new_non_blank_score + boost);
                    } else {
                        let new_non_blank_score =
                            log_add(hyp.blank_score, hyp.non_blank_score) + token_log_prob;
                        let mut new_tokens = hyp.tokens.clone();
                        new_tokens.push(token_id);
                        let boost = if !hotword_trie.is_empty() {
                            hotword_trie.boost_for_token(&hyp.hotword_context, token_id)
                        } else {
                            0.0
                        };
                        let mut new_context = hyp.hotword_context.clone();
                        new_context.push(token_id);
                        let trie_match = hotword_trie.query(&new_context);
                        if !trie_match.is_prefix && !trie_match.is_complete {
                            let single = hotword_trie.query(&[token_id]);
                            new_context = if single.is_prefix || single.is_complete {
                                vec![token_id]
                            } else {
                                Vec::new()
                            };
                        }
                        let entry =
                            next_beam.entry(new_tokens.clone()).or_insert_with(|| BeamHypothesis {
                                tokens: new_tokens,
                                blank_score: f32::NEG_INFINITY,
                                non_blank_score: f32::NEG_INFINITY,
                                hotword_context: new_context.clone(),
                            });
                        entry.non_blank_score =
                            log_add(entry.non_blank_score, new_non_blank_score + boost);
                    }
                }
            }

            beam = next_beam.into_values().collect();
            beam.sort_by(|a, b| {
                b.total_score().partial_cmp(&a.total_score()).unwrap_or(std::cmp::Ordering::Equal)
            });
            beam.truncate(beam_width);
        }

        let best = beam
            .into_iter()
            .max_by(|a, b| {
                a.total_score().partial_cmp(&b.total_score()).unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(BeamHypothesis {
                tokens: Vec::new(),
                blank_score: f32::NEG_INFINITY,
                non_blank_score: f32::NEG_INFINITY,
                hotword_context: Vec::new(),
            });

        Ok(best.tokens)
    }

    fn ambiguous_logits() -> Array2<f32> {
        let mut logits = Array2::<f32>::from_elem((2, BLANK_TOKEN_ID as usize + 1), -10.0);
        logits[[0, 5]] = 5.0;
        logits[[0, 3]] = 4.5;
        logits[[1, BLANK_TOKEN_ID as usize]] = 10.0;
        logits
    }

    fn entry(text: &str, boost_score: f32, ids: Vec<u32>) -> (HotwordEntry, Vec<u32>) {
        (HotwordEntry { text: text.into(), boost_score }, ids)
    }

    #[test]
    fn a_context_hotword_wins_an_ambiguous_frame() {
        let base = merge_hotwords(Vec::new(), &[]);
        assert_eq!(ctc_beam_search_decode(&ambiguous_logits(), &base, 10).unwrap(), vec![5]);

        let with_context =
            merge_hotwords(vec![entry("hyprctl", CONTEXT_BOOST_SCORE, vec![3])], &[]);
        assert_eq!(
            ctc_beam_search_decode(&ambiguous_logits(), &with_context, 10).unwrap(),
            vec![3]
        );
    }

    #[test]
    fn without_context_decoding_matches_the_user_trie() {
        let user = vec![entry("kubectl", 2.0, vec![7, 8])];
        let base = HotwordTrie::from_token_sequences(&user);
        let merged = merge_hotwords(Vec::new(), &user);
        assert_eq!(
            ctc_beam_search_decode(&ambiguous_logits(), &base, 10).unwrap(),
            ctc_beam_search_decode(&ambiguous_logits(), &merged, 10).unwrap()
        );
        assert_eq!(merged.len(), base.len());
    }

    #[test]
    fn merged_trie_holds_context_and_user_hotwords() {
        let user = vec![entry("kubectl", 2.0, vec![1, 2])];
        let context = vec![
            entry("hyprctl", CONTEXT_BOOST_SCORE, vec![3]),
            entry("kubectl", CONTEXT_BOOST_SCORE, vec![1, 2]),
        ];
        let trie = merge_hotwords(context, &user);
        assert_eq!(trie.len(), 3);
        assert!(trie.query(&[3]).is_complete);
        assert!(trie.query(&[1, 2]).is_complete);
        assert_eq!(trie.boost_for_token(&[], 1), 1.0);
        assert_eq!(trie.boost_for_token(&[], 3), CONTEXT_BOOST_SCORE);
    }

    #[test]
    fn test_log_add_identity() {
        assert_eq!(log_add(f32::NEG_INFINITY, 1.0), 1.0);
        assert_eq!(log_add(1.0, f32::NEG_INFINITY), 1.0);
        let result = log_add(0.0, 0.0);
        assert!((result - 2.0_f32.ln()).abs() < 1e-5);
    }

    #[test]
    fn test_log_softmax_sums_to_one() {
        let logits = Array2::from_shape_vec((1, 4), vec![1.0f32, 2.0, 3.0, 4.0]).unwrap();
        let lsm = log_softmax(&logits);
        let sum: f32 = (0..4).map(|i| lsm[[0, i]].exp()).sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn test_top_k_tokens_excludes_blank() {
        let log_probs = vec![-1.0, 0.0, -2.0, -3.0];
        let top = top_k_tokens(&log_probs, 3, 1);
        assert!(top.iter().all(|(id, _)| *id != 1));
        assert_eq!(top[0].0, 0);
    }
}
