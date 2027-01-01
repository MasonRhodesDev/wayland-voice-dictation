use clap::{Parser, Subcommand};
use dictation_engine::control::{ControlReply, ControlRequest, DaemonState};
use dictation_engine::platform;
use schema_tui::SchemaTUIBuilder;
use serde_json::Value;
use std::fs;
use std::future::Future;
use std::io::{self, Write as IoWrite};
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

mod utils;

#[derive(Parser)]
#[command(name = "voice-dictation")]
#[command(version)]
#[command(about = "Voice dictation system with Parakeet speech recognition", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Start the dictation engine daemon")]
    Daemon,
    #[command(about = "Start recording session")]
    Start,
    #[command(about = "Stop recording session")]
    Stop,
    #[command(about = "Confirm and finalize transcription")]
    Confirm,
    #[command(
        about = "Toggle recording (start if stopped, keep a held one going, confirm otherwise)"
    )]
    Toggle,
    #[command(
        about = "Push-to-talk release: confirm a held start, cancel a tap shorter than min_hold_ms"
    )]
    Release,
    #[command(
        about = "Rewrite the selected text from a spoken instruction (run again to apply)",
        long_about = "Command mode. Select text, run this, speak an instruction such as \"make this\n\
                      more formal\", then run it again. The daemon reads the primary selection,\n\
                      transcribes the instruction, sends both with a fixed system prompt to the\n\
                      LLM backend named in [command_mode] of config.toml, and types the reply over\n\
                      the selection. It stays off until [command_mode] backend is set, and nothing\n\
                      is read or sent unless you run this command."
    )]
    Command,
    #[command(about = "Show current status")]
    Status,
    #[command(
        about = "Type the last dictation again into the focused window",
        long_about = "Type the last dictation's final text again into the window that has focus\n\
                      now. Bind it to a compositor key, because run from a terminal it types into\n\
                      that terminal. --back N picks an older dictation. With --retranscribe, first\n\
                      run that dictation's audio through the engine again, or through another\n\
                      engine with --model. The daemon keeps the audio of the last\n\
                      `recent_utterances` dictations (default 5) in memory only; 0 keeps none."
    )]
    Retry {
        #[arg(long, help = "Transcribe the kept audio again instead of reusing the last text")]
        retranscribe: bool,
        #[arg(
            long,
            default_value_t = 1,
            value_parser = clap::value_parser!(u32).range(1..),
            help = "Which dictation to retry: 1 is the last one, 2 the one before it"
        )]
        back: u32,
        #[arg(
            long,
            requires = "retranscribe",
            help = "Model spec for the new transcription, e.g. parakeet:default or openai:gpt-live-transcribe"
        )]
        model: Option<String>,
    },
    #[command(about = "Open configuration TUI")]
    Config,
    #[command(about = "List available models")]
    ListModels,
    #[command(about = "List available preview (fast) models")]
    ListPreviewModels {
        #[arg(default_value = "en")]
        language: String,
    },
    #[command(about = "List available final (accurate) models")]
    ListFinalModels {
        #[arg(default_value = "en")]
        language: String,
    },
    #[command(about = "List available audio input devices")]
    ListAudioDevices,
    #[command(
        about = "Transcribe a WAV through an engine and its post-processing stages",
        long_about = "Run a 16 kHz mono WAV through the configured engine (or --model) and the\n\
                      same resolved post-processing stages the daemon uses, then print the raw\n\
                      and processed text with timings. Use it to compare engines on one clip.\n\n\
                      With --paced and incremental_finalize = true it also runs the speech\n\
                      detection of the daemon, which downloads the Silero model if it is missing."
    )]
    TranscribeFile {
        #[arg(help = "Path to a 16 kHz mono 16-bit WAV")]
        wav: PathBuf,
        #[arg(
            long,
            help = "Model spec override, e.g. parakeet:default or openai:gpt-live-transcribe"
        )]
        model: Option<String>,
        #[arg(long, help = "Stage list override, e.g. \"acronyms,punctuation\" or \"none\"")]
        stages: Option<String>,
        #[arg(
            long,
            help = "Feed audio at speaking speed so partial and final timings match live use"
        )]
        paced: bool,
    },
    #[command(about = "Debug recording tools (requires VOICE_DICTATION_DEBUG_AUDIO=1)")]
    Debug {
        #[command(subcommand)]
        command: DebugCommands,
    },
    #[command(about = "Show audio backend diagnostics and configuration")]
    Diagnose,
    #[command(about = "Download Parakeet speech recognition model from HuggingFace")]
    DownloadModel,
    #[command(about = "Open the test loop UI for iterative transcription improvement")]
    TestLoop {
        #[arg(long, help = "Path to a specific recording WAV file (defaults to most recent)")]
        recording: Option<String>,
    },
    #[command(
        about = "Re-arm correction monitoring for the last dictation (captures late edits as corrections)"
    )]
    SnapshotCorrection,
    #[command(about = "Show correction learning statistics")]
    CorrectionStats,
    #[command(about = "Manage learned corrections")]
    Corrections {
        #[command(subcommand)]
        command: CorrectionCommands,
    },
    #[command(
        about = "Manage the user dictionary (words exempt from spell checking)",
        long_about = "Manage the user dictionary (words exempt from spell checking).\n\n\
                      Edits user_words.txt directly. The file is in\n\
                      ~/.local/share/voice-dictation/ on Linux and in\n\
                      ~/Library/Application Support/voice-dictation/ on macOS. The running daemon\n\
                      reloads the file when it changes, so no restart is needed."
    )]
    Dict {
        #[command(subcommand)]
        command: DictCommands,
    },
    #[command(
        about = "Manage word substitutions (spoken phrase -> replacement)",
        long_about = "Manage word substitutions (spoken phrase -> replacement).\n\n\
                      Edits substitutions.txt directly. The file is in\n\
                      ~/.local/share/voice-dictation/ on Linux and in\n\
                      ~/Library/Application Support/voice-dictation/ on macOS. The running daemon\n\
                      reloads the file when it changes, so no restart is needed."
    )]
    Subst {
        #[command(subcommand)]
        command: SubstCommands,
    },
}

