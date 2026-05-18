{
  description = "tinysnap - lightweight gpu-accelerated wayland screen capture";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system: f { pkgs = nixpkgs.legacyPackages.${system}; }
        );
    in
    {
      packages = forAllSystems (
        { pkgs }:
        {
          default = self.packages.${pkgs.system}.tinysnap;
          tinysnap = pkgs.callPackage ./package.nix { };
        }
      );

      devShells = forAllSystems (
        { pkgs }:
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${pkgs.system}.tinysnap ];
            packages = with pkgs; [
              rust-analyzer
              clippy
              rustfmt
              samply
              hyperfine
              just
            ];
            # winit + wgpu transitively dlopen these at runtime, mkShell's
            # buildInputs only cover build-time linkage
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
              with pkgs;
              [
                wayland
                libxkbcommon
                vulkan-loader
                libGL
              ]
            );
          };
        }
      );

      overlays.default = final: _prev: {
        tinysnap = final.callPackage ./package.nix { };
      };

      formatter = forAllSystems ({ pkgs }: pkgs.nixfmt-rfc-style);
    };
}
