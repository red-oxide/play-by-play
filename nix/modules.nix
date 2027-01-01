# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# Exports the NixOS module with this flake's package as its default. The module
# itself lives in ../modules because devfmt loads every file in this directory
# as a flake-parts module.
{ self, lib, ... }:
let
  play-by-play =
    { pkgs, ... }:
    {
      imports = [ ../modules/nixos.nix ];
      services.play-by-play.package =
        lib.mkDefault
          self.packages.${pkgs.stdenv.hostPlatform.system}.play-by-play;
    };
in
{
  flake.nixosModules = {
    inherit play-by-play;
    default = play-by-play;
  };
}
