use anyhow::{Context, Result};
use hound::WavReader;
use std::path::Path;

use dictation_config::Config;
use dictation_engine::model_selector::ModelSpec;
use dictation_engine::post_processing::{Pipeline, WordSubstitutionProcessor};

pub fn rerun_on_wav(wav_path: &Path) -> Result<String> {
    let config = Config::load()?;

    let spec = ModelSpec::parse(&config.daemon.model)?;
    let engine = spec.create_engine(16000)?;

    let mut reader =
        WavReader::open(wav_path).with_context(|| format!("opening WAV {}", wav_path.display()))?;
    let samples: Vec<i16> = reader
        .samples::<i16>()
        .collect::<std::result::Result<_, _>>()
        .context("reading WAV samples")?;

    engine.process_audio(&samples)?;
    let raw = engine.get_final_result()?;

    let word_sub = if config.daemon.enable_word_substitution {
        WordSubstitutionProcessor::new(None).ok()
    } else {
        None
    };
    let pipeline = Pipeline::from_config_with_dict(
        config.daemon.enable_acronyms,
        config.daemon.enable_punctuation,
        config.daemon.enable_grammar,
        None,
        config.daemon.enable_word_substitution,
        word_sub,
        false,
    );
    let processed = pipeline.process(&raw)?;

    Ok(processed)
}
