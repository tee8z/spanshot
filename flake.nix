{
  description = "tracing-compact-tree development and mutation testing shells";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/c555305170f8bdcc9d420912c04cdf3d6d61d08c";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/3634862b2b099c01fad1fad1be7896458f22a279";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, rust-overlay, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forSystems = nixpkgs.lib.genAttrs systems;
      packagesFor = system: import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
    in {
      devShells = forSystems (system:
        let
          pkgs = packagesFor system;
          rust = pkgs.rust-bin.stable."1.98.1".minimal.override {
            extensions = [ "clippy" "rustfmt" "rust-src" ];
          };
        in {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rust
              stdenv.cc
              pkg-config
              just
              cargo-mutants
              cargo-nextest
            ];
            shellHook = ''
              echo "tracing-compact-tree dev shell: run 'just check'."
            '';
          };
        });
    };
}
