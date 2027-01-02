# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

_: {
  perSystem =
    {
      pkgs,
      config,
      craneLib,
      ...
    }:
    {
      devShells.default = craneLib.devShell {
        packages = [
          config.treefmt.build.wrapper
          pkgs.cargo-deny
          pkgs.cargo-tarpaulin
          pkgs.just
          pkgs.reuse
        ];
      };

      formatter = config.treefmt.build.wrapper;
    };
}
