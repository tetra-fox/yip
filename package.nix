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
  # the binary runs off a normal distro, not the nix store, so its ELF
  # interpreter is reset to the distro-standard loader for the arch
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

    # link ffmpeg statically (via ffmpeg-the-third/static) so the binary
    # carries it instead of asking users to install one
    buildFeatures = ["ffmpeg-static"];
    # the bin's features only exist on the yip package, not the workspace root
    cargoBuildFlags = ["-p" "yip"];

    postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
      installShellCompletion --cmd yip \
        --bash <($out/bin/yip completions bash) \
        --zsh <($out/bin/yip completions zsh) \
        --fish <($out/bin/yip completions fish)
    '';

    # point the binary at the distro loader and drop the nix RUNPATH. ffmpeg
    # and x265 are static so they aren't NEEDED. the remaining NEEDED libs
    # (glibc, libstdc++, libgcc_s, pipewire, xkbcommon, gbm) resolve from the
    # system on any modern wayland desktop. runs after postInstall's completion probe,
    # which still needs the un-patched binary to execute in the build sandbox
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
