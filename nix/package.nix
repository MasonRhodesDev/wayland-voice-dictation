{
  lib,
  stdenv,
  bash,
  rustPlatform,
  pkg-config,
  makeBinaryWrapper,
  makeWrapper,
  onnxruntime,
  oniguruma,
  alsa-lib,
  pipewire,
  fontconfig,
  freetype,
  libxkbcommon,
  wayland,
  libGL,
  wtype,
  which,
  curl,
  coreutils,
}:

let
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
  ortLibrary = "${lib.getLib onnxruntime}/lib/libonnxruntime${stdenv.hostPlatform.extensions.sharedLibrary}";
  linuxRuntimeLibraries = [
    wayland
    libxkbcommon
    fontconfig
    freetype
    libGL
  ];
  scriptTools = [
    curl
    coreutils
  ];
  wrapperArgs = [
    "--set-default"
    "ORT_DYLIB_PATH"
    ortLibrary
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    "--prefix"
    "PATH"
    ":"
    (lib.makeBinPath [
      wtype
      which
    ])
  ];
in
rustPlatform.buildRustPackage {
  pname = "voice-dictation";
  inherit (cargoToml.workspace.package) version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/.rustfmt.toml")
      (root + "/build.rs")
      (root + "/config-schema.json")
      (root + "/src")
      (root + "/dist")
      (root + "/scripts/download-parakeet-model.sh")
      (root + "/correction-engine")
      (root + "/dictation-config")
      (root + "/dictation-engine")
      (root + "/dictation-types")
      (root + "/slint-gui")
      (root + "/test-loop-ui")
      (root + "/third_party")
    ];
  };

  cargoLock = {
    lockFile = root + "/Cargo.lock";
    outputHashes = {
      "hypr-slint-runtime-0.1.0" = "sha256-ZUbG7x10FNSXCOGjA+Q+bdtTflTSZ0XSVmdlB6PIjts=";
      "ksni-0.3.3" = "sha256-zYUT8op7aSSPq9lpwijSN9j9bsgbld/UUNvpJ1jBGTs=";
      "schema-tui-0.1.0" = "sha256-YbVTwxVyRJSSTyDERmhmaO+a8/AWQCiFSnW9bl9vzx0=";
    };
  };

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
    makeBinaryWrapper
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [ makeWrapper ];

  buildInputs = [
    oniguruma
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    bash
    alsa-lib
    pipewire
    fontconfig
    freetype
    libxkbcommon
    wayland
  ];

  cargoTestFlags = [
    "--workspace"
    "--no-fail-fast"
  ];

  doCheck = stdenv.hostPlatform.isLinux;

  preCheck = ''
    export HOME="$(mktemp -d)"
    export XDG_CONFIG_HOME="$HOME/.config"
    export XDG_DATA_HOME="$HOME/.local/share"
    export XDG_CACHE_HOME="$HOME/.cache"
    export XDG_STATE_HOME="$HOME/.local/state"
    unset WAYLAND_DISPLAY DISPLAY
  '';

  postInstall = lib.optionalString stdenv.hostPlatform.isLinux ''
    install -Dm644 dist/voice-dictation.service $out/lib/systemd/user/voice-dictation.service
    substituteInPlace $out/lib/systemd/user/voice-dictation.service \
      --replace-fail "ExecStart=/usr/bin/voice-dictation" "ExecStart=$out/bin/voice-dictation"
    install -Dm755 scripts/download-parakeet-model.sh $out/share/voice-dictation/download-parakeet-model.sh
  '';

  postFixup =
    lib.optionalString stdenv.hostPlatform.isLinux ''
      patchelf --add-rpath ${lib.makeLibraryPath linuxRuntimeLibraries} $out/bin/voice-dictation
      wrapProgramShell $out/share/voice-dictation/download-parakeet-model.sh \
        --prefix PATH : ${lib.makeBinPath scriptTools}
    ''
    + ''
      wrapProgramBinary $out/bin/voice-dictation ${lib.escapeShellArgs wrapperArgs}
    '';

  meta = {
    description = "Offline voice dictation that types into the focused app, with Parakeet speech recognition run locally through ONNX Runtime";
    homepage = "https://github.com/MasonRhodesDev/wayland-voice-dictation";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "voice-dictation";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
}
