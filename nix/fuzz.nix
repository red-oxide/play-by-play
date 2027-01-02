# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# The shell `just fuzz` runs in: the toolchain pbpd is built with, cargo-fuzz, and
# ffmpeg to make the files it starts from.
_: {
  perSystem =
    { pkgs, rustToolchain, ... }:
    {
      devShells.fuzz = pkgs.mkShell {
        packages = [
          rustToolchain
          pkgs.cargo-fuzz
          pkgs.ffmpeg-headless
          pkgs.just
        ];
      };
    };
}
