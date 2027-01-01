# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# pbpd and pbp, built with crane.
_: {
  perSystem =
    {
      pkgs,
      lib,
      craneLib,
      ...
    }:
    let
      commonArgs = {
        pname = "play-by-play";
        inherit ((lib.importTOML ../Cargo.toml).workspace.package) version;
        src = lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions [
            ../Cargo.toml
            ../Cargo.lock
            # Tests check them.
            ../contrib/play-by-play.toml
            ../docs/openapi.json
            (craneLib.fileset.commonCargoSources ../crates)
          ];
        };
        strictDeps = true;
        # Looking books up needs the system's certificates to start.
        nativeCheckInputs = [ pkgs.cacert ];
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
    in
    {
      packages = rec {
        play-by-play = craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            meta = {
              description = "Audiobook and ebook server that keeps one place in both";
              homepage = "https://github.com/red-oxide/play-by-play";
              license = lib.licenses.agpl3Only;
              mainProgram = "pbpd";
              platforms = lib.platforms.linux;
            };
          }
        );
        default = play-by-play;
      };

      checks.clippy = craneLib.cargoClippy (
        commonArgs
        // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
        }
      );
    };
}
