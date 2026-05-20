{
  lib,
  rustPlatform,
  pkg-config,
  wayland,
  libxkbcommon,
  zlib,
  libgbm,
  libdrm,
}:
rustPlatform.buildRustPackage {
  pname = "awrf";
  version = "0.1.0";

  src = ./.;

  cargoLock = {
    lockFile = ./Cargo.lock;
    outputHashes = {
      # tetra-fox/mtpng
      "mtpng-0.4.1" = "sha256-Bgty5Ul4T/3eDgqpsaQSZP/B15RWPObts0yeYTQoS3w=";
    };
  };

  nativeBuildInputs = [pkg-config];
  buildInputs = [
    wayland
    libxkbcommon
    zlib
    libgbm
    libdrm
  ];

  meta = {
    description = "fast gpu-accelerated screen capture utility";
    license = lib.licenses.gpl3Only;
    platforms = lib.platforms.linux;
    mainProgram = "awrf";
  };
}
