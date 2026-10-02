{
  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";

  outputs = {nixpkgs, ...}: let
    inherit (nixpkgs) lib;

    forEachSystem = fn: lib.genAttrs lib.systems.flakeExposed (system: fn system nixpkgs.legacyPackages.${system});
  in {
    formatter = forEachSystem (_: pkgs: let
      rustfmt' = pkgs.rustfmt.override {asNightly = true;};
    in
      pkgs.writeShellApplication {
        name = "fmt";
        runtimeInputs = builtins.attrValues {
          inherit (pkgs) alejandra fd cargo dioxus-cli;
          inherit rustfmt';
        };
        text = ''
          fd "$@" -t f -e nix -X alejandra -q '{}'
          dx fmt
          cargo fmt --all
        '';
      });

    devShells = forEachSystem (system: pkgs: let
      rustfmt' = pkgs.rustfmt.override {asNightly = true;};
    in {
      default = pkgs.mkShell {
        nativeBuildInputs = builtins.attrValues {
          inherit (pkgs) rustc cargo clippy python3 pkg-config fontconfig;
          inherit rustfmt';
        };
        env.LD_LIBRARY_PATH = lib.makeLibraryPath (with pkgs; [wayland vulkan-loader libglvnd]);
      };
    });
  };
}
