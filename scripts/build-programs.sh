#!/usr/bin/env bash
# Builds every on-chain program in `programs/`, one at a time, into programs/target/deploy.
#
# Each program is built on its own because building the whole workspace in one cargo run
# unifies dependency features across programs, which changes the router's bytes. Built
# this way, the router matches what `solana-verify build` produces for it.
#
# Usage: scripts/build-programs.sh [program …]   (default: every workspace member)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/programs"

# Prefer the toolchain kept for this repo (see docs/DEVNET.md), if installed.
TOOLS="${PIPELINE_TOOLS:-$HOME/.local/share/pipeline-tools}"
if [ -x "$TOOLS/bin/cargo-build-sbf" ]; then
  PATH="$TOOLS/bin:$PATH"
fi
# Programs are deployed as sBPF v3, which needs cargo-build-sbf 4.4 or later. Older
# versions build sBPF v0 without complaint, so refuse them here.
sbf_version="$(cargo build-sbf --version | head -n 1 | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1)"
sbf_major="${sbf_version%%.*}"
sbf_minor="$(echo "$sbf_version" | cut -d. -f2)"
if [ "$sbf_major" -lt 4 ] || { [ "$sbf_major" -eq 4 ] && [ "$sbf_minor" -lt 4 ]; }; then
  echo "cargo-build-sbf $sbf_version builds sBPF v0; install 4.4 or later:" >&2
  echo "  cargo install cargo-build-sbf --version 4.6.0 --locked" >&2
  exit 1
fi

if [ "$#" -gt 0 ]; then
  programs=("$@")
else
  programs=()
  while IFS= read -r name; do
    programs+=("$name")
  done < <(python3 -c 'import tomllib; print("\n".join(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["members"]))')
fi

for program in "${programs[@]}"; do
  echo "== $program"
  cargo build-sbf --manifest-path "$program/Cargo.toml"
done

# Test-only programs with their own workspace (not members above), built when present and
# no programs were named. They write to their own target/deploy.
if [ "$#" -eq 0 ]; then
  for program in test-quote-reads-input-vault test-review2-target; do
    if [ -f "$program/Cargo.toml" ]; then
      echo "== $program (standalone test program)"
      cargo build-sbf --manifest-path "$program/Cargo.toml"
    fi
  done
fi
