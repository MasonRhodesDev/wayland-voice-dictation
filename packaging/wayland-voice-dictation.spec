%bcond_without check

%global __cargo_common_opts %{?_smp_mflags} -Z avoid-dev-deps --locked

Name:           wayland-voice-dictation
Version:        0.12.1
Release:        1%{?dist}
Obsoletes:      hyprland-voice-dictation < 0.6.0
Provides:       hyprland-voice-dictation = %{version}-%{release}
Summary:        Offline voice dictation for Wayland desktops with Parakeet speech recognition
License:        MIT OR Apache-2.0
URL:            https://github.com/MasonRhodesDev/wayland-voice-dictation
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.xz

BuildRequires:  rust
BuildRequires:  cargo
BuildRequires:  cargo-rpm-macros >= 24
BuildRequires:  systemd-rpm-macros
BuildRequires:  pkg-config
BuildRequires:  clang-devel
BuildRequires:  pkgconfig(libonnxruntime)
BuildRequires:  pipewire-devel
BuildRequires:  alsa-lib-devel
BuildRequires:  fontconfig-devel
BuildRequires:  freetype-devel
BuildRequires:  libxkbcommon-devel
BuildRequires:  wayland-devel
%if %{with check}
BuildRequires:  dejavu-sans-fonts
%endif
Requires:       wtype
Requires:       pipewire
Requires:       onnxruntime
Recommends:     playerctl
Recommends:     wl-clipboard
Suggests:       grim
Suggests:       tesseract

%description
Offline voice dictation daemon for Hyprland (and other Wayland compositors)
using NVIDIA Parakeet TDT speech recognition via ONNX Runtime. Press a key
to start recording, press again to transcribe and type the result into the
focused window with wtype. Ships a systemd user service and a standalone
model download script. The ~1.6 GB Parakeet model is NOT part of this
package; download it after install with `voice-dictation download-model`.

%prep
%autosetup -p1 -a1
%cargo_prep -v vendor
cfg=.cargo/config.toml
[ -f "$cfg" ] || cfg=.cargo/config
cat vendor-git-sources.toml >> "$cfg"

%build
%cargo_build
%{cargo_license_summary}
%{cargo_license} > LICENSE.dependencies

%install
%cargo_install
install -Dpm0644 dist/voice-dictation.service %{buildroot}%{_userunitdir}/voice-dictation.service
install -Dpm0755 scripts/download-parakeet-model.sh %{buildroot}%{_datadir}/%{name}/download-parakeet-model.sh

%if %{with check}
%check
%cargo_test
%endif

%post
%systemd_user_post voice-dictation.service

%preun
%systemd_user_preun voice-dictation.service

%postun
%systemd_user_postun_with_restart voice-dictation.service

%files
%license LICENSE-MIT LICENSE-APACHE LICENSE.dependencies
%doc README.md
%{_bindir}/voice-dictation
%{_userunitdir}/voice-dictation.service
%dir %{_datadir}/%{name}
%{_datadir}/%{name}/download-parakeet-model.sh

%changelog
* Fri Jan 01 2027 Mason Rhodes <mrhodesdev@gmail.com> - 0.12.1-1
- 0.12.0 was never published. This version brings everything listed under
  0.12.0 below.
- After make install on Linux, the service starts the binary that was just
  installed. If you made a drop-in for this before, remove it, because it
  still takes precedence. The README says how.
- When a dictation goes in through a paste, the text is on the clipboard
  for a moment, so a clipboard history tool can record it.
- ammonia 4.2.9 closes RUSTSEC-2026-0756.

* Thu Dec 31 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.12.0-1
- A dictation no longer replaces your clipboard. On Linux the text goes in
  through the Wayland input method, or through a paste that puts your
  clipboard back, or it is typed with wtype. Terminals still get typed
  text. Under [daemon], text_writer = "wtype" always types, and
  keep_result_in_clipboard = true also leaves each result on the
  clipboard.
- The daemon cannot tell when a window ignores the paste. If no text
  appears, press your retry key, which always types on Linux.
- Konsole, GNOME Terminal, Ptyxis, Tilix, XTerm and other terminals are
  recognised as terminals.
- On Hyprland, text dictated into a code editor fits the open file. In a
  code file a single sentence loses its final period, and in the middle of
  a line it starts in lowercase if the editor shares its text with
  accessibility. Text files such as notes.md stay as before. In VS Code,
  VSCodium and Cursor this needs an open folder. In other editors, when
  the title names no file, the daemon takes a picture of the window and
  reads it with grim and tesseract if both are installed. Nothing it reads
  for this leaves your machine. Under [app_styles], editor_context = false
  turns all of this off, and editor_window_picture = false only the
  picture.
- On Hyprland with a Lua config, the text goes back to the window you
  started in when you switched windows in the meantime.
- voice-dictation config changes only the setting you edit. It keeps
  comments and values it cannot edit, and restores the terminal when it
  ends. It no longer writes defaults into the file, so a setting you never
  set follows the new default when a later release changes it.
- New option enable_context_biasing under [daemon], off by default: unusual
  words in the window you dictate into help recognition and keep their
  spelling. The list of words stays in memory on your machine.