#[derive(Subcommand)]
enum DictCommands {
    #[command(about = "Add a word to the user dictionary")]
    Add {
        #[arg(help = "Word to add")]
        word: String,
    },
    #[command(about = "Remove a word from the user dictionary")]
    Remove {
        #[arg(help = "Word to remove")]
        word: String,
    },
    #[command(about = "List all user dictionary words")]
    List,
}

#[derive(Subcommand)]
enum SubstCommands {
    #[command(about = "Add a substitution (spoken phrase -> replacement)")]
    Add {
        #[arg(help = "Spoken phrase as transcribed (e.g. \"shay moy\")")]
        spoken: String,
        #[arg(help = "Replacement text (e.g. \"chezmoi\")")]
        replacement: String,
    },
    #[command(about = "Remove a substitution by its spoken phrase")]
    Remove {
        #[arg(help = "Spoken phrase of the substitution to remove")]
        spoken: String,
    },
    #[command(about = "List all substitutions")]
    List,
}

#[derive(Subcommand)]
enum CorrectionCommands {
    #[command(about = "List all learned corrections (and blocklisted pairs)")]
    List,
    #[command(
        about = "Remove learned corrections by their original phrase and blocklist them",
        long_about = "Remove learned corrections by their original phrase (from 'corrections list').\n\n\
                      Removed pairs go to a persisted blocklist and are never re-recorded or\n\
                      auto-promoted again."
    )]
    Remove {
        #[arg(help = "Original (transcribed) phrase of the correction(s) to remove")]
        original: String,
    },
    #[command(about = "Remove all learned corrections and start fresh (blocklist is kept)")]
    Clear,
    #[command(about = "Open corrections file in $EDITOR")]
    Edit,
}

#[derive(Subcommand)]
enum DebugCommands {
    #[command(about = "List debug recordings in /tmp/voice-dictation-debug")]
    List,
    #[command(about = "Play a debug recording WAV file")]
    Play {
        #[arg(help = "WAV filename to play (from 'debug list' output)")]
        filename: String,
    },
    #[command(
        about = "Probe the wezterm mux plumbing used by the wezterm correction backend",
        long_about = "Probe the wezterm mux plumbing used by the wezterm correction backend.\n\n\
                      Read-only: discovers the live wezterm socket, lists panes, and prints the\n\
                      first lines of the active pane's text — validating everything the daemon\n\
                      needs for wezterm-native correction detection in one command."
    )]
    WeztermProbe,
    #[command(
        about = "Time-boxed zwp_input_method_v2 diagnostic probe (holds the compositor IME slot)",
        long_about = "Bind zwp_input_method_v2 for a fixed number of seconds and log every IME\n\
                      event (activate/deactivate, surrounding_text, text_change_cause,\n\
                      content_type), tagged with the focused window class.\n\n\
                      Never grabs the keyboard. Exits immediately if another IME holds the slot.\n\
                      --commit sends commit_string into the focused editor for write-path\n\
                      validation, but ONLY while a window whose class exactly matches\n\
                      --commit-class is focused (use a throwaway target like `zenity --entry`)."
    )]
    ImeProbe {
        #[arg(long, default_value_t = 30, help = "Seconds to hold the IME slot")]
        secs: u64,
        #[arg(long, help = "Emit a machine-readable JSON summary on stdout")]
        json: bool,
        #[arg(
            long,
            requires = "commit_class",
            help = "Text to commit_string into the focused editor (write-path test)"
        )]
        commit: Option<String>,
        #[arg(
            long,
            help = "Exact window class the commit is restricted to (safety gate, e.g. 'zenity')"
        )]
        commit_class: Option<String>,
    },
}

fn block_on<T>(future: impl Future<Output = T>) -> Result<T, Box<dyn std::error::Error>> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(future))
}

fn request(req: ControlRequest) -> Result<ControlReply, Box<dyn std::error::Error>> {
    block_on(platform::send_request(req))?.map_err(|e| {
        format!("Failed to communicate with daemon: {}\nTry: {}", e, platform::SERVICE_STATUS_HINT)
            .into()
    })
}

fn send(req: ControlRequest) -> Result<(), Box<dyn std::error::Error>> {
    match request(req)? {
        ControlReply::Error(message) => Err(message.into()),
        _ => Ok(()),
    }
}

fn get_state() -> Result<DaemonState, Box<dyn std::error::Error>> {
    match request(ControlRequest::Status)? {
        ControlReply::Status { state, .. } => Ok(state),
        other => Err(format!("Unexpected status reply: {:?}", other).into()),
    }
}

fn is_daemon_running() -> bool {
    block_on(platform::daemon_running()).unwrap_or(false)
}

fn require_daemon() -> Result<(), Box<dyn std::error::Error>> {
    if is_daemon_running() {
        return Ok(());
    }
    eprintln!("Error: Daemon not running");
    eprintln!("Start the daemon with: {}", platform::SERVICE_START_HINT);
    eprintln!("Or run manually: voice-dictation daemon");
    Err("Daemon not running".into())
}

fn start_recording() -> Result<(), Box<dyn std::error::Error>> {
    send(ControlRequest::StartRecording)?;
    println!("Recording");
    Ok(())
}

