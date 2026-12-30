use std::f32::consts::PI;
use std::sync::{Arc, Mutex};

use dictation_engine::vad::silero::{
    ensure_model, load, model_is_current, RuntimeUnavailable, SileroVadDetector, MODEL_FILE,
};
use dictation_engine::vad::{
    silero_model_dir, silero_model_path, SessionVad, SharedVad, VadSettings, VoiceActivityDetector,
    SILERO,
};

const SAMPLE_RATE: u32 = 16_000;
const CHUNK: usize = 480;
const VOWEL_FORMANTS: [[f32; 3]; 4] = [
    [730.0, 1090.0, 2440.0],
    [270.0, 2290.0, 3010.0],
    [300.0, 870.0, 2240.0],
    [530.0, 1840.0, 2480.0],
];
const FORMANT_BANDWIDTHS: [f32; 3] = [80.0, 90.0, 120.0];

fn glottal_pulses(len: usize) -> Vec<f32> {
    let mut phase = 0.0f32;
    (0..len)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE as f32;
            let pitch =
                120.0 + 25.0 * (2.0 * PI * 0.7 * t).sin() + 4.0 * (2.0 * PI * 5.5 * t).sin();
            phase += pitch / SAMPLE_RATE as f32;
            if phase >= 1.0 {
                phase -= 1.0;
                1.0
            } else {
                0.0
            }
        })
        .collect()
}

fn resonate(source: &[f32], frequency: f32, bandwidth: f32) -> Vec<f32> {
    let radius = (-PI * bandwidth / SAMPLE_RATE as f32).exp();
    let feedback = 2.0 * radius * (2.0 * PI * frequency / SAMPLE_RATE as f32).cos();
    let (mut previous, mut before_previous) = (0.0f32, 0.0f32);
    source
        .iter()
        .map(|&input| {
            let output = input + feedback * previous - radius * radius * before_previous;
            before_previous = previous;
            previous = output;
            output
        })
        .collect()
}

fn vowels(seconds: f32) -> Vec<i16> {
    let len = (seconds * SAMPLE_RATE as f32) as usize;
    let syllable = SAMPLE_RATE as usize / 4;
    let pulses = glottal_pulses(len);

    let mut voiced = Vec::with_capacity(len);
    for (index, source) in pulses.chunks(syllable).enumerate() {
        let formants = VOWEL_FORMANTS[index % VOWEL_FORMANTS.len()];
        let resonances: Vec<Vec<f32>> = formants
            .iter()
            .zip(FORMANT_BANDWIDTHS)
            .map(|(&frequency, bandwidth)| resonate(source, frequency, bandwidth))
            .collect();
        for position in 0..source.len() {
            let envelope = (PI * position as f32 / source.len() as f32).sin().sqrt();
            let sample: f32 = resonances.iter().map(|resonance| resonance[position]).sum();
            voiced.push(sample * envelope);
        }
    }

    let peak = voiced.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    voiced.iter().map(|sample| (sample / peak * 0.5 * 32767.0) as i16).collect()
}

fn white_noise(len: usize) -> Vec<i16> {
    let mut seed = 0x2545_f491u32;
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) as i16) / 10
        })
        .collect()
}

fn silero() -> Option<SileroVadDetector> {
    let model_path = silero_model_path();
    if !model_is_current(&model_path) {
        eprintln!("skipped: the pinned Silero model is not at {}", model_path.display());
        return None;
    }
    let settings = VadSettings {
        silero_enabled: true,
        silero_threshold: 0.5,
        silence_threshold_db: -60.0,
        sample_rate: SAMPLE_RATE,
    };
    match load(&silero_model_dir(), &settings) {
        Ok(detector) => Some(detector),
        Err(e) if e.is::<RuntimeUnavailable>() => {
            eprintln!("skipped: {e}");
            None
        }
        Err(e) => panic!("Silero model does not load: {e:#}"),
    }
}

fn speech_chunks(detector: &mut SileroVadDetector, samples: &[i16]) -> (usize, usize) {
    detector.reset();
    let verdicts: Vec<bool> =
        samples.chunks(CHUNK).map(|chunk| detector.process(chunk).expect("inference")).collect();
    (verdicts.iter().filter(|&&is_speech| is_speech).count(), verdicts.len())
}

#[test]
fn voiced_audio_is_speech_and_silence_or_noise_is_not() {
    let Some(mut detector) = silero() else { return };

    let (speech, total) = speech_chunks(&mut detector, &vowels(2.0));
    assert!(speech * 10 >= total * 8, "only {speech} of {total} voiced chunks scored as speech");

    let (speech, total) = speech_chunks(&mut detector, &vec![0i16; 2 * SAMPLE_RATE as usize]);
    assert_eq!(speech, 0, "{speech} of {total} silent chunks scored as speech");

    let (speech, total) = speech_chunks(&mut detector, &white_noise(2 * SAMPLE_RATE as usize));
    assert_eq!(speech, 0, "{speech} of {total} noise chunks scored as speech");
}

#[test]
fn a_pause_between_words_is_counted_as_silence_at_full_length() {
    let Some(detector) = silero() else { return };
    let shared: SharedVad = Arc::new(Mutex::new(Box::new(detector)));
    let mut session = SessionVad::begin(&shared, -60.0, true);

    let recording =
        [vowels(1.0), vec![0i16; 2 * SAMPLE_RATE as usize], vowels(1.0), vec![0i16; 8_000]]
            .concat();
    for chunk in recording.chunks(CHUNK) {
        session.observe(chunk);
    }

    let tracker = session.tracker();
    let seconds = |samples: u64| samples as f32 / SAMPLE_RATE as f32;
    assert_eq!(session.name(), SILERO);
    assert_eq!(tracker.total_samples(), recording.len() as u64);
    let speech = seconds(tracker.speech_samples());
    assert!((1.4..=2.6).contains(&speech), "{speech}s of speech in 2s of voiced audio");
    let leading = seconds(tracker.leading_silence().expect("speech was detected"));
    assert!(leading < 0.3, "{leading}s of leading silence");
    let trailing = seconds(tracker.trailing_silence().expect("speech was detected"));
    assert!((0.2..=0.6).contains(&trailing), "{trailing}s of trailing silence");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads the Silero model from GitHub"]
async fn a_stale_model_is_replaced_by_the_pinned_download() {
    let model_dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(model_dir.path().join(MODEL_FILE), b"not the pinned model").expect("stale file");

    let target = model_dir.path().to_path_buf();
    let model_path = tokio::task::spawn_blocking(move || ensure_model(&target))
        .await
        .expect("download task")
        .expect("download");

    assert!(model_is_current(&model_path));
    SileroVadDetector::new(&model_path, 0.5, SAMPLE_RATE).expect("downloaded model loads");
}
