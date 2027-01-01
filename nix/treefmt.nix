# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# Languages devfmt formats beyond its defaults (Nix, shell, just, TOML,
# Markdown, JSON, YAML).
_: {
  perSystem.treefmt.devfmt.rust.enable = true;
}