- The overlay shows "Formatting..." while LLM formatting waits for the
  model.
- To keep LLM formatting away from apps the daemon does not recognise, add
  general to skip_categories under [llm_format].
- The Arch package for x86_64 depends on onnxruntime.
- zbus 5.19.3 closes RUSTSEC-2026-0752.

* Wed Dec 30 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.11.0-1
- Long dictations keep every sentence. The default Parakeet engine lost
  whole sentences and repeated phrases in recordings of about a minute.
  Shorter dictations have fewer wrong words too.
- The focused app picks a writing style. Chat apps now drop the final
  period of a single sentence, and code editors skip the punctuation and
  grammar stages. Set chat = "formal" or editor = "formal" under
  [app_styles] to get the old behaviour back.
- New LLM formatting, off by default: a chat model you choose removes
  "um", false starts and repeated words, and fixes punctuation and casing.
  Set enabled = true under [llm_format], and endpoint and model under
  [command_mode]. When the model is slow, unreachable or changes more than
  a light edit, the text is typed without that cleanup. For a model on a
  CPU, raise timeout_ms under [llm_format], for example to 5000.
- With LLM formatting on, the daemon sends the text of each dictation to
  that endpoint, except in terminals and code editors by default.
  retry --retranscribe in a code editor, or editor = "formal", sends it
  too. Set skip_categories = "terminal, editor" under [llm_format] to
  prevent that. On Linux the daemon knows the focused app only on
  Hyprland, so on other compositors it sends the text from every app.
- retry --retranscribe types into the window that had focus when you ran
  it, also when you switch windows while it transcribes.
- The daemon logs a warning with the reason when incremental_finalize is
  on and cannot work.

* Tue Dec 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.10.0-1
- New push to talk: bind start to the press of a key and the new release
  command to letting it go. A tap shorter than min_hold_ms, 250 ms by
  default, is cancelled and types nothing. Set it to 0 to turn that off.
  Restart the daemon before you add the binds.
- A cancelled recording resumes the media it paused, and media stays
  paused in a recording that directly follows a tap.
- A start tries again after a start that failed.
- New option incremental_finalize transcribes each part of a dictation at
  a pause while you still talk, so the text comes sooner after you confirm.
  It is off by default and needs a Parakeet model and the Silero speech
  detection.
- The daemon releases an unused engine after a cancelled recording too.

* Tue Dec 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.9.1-1
- The daemon no longer collects open files, and no longer crashes from
  that, while a monitor drops out and returns behind a hidden overlay.
- A monitor that returns gets its overlay without a restart of the daemon.
- The overlay no longer hangs after the screen was off or a monitor was
  unplugged.
- An idle daemon waits for the next event instead of polling.
- zbus and zvariant close RUSTSEC-2026-0740 and RUSTSEC-2026-0741.

* Mon Dec 28 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.9.0-1
- New command mode rewrites the selected text from a spoken instruction
  with an LLM you choose. It works only on Hyprland and is off until you
  set a backend under [command_mode] in config.toml.
- New retry command types the last dictation again, or transcribes its
  audio again first. The last five recordings are kept in memory only.
- Pauses stay in the audio, so the breaks between sentences are no longer
  lost. Speech is detected with the Silero model, which the daemon
  downloads when it starts. Set vad_enabled = false to turn that off.
- The overlay follows the desktop light or dark style and accent color,
  and it appears on a fresh install. A custom overlay file that no longer
  fits is replaced by the built-in one.
- Dictation that starts with a hyphen is typed instead of dropped, and a
  failed typing run no longer ends the daemon.
- A config file with missing keys keeps its other settings.
- Debug logs hold the length of partial transcripts and learned
  corrections, not the words. With RUST_LOG=info the final transcript of
  each dictation is still logged. The default log level leaves it out.
- A security hole in the zbus library is closed.

* Mon Nov 30 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.6-1
- The daemon no longer exits when the audio input cannot be opened at
  startup, such as while the macOS Microphone grant is pending. It serves
  status and opens the input when dictation starts.
- Real words missing from the spelling dictionary are no longer replaced,
  and dictation into Linux terminals is typed in one call instead of word
  by word with a 50 ms pause.

* Mon Nov 30 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.5-1
- Dictation starts capturing within about 6 ms of the shortcut. Audio is
  armed before focus capture, engine reload and idle inhibit, so the first
  words after a pause are no longer lost, and toggle is a single request.

* Sat Nov 28 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.4-1
- The daemon no longer exits in a restart loop when its model is missing,
  OPENAI_API_KEY is unset, or audio fails to start. It stays up, refuses
  start with the reason and reports it in status. A session that captures
  no audio now logs a warning naming the input.

* Tue Nov 24 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.3-1
- Ending a dictation no longer crashes the daemon on Linux. The idle
  inhibitor's blocking D-Bus connection was dropped on the async runtime,
  which panicked and left systemd's watchdog to abort the daemon.

* Tue Nov 24 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.2-1
- A dictation shorter than 25 ms no longer panics the Parakeet engine, and a
  panic in any local model surfaces as an error instead of leaving dictation
  dead until the daemon restarts.

