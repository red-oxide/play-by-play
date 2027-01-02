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
            ../crates/pbpd/tests/files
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

      checks = {
        clippy = craneLib.cargoClippy (
          commonArgs
          // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
          }
        );
      }
      // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Line coverage, as `just coverage` measures it, which has to stay at 90% or
        # more. The instrumented build shares nothing with the others.
        coverage = craneLib.cargoTarpaulin (
          commonArgs
          // {
            cargoArtifacts = null;
            doInstallCargoArtifacts = false;
            # The code as written, not as optimized away.
            CARGO_PROFILE = "dev";
            cargoExtraArgs = "--locked --workspace";
            cargoTarpaulinExtraArgs = "--engine llvm --fail-under 90 --skip-clean --out xml --output-dir $out";
            # Tarpaulin runs the tests in the build phase.
            nativeBuildInputs = [ pkgs.cacert ];
          }
        );
      };
    };
}
