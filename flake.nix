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
  in {
    packages = forAllSystems (
      {
        pkgs,
        system,
      }: {
        default = self.packages.${system}.yip;
        yip = pkgs.callPackage ./package.nix {};
      }
    );

    devShells = forAllSystems (
      {
        pkgs,
        system,
      }: let
        rustToolchain = fenix.packages.${system}.combine [
          fenix.packages.${system}.stable.defaultToolchain
          fenix.packages.${system}.targets.x86_64-unknown-linux-musl.stable.rust-std
        ];
      in {
        default = pkgs.mkShell {
          inputsFrom = [self.packages.${system}.yip];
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
