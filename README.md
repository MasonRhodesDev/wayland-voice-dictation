# Wayland Voice Dictation

Voice dictation for Linux Wayland desktops and macOS. Press a key to start recording, press it again, and the transcription is typed into the window you were using. By default, speech recognition runs on your machine with NVIDIA Parakeet. Hosted OpenAI engines are available if you opt in.

## Features

- **Local by default.** The default engine and every default text stage run on your machine. The OpenAI engines and the LLM stages are opt-in (see [Privacy](#privacy)).
- **NVIDIA Parakeet TDT 0.6b v3** through ONNX Runtime, with a live preview while you speak. Parakeet CTC models are also supported.
- **Opt-in OpenAI engines.** `openai:<model>` sends audio to OpenAI with your `OPENAI_API_KEY`. The realtime model streams a live preview.
- **Post-processing stages.** Acronyms, punctuation and casing, word substitution, fuzzy matching against your own vocabulary, Harper grammar, and two optional LLM passes: correction through Amazon Bedrock, and formatting through a chat server you choose, such as a model on your own machine.
- **Command mode.** Select text, speak an instruction such as "make this more formal", and an LLM of your choice rewrites the selection. It is off by default and works only on Hyprland (see [Command mode](#command-mode)).
- **Per-app behaviour.** The focused app picks a category and a writing style. Chat apps drop the final period of a single sentence, editors skip the `punctuation`, `grammar` and `llm_format` stages, and terminals get their text escaped so the shell does not expand it. The original window is refocused before typing.
- **Correction learning.** After typing, the daemon watches for edits you make to the text. A fix you repeat becomes a word substitution.
- **Overlay and tray.** A transparent overlay shows the recording state and the live text. A tray or menu bar icon offers device selection and daemon controls.
- **Stays up.** If dictation cannot start because of a missing permission, model or API key, the daemon keeps running and tells you why when you try to record.
- **Media pause.** Playing media pauses while you record and resumes afterwards.

## How it works

```mermaid
flowchart TD
    key["Keybind or hotkey tool"] -->|"voice-dictation toggle"| cli["CLI client"]
    cli -->|"Linux: D-Bus com.voicedictation.Daemon<br/>macOS: unix socket"| engine

    subgraph engine["voice-dictation daemon"]
        cap["Audio capture: PipeWire or cpal"] --> asr["Speech engine: Parakeet on ONNX Runtime"]
        asr -.->|"opt-in"| openai["OpenAI engine: audio sent to OpenAI"]
        asr --> post["Stages: acronyms, punctuation, word substitution, fuzzy vocab, Harper grammar"]
        post -.->|"opt-in"| llm["LLM correction: final text sent to Amazon Bedrock"]
        post -.->|"opt-in"| fmt["LLM formatting: final text sent to your chat server"]
        post --> san["Per-app sanitisation"]
        san --> inject["Refocus the window, write the text"]
        inject --> learn["Correction learning"]
        learn -->|"promote to substitutions.txt"| post
    end

    engine --> hud["Overlay"]
    engine --> tray["Tray or menu bar icon"]
    svc["systemd user unit or LaunchAgent"] -->|"starts and restarts"| engine

    classDef optional stroke-dasharray: 5 5
    class openai,llm,fmt optional
```

## Privacy

- **Default:** audio and text stay on your machine. Parakeet transcribes locally, and every default stage is local.
- **Opt-in hosted engine:** `model = "openai:<model>"` sends your audio to OpenAI, plus your user-dictionary words as keyword hints.
- **Opt-in context biasing:** with `enable_context_biasing = true`, the daemon reads unusual words from the window you dictate into and uses them on your machine only. They are not sent to OpenAI or to an LLM as hints. A word you dictate can take its on-screen spelling, and that text goes wherever your dictated text goes (see [Context biasing](#context-biasing)).
- **Code editors:** on Hyprland, when you dictate into a code editor, the daemon reads the window title and the text before the cursor to fit capitals and the final period to the file. If the title does not show which file is open, or the editor does not share the text before the cursor of a code file, and `grim` and `tesseract` are installed, it also takes pictures of the part of the screen where that window is, up to 13 in about two seconds, and reads them with `tesseract`. For VS Code, VSCodium and Cursor it reads the names of the folders they have opened from their own `storage.json`, and it checks the command line of the editor process for `--user-data-dir`. All of this stays in memory on your machine. It is never sent, logged or written to a file. Set `editor_context = false` in `[app_styles]` to turn it off, or `editor_window_picture = false` to turn off only the pictures (see [Code editors](#code-editors)).
- **Opt-in LLM stage:** adding `llm_correction` to a `[pipeline]` list sends the final text to Amazon Bedrock.
- **Opt-in LLM formatting:** with `enabled = true` in `[llm_format]`, the daemon sends the final text of each dictation, the kind of app you dictate into and the user-dictionary words found in the text to the `endpoint` in `[command_mode]`, with the bearer token if you set `api_key_env`. It does this whatever `backend` is, also when command mode is `off`. The text stays on your machine only if that endpoint is on your machine. The proxy rules under command mode below apply here too.
- **Opt-in command mode:** each time you run `voice-dictation command` and confirm it, the daemon sends the selected text, the transcribed instruction and a fixed system prompt to the backend you set in `[command_mode]`. That is either the `endpoint` you name, which also gets the bearer token if you set `api_key_env`, or Amazon Bedrock. The selected text can be old text or come from another window. The overlay shows up to its first 30 characters before you confirm, but the daemon sends all of it. If the daemon's environment sets a proxy such as `HTTP_PROXY`, a request to an `http://` endpoint on another host goes through that proxy, unless `NO_PROXY` excludes the host. The proxy can then read the selected text and the bearer token. A request to `localhost`, a name under `.localhost` or a loopback address such as `127.0.0.1` or `::1` never goes through a proxy. While `backend` is `off`, command mode neither reads the selection nor sends anything.
- **Model downloads:** `voice-dictation download-model` fetches the Parakeet model from Hugging Face. When the daemon starts and the Silero speech detection model is missing, it downloads that model from GitHub and checks its checksum. Set `vad_enabled = false` under `[daemon]` to prevent this download.

## Requirements

### Linux

- A Wayland compositor. Hyprland gets the most features (see [Per-app behaviour](#per-app-behaviour)).
- `wtype` to type the text
- PipeWire, or ALSA through the cpal backend
- ONNX Runtime (`libonnxruntime.so`). The daemon loads it at runtime from the library path, or from `ORT_DYLIB_PATH` if you set it.
- About 2.5 GB of disk space for the Parakeet model

Optional:

- `playerctl` to pause and resume media
- `grim` and `tesseract` with its English data, to read the file name and the text before the cursor from a picture of a [code editor](#code-editors) window when the editor does not give them
- `wl-clipboard` to paste text into windows that take no input-method text, and, if you turn that on, to keep a copy of each result on the clipboard (see [Text writers](#text-writers)). [Command mode](#command-mode) needs it, because it reads the selected text with `wl-paste`.
- Hyprland (`hyprctl`) for window refocus and per-app detection. [Command mode](#command-mode) works only on Hyprland, because it must know which window to type into.
- AT-SPI2 and `gsettings` for correction learning in GTK and Qt apps
- `wezterm` for correction learning inside wezterm

### macOS

- macOS on Apple silicon
- Xcode Command Line Tools (`xcode-select --install`) and a Rust toolchain
- ONNX Runtime, for example `brew install onnxruntime`
- About 2.5 GB of disk space for the Parakeet model

## Installation

### Arch Linux

Import the signing key as described in the [arch-repo README](https://github.com/MasonRhodesDev/arch-repo#use-it), then add the repository to `/etc/pacman.conf`:

```ini
[mason]
SigLevel = Required DatabaseRequired
Server = https://masonrhodesdev.github.io/arch-repo/$arch
```

pacman fills in `$arch`, so the same stanza works on x86_64 and aarch64. Then install:

```bash
sudo pacman -Sy wayland-voice-dictation onnxruntime
```

On x86_64, `onnxruntime` is provided by `onnxruntime-cpu`, `onnxruntime-cuda` and `onnxruntime-rocm`, and pacman asks which one to install. To choose it yourself, name that package in place of `onnxruntime`. Packages newer than 0.11.0 depend on `onnxruntime`, so there you can leave it out of the command.

Arch Linux ARM has no ONNX Runtime package. On aarch64, leave `onnxruntime` out of the command, install the library another way, and set `ORT_DYLIB_PATH` if it is not on the library path.

### Fedora

```bash
sudo dnf copr enable solaris765/wayland-voice-dictation
sudo dnf install wayland-voice-dictation
```

Both packages install the binary to `/usr/bin/voice-dictation`, the systemd user unit, and the standalone model download script under `/usr/share/wayland-voice-dictation/`.

### Nix

The repository is a flake for x86_64-linux, aarch64-linux and aarch64-darwin. The commands below need the `nix-command` and `flakes` experimental features. Try it without installing:

```bash
nix run github:MasonRhodesDev/wayland-voice-dictation -- --help
```

Install it into your profile, or add the flake as an input and use `packages.<system>.default` or `overlays.default`, which adds `pkgs.voice-dictation`:

```bash
nix profile add github:MasonRhodesDev/wayland-voice-dictation
```

The wrapped binary finds ONNX Runtime from nixpkgs on its own, so no separate `onnxruntime` install is needed. On Linux the package also ships the systemd user unit, with `ExecStart` pointing at the Nix store binary, and the standalone model download script under `share/voice-dictation/` in the package output. The wrapper puts only `wtype` and `which` on `PATH`, so the [optional tools](#linux) you want, such as `hyprctl`, `playerctl`, `pactl`, `wl-copy` and `wl-paste`, must be on the daemon's own `PATH`. On macOS it ships the binary only, so set up the LaunchAgent yourself. `nix develop` opens a shell with the Rust toolchain and every build dependency.

### From source on Linux

Build dependencies: Rust, `pkg-config`, `clang`, and the development files for ONNX Runtime, PipeWire, ALSA, fontconfig, freetype, libxkbcommon and Wayland. `scripts/check-deps.sh` reports what is missing.

`cargo test` also needs at least one installed font, because the overlay render tests create a window and the font loader panics when fontconfig finds none. A minimal container or CI image needs one added, such as `ttf-dejavu` on Arch or `dejavu-sans-fonts` on Fedora, which are the packages the PKGBUILD and the RPM spec install for their checks.

```bash
git clone https://github.com/MasonRhodesDev/wayland-voice-dictation
cd wayland-voice-dictation
make install
```

`make install` builds the release binary, installs it to `~/.local/bin/voice-dictation`, installs the systemd user unit to `~/.config/systemd/user/`, reloads systemd, removes a stale copy in `~/.cargo/bin` if there is one, restarts the daemon if it is running, and runs `make doctor`. Override the locations with `BINDIR` and `UNITDIR`:

```bash
make install BINDIR=/usr/local/bin UNITDIR=/etc/systemd/user
```

The installed unit starts the binary in `BINDIR`. A drop-in that sets `ExecStart` still takes precedence. If you added one for an earlier source install, run `systemctl --user edit voice-dictation` and remove both `ExecStart` lines.

`make uninstall` stops the daemon and removes the binary and the unit. Your model and config under `~/.config/voice-dictation` are kept.

> **Do not use `cargo install --path .`** It installs to `~/.cargo/bin`, which usually comes before `~/.local/bin` on `PATH`. Your keybind would then run one binary while the daemon runs another. `make install` keeps a single copy. Do not mix a source install with a package either. `make doctor` and `voice-dictation diagnose` both warn when more than one `voice-dictation` is on `PATH`.

`tests/hyprland/run.sh` runs the daemon in a nested Hyprland and checks that the overlay survives monitors that disappear and return. It needs Docker and a GPU render node, so CI does not run it. Give it the directory of a built binary and a scenario, either `format-tables`, `monitor-returns` or `monitor-flaps`. `RENDER_NODE` picks another GPU than `/dev/dri/renderD128`.

```bash
tests/hyprland/run.sh target/release monitor-returns
```

### macOS

```bash
git clone https://github.com/MasonRhodesDev/wayland-voice-dictation
cd wayland-voice-dictation
ORT_DYLIB_PATH="$(brew --prefix onnxruntime)/lib/libonnxruntime.dylib" make install
~/.local/bin/voice-dictation download-model
```

Add `~/.local/bin` to your `PATH` so the plain `voice-dictation` command works afterwards. `make install` refuses to run without `ORT_DYLIB_PATH`, because the daemon needs it at runtime. It installs the binary to `~/.local/bin/voice-dictation` and loads a LaunchAgent, `~/Library/LaunchAgents/com.voicedictation.daemon.plist`, with `ORT_DYLIB_PATH` written into it. The LaunchAgent starts the daemon at login, restarts it after a crash or after **Restart Daemon** in the menu bar, and leaves it stopped after **Quit**. The daemon logs to `~/Library/Logs/voice-dictation.log`.

#### Permissions

On its first start the daemon asks for two permissions under System Settings > Privacy & Security:

- **Microphone**, to record
- **Accessibility**, to type into other apps and to watch for corrections

Allow `voice-dictation` in both, then restart the daemon:

```bash
launchctl kickstart -k gui/$(id -u)/com.voicedictation.daemon
```

Until both are granted, the daemon stays up but refuses to start a recording. `voice-dictation start` and `toggle` then print which permission is missing and where to allow it.

A binary you build yourself is ad-hoc signed, and macOS ties these grants to that signature. **Every rebuild and reinstall needs both permissions granted again.** If the old entry is still listed and switched on, remove it with the minus button and allow the new binary.

Pausing media uses AppleScript for Music and Spotify, so macOS may also ask for **Automation** permission for those apps. Denying it only turns off the media pause.

#### Hotkey

macOS has no built-in keybind for this. Use any hotkey tool that can run a command, and bind `voice-dictation toggle` to one key. For push to talk, run `voice-dictation start` on key press and `voice-dictation release` on release. Use a tool that runs `start` once per press and does not repeat it while you hold the key. Pressing the `toggle` key during a hold keeps the recording going (see [Push to talk](#push-to-talk)). Bind `voice-dictation retry` to a second key to type the last dictation again (see [Retry](#retry)).

## Download the model

The Parakeet model (about 2.5 GB) is not bundled:

```bash
voice-dictation download-model
```

This downloads `encoder-model.onnx`, `encoder-model.onnx.data`, `decoder_joint-model.onnx` and `vocab.txt` from [istupakov/parakeet-tdt-0.6b-v3-onnx](https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx) to `~/.config/voice-dictation/models/parakeet/`. Files already present are skipped.

The same download is available as a shell script that only needs `curl`:

```bash
bash scripts/download-parakeet-model.sh
# from a package install:
bash /usr/share/wayland-voice-dictation/download-parakeet-model.sh
```

Both fetch the TDT model only. For the CTC engines, put the model files in `~/.config/voice-dictation/models/parakeet-ctc/` yourself (see [Models](#models)).

## Setup on Linux

### Start the daemon

```bash
systemctl --user enable --now voice-dictation
voice-dictation status
```

The unit is `Type=notify` with a 30 second watchdog, and systemd restarts the daemon if it fails.

### Keybind

On Hyprland, add to `~/.config/hypr/hyprland.conf`:

```
bind = SUPER, V, exec, voice-dictation toggle
bind = SUPER SHIFT, V, exec, voice-dictation retry
```

Press `Super+V` to start recording and again to type the transcription. `Super+Shift+V` types the last dictation again into the window that has focus (see [Retry](#retry)). On other compositors, bind `voice-dictation toggle` and `voice-dictation retry` with the compositor's own keybind setting.

`toggle` is one request to the daemon, which starts a recording when idle and confirms it when recording. During a push to talk hold, it keeps the recording going instead (see [Push to talk](#push-to-talk)). Capture starts as soon as the request arrives.

### Push to talk

Hold a key to dictate and let go to type. Bind `voice-dictation start` to the key press and `voice-dictation release` to the key release. For hands-free dictation, bind `voice-dictation toggle` to a second key. Press that key on its own to record without holding anything, or press it during a hold to keep that recording going after you let go.

On Hyprland, these lines put push to talk on `Super+V` and hands-free dictation on `Super+B`. Remove the `toggle` bind on `Super+V` from the section above first.

```
bind = SUPER, V, exec, voice-dictation start
bindr = SUPER, V, exec, voice-dictation release
bind = SUPER, B, exec, voice-dictation toggle
```

If your Hyprland reads `~/.config/hypr/hyprland.lua`, use these lines instead:

```lua
hl.bind("SUPER + V", hl.dsp.exec_cmd("voice-dictation start"))
hl.bind("SUPER + V", hl.dsp.exec_cmd("voice-dictation release"), { release = true })
hl.bind("SUPER + B", hl.dsp.exec_cmd("voice-dictation toggle"))
```

On Sway, use the same two keys. Keep `--no-repeat` on both, because Sway otherwise runs the command again and again while you hold the key, and a repeated `toggle` ends the recording it has just kept going.

```
bindsym --no-repeat $mod+v exec voice-dictation start
bindsym --release $mod+v exec voice-dictation release
bindsym --no-repeat $mod+b exec voice-dictation toggle
```

With these binds, hold `Super+V`, press `Super+B`, then let go of both keys. The recording keeps going and nothing is typed yet. The daemon ignores the `release` of that hold, and it does not matter if the compositor never runs it. The next press of `Super+V` or `Super+B` types the text, and letting go of that key does nothing more. `voice-dictation stop` cancels the recording as usual.

- **Short taps:** if you let go sooner than `min_hold_ms` after the press (250 ms by default), the daemon cancels the recording, types nothing, and resumes any media it paused. Set `min_hold_ms = 0` under `[daemon]` to turn this off. `toggle` and `confirm` ignore this setting, and so does a hold that the second key keeps going.
- **Other sessions:** `release` only ends a recording that `start` began. It does nothing to a recording started by `toggle`, `command` or the tray, or to one that the second key keeps going.
- **While a dictation is processing:** a press is ignored, and so is its release. Press again when the text has been typed.
- **After an upgrade:** restart the daemon before you add these binds. An older daemon that is still running starts the recording but does not know `release`, so the recording continues until `voice-dictation stop`.
- **A missed release:** if the compositor does not run `release`, for example because you let go of the modifier first, the recording continues. Press and release the key again to type the text, or run `voice-dictation stop` to cancel. The daemon cannot tell a missed release from a key that is still down, so the second key then keeps the recording going, and the press after it types the text.

## Commands

`voice-dictation --help` lists every command, and `voice-dictation <command> --help` shows its options.

| Command | What it does |
|---|---|
| `daemon` | Run the daemon in the foreground. The systemd unit and the LaunchAgent run this. |
| `toggle` | Start recording when idle, confirm when recording. During a push to talk hold, keep the recording going after the release (see [Push to talk](#push-to-talk)). |
| `start` | Start recording, or type the text of a hold that `toggle` keeps going |
| `confirm` | Stop recording, transcribe and type the text |
| `release` | End a recording that `start` began: type the text, or cancel after a short tap (see [Push to talk](#push-to-talk)) |
| `stop` | Cancel the recording without typing anything, also while it is still starting. In [command mode](#command-mode) it also cancels a rewrite you have confirmed, and stops the typing of the reply. |
| `command` | Hyprland only: rewrite the selected text from a spoken instruction. Run it once to record the instruction and again to apply it (see [Command mode](#command-mode)). |
| `status` | Show whether the daemon is running, its state, and the health of the overlay, engine and audio |
| `retry` | Type the last dictation again into the focused window, run from a keybind (`--retranscribe`, `--model`, `--back N`) |
| `config` | Open the configuration editor in the terminal |
| `diagnose` | Show audio devices, model files, debug recording settings, and which binaries the client and daemon run |
| `download-model` | Download the Parakeet TDT model |
| `list-models` | List the common model specs (`parakeet:ctc-*` specs are accepted too but not listed) |
| `list-preview-models`, `list-final-models` | The same list, kept for older scripts |
| `list-audio-devices` | List audio input devices |
| `transcribe-file WAV` | Run a 16 kHz mono WAV through an engine and its stages (`--model`, `--stages`, `--paced`) |
| `test-loop` | Open a window for replaying a recording through the engine (`--recording FILE`, default the newest) |
| `dict add\|remove WORD`, `dict list` | Edit the user dictionary |
| `subst add SPOKEN REPLACEMENT`, `subst remove SPOKEN`, `subst list` | Edit word substitutions |
| `corrections list\|remove PHRASE\|clear\|edit` | Manage learned corrections |
| `correction-stats` | Show correction learning statistics |
| `snapshot-correction` | Watch the last dictation for corrections again |
| `debug list`, `debug play FILE` | List and play debug recordings |
| `debug wezterm-probe` | Check the wezterm setup the wezterm correction backend uses |
| `debug ime-probe` | Linux only: log Wayland input method events for a while (`--secs`, `--json`, `--commit`, `--commit-class`) |

`dict` and `subst` edit `user_words.txt` and `substitutions.txt` in the data directory: `~/.local/share/voice-dictation/` on Linux and `~/Library/Application Support/voice-dictation/` on macOS. The running daemon reloads both files when they change.

Debug recordings are saved to `/tmp/voice-dictation-debug` when the daemon runs with `VOICE_DICTATION_DEBUG_AUDIO=1`. `debug play` uses `paplay` or `aplay`, so it works on Linux only.

### Retry

If the text lands in the wrong window or the transcript is wrong, focus the right window and press the `voice-dictation retry` key from the [Keybind](#keybind) section or your macOS hotkey tool. It types the last dictation's text again, on Linux always with `wtype`, so it also helps in a window that ignored the paste shortcut. Run `retry` from a keybind, because the daemon types into whichever window has focus when the request arrives. Run from a shell, it types into that terminal.

`retry --retranscribe` runs the dictation's audio through the engine again first, and `--model SPEC` picks another engine for that run, for example `openai:gpt-live-transcribe`. `--back N` picks an older dictation, where 1 is the last one and 2 the one before it.

The daemon keeps the audio and text of the last `recent_utterances` dictations (default 5, and at most 10 minutes of audio in total) in memory only, so `--back` reaches that many. Nothing is written to disk, and the audio is gone when the daemon stops. With `recent_utterances = 0` under `[daemon]` no audio is kept, and a plain `retry` still types the last text.

## Configuration

`voice-dictation config` opens an editor for every setting:

![voice-dictation config editor showing daemon settings: audio device, model, post-processing switches, correction learning](.github/screenshots/config-tui.png)

The settings live in `~/.config/voice-dictation/config.toml` on both Linux and macOS. Every key is optional, and a missing key takes its default. If the file does not parse, the daemon logs a warning and uses the defaults for everything. Changes take effect when the daemon restarts.

These are the `[daemon]` keys with their defaults:

```toml
[daemon]
audio_device = "default"
sample_rate = "16000"
audio_backend = "auto"                  # "auto" (PipeWire, else cpal), "pipewire" or "cpal"
model = "parakeet:default"              # see Models

enable_acronyms = true                  # see Post-processing stages
enable_punctuation = true
enable_word_substitution = true
enable_fuzzy_vocab = true
enable_grammar = true

vad_enabled = true                      # detect speech with the Silero model; false uses the silence threshold
vad_threshold = 0.5                     # speech probability above which Silero counts audio as speech
incremental_finalize = false            # transcribe each part at a pause while you talk, so confirming waits only for the last part; needs Silero and a local model
silence_threshold_db = -60.0            # a recording that never gets louder than this types nothing
trailing_buffer_ms = 750                # keep recording this long after you confirm
min_hold_ms = 250                       # a push to talk release sooner than this cancels; 0 turns it off
idle_release_timeout_secs = 30          # keep the microphone open this long after a recording; 0 releases it at once
engine_idle_timeout_secs = 300          # unload an idle engine after this long; the next recording loads it again
media_resume_delay_ms = 25              # wait this long before resuming paused media
recent_utterances = 5                   # recordings kept in memory for retry, see Retry

enable_correction_learning = true       # see Correction learning
correction_monitor_duration_secs = 60
correction_auto_promote_threshold = 3
correction_max_age_days = 30
enable_accessibility_bridge = true
correction_backend_wezterm = true
```

The other sections are `[pipeline]`, `[openai]`, `[llm_correction]`, `[llm_format]`, `[command_mode]` and `[appearance]`, described below. `config-schema.json` in this repository describes every key.

### Text writers

On Linux the daemon has three ways to put the final text into the focused window. It tries them in this order and uses the first one that is available:

1. **Input method** (`zwp_input_method_v2`): commits the whole text in one step and does not use the clipboard. It needs a window that supports Wayland text input, such as a GTK app, or Chromium or Electron started with `--enable-wayland-ime`. It is skipped when another input method (fcitx5, ibus) is active, when the compositor lacks the protocol, when the text is longer than 3500 bytes, or when the window accepts no input-method text within 300 ms.
2. **Clipboard paste**: copies the text and presses Ctrl+V, or Ctrl+Shift+V in terminals. It needs `wl-clipboard` and a compositor that supports virtual keyboards. The daemon cannot tell whether the window accepted the paste. If no text appears, press your [`retry`](#retry) key.
3. **`wtype`**: types the text.

Trying a writer takes time, so the daemon checks again that the window you dictated into is active before it moves on to the next writer and before it presses the paste shortcut. If another window is active and it cannot refocus yours, it writes nothing, logs an error and shows a notification, and `retry` types the text later.

These keys go in the `[daemon]` section:

```toml
text_writer = "ime"                     # first writer to try: ime, paste or wtype
keep_result_in_clipboard = false        # true also leaves each result on the clipboard
ime_in_terminals = false                # let terminals use the first two writers
paste_restore_delay_ms = 500            # wait before the old clipboard is put back, 50 to 5000
```

**Clipboard.** By default your clipboard stays yours: the input method and `wtype` do not use it, and the paste writer puts back everything that was on it after `paste_restore_delay_ms`. Something you copy during that delay is kept, as long as the daemon can read the clipboard. If the clipboard cannot be read completely within 1.5 seconds, or holds more than 64 MiB, the paste writer is skipped. Without the `wlr-data-control` protocol only one type, preferably plain text, is put back. The daemon itself serves the clipboard it put back, so your old clipboard is lost if the daemon stops before you copy something else, or during the delay. With `keep_result_in_clipboard = true` every result replaces what was on the clipboard, so you can paste it by hand.

**Terminals.** Terminals get `wtype` only, unless `ime_in_terminals = true`. The daemon knows the terminals listed under [Per-app behaviour](#per-app-behaviour). If yours is missing, add it to `overrides` there as a `terminal`, because Ctrl+V does not paste in most terminals. Editors use the input method or `wtype` and never the paste writer, because their built-in terminals have the same problem. The window class comes from `hyprctl`, so on other compositors every window is unknown. Unknown windows also get `wtype` only, or the input method and then `wtype` with `ime_in_terminals = true`. They never get the paste writer, because the right paste shortcut is not known.

`voice-dictation diagnose` shows which writers are available and which one wrote the last text that was written. [Command mode](#command-mode) always uses `wtype`, because it checks the window before each piece of text. macOS always uses keyboard events.

### Models

Set `model` in `[daemon]`:

| Model | Runs | Live preview | Needs |
|---|---|---|---|
| `parakeet:default` | Locally, Parakeet TDT | Yes | `models/parakeet/` from `download-model` |
| `parakeet:ctc-<name>`, for example `ctc-1.1b` | Locally, Parakeet CTC through parakeet-rs with greedy decoding | Yes | `models/parakeet-ctc/` |
| `parakeet:ctc-direct` | Locally, Parakeet CTC on ONNX Runtime with beam search and hotword boosting | Yes | `models/parakeet-ctc/` |
| `openai:gpt-live-transcribe` | OpenAI realtime WebSocket | Yes | `OPENAI_API_KEY` |
| `openai:gpt-transcribe`, `openai:whisper-1`, or another OpenAI model | OpenAI, one upload when you confirm | No | `OPENAI_API_KEY` |

Model directories are under `~/.config/voice-dictation/models/`. A CTC directory needs `tokenizer.json` and an `.onnx` model; `parakeet:ctc-direct` loads only a file named exactly `model.onnx`, although `status` accepts any `.onnx` file there. `ctc-direct` boosts the words listed one per line in `~/.local/share/voice-dictation/hotwords.txt`.

An `openai:` model whose name starts with `gpt-live-transcribe` or contains `realtime` uses the realtime engine, and any other name uses the batch engine. If the realtime stream fails, the recorded audio is transcribed once with `gpt-transcribe`, so the dictation is not lost.

The `[openai]` section tunes both OpenAI engines:

```toml
[openai]
prompt = ""                             # what you usually dictate, sent as context
keywords_from_dictionary = true         # send user-dictionary words as keyword hints
extra_keywords = ""                     # comma-separated, sent before the dictionary words
languages = ""                          # comma-separated ISO codes; empty lets the model detect
delay = "low"                           # realtime latency versus accuracy
realtime_url = "wss://api.openai.com/v1/realtime?intent=transcription"
```

The daemon reads `OPENAI_API_KEY` from its own environment, not from your shell. Without it, the daemon stays up and `status` reports `Engine: unavailable: model 'openai:...' needs OPENAI_API_KEY, which is not set for the daemon`.

On Linux, run `systemctl --user edit voice-dictation` and add:

```ini
[Service]
Environment=OPENAI_API_KEY=your-key
```

On macOS, add the key to the `EnvironmentVariables` dictionary in `~/Library/LaunchAgents/com.voicedictation.daemon.plist`, next to `ORT_DYLIB_PATH`, then reload the agent:

```bash
launchctl bootout gui/$(id -u)/com.voicedictation.daemon
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.voicedictation.daemon.plist
```

`make install` writes that file again from its template, so add the key again after a reinstall.

### Post-processing stages

| Stage | What it does |
|---|---|
| `acronyms` | Joins spelled-out letters: "a p i" becomes "API" |
| `punctuation` | Capitalises the first word, sentence starts and the pronoun "I" |
| `word_substitution` | Rewrites exact spoken phrases from `substitutions.txt` |
| `fuzzy_vocab` | Snaps near misses onto words in your user dictionary |
| `grammar` | Applies Harper grammar fixes. It never respells a word, so real words missing from its dictionary are kept. |
| `llm_correction` | Rewrites the final text with an LLM (opt-in, see below) |
| `llm_format` | Removes fillers and fixes punctuation with an LLM (opt-in, see below) |

Each engine declares the stages it needs. Parakeet declares the first five. The OpenAI engines declare none, because their output is already punctuated and they get your vocabulary as keyword hints.

`[pipeline]` overrides the declaration for each engine family. `default` keeps the declaration, `none` runs no stages (not even `llm_format`), and a comma-separated list runs those stages. The `enable_*` switches in `[daemon]` still turn a stage off for every engine.

```toml
[pipeline]
parakeet = "acronyms,punctuation,word_substitution,fuzzy_vocab"
openai = "default"
```

`grammar`, `llm_correction` and `llm_format` run on the final text only, never on the live preview. After the stages, the text is sanitised for the target app (see [Per-app behaviour](#per-app-behaviour)).

To compare engines or stage lists on one recording, convert it to 16 kHz mono and run:

```bash
voice-dictation transcribe-file clip.wav --model parakeet:default --stages none --paced
```

### Context biasing

Context biasing makes one recording prefer the unusual words on your screen, such as `hotword_trie` or `hyprctl`. It is off by default:

```toml
[daemon]
enable_context_biasing = true
context_focused_field = true
context_terminal_pane = true
context_window_title = true
context_max_words = 40
```

When a recording starts, audio capture begins first. In the background the daemon reads the window it will type into: up to 2000 characters around the cursor of the focused text field over AT-SPI (password fields are skipped), the visible text of the active wezterm pane, and the window title. A source that takes longer than 300 ms is skipped. The daemon keeps up to `context_max_words` distinctive words: identifiers and words outside the English dictionary. Common words, typos of common words, numbers, hashes and terminal noise are dropped. When the list is full, the focused field ranks above the terminal pane, and the pane ranks above the title.

The words bias that recording only:

- The `parakeet:ctc-direct` engine boosts them in beam search at half the weight of a `hotwords.txt` entry.
- The `fuzzy_vocab` stage matches them exactly, or as a split identifier, and restores their on-screen spelling, so "hotword trie" becomes `hotword_trie`. They are never matched fuzzily, so a similar on-screen word cannot pull correct speech toward it. Your dictionary wins when both have the same word.

The words stay in memory and are dropped when the recording ends. They are never written to the user dictionary or any file, and the daemon logs only their count. Command mode does not read the window for words, and `retry` does not use words from the screen.

The list of words stays on your machine. No OpenAI request carries it, and the `llm_correction` and `llm_format` stages do not receive it. The dictated text itself can hold a spelling that `fuzzy_vocab` restored, and it goes wherever your dictated text goes, for example to the endpoint of an LLM stage you turned on. With an OpenAI engine, the words have an effect only if you add `fuzzy_vocab` to `openai` under `[pipeline]`.

Tokens that look like API keys, access tokens or recovery codes are not kept, and neither are long runs of random-looking base64 text such as key files. These rules are a heuristic, so a password in clear text or a piece of a secret can still be in the list while you record.

The focused field source is Linux only and needs accessibility on for GTK apps (`enable_accessibility_bridge`). On macOS no source can read context yet, so context biasing stays off there and the daemon logs that at startup.

### LLM correction

The `llm_correction` stage sends the final text to a model on Amazon Bedrock. It applies spoken self-corrections such as "scratch that" and fixes glossary terms. Add it to a `[pipeline]` list and set a model:

```toml
[llm_correction]
model = "arn:aws:bedrock:us-west-2:123456789012:application-inference-profile/abc123"
region = "us-west-2"
aws_profile = "my-sso-profile"          # read with `aws configure export-credentials`; empty uses AWS_* variables
timeout_ms = 3000
```

An empty `model` turns the stage off. On a timeout, an expired credential, or a reply that is not an edit of the input, the stage keeps the original text and logs a warning.

### LLM formatting

The `llm_format` stage runs after the other stages. It asks a chat server, such as Ollama or the llama.cpp server on your own machine, to remove hesitations ("um"), false starts and repeated words, and to fix punctuation and casing. It is off by default:

```toml
[llm_format]
enabled = true                          # default false; true adds the stage for every engine
timeout_ms = 1500                       # type the unformatted text after this long (200 to 10000)
max_dropped_words = 1                   # words a reply may delete besides hesitations and repeats (0 to 10)
soft_fillers = false                    # true also removes "like", "so", "okay", "you know" and "I mean"
skip_categories = "terminal"            # app categories that never go through the model

[command_mode]
endpoint = "http://localhost:11434/v1/chat/completions"
model = "my-model"
```

It shares `endpoint`, `model` and `api_key_env` with [command mode](#command-mode) and ignores `backend` there, so it works with command mode `off`. If `endpoint` or `model` is empty, or the variable named by `api_key_env` is not set, the daemon logs a warning and skips the stage.

`enabled` is the only switch. While it is false, listing `llm_format` in `[pipeline]` does nothing. While it is true, the stage runs for every engine except one whose `[pipeline]` entry is `none`. It skips the categories in `skip_categories` and every category with the `literal` style, which by default is editors (see [Per-app behaviour](#per-app-behaviour)).

The daemon uses the reply only if it is a light edit, and types the text of the other stages otherwise. A light edit:

- keeps the words in order and adds none
- deletes only hesitations, words repeated within the next three words, and at most `max_dropped_words` others
- never deletes a word that contains a digit or a symbol, or an English number word from "zero" to "twenty", a ten such as "thirty", "hundred", "thousand", "million" or "billion", even when it is repeated. Other number words, such as "third" or "half", count as ordinary words
- never deletes a negation such as "not" or "never", unless the next word repeats it
- adds, moves and removes no line break, tab, quote or symbol, and keeps everything between two spaces whole except casing and the sentence punctuation after it, so `-5`, `$5`, `10:30`, `example.com` and `./run.sh` stay as they are
- keeps each user-dictionary word as written

If the server is unreachable, returns an error or takes longer than `timeout_ms`, the daemon also types the text of the other stages. Each fallback logs a warning with the reason, but not the text.

While the daemon waits for the server, the overlay shows "Formatting..." next to the spinner. A custom `dictation.slint` shows its spinner without a label unless it declares the `formatting` property (see the `ui/examples/README.md` next to it).

The default `timeout_ms` of 1500 is meant for a model that runs on a GPU, although it has not been measured on one yet. It is too short for a CPU: Qwen2.5 3B in llama.cpp on 4 CPU threads mostly needed 1.1 to 2.3 seconds, and 9 of 11 dictations timed out. On a CPU, use a smaller model or raise `timeout_ms`, for example to 5000.

### Command mode

Command mode rewrites text you have selected. It works only on Hyprland and stays off until you set a backend:

```toml
[command_mode]
backend = "openai_compatible"           # "off" (default), "openai_compatible" or "bedrock"
endpoint = "http://localhost:11434/v1/chat/completions"  # full chat completions URL
model = "my-model"                      # model name sent to the endpoint
api_key_env = ""                        # name of the variable that holds a bearer token; empty sends none
timeout_ms = 20000                      # give up on the rewrite after this long; a value below 1000 counts as 1000
max_selection_chars = 4000              # refuse a longer selection
```

- `openai_compatible` posts to any OpenAI-compatible chat completions server, such as Ollama or the llama.cpp server. It needs `endpoint` and `model`. If you set `api_key_env`, put that variable in the daemon's environment the same way as `OPENAI_API_KEY` (see [Models](#models)).
- `bedrock` uses `model`, `region` and `aws_profile` from [`[llm_correction]`](#llm-correction) and ignores `endpoint`, `model` and `api_key_env` here. You do not need to add the `llm_correction` stage to a pipeline.

Bind `voice-dictation command` to a key, for example in `~/.config/hypr/hyprland.conf`:

```
bind = SUPER SHIFT, C, exec, voice-dictation command
```

To rewrite text:

1. Select the text with the mouse or the keyboard. The daemon reads the primary selection, which most apps set as soon as you select text. It can still hold old text or text from another window, so check the preview in the next step.
2. Press the key and say what to change, for example "make this more formal". While you speak, the overlay shows `Rewrite: ` and up to the first 30 characters of the selected text instead of the live transcript. If that is not the text you meant, cancel with `voice-dictation stop`, and the selected text is not sent.
3. Press the key again to confirm. `voice-dictation toggle` and `voice-dictation confirm` confirm it too. The daemon transcribes the instruction, sends it with the whole selection to the backend, and types the reply. The reply replaces the text only while that text is still selected in a field you can edit. If nothing is selected any more, the reply is still typed, at the cursor.

`voice-dictation stop` also cancels after you confirm, and so does **Cancel** in the tray or menu bar icon. If the daemon is still transcribing the instruction or loading AWS credentials, it stops at once, and it sends and types nothing. If it is waiting for the reply, it types nothing, but the backend may already have the text. If it is typing the reply, the piece in progress finishes and the rest is not typed, so the selection may be partly replaced.

Command mode refuses to start while the overlay is not running, because then it could not show you the text.

Command mode types only into the window you started in, and `hyprctl` is how it identifies that window. On other compositors, or when Hyprland reports no active window, it refuses to run. It then sends and types nothing, and shows a desktop notification with the reason.

Before typing, the daemon checks that the window you started in is active. If another window is active, it tries to refocus the original one, and types nothing if that fails. It types the reply in pieces of at most 32 characters and checks the window again before each piece. If you switch windows while it types, it stops and does not switch back. A piece that is already being typed can still land in the new window. The selection may then be partly replaced, and the daemon logs how many characters it had typed. The check only compares windows, so do not switch to another tab, pane or field in the same window until the reply is finished.

The reply is typed as one line, because a line break could run a command in a terminal or send a chat message. Only LibreOffice Writer, Mousepad and GNOME Text Editor keep line breaks.

In terminals, including apps you assign to the terminal category under [Per-app behaviour](#per-app-behaviour), it also adds a backslash before each `$`, `` ` ``, `\` and `!` in the reply. Writing styles do not change the reply.

If the backend fails, times out or cuts the reply short, nothing is typed and the daemon logs the reason.

### Overlay colors

The overlay follows the desktop color scheme and accent color. On Linux it reads `color-scheme` and `accent-color` from the freedesktop settings portal (`org.freedesktop.appearance`) and updates when either changes. On macOS it reads the system appearance and accent color when the overlay appears. When the desktop reports no preference, the overlay keeps its dark surface and white marks. Some desktops report no preference for their light style instead of light. GNOME, for example, writes `default` for its standard style. Under `auto` those desktops keep the dark overlay, so set `color_scheme = "light"` to force the light surface.

```toml
[appearance]
color_scheme = "auto"                   # "auto" follows the desktop, "dark" or "light" fixes it
accent_color = "auto"                   # "auto" follows the desktop, "none" uses the text color, or a hex color such as "#3584e4"
```

A custom `~/.config/voice-dictation/ui/dictation.slint` follows these only when it declares the `color-scheme` and `accent-color` properties. The `ui/examples/README.md` next to it shows how.

### Per-app behaviour

When recording starts, the daemon notes the focused app. On Linux that is the window class from `hyprctl activewindow`, and on macOS the frontmost app's bundle id. The app picks a category, and the category picks a writing style, the sanitisation rules and the typing speed. The daemon log names the class, category and style for every recording, with the class shown as `unknown` when no app was detected.

The categories are terminal, editor, chat, browser, email and general. Terminals match these names exactly, and every other built-in app matches case-insensitively:

- Terminal, Linux window classes: `kitty`, `Alacritty`, `foot`, `org.wezfurlong.wezterm`, `com.mitchellh.ghostty`, `ghostty`, `tmux`, `XTerm`, `URxvt`, `org.kde.konsole`, `konsole`, `org.gnome.Terminal`, `gnome-terminal-server`, `org.gnome.Console`, `org.gnome.Ptyxis`, `xfce4-terminal`, `com.gexperts.Tilix`, `terminator`, and under XWayland `Gnome-terminal`, `Xfce4-terminal`, `Terminator`, `Tilix`, `UXTerm`, `St`, `st-256color`
- Terminal, macOS bundle ids: `com.apple.Terminal`, `com.googlecode.iterm2`, `net.kovidgoyal.kitty`, `org.alacritty`, `com.github.wez.wezterm`, `com.mitchellh.ghostty`
- Editor: VS Code, VSCodium, Cursor, Zed, Neovide, Sublime Text and Xcode
- Chat: Discord, Slack, Signal, Telegram, Element and Messages
- Browser: Firefox, LibreWolf, Chromium, Chrome, Brave, Vivaldi, Edge and Safari
- Email: Thunderbird, Betterbird, Geary, Evolution, KMail, Mail and Outlook

The full lists of classes and bundle ids are in `dictation-engine/src/app_profile.rs`. Any other app is general.

Each category has a writing style. A style only removes stages or trims the result, so it combines with `[pipeline]` and the `enable_*` switches and never turns a stage on.

| Style | Effect | Default for |
|---|---|---|
| `formal` | Runs every configured stage | terminal, browser, email, general |
| `casual` | Runs every configured stage, then drops the final period when the text is a single sentence | chat |
| `literal` | Skips the `punctuation`, `grammar` and `llm_format` stages. Every other configured stage runs | editor |

`literal` does not lowercase anything or remove punctuation. Text the engine already cased and punctuated passes through unchanged. The default engine, `parakeet:default`, emits capitals, the pronoun I, commas and a final period by itself, so `literal` removes only the Harper grammar pass, and "sounds good, i will be there" still arrives as `Sounds good, I will be there.` In an editor, the [open file](#code-editors) can then change the first capital and the final period. The OpenAI engines run no stages, so `literal` changes nothing for them, while `casual` still drops the final period.

The `[app_styles]` section adds apps and changes the style per category:

```toml
[app_styles]
overrides = "obsidian=editor, com.apple.Notes=chat"
chat = "formal"
terminal = "literal"
```

Write `overrides` as one string of comma-separated `app=category` pairs. A TOML table also works. `voice-dictation config` keeps the table in the file but cannot open it for editing. The daemon logs a warning and ignores an entry with an unknown category, and an unknown style name, and the rest of the config still loads.

When you confirm, the daemon:

1. Runs the stages the style allows on the final text, then the style's final step, and in an editor fits the result to the [open file](#code-editors). The live preview uses the same stage list.
2. Sanitises the text. Every category strips ANSI escape sequences and control characters. Terminals also escape `$`, `` ` ``, `\` and `!`, so the shell does not expand them, whatever their style.
3. On Linux, copies the text with `wl-copy` as a backup if `keep_result_in_clipboard = true`.
4. Refocuses the original window, in case you switched windows while speaking.
5. Types the text. Linux uses the first [text writer](#text-writers) that works. macOS posts keyboard events, word by word with a 50 ms pause in terminals.

`retry` sanitises and types for the window focused when it runs. It types the stored text, which already had the original app's style applied. With `--retranscribe` it runs every configured stage and applies no style, but `llm_format` still skips the categories in `skip_categories`.

On Linux compositors other than Hyprland, the focused app is unknown, so every recording gets the general category and style, and step 4 is skipped. [Command mode](#command-mode) refuses to run there.

#### Code editors

In an app of the editor category, the daemon fits the final text to the open file, whatever the style. For the spoken words "rename the parser function":

| Where | Typed text |
|---|---|
| Text file such as `notes.md` | `Rename the parser function.` |
| Code file, new line or start of a comment | `Rename the parser function` |
| Code file, in the middle of a line, after `// TODO: first ` | `rename the parser function` |
| Code file, cursor position not known | `Rename the parser function` |
| Any other file, such as `LICENSE`, or no known file | `Rename the parser function.` |

Text with more than one sentence keeps its periods. Only a plain capitalised first word becomes lowercase, so `I`, `API` and `HashMap` stay. A name you say first in the middle of a line, such as "Anna", becomes lowercase too.

The daemon uses these sources:

1. The window title, read at the place where VS Code, VSCodium, Cursor, Zed, Sublime Text and Neovide put the file. The text before the cursor comes from accessibility (AT-SPI), if the editor shares it.
2. Pictures of the window, if `grim` and `tesseract` are installed. This is best effort.
   - **Cursor:** in a code file whose editor does not share its text, such as Zed and Cursor by default, the daemon takes a picture every tenth of a second at most 12 times, until it sees the thin bar that blinks. It then reads the one line up to that bar, from the line number in the same pane. If no line number stands there, or the text is not clear, the cursor position stays unknown.
   - **File:** if the title does not show which file is open, it reads the file name. It accepts a name only if it stands in two rows at the edge of the window, such as the tab and the path below it, and not in the window title. It does not do this for VS Code, VSCodium and Cursor. By default their title names the open file, and a name in the title does not count in the picture.

It reads when recording starts, so a cursor you move while speaking is not noticed. If a source is still not ready half a second after you stop, only what is known by then counts. After a very short dictation that can be the file without the cursor position.

```toml
[app_styles]
editor_context = true
editor_window_picture = true
```

This works on Hyprland only, because the title and position of the window come from `hyprctl`. An editor inside a terminal, such as Neovim, counts as a terminal and is not read.

Limits:

- The cursor is found in a picture only if it is a thin upright bar that blinks and the editor shows line numbers. With a block cursor, with blinking switched off, without line numbers, or on the second row of a wrapped line, the position stays unknown, so the capital stays.
- A word at the end of the text before the cursor can be misread, for example a lost final period. The first word can then start in lowercase where it should not.
- VS Code, VSCodium and Cursor count a file only if one of the folders they have opened stands after it in the title, because a folder and a profile look like a file and its folder there. The daemon reads those folder names from the editor's own `storage.json`. A file opened without a folder, a portable install, a sandboxed install such as Flatpak, `--user-data-dir` and a temporary profile therefore count as no known file.
- A name in the picture that also stands in the window title does not count, because it can be the project. For an app you set to `editor` in `overrides`, a file named in its title is therefore not found.
- If the window title does not show the project, and the project is named like a code file, such as `next.js`, the picture can still take the project for the open file. The same can happen with a file or folder that stands in two rows at the edge of the window.
- The titles are read in their default form. In Zed, a folder name that contains the separator of the title, or a changed title format, can be taken for the file. In Neovide, a directory listing can be taken for a file.
- A chat panel, the built-in terminal, the search box and the commit box of an editor are treated like the open file.

### Correction learning

After typing, the daemon watches the target for edits you make to the injected text, for `correction_monitor_duration_secs`. It records each original and corrected pair in `corrections.json` in the data directory. When the same correction has been seen `correction_auto_promote_threshold` times, it is added to `substitutions.txt` and the `word_substitution` stage applies it from then on. Unpromoted corrections older than `correction_max_age_days` are pruned at startup.

How the daemon sees your edits:

- **Linux, most apps:** AT-SPI2 text events. GTK apps only load the accessibility bridge when `org.gnome.desktop.interface toolkit-accessibility` is on, so with `enable_accessibility_bridge = true` the daemon turns it on with `gsettings` at startup.
- **macOS, most apps:** the Accessibility API, polling the focused text field. Password fields are skipped.
- **wezterm, on both:** AT-SPI2 cannot see into wezterm, so with `correction_backend_wezterm = true` the daemon reads the focused pane through `wezterm cli get-text` and polls it for edits. Full-screen TUIs that redraw the screen are not tracked well. `voice-dictation debug wezterm-probe` checks this setup.

`voice-dictation corrections list|remove|clear|edit` manages the store. A removed pair is blocklisted, so it is never recorded or promoted again. `clear` keeps the blocklist. `snapshot-correction` watches the last dictation again, to catch edits made after the watch ended.

## Troubleshooting

Start with:

```bash
voice-dictation status
voice-dictation diagnose
```

`status` shows whether the daemon is running, its state, and the health of the overlay, engine and audio. When the model is missing or its API key is not set, the engine line gives the reason. When dictation cannot start for any reason, including a missing macOS permission, `start` and `toggle` print the reason as an error. `diagnose` lists audio devices and model files, and warns when the client and the daemon run different binaries or when more than one `voice-dictation` is on `PATH`.

**Logs.** The daemon logs warnings and errors by default. Set `RUST_LOG=info` (or `debug`) in its environment, the same way as `OPENAI_API_KEY` above, for more. These logs contain private text. At `info` they include the final transcript of each dictation. At `debug` they add partial transcripts, the spoken instructions of command mode and typed text, including command mode replies, but only as lengths and not as text. Correction learning logs the words it compares only as lengths too. `debug` also saves the audio and transcript of each plain dictation to `/tmp/voice-dictation-debug`, but not those of command mode.

```bash
# Linux
journalctl --user -u voice-dictation -f
# macOS
tail -f ~/Library/Logs/voice-dictation.log
```

**Restart the daemon:**

```bash
# Linux
systemctl --user restart voice-dictation
# macOS
launchctl kickstart -k gui/$(id -u)/com.voicedictation.daemon
```

**Model missing.** `status` reports `model 'parakeet:default' is not installed at ...`. Run `voice-dictation download-model`.

**No audio or the wrong microphone.** Run `voice-dictation list-audio-devices`, then set `audio_device` with `voice-dictation config` and restart the daemon. If quiet speech is lost, lower `silence_threshold_db`.

**macOS records or types nothing.** Check that Microphone and Accessibility are allowed for the binary the daemon runs, and grant them again after every rebuild (see [Permissions](#permissions)).

**Linux keybind does nothing.** Run `make doctor` or `voice-dictation diagnose`. The usual causes are a second binary on `PATH`, or a source install whose unit still points at `/usr/bin` (see [From source on Linux](#from-source-on-linux)).

**`wtype` not found.** Install it: `sudo pacman -S wtype` on Arch, `sudo dnf install wtype` on Fedora.

**OpenAI engine unavailable.** `status` names the missing `OPENAI_API_KEY`. Set it in the daemon's environment, not only in your shell (see [Models](#models)).

## Project structure

```
src/                          CLI client (main.rs) and model and device listing (utils.rs)
dictation-engine/             The daemon
  src/lib.rs                  Startup and the recording state machine
  src/control.rs              Control requests, status and health
  src/model_selector.rs       Model specs and engine construction
  src/parakeet_engine.rs      Parakeet TDT engine
  src/ctc_engine.rs           Parakeet CTC engine (parakeet-rs)
  src/ctc_direct_engine.rs    Parakeet CTC engine on ONNX Runtime with hotword beam search
  src/openai_engine.rs        OpenAI batch engine
  src/openai_realtime_engine.rs  OpenAI realtime engine
  src/audio_backend/          PipeWire and cpal capture
  src/post_processing/        Stages and sanitisation
  src/app_profile.rs          App categories, writing styles and typing profiles
  src/platform/linux/         D-Bus control, hyprctl focus, text writers, tray, IME probe
  src/platform/macos/         Socket control, permissions, focus, typing, menu bar, media
dictation-config/             The config file model shared by the daemon and tools
dictation-types/              Shared types
correction-engine/            Correction learning store, diffing and wezterm backend
slint-gui/                    Overlay (Slint)
test-loop-ui/                 The test-loop window
third_party/layer-shika-adapters/  Patched crate for overlay mouse passthrough and monitor changes
third_party/parakeet-rs/  Patched parakeet-rs 0.2.7 that keeps speech after a pause
tests/hyprland/               Overlay scenarios in a nested Hyprland
tests/install/                Check that make install points the unit at the installed binary
dist/
  voice-dictation.service     systemd user unit
  macos/                      LaunchAgent template and the Info.plist embedded in the binary
packaging/                    Arch PKGBUILD and Fedora spec
flake.nix, nix/package.nix      Nix flake and package
scripts/                      Dependency check, model download, audio device listing
config-schema.json            Every config key, used by the config editor
```

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE) at your option.