fn stop_recording() -> Result<(), Box<dyn std::error::Error>> {
    if !is_daemon_running() {
        eprintln!("Daemon not running");
        return Ok(());
    }

    let state = get_state()?;
    println!("{}", stop_from(state, send)?);

    Ok(())
}

fn stop_from<E>(
    state: DaemonState,
    send: impl FnOnce(ControlRequest) -> Result<(), E>,
) -> Result<&'static str, E> {
    send(ControlRequest::StopRecording)?;
    Ok(match state {
        DaemonState::Idle => "Not recording",
        DaemonState::Recording | DaemonState::Processing => "Recording canceled",
    })
}

fn confirm_recording() -> Result<(), Box<dyn std::error::Error>> {
    require_daemon()?;

    let state = get_state()?;
    if state == DaemonState::Processing {
        eprintln!("Not in recording state (current: {})", state);
        return Err("Invalid state".into());
    }

    println!("Confirming transcription...");
    send(ControlRequest::Confirm)?;

    thread::sleep(Duration::from_millis(500));

    println!("Transcription confirmed");

    Ok(())
}

fn toggle_recording() -> Result<(), Box<dyn std::error::Error>> {
    match request(ControlRequest::Toggle)? {
        ControlReply::Toggled { from: DaemonState::Idle } => println!("Recording"),
        ControlReply::Toggled { .. } => println!("Confirming transcription"),
        ControlReply::HandsFree => println!("Recording hands-free"),
        ControlReply::Error(message) => return Err(message.into()),
        other => return Err(format!("Unexpected toggle reply: {:?}", other).into()),
    }
    Ok(())
}

fn retry(
    retranscribe: bool,
    model: Option<String>,
    back: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    require_daemon()?;
    if retranscribe {
        println!("Transcribing that dictation again...");
    }
    match request(ControlRequest::Retry { retranscribe, model, back })? {
        ControlReply::Retried { text } => println!("Typed: {}", text),
        ControlReply::Error(message) => return Err(message.into()),
        other => return Err(format!("Unexpected retry reply: {:?}", other).into()),
    }
    Ok(())
}

fn command_mode() -> Result<(), Box<dyn std::error::Error>> {
    match request(ControlRequest::Command)? {
        ControlReply::Toggled { from: DaemonState::Idle } => {
            println!("Recording the instruction. Run `voice-dictation command` again to apply it.")
        }
        ControlReply::Toggled { .. } => println!("Rewriting the selection"),
        ControlReply::Error(message) => return Err(message.into()),
        other => return Err(format!("Unexpected command reply: {:?}", other).into()),
    }
    Ok(())
}

fn show_status() {
    let daemon_running = is_daemon_running();
    println!("Daemon: {}", if daemon_running { "running" } else { "NOT running" });

    if daemon_running {
        match get_state() {
            Ok(state) => println!("State: {}", state),
            Err(e) => println!("State: unavailable ({})", e),
        }

        match block_on(platform::send_request(ControlRequest::HealthCheck)) {
            Ok(Ok(ControlReply::Health { gui, engine, audio })) => {
                println!("\nSubsystem Health:");
                println!("  GUI:    {}", gui);
                println!("  Engine: {}", engine);
                println!("  Audio:  {}", audio);
            }
            Ok(Ok(other)) => println!("Health check unavailable: {:?}", other),
            Ok(Err(e)) => println!("Health check unavailable: {}", e),
            Err(e) => println!("Health check unavailable: {}", e),
        }
    }
}

fn validate_and_prompt_models(_config_path: &PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var("HOME")?;
    let models_dir = PathBuf::from(&home).join(".config/voice-dictation/models");

    if !models_dir.exists() {
        fs::create_dir_all(&models_dir)?;
    }

    let parakeet_dir = models_dir.join("parakeet");
    if !parakeet_dir.join("encoder-model.onnx").exists()
        || !parakeet_dir.join("decoder_joint-model.onnx").exists()
        || !parakeet_dir.join("vocab.txt").exists()
    {
        eprintln!("Parakeet model not found at {:?}", parakeet_dir);
        eprintln!("The Parakeet model is required for speech recognition.");
        eprintln!("Please install the model files to: {}", parakeet_dir.display());
    }

    Ok(())
}

const CONFIG_SCHEMA: &str = include_str!("../config-schema.json");

const UI_STYLE1_EXAMPLE: &str = include_str!("../slint-gui/ui/dictation.slint");
const UI_STYLE2_EXAMPLE: &str = include_str!("../slint-gui/ui/examples/style2-minimal.slint");
const UI_EXAMPLES_README: &str = include_str!("../slint-gui/ui/examples/README.md");

