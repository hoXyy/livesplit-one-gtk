{
  description = "Linux desktop version of LiveSplit One using GTK4 and libadwaita";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      # default.nix does the actual work, so flake and non-flake builds are the same.
      build =
        pkgs:
        import ./. {
          inherit pkgs;
          fenix = fenix.packages.${pkgs.stdenv.hostPlatform.system};
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        livesplit-one-gtk = build pkgs;
        default = livesplit-one-gtk;
      });

      overlays.default = final: _prev: {
        livesplit-one-gtk = build final;
      };
    };
}
