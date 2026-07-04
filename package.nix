{
  lib,
  rustPlatform,
  pkg-config,
  installShellFiles,
  stdenv,
  wayland,
  libxkbcommon,
  zlib,
  libgbm,
  libdrm,
  ffmpeg,
  pipewire,
}:
rustPlatform.buildRustPackage {
  pname = "yip";
  version = "0.1.0";

  src = ./.;

  cargoLock = {
    lockFile = ./Cargo.lock;
    outputHashes = {
      # tetra-fox/mtpng
      "mtpng-0.4.1" = "sha256-Bgty5Ul4T/3eDgqpsaQSZP/B15RWPObts0yeYTQoS3w=";
      # upstream EPIPE fix ahead of the next release, see Cargo.toml
      "wl-clipboard-rs-0.9.3" = "sha256-wnGIv2wzeGs1L19xxTrQnNhrbDC5FgtPWjk1HgfRQm8=";
    };
  };

  nativeBuildInputs = [
    pkg-config
    installShellFiles
    # ffmpeg-sys-the-third generates its bindings with bindgen at build
    # time, which needs libclang plus nix-aware include paths
    rustPlatform.bindgenHook
  ];
  buildInputs = [
    wayland
    libxkbcommon
    zlib
    libgbm
    libdrm
    ffmpeg
    pipewire
  ];

  postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    installShellCompletion --cmd yip \
      --bash <($out/bin/yip --completions bash) \
      --zsh <($out/bin/yip --completions zsh) \
      --fish <($out/bin/yip --completions fish)
  '';

  meta = {
    description = "fast gpu-accelerated screen capture utility";
    license = lib.licenses.gpl3Only;
    platforms = lib.platforms.linux;
    mainProgram = "yip";
  };
}