fn migrate_config(config_path: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    if !config_path.exists() {
        return Ok(false);
    }

    let content = fs::read_to_string(config_path)?;

    let has_old_format = content.lines().any(|line| {
        let line = line.trim();
        line.starts_with("transcription_engine")
            || line.starts_with("preview_model_custom_path")
            || line.starts_with("final_model_custom_path")
            || line.starts_with("whisper_final_model")
            || line.starts_with("whisper_model_path")
            || line.starts_with("use_gpu")
            || line.starts_with("muxer_")
    });

    let has_vosk_whisper_model = content.lines().any(|line| {
        let line = line.trim();
        (line.starts_with("preview_model") || line.starts_with("final_model"))
            && (line.contains("vosk:") || line.contains("whisper:"))
    });

    if !has_old_format && !has_vosk_whisper_model {
        return Ok(false);
    }

    println!("Migrating config to Parakeet-only format...");

    let mut new_lines: Vec<String> = Vec::new();
    let mut updated_preview = false;
    let mut updated_final = false;

    for line in content.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("transcription_engine")
            || trimmed.starts_with("preview_model_custom_path")
            || trimmed.starts_with("final_model_custom_path")
            || trimmed.starts_with("whisper_preview_model")
            || trimmed.starts_with("whisper_final_model")
            || trimmed.starts_with("whisper_model_path")
            || trimmed.starts_with("use_gpu")
            || trimmed.starts_with("muxer_")
        {
            continue;
        }

        if trimmed.starts_with("preview_model")
            && !trimmed.contains("custom_path")
            && (trimmed.contains("vosk:") || trimmed.contains("whisper:"))
        {
            new_lines.push("preview_model = \"parakeet:default\"".to_string());
            updated_preview = true;
            continue;
        }

        if trimmed.starts_with("final_model")
            && !trimmed.contains("custom_path")
            && (trimmed.contains("vosk:") || trimmed.contains("whisper:"))
        {
            new_lines.push("final_model = \"parakeet:default\"".to_string());
            updated_final = true;
            continue;
        }

        new_lines.push(line.to_string());
    }

    let new_content = new_lines.join("\n");
    fs::write(config_path, &new_content)?;

    println!("Config migrated to Parakeet-only format");
    if updated_preview || updated_final {
        println!("  Models updated to parakeet:default");
    }

    Ok(true)
}

fn open_config() -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var("HOME")?;
    let config_dir = PathBuf::from(&home).join(".config/voice-dictation");
    let config_path = config_dir.join("config.toml");
    let schema_path = config_dir.join("config-schema.json");

    if !config_dir.exists() {
        fs::create_dir_all(&config_dir)?;
    }

    let ui_examples_dir = config_dir.join("ui/examples");
    if !ui_examples_dir.exists() {
        fs::create_dir_all(&ui_examples_dir)?;
        fs::write(ui_examples_dir.join("style1-default.slint"), UI_STYLE1_EXAMPLE)?;
        fs::write(ui_examples_dir.join("style2-minimal.slint"), UI_STYLE2_EXAMPLE)?;
        fs::write(ui_examples_dir.join("README.md"), UI_EXAMPLES_README)?;
    }

    if !config_path.exists() {
        fs::write(&config_path, "")?;
    }

    migrate_config(&config_path)?;

    fs::write(&schema_path, CONFIG_SCHEMA)?;

    let mut tui =
        SchemaTUIBuilder::new().schema_file(&schema_path)?.config_file(&config_path)?.build()?;

    tui.run()?;

    validate_and_prompt_models(&config_path)?;

    Ok(())
}

const DEBUG_DIR: &str = "/tmp/voice-dictation-debug";

fn debug_list() -> Result<(), Box<dyn std::error::Error>> {
    let debug_dir = std::path::Path::new(DEBUG_DIR);
    if !debug_dir.exists() {
        println!("No debug recordings found (directory does not exist)");
        println!("Enable debug audio with: VOICE_DICTATION_DEBUG_AUDIO=1 voice-dictation daemon");
        return Ok(());
    }

    let mut entries: Vec<_> = fs::read_dir(debug_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|ext| ext == "json").unwrap_or(false))
        .collect();

    entries.sort_by_key(|a| a.file_name());

    if entries.is_empty() {
        println!("No debug recordings found");
        println!("Enable debug audio with: VOICE_DICTATION_DEBUG_AUDIO=1 voice-dictation daemon");
        return Ok(());
    }

    println!("{:<35} {:>8} {:>6}  Text preview", "File", "Duration", "Device");
    println!("{}", "-".repeat(80));

    for entry in entries {
        let json_path = entry.path();
        let wav_name = json_path
            .with_extension("wav")
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        if let Ok(content) = fs::read_to_string(&json_path) {
            if let Ok(meta) = serde_json::from_str::<Value>(&content) {
                let duration_ms = meta["duration_ms"].as_u64().unwrap_or(0);
                let device = meta["active_device"].as_str().unwrap_or("?");
                let device_short = if device.len() > 6 { &device[..6] } else { device };
                let text = meta["final_text"]
                    .as_str()
                    .or_else(|| meta["preview_text"].as_str())
                    .unwrap_or("(no text)");
                let text_preview =
                    if text.len() > 35 { format!("{}...", &text[..32]) } else { text.to_string() };
                println!(
                    "{:<35} {:>6}ms {:>6}  {}",
                    wav_name, duration_ms, device_short, text_preview
                );
            } else {
                println!("{:<35} (unreadable metadata)", wav_name);
            }
        }
    }

    Ok(())
}

fn debug_play(filename: &str) -> Result<(), Box<dyn std::error::Error>> {
    let wav_path = if filename.contains('/') {
        PathBuf::from(filename)
    } else {
        PathBuf::from(DEBUG_DIR).join(filename)
    };

    if !wav_path.exists() {
        return Err(format!("File not found: {}", wav_path.display()).into());
    }

    let player = if Command::new("which")
        .arg("paplay")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        "paplay"
    } else if Command::new("which")
        .arg("aplay")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        "aplay"
    } else {
        return Err(
            "No audio player found. Install pipewire-utils (paplay) or alsa-utils (aplay).".into(),
        );
    };

    println!("Playing: {}", wav_path.display());
    let status = Command::new(player).arg(&wav_path).status()?;
    if !status.success() {
        return Err(format!("{} failed with status: {}", player, status).into());
    }

    Ok(())
}

