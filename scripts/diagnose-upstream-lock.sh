#!/usr/bin/env bash
# Diagnose a pinned source build. Never use the generated lockfile in an image.
# Runs the same normalization as the Dockerfile, then prints the real diff of
# Cargo.toml and Cargo.lock, also when the normalization rejects the change.
set -euo pipefail

rust_image="$(sed -n 's/^ARG RUST_BUILD_IMAGE=//p' Dockerfile)"
pass_commit="$(sed -n 's/^ARG PROTON_PASS_COMMIT=//p' Dockerfile)"
[[ "$rust_image" =~ ^rust:([0-9]+\.){2}[0-9]+-[a-z0-9.-]+(@sha256:[0-9a-f]{64})?$ ]]
[[ "$pass_commit" =~ ^[0-9a-f]{40}$ ]]

docker run --rm \
  --volume "$PWD/scripts/apply-upstream-lock-patch.sh:/apply-upstream-lock-patch.sh:ro" \
  --volume "$PWD/upstream-lock-patches:/upstream-lock-patches:ro" \
  "$rust_image" /bin/sh -eu -c '
  mkdir /diagnostic
  cd /diagnostic
  git init -q
  git remote add origin https://github.com/protonpass/pass-cli.git
  git fetch --depth 1 origin "$1"
  git checkout --detach "$1"
  test "$(git rev-parse HEAD)" = "$1"
  status=0
  /bin/sh /apply-upstream-lock-patch.sh "$1" || status=$?
  echo "normalization exit status: $status"
  git status --short
  git diff --stat -- Cargo.toml Cargo.lock
  git diff -- Cargo.toml Cargo.lock
  exit "$status"
' diagnostic "$pass_commit"
