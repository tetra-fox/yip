{
  description = "yip - fast gpu-accelerated screen capture utility";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    fenix,
  }: let
    systems = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    forAllSystems = f:
      nixpkgs.lib.genAttrs systems (
        system:
          f {
            inherit system;
            pkgs = nixpkgs.legacyPackages.${system};
          }
      );

    # ffmpeg built as static archives, linked into the portable release
    # binary so users don't need a system ffmpeg. only the encoders the
    # recording path names get enabled (see src/rec/encoder.rs): libx265
    # (software hevc, the always-present fallback) and nvenc, which is
    # dlopen'd at runtime so it adds no hard NEEDED. vaapi is off for now:
    # it would add a hard NEEDED libva.so, so a box without vaapi couldn't
    # even start the binary. enabling it needs a static libva too, follow-up.
    ffmpegStatic = pkgs:
      (pkgs.ffmpeg.override {
        withX265 = true;
        withNvcodec = true;
        withVaapi = false;
      })
      .overrideAttrs (old: {
        configureFlags =
          (old.configureFlags or [])
          ++ ["--enable-static" "--pkg-config-flags=--static"];
        dontDisableStatic = true;
      });
  in {
    packages = forAllSystems (
      {
        pkgs,
        system,
      }: {
        default = self.packages.${system}.yip;
        # the only build: static ffmpeg linked in, ELF interpreter reset to
        # the distro-standard path so the binary runs off the nix store.
        yip = pkgs.callPackage ./package.nix {
          ffmpeg = ffmpegStatic pkgs;
        };
      }
    );

    devShells = forAllSystems (
      {
        pkgs,
        system,
      }: let
        rustToolchain = fenix.packages.${system}.stable.defaultToolchain;
      in {
        default = pkgs.mkShell {
          # dev builds link ffmpeg dynamically (fast, cached from the binary
          # cache), so pull build inputs from a plain-ffmpeg instance. using
          # the release package here would force a from-source static ffmpeg
          # build just to enter the shell.
          inputsFrom = [(pkgs.callPackage ./package.nix {})];
          packages = [
            rustToolchain
            pkgs.rust-analyzer
            pkgs.samply
            pkgs.hyperfine
            pkgs.just
          ];
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
            with pkgs; [
              wayland
              libxkbcommon
              libgbm
              libdrm
              zlib
              vulkan-loader
              libGL
              ffmpeg
              pipewire
            ]
          );
        };
      }
    );

    overlays.default = final: _prev: {
      yip = final.callPackage ./package.nix {};
    };

    formatter = forAllSystems ({pkgs, ...}: pkgs.nixfmt-rfc-style);
  };
}
