# Non-flake entry point. Builds with your nixpkgs (from NIX_PATH by default) and a
# Rust toolchain from fenix, pinned in flake.lock, so the Rust version doesn't
# depend on which channel you're on:
#
#   nix-build
#   import ./. { inherit pkgs; }
let
  fetchLocked =
    name:
    let
      locked = (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.${name}.locked;
    in
    fetchTarball {
      url = "https://github.com/${locked.owner}/${locked.repo}/archive/${locked.rev}.tar.gz";
      sha256 = locked.narHash;
    };
in
{
  pkgs ? import <nixpkgs> { },
  fenix ? import (fetchLocked "fenix") { inherit pkgs; },
}:

let
  toolchain = fenix.stable.minimalToolchain;
in
pkgs.callPackage ./nix/package.nix {
  rustPlatform = pkgs.makeRustPlatform {
    cargo = toolchain;
    rustc = toolchain;
  };
}
