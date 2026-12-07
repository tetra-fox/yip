{
  description = "yip - fast gpu-accelerated screen capture utility";

  inputs.ci.url = "github:tetra-fox/ci";

  outputs = {
    self,
    ci,
  }: let
    # every build uses the toolchain of rust-toolchain.toml, since nixpkgs' rustc can be older
    # than the manifest's rust-version
    rustPlatform = pkgs: let
      toolchain = ci.lib.toolchain pkgs ./rust-toolchain.toml;
    in
      pkgs.makeRustPlatform {
        cargo = toolchain;
        rustc = toolchain;
      };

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
    packages = ci.lib.eachSystem ci.lib.linux (pkgs: {
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.yip;
      # the only build: static ffmpeg linked in, ELF interpreter reset to
      # the distro-standard path so the binary runs off the nix store.
      yip = pkgs.callPackage ./package.nix {
        ffmpeg = ffmpegStatic pkgs;
        rustPlatform = rustPlatform pkgs;
      };
    });

    devShells = ci.lib.eachSystem ci.lib.linux (pkgs: {
      default = pkgs.mkShell {
        # dev builds link ffmpeg dynamically (fast, cached from the binary
        # cache), so pull build inputs from a plain-ffmpeg instance. using
        # the release package here would force a from-source static ffmpeg
        # build just to enter the shell.
        inputsFrom = [(pkgs.callPackage ./package.nix {rustPlatform = rustPlatform pkgs;})];
        packages = [
          (ci.lib.toolchain pkgs ./rust-toolchain.toml)
          pkgs.just
          pkgs.samply
          pkgs.hyperfine
        ];

        # the mingw compiler builds the x86_64-pc-windows-gnu check of `just check-windows`
        env =
          ci.lib.mingw pkgs
          // {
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
      };
    });

    formatter = ci.formatter;
  };
}