fn debug_wezterm_probe() -> Result<(), Box<dyn std::error::Error>> {
    use correction_engine::wezterm::{WeztermCli, WeztermClient};

    let Some(install) = platform::wezterm_install() else {
        println!("WezTerm: NOT FOUND (cannot locate the wezterm CLI or its socket directory)");
        return Ok(());
    };
    println!("CLI:    {}", install.program.display());
    let Some(cli) = WeztermCli::discover(&install.program, &install.socket_dir) else {
        println!("Socket: NOT FOUND");
        println!(
            "No live wezterm socket under {} (and $WEZTERM_UNIX_SOCKET is unset or stale). \
             Is a wezterm GUI instance running?",
            install.socket_dir.display()
        );
        return Ok(());
    };
    println!("Socket: {}", cli.socket().display());
    tokio::runtime::Runtime::new()?.block_on(async move {
        let panes = cli.list_panes().await?;
        println!("Panes:  {}", panes.len());
        for p in &panes {
            println!(
                "  pane {:<4} {}  workspace={:<10} title={}",
                p.pane_id,
                if p.is_active { "[active]" } else { "        " },
                p.workspace,
                p.title
            );
        }

        let Some(target) = panes.iter().find(|p| p.is_active).or_else(|| panes.first()) else {
            println!("No panes found — nothing to get-text from.");
            return Ok(());
        };
        println!("Active pane: {}", target.pane_id);

        let text = cli.get_text(target.pane_id).await?;
        println!("First 5 lines of get-text:");
        for line in text.lines().take(5) {
            println!("  | {}", line.trim_end());
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    Ok(())
}

fn corrections_command(command: CorrectionCommands) -> Result<(), Box<dyn std::error::Error>> {
    use correction_engine::{CorrectionStore, MonitorConfig};

    let config = MonitorConfig::default();

    match command {
        CorrectionCommands::List => {
            let store = CorrectionStore::load(&config)?;
            let records = store.records();
            if records.is_empty() {
                println!("No corrections recorded yet.");
            } else {
                println!("{:>5}  {:<20} {:<20} Status", "Count", "Original", "Corrected");
                println!("{}", "-".repeat(70));
                for r in records {
                    let status = if r.promoted { "promoted" } else { "pending" };
                    println!("{:>5}  {:<20} {:<20} {}", r.count, r.original, r.corrected, status);
                }
            }
            let blocklist = store.blocklist();
            if !blocklist.is_empty() {
                println!("\nBlocklisted (never re-learned):");
                for b in blocklist {
                    println!("  '{}' → '{}'", b.original, b.corrected);
                }
            }
            println!("\nFile: {}", config.store_path.display());
        }
        CorrectionCommands::Remove { original } => {
            let mut store = CorrectionStore::load(&config)?;
            let removed = store.remove(&original)?;
            if removed.is_empty() {
                println!(
                    "No correction found for '{}'. Use 'voice-dictation corrections list' to see originals.",
                    original
                );
                return Err("No matching correction".into());
            }
            for r in &removed {
                println!("Removed and blocklisted: '{}' → '{}'", r.original, r.corrected);
            }
        }
        CorrectionCommands::Clear => {
            print!("Remove all learned corrections? [y/N] ");
            io::stdout().flush()?;
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            if input.trim().to_lowercase() == "y" {
                let mut store = CorrectionStore::load(&config)?;
                let count = store.clear()?;
                println!("Cleared {} correction(s). Blocklist kept.", count);
            } else {
                println!("Cancelled.");
            }
        }
        CorrectionCommands::Edit => {
            let corrections_path = &config.store_path;
            if !corrections_path.exists() {
                if let Some(dir) = corrections_path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let data = serde_json::json!({"version": 1, "corrections": [], "blocklist": []});
                fs::write(corrections_path, serde_json::to_string_pretty(&data)?)?;
            }
            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
            let status = Command::new(&editor).arg(corrections_path).status()?;
            if !status.success() {
                eprintln!("{} exited with: {}", editor, status);
            }
        }
    }

    Ok(())
}

fn dict_command(command: DictCommands) -> Result<(), Box<dyn std::error::Error>> {
    use dictation_engine::user_dictionary::UserDictionary;

    let dict = UserDictionary::new()?;

    match command {
        DictCommands::Add { word } => {
            let word = word.trim().to_lowercase();
            if word.is_empty() {
                return Err("Word must not be empty".into());
            }
            if dict.app_words().contains(&word) {
                println!("'{}' is already in the user dictionary", word);
                return Ok(());
            }
            dict.add(&word)?;
            println!("Added '{}' to the user dictionary (daemon hot-reloads automatically)", word);
        }
        DictCommands::Remove { word } => {
            let word = word.trim().to_lowercase();
            if !dict.app_words().contains(&word) {
                println!("'{}' is not in the user dictionary", word);
                return Ok(());
            }
            dict.remove(&word)?;
            println!(
                "Removed '{}' from the user dictionary (daemon hot-reloads automatically)",
                word
            );
        }
        DictCommands::List => {
            let words = dict.app_words();
            if words.is_empty() {
                println!("User dictionary is empty.");
            } else {
                for word in &words {
                    println!("{}", word);
                }
                println!("\n{} word(s)", words.len());
            }
        }
    }

    Ok(())
}

fn parse_substitution_spoken(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || !trimmed.contains("->") {
        return None;
    }
    let spoken = trimmed.split("->").next()?.trim();
    if spoken.is_empty() {
        return None;
    }
    Some(spoken.split_whitespace().map(|w| w.to_lowercase()).collect())
}

fn subst_command(command: SubstCommands) -> Result<(), Box<dyn std::error::Error>> {
    use dictation_engine::post_processing::WordSubstitutionProcessor;

    let path = WordSubstitutionProcessor::get_substitutions_path()?;

    match command {
        SubstCommands::Add { spoken, replacement } => {
            let spoken = spoken.trim();
            let replacement = replacement.trim();
            if spoken.is_empty() || replacement.is_empty() {
                return Err("Spoken phrase and replacement must not be empty".into());
            }

            let spoken_words: Vec<String> =
                spoken.split_whitespace().map(|w| w.to_lowercase()).collect();
            let entries = WordSubstitutionProcessor::load_substitutions(&path)?;
            if let Some((_, existing)) = entries.iter().find(|(words, _)| *words == spoken_words) {
                println!(
                    "Substitution already exists: {} -> {}\nRemove it first: voice-dictation subst remove \"{}\"",
                    spoken_words.join(" "),
                    existing,
                    spoken_words.join(" ")
                );
                return Ok(());
            }

            let mut content =
                if path.exists() { fs::read_to_string(&path)? } else { String::new() };
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("{} -> {}\n", spoken, replacement));
            fs::write(&path, content)?;
            println!(
                "Added substitution: {} -> {} (daemon hot-reloads automatically)",
                spoken, replacement
            );
        }
        SubstCommands::Remove { spoken } => {
            if !path.exists() {
                println!("No substitutions file found at {}", path.display());
                return Ok(());
            }
            let spoken_words: Vec<String> =
                spoken.split_whitespace().map(|w| w.to_lowercase()).collect();

            let content = fs::read_to_string(&path)?;
            let kept: Vec<&str> = content
                .lines()
                .filter(|line| parse_substitution_spoken(line).as_ref() != Some(&spoken_words))
                .collect();

            let removed = content.lines().count() - kept.len();
            if removed == 0 {
                println!("No substitution found for '{}'", spoken_words.join(" "));
                return Ok(());
            }

            let mut new_content = kept.join("\n");
            if !new_content.is_empty() {
                new_content.push('\n');
            }
            fs::write(&path, new_content)?;
            println!(
                "Removed {} substitution(s) for '{}' (daemon hot-reloads automatically)",
                removed,
                spoken_words.join(" ")
            );
        }
        SubstCommands::List => {
            let entries = WordSubstitutionProcessor::load_substitutions(&path)?;
            if entries.is_empty() {
                println!("No substitutions defined.");
                println!("File: {}", path.display());
            } else {
                for (spoken_words, replacement) in &entries {
                    println!("{} -> {}", spoken_words.join(" "), replacement);
                }
                println!("\n{} substitution(s)  File: {}", entries.len(), path.display());
            }
        }
    }

    Ok(())
}

fn binaries_on_path(name: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen_canonical: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(name);
            if !candidate.is_file() {
                continue;
            }
            let canonical = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if !seen_canonical.contains(&canonical) {
                seen_canonical.push(canonical);
                found.push(candidate);
            }
        }
    }
    found
}