* Mon Nov 23 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.1-1
- download-model and download-parakeet-model.sh fetch vocab.txt, which
  parakeet-rs needs to load the model. Fresh installs failed at daemon start
  with "vocab.txt not found".
- Idle inhibit goes through keepawake and systemd readiness through
  sd-notify, so systemd-devel is no longer a build dependency.
- macOS permission checks come from rust-platform-kit 0.2.
- url 2.5.9 for RUSTSEC-2026-0592.

* Thu Nov 19 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.8.0-1
- macOS support behind a per-OS platform layer. Linux keeps its D-Bus
  interface, CLI and service unchanged.
- Logs default to WARN, and the systemd unit no longer forces RUST_LOG=info.
- Restart Daemon no longer races the overlay's exit, so systemd reliably
  restarts it.
- confirm queues behind a pending start, so a quick push-to-talk tap no
  longer leaves the daemon recording.
- cpal falls back to the device's native format and resamples when it cannot
  open mono 16 kHz, and builds its streams paused.
- download-model writes each file to a .part file first, so an interrupted
  download is retried instead of skipped.
- Correction learning matches AT-SPI events to the focused window by pid, so
  it learns on Hyprland, and no longer learns from a cleared, sent or
  replaced dictation.
- ammonia 4.2.5 for RUSTSEC-2026-0533.

* Tue Nov 10 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.7.1-1
- The overlay survives a monitor being removed. It destroyed its wl_surface
  before the layer surface, which Hyprland answers with a fatal "invalid
  object" protocol error, so every undock killed the daemon.
- A removed monitor no longer releases the pointer for the overlays that
  remain.
- Hyprland's FALLBACK placeholder output is not expected to carry an overlay.

* Fri Oct 09 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.7.0-1
- Engines declare their post-processing stages; [pipeline] overrides them per engine.
- New openai:gpt-live-transcribe realtime engine with live preview and batch fallback.
- gpt-transcribe keyword, prompt and language hints from the user dictionary.
- Optional llm_correction stage on Amazon Bedrock.
- transcribe-file command for comparing engines and stage lists.
- Obsolete the old hyprland-voice-dictation package name.

* Sat Aug 22 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.6.2-1
- Republish so the wayland-voice-dictation COPR project is created with current chroots.

* Sat Aug 22 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.6.1-1
- Resolve hypr-ipc 0.1.1 so the old hypr-paths crate leaves the dependency graph.

* Sat Aug 22 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.6.0-1
- Rename package from hyprland-voice-dictation (desktop-commons ADR 0005).
- Depend on xdg-paths and logind-session (renamed crates).

* Thu Aug 20 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.5-1
- Use Rustls for HTTP and dynamically load system ONNX Runtime, removing native OpenSSL build dependencies

* Thu Aug 20 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.4-1
- Admit the pinned shared Slint runtime and update h2 for RUSTSEC-2026-0258

* Thu Aug 20 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.3-1
- Freeze the Slint overlay while hidden and wake it from real events

* Sun Aug 16 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.2-1
- Pin hypr-paths, hypr-logind, and hypr-ipc to crates.io 0.1.0.

* Fri Jul 24 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.1-1
- Fuzzy vocabulary post-correction: snap transcribed words onto the user
  dictionary to fix vendor/product names and split words (e.g. "aws agent
  tools" -> "aws-agent-tools", "hyperland" -> "hyprland"). Engine-agnostic;
  toggle with enable_fuzzy_vocab.

* Tue Jul 21 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.5.0-1
- Event-emitting StreamingEngine contract + LocalEngineDriver (streaming
  partials and correct finalize); daemon loop rewired to consume engine events
- Opt-in OpenAI transcription engine: set model = "openai:whisper-1" with
  OPENAI_API_KEY (batch transcription, no streaming partials)
- Minimal (style2) overlay now renders live transcription text; UI split into
  reusable components

* Tue Jul 14 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.4.1-1
- BuildRequires pkgconfig(libonnxruntime): COPR builders have no network for
  ort-sys' prebuilt-binary fallback

* Sat Jul 04 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.4.0-1
- Correction/dictionary UX: dict/subst/corrections CLI, learned-correction
  store with hot-reload, wezterm-native correction backend, IME probe
- Reject shell-execution as corrections; hot-reload corrections.json on CLI edits
- Real AT-SPI2 e2e test; fix AT-SPI listener dying on first stream error

* Fri Jul 03 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.4-1
- Disable makepkg LTO (onig C objects vs ld.lld)

* Fri Jul 03 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.3-1
- pipewire-rs 0.10 migration (builds against pipewire 1.6)

* Fri Jul 03 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.2-1
- Fix first-run CI gates (see git log)

* Fri Jul 03 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.1-1
- Standardized packaging release: shared CI, arch-repo + COPR pipeline

* Thu Jul 02 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.0-1
- Standardized packaging: PKGBUILD + RPM spec share the dist/ payload,
  systemd user unit uses the packaged /usr/bin/voice-dictation path
- First COPR-buildable release (vendored cargo sources incl. git deps)
