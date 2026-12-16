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
  patchelf,
}: let
  sysInterpreter =
    if stdenv.hostPlatform.isAarch64
    then "/lib/ld-linux-aarch64.so.1"
    else "/lib64/ld-linux-x86-64.so.2";
  workspaceToml = lib.importTOML ./Cargo.toml;
  crateToml = lib.importTOML ./crates/yip/Cargo.toml;
in
  rustPlatform.buildRustPackage {
    pname = "yip";
    inherit (workspaceToml.workspace.package) version;

    src = ./.;

    cargoLock = {
      lockFile = ./Cargo.lock;
      outputHashes = {
        "mtpng-0.4.1" = "sha256-Bgty5Ul4T/3eDgqpsaQSZP/B15RWPObts0yeYTQoS3w=";
        "wl-clipboard-rs-0.9.3" = "sha256-wnGIv2wzeGs1L19xxTrQnNhrbDC5FgtPWjk1HgfRQm8=";
      };
    };

    nativeBuildInputs = [
      pkg-config
      installShellFiles
      # ffmpeg-sys-the-third runs bindgen
      rustPlatform.bindgenHook
      patchelf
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

    # wgpu turns on wayland-sys's dlopen, so the overlay tests load libwayland by name
    preCheck = ''
      export LD_LIBRARY_PATH=${lib.makeLibraryPath [wayland]}
    '';

    buildFeatures = ["ffmpeg-static"];
    # the features only exist on the yip package
    cargoBuildFlags = ["-p" "yip"];

    postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
      installShellCompletion --cmd yip \
        --bash <($out/bin/yip completions bash) \
        --zsh <($out/bin/yip completions zsh) \
        --fish <($out/bin/yip completions fish)
    '';

    # runs off any distro. after postInstall, whose completion probe needs the
    # unpatched binary
    postFixup = ''
      patchelf --set-interpreter ${sysInterpreter} --remove-rpath $out/bin/yip
    '';

    meta = {
      inherit (crateToml.package) description;
      license = lib.licenses.gpl3Only;
      platforms = lib.platforms.linux;
      mainProgram = "yip";
    };
  }