fn check_binary_consistency() {
    println!("\nBinary consistency:");
    println!("  Version: {}", env!("CARGO_PKG_VERSION"));

    let self_exe = std::env::current_exe().ok();
    let self_canonical =
        self_exe.as_ref().map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()));

    let bins = binaries_on_path("voice-dictation");
    if bins.len() > 1 {
        println!("  WARNING: {} 'voice-dictation' binaries on PATH (first wins):", bins.len());
        for b in &bins {
            println!("    {}", b.display());
        }
        println!("  Keep only one — prefer ~/.local/bin (see README). Remove the others.");
    } else if let Some(b) = bins.first() {
        println!("  Client binary: {}", b.display());
    }

    match block_on(platform::daemon_exe()).ok().flatten() {
        Some(daemon) => {
            println!("  Daemon binary: {}", daemon.display());
            let daemon_canonical = fs::canonicalize(&daemon).unwrap_or_else(|_| daemon.clone());
            if let Some(self_canonical) = &self_canonical {
                if *self_canonical != daemon_canonical {
                    println!("  WARNING: client and daemon are different binaries.");
                    println!("  Restart the daemon so it matches the installed binary:");
                    println!("    {}", platform::SERVICE_RESTART_HINT);
                }
            }
        }
        None => println!("  Daemon binary: (daemon not running)"),
    }
}

