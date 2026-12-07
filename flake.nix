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

    # x265 as a static archive alone, for the static ffmpeg below. nixpkgs
    # deletes the archive it builds and links numa, which has none. 8-bit
    # only, the depth the recorder feeds it (yuv420p): the 10 and 12-bit
    # builds are linked into the shared library alone, so the archive would
    # reference them without carrying them
    x265Static = pkgs:
      (pkgs.x265.override {
        numaSupport = false;
        multibitdepthSupport = false;
        cliSupport = false;
      })
      .overrideAttrs (old: {
        preConfigure = old.preConfigure + "cmakeFlagsArray+=(-DENABLE_SHARED=OFF)";
        postInstall = "";
      });

    # ffmpeg built as static archives, linked into the portable release
    # binary so users don't need a system ffmpeg. it starts from none of
    # nixpkgs' optional deps, whose own deps have no static archives, and
    # builds the libraries yip links (see Cargo.toml) with the encoders the
    # recording path names (see crates/yip-rec/src/encoder.rs): libx265 (software hevc,
    # the always-present fallback) and nvenc, which is dlopen'd at runtime so
    # it adds no hard NEEDED. aac and the mp4 muxer are ffmpeg's own. vaapi
    # stays off: it adds a hard NEEDED libva.so, so a box without vaapi
    # couldn't start the binary. TODO: enable it with a static libva
    ffmpegStatic = pkgs:
      (pkgs.ffmpeg.override {
        withHeadlessDeps = false;
        withSmallDeps = false;
        buildAvcodec = true;
        buildAvformat = true;
        buildAvutil = true;
        buildSwscale = true;
        withX265 = true;
        x265 = x265Static pkgs;
        withNvcodec = true;
        withNvenc = true;
      })
      .overrideAttrs (old: {
        configureFlags =
          (old.configureFlags or [])
          ++ ["--enable-static" "--pkg-config-flags=--static"];
        dontDisableStatic = true;
        # `make check` builds every ffmpeg tool, example and test program
        # whatever configure left out, so it can't link against these libraries
        doCheck = false;
      });
  in {
    packages = ci.lib.eachSystem ci.lib.linux (pkgs: {
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.yip;
      # the only build: static ffmpeg linked in, ELF interpreter reset to
      # the distro-standard path so the binary runs off the nix store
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
        # build just to enter the shell
        inputsFrom = [(pkgs.callPackage ./package.nix {rustPlatform = rustPlatform pkgs;})];
        packages = [
          (ci.lib.toolchain pkgs ./rust-toolchain.toml)
          pkgs.just
          pkgs.samply
          pkgs.hyperfine
          # reads hyperfine's json export in bench.sh
          pkgs.jq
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
