{
  description = "yip - fast gpu-accelerated screen capture utility";

  inputs.devkit.url = "github:tetra-fox/devkit";

  outputs = {
    self,
    devkit,
  }: let
    # nixpkgs' rustc can be older than rust-version
    rustPlatform = pkgs: let
      toolchain = devkit.lib.toolchain pkgs ./rust-toolchain.toml;
    in
      pkgs.makeRustPlatform {
        cargo = toolchain;
        rustc = toolchain;
      };

    # nixpkgs deletes the static archive and links numa, which has none. the
    # 10 and 12-bit builds only exist in the shared library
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

    # none of nixpkgs' optional deps, whose own deps have no static archives.
    # nvenc is dlopen'd at runtime. vaapi would add a hard NEEDED on libva
    # TODO: enable vaapi with a static libva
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
        # `make check` builds the tools configure left out
        doCheck = false;
      });
  in {
    packages = devkit.lib.eachSystem devkit.lib.linux (pkgs: {
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.yip;
      yip = pkgs.callPackage ./package.nix {
        ffmpeg = ffmpegStatic pkgs;
        rustPlatform = rustPlatform pkgs;
      };
      yip-portable = pkgs.callPackage ./portable.nix {
        inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) yip;
      };
    });

    devShells = devkit.lib.eachSystem devkit.lib.linux (pkgs: {
      default = pkgs.mkShell {
        # the plain ffmpeg, so entering the shell doesn't build the static one
        inputsFrom = [(pkgs.callPackage ./package.nix {rustPlatform = rustPlatform pkgs;})];
        packages = [
          (devkit.lib.toolchain pkgs ./rust-toolchain.toml)
          pkgs.just
          pkgs.samply
          pkgs.hyperfine
          pkgs.jq
        ];

        env =
          devkit.lib.mingw pkgs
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

    formatter = devkit.formatter;
  };
}