fn diagnose() -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var("HOME")?;
    let config_path = PathBuf::from(&home).join(".config/voice-dictation/config.toml");

    println!("=== Voice Dictation Diagnostics ===\n");

    println!("Audio Input Devices:");
    for dev in utils::list_audio_devices() {
        let marker = if dev.is_default { " (default)" } else { "" };
        println!("  {}{}", dev.description, marker);
    }

    println!("\nConfiguration ({}):", config_path.display());
    if config_path.exists() {
        let config = fs::read_to_string(&config_path)?;
        let mut shown_any = false;
        for line in config.lines() {
            let t = line.trim();
            if t.starts_with("audio_backend")
                || t.starts_with("preview_model")
                || t.starts_with("final_model")
                || t.starts_with("audio_device")
                || t.starts_with("vad_")
                || t.starts_with("silence_threshold_db")
            {
                println!("  {}", t);
                shown_any = true;
            }
        }
        if !shown_any {
            println!("  (using defaults - no relevant settings found)");
        }
    } else {
        println!("  (config file not found - using defaults)");
    }

    println!("\nAvailable engines: {}", utils::get_engine_summary());

    let models_dir = PathBuf::from(&home).join(".config/voice-dictation/models/parakeet");
    let encoder_exists = models_dir.join("encoder-model.onnx").exists();
    let decoder_exists = models_dir.join("decoder_joint-model.onnx").exists();
    let vocab_exists = models_dir.join("vocab.txt").exists();
    println!("\nParakeet model:");
    println!("  Directory: {}", models_dir.display());
    println!("  Encoder:   {}", if encoder_exists { "found" } else { "MISSING" });
    println!("  Decoder:   {}", if decoder_exists { "found" } else { "MISSING" });
    println!("  Vocab:     {}", if vocab_exists { "found" } else { "MISSING" });

    println!("\nVoice activity detection:");
    print!("{}", dictation_engine::vad_report());

    let debug_enabled = std::env::var("VOICE_DICTATION_DEBUG_AUDIO")
        .map(|v| v == "1" || v.to_lowercase() == "true")
        .unwrap_or(false);
    let rust_log_debug = std::env::var("RUST_LOG")
        .map(|v| v.contains("debug") || v.contains("trace"))
        .unwrap_or(false);
    println!(
        "\nDebug audio recording: {}",
        if debug_enabled || rust_log_debug { "enabled" } else { "disabled" }
    );
    if !debug_enabled && !rust_log_debug {
        println!("  Enable with: VOICE_DICTATION_DEBUG_AUDIO=1 voice-dictation daemon");
    } else {
        println!("  Recordings saved to: {}", DEBUG_DIR);
        let count = fs::read_dir(DEBUG_DIR)
            .ok()
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().map(|x| x == "wav").unwrap_or(false))
                    .count()
            })
            .unwrap_or(0);
        println!("  Current recordings: {} (use 'voice-dictation debug list' to view)", count);
    }

    let writers = platform::text_writer_report();
    if !writers.is_empty() {
        println!("\nText writers (tried in order, see text_writer in config):");
        for line in writers {
            println!("  {}", line);
        }
    }

    check_binary_consistency();

    Ok(())
}

