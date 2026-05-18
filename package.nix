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
  pname = "tinysnap";
  version = "0.1.0";

  src = ./.;

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [ pkg-config ];
  # wayland-sys needs libwayland-client; libxkbcommon comes in via enigo's
  # wayland feature; libz-sys (transitive via mtpng) needs zlib at link +
  # runtime; gbm (for dmabuf capture) needs libgbm + libdrm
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
    mainProgram = "tinysnap";
  };
}
