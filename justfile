# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

set dotenv-load := false

# Every input is a tack pin (.tack/pins.toml); nixpkgs only packages tack 1.0.x
tack := "nix run github:manic-systems/tack/v2.0.0 --"

# Cargo comes from the dev shell: used directly inside it (or with direnv), and
# through `nix develop` otherwise.
cargo := if env("IN_NIX_SHELL", "") == "" { "nix develop --command cargo" } else { "cargo" }

# List available recipes
default:
    @just --list

# Build everything
build:
    {{ cargo }} build --workspace

# Run the tests
test:
    {{ cargo }} test --workspace

# Lint with Clippy, warnings as errors (as CI does)
lint:
    {{ cargo }} clippy --workspace --all-targets -- -D warnings

# Rewrite docs/openapi.json from the API (a test fails when it is out of date)
openapi:
    UPDATE_OPENAPI=1 {{ cargo }} test -q -p pbpd --lib the_checked_in_description_is_current

# Check dependencies: advisories, licenses, duplicates and sources
deny:
    {{ cargo }} deny check

# Run the server, e.g. `just server my.toml`
server config="play-by-play.toml":
    {{ cargo }} run -p pbpd -- -c {{ config }}

# Run pbp, e.g. `just ctl -s ./control.sock status`
ctl *args:
    {{ cargo }} run -q -p pbpd --bin pbp -- {{ args }}

# Run the flake checks: the build and tests, the module in a VM, formatting and licensing
check:
    nix flake check

# Format Rust, Nix and the other configured files
fmt:
    nix fmt

# Check formatting without modifying files (the flake's treefmt check, run on a copy)
fmt-check:
    nix build --no-link ".#checks.$(nix eval --impure --raw --expr builtins.currentSystem).treefmt"

# Update every tack pin (.tack/pins.toml)
update:
    {{ tack }} update

# Update specific pins, e.g. `just update-input nixpkgs`
update-input +inputs:
    {{ tack }} update {{ inputs }}

# Everything CI checks
verify: fmt-check lint test deny check