fn download_model() -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var("HOME")?;
    let model_dir = PathBuf::from(&home).join(".config/voice-dictation/models/parakeet");

    fs::create_dir_all(&model_dir)?;

    const BASE_URL: &str =
        "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main";
    const FILES: &[&str] =
        &["encoder-model.onnx", "encoder-model.onnx.data", "decoder_joint-model.onnx", "vocab.txt"];

    println!("Model directory: {}", model_dir.display());
    println!("Source: {}", BASE_URL);
    println!();

    let client = reqwest::blocking::Client::builder().timeout(None).build()?;

    for filename in FILES {
        let dest = model_dir.join(filename);

        if dest.exists() {
            let size = fs::metadata(&dest)?.len();
            if size > 0 {
                println!(
                    "  {} already exists ({:.1} MB), skipping",
                    filename,
                    size as f64 / 1_048_576.0
                );
                continue;
            }
        }

        let url = format!("{}/{}", BASE_URL, filename);
        print!("  Downloading {}... ", filename);
        io::stdout().flush()?;

        let mut response = client.get(&url).send()?;
        if !response.status().is_success() {
            eprintln!("HTTP {}", response.status());
            return Err(
                format!("Failed to download {}: HTTP {}", filename, response.status()).into()
            );
        }

        let partial = model_dir.join(format!("{}.part", filename));
        let size = io::copy(&mut response, &mut fs::File::create(&partial)?)?;
        fs::rename(&partial, &dest)?;
        println!("{:.1} MB", size as f64 / 1_048_576.0);
    }

    println!();
    println!("Model download complete.");
    println!("You can now start the daemon: {}", platform::SERVICE_START_HINT);

    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Daemon => {
            platform::check_runtime_dependencies(true, true)?;
            dictation_engine::run()?;
        }
        Commands::Start => {
            start_recording()?;
        }
        Commands::Stop => {
            stop_recording()?;
        }
        Commands::Confirm => {
            platform::check_runtime_dependencies(true, false)?;
            confirm_recording()?;
        }
        Commands::Toggle => {
            toggle_recording()?;
        }
        Commands::Release => {
            send(ControlRequest::Release)?;
        }
        Commands::Command => {
            command_mode()?;
        }
        Commands::Status => {
            show_status();
        }
        Commands::Retry { retranscribe, back, model } => {
            platform::check_runtime_dependencies(true, false)?;
            retry(retranscribe, model, back)?;
        }
        Commands::Config => {
            open_config()?;
        }
        Commands::ListModels => {
            for model in utils::list_models() {
                println!("{}", model);
            }
        }
        Commands::ListPreviewModels { language } => {
            for model in utils::list_preview_models(&language) {
                println!("{}", model);
            }
        }
        Commands::ListFinalModels { language } => {
            for model in utils::list_final_models(&language) {
                println!("{}", model);
            }
        }
        Commands::TranscribeFile { wav, model, stages, paced } => {
            let rt = tokio::runtime::Runtime::new()?;
            let r = rt.block_on(dictation_engine::transcribe_file(
                &wav,
                model.as_deref(),
                stages.as_deref(),
                paced,
            ))?;
            println!("model:      {}", r.model);
            println!("stages:     {}", r.stages);
            println!("vad:        {}", r.vad);
            println!("audio:      {:.1} s", r.audio_secs);
            match r.first_partial_ms {
                Some(ms) => println!("partials:   {} (first after {} ms)", r.partials, ms),
                None => println!("partials:   0"),
            }
            println!("final:      {} ms after end of audio", r.final_ms);
            println!("raw:        {}", r.raw);
            println!("processed:  {}", r.processed);
        }
        Commands::ListAudioDevices => {
            for dev in utils::list_audio_devices() {
                let marker = if dev.is_default { " (default)" } else { "" };
                println!("  {}{}", dev.description, marker);
            }
        }
        Commands::Debug { command } => match command {
            DebugCommands::List => debug_list()?,
            DebugCommands::Play { filename } => debug_play(&filename)?,
            DebugCommands::WeztermProbe => debug_wezterm_probe()?,
            DebugCommands::ImeProbe { secs, json, commit, commit_class } => {
                platform::run_ime_probe(platform::ImeProbeOptions {
                    secs,
                    json,
                    commit_text: commit,
                    commit_class,
                })?;
            }
        },
        Commands::Diagnose => diagnose()?,
        Commands::Dict { command } => dict_command(command)?,
        Commands::Subst { command } => subst_command(command)?,
        Commands::DownloadModel => download_model()?,
        Commands::TestLoop { recording } => {
            let rt = tokio::runtime::Runtime::new()?;
            let _guard = rt.enter();
            test_loop_ui::run(recording.as_deref())?;
        }
        Commands::SnapshotCorrection => {
            send(ControlRequest::SnapshotCorrection)?;
            println!("Correction monitoring re-armed for the last dictation");
        }
        Commands::CorrectionStats => {
            let corrections_path = correction_engine::MonitorConfig::default().store_path;
            if corrections_path.exists() {
                let content = fs::read_to_string(&corrections_path)?;
                let data: Value = serde_json::from_str(&content)?;
                if let Some(corrections) = data["corrections"].as_array() {
                    let total = corrections.len();
                    let promoted = corrections
                        .iter()
                        .filter(|c| c["promoted"].as_bool().unwrap_or(false))
                        .count();
                    let total_obs: u64 =
                        corrections.iter().filter_map(|c| c["count"].as_u64()).sum();
                    println!("Correction Learning Statistics:");
                    println!("  Unique corrections: {}", total);
                    println!("  Total observations: {}", total_obs);
                    println!("  Auto-promoted:      {}", promoted);
                    println!("  Pending:            {}", total - promoted);
                    println!();
                    if total > 0 {
                        println!("Top corrections:");
                        let mut sorted: Vec<&Value> = corrections.iter().collect();
                        sorted.sort_by(|a, b| {
                            b["count"].as_u64().unwrap_or(0).cmp(&a["count"].as_u64().unwrap_or(0))
                        });
                        for c in sorted.iter().take(10) {
                            let orig = c["original"].as_str().unwrap_or("?");
                            let corr = c["corrected"].as_str().unwrap_or("?");
                            let count = c["count"].as_u64().unwrap_or(0);
                            let prom = if c["promoted"].as_bool().unwrap_or(false) {
                                " [promoted]"
                            } else {
                                ""
                            };
                            println!("  {:>3}x  '{}' → '{}'{}", count, orig, corr, prom);
                        }
                    }
                } else {
                    println!("No corrections recorded yet.");
                }
            } else {
                println!(
                    "No corrections file found. Correction learning has not recorded any data yet."
                );
                println!("File location: {}", corrections_path.display());
            }
        }
        Commands::Corrections { command } => corrections_command(command)?,
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_schema_loads_in_the_config_tui() {
        let schema = schema_tui::SchemaParser::from_string(CONFIG_SCHEMA).expect("schema parses");
        let daemon_fields: Vec<&str> = schema
            .sections
            .iter()
            .filter(|section| section.id == "daemon")
            .flat_map(|section| section.fields.iter().map(|field| field.id.as_str()))
            .collect();
        for id in ["vad_enabled", "vad_threshold", "incremental_finalize", "silence_threshold_db"] {
            assert!(daemon_fields.contains(&id), "schema is missing daemon.{id}");
        }
    }

    #[test]
    fn stop_reaches_the_daemon_in_every_state() {
        for (state, message) in [
            (DaemonState::Idle, "Not recording"),
            (DaemonState::Recording, "Recording canceled"),
            (DaemonState::Processing, "Recording canceled"),
        ] {
            let mut sent = None;
            let shown = stop_from(state, |request| {
                sent = Some(request);
                Ok::<_, String>(())
            });
            assert_eq!(shown, Ok(message));
            assert_eq!(sent, Some(ControlRequest::StopRecording));
        }
    }

    #[test]
    fn retry_takes_a_model_only_with_retranscribe() {
        assert!(Cli::try_parse_from(["voice-dictation", "retry", "--model", "openai:x"]).is_err());
        let cli = Cli::try_parse_from([
            "voice-dictation",
            "retry",
            "--retranscribe",
            "--model",
            "openai:x",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Retry { retranscribe: true, model: Some(ref m), back: 1 } if m == "openai:x"
        ));
        let plain = Cli::try_parse_from(["voice-dictation", "retry"]).unwrap();
        assert!(matches!(
            plain.command,
            Commands::Retry { retranscribe: false, model: None, back: 1 }
        ));
    }

    #[test]
    fn retry_back_starts_at_one() {
        let older = Cli::try_parse_from(["voice-dictation", "retry", "--back", "3"]).unwrap();
        assert!(matches!(older.command, Commands::Retry { back: 3, .. }));
        assert!(Cli::try_parse_from(["voice-dictation", "retry", "--back", "0"]).is_err());
    }

    #[test]
    fn dict_and_subst_help_name_the_data_directory_of_each_platform() {
        for (command, file) in [("dict", "user_words.txt"), ("subst", "substitutions.txt")] {
            let help = match Cli::try_parse_from(["voice-dictation", command, "--help"]) {
                Err(shown) => shown.to_string(),
                Ok(_) => panic!("{command} --help ran a command"),
            };
            for expected in [
                file,
                "~/.local/share/voice-dictation/",
                "~/Library/Application Support/voice-dictation/",
            ] {
                assert!(help.contains(expected), "{command} help lacks {expected:?}:\n{help}");
            }
        }
    }
}
