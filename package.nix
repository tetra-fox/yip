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

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [pkg-config];
  buildInputs = [
    wayland
    libxkbcommon
    zlib
    libgbm
    libdrm
  ];

  meta = {
    description = "lightweight gpu-accelerated wayland screen capture";
    license = lib.licenses.gpl3Only;
    platforms = lib.platforms.linux;
    mainProgram = "awrf";
  };
}
