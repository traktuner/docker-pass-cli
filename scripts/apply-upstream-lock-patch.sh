#!/bin/sh
# Normalize the pinned upstream workspace so `cargo build --locked` works.
#
# Usage: apply-upstream-lock-patch.sh <40-hex upstream commit>
# Run it in the root of the clean upstream checkout.
#
# 1. A reviewed commit-keyed patch in $UPSTREAM_LOCK_PATCHES_DIR/<commit> wins
#    (default directory: /upstream-lock-patches).
# 2. Otherwise the generic path runs:
#    - A strict parser drops `default-members` entries whose
#      `<name>/Cargo.toml` does not exist. It rejects every layout that it
#      does not handle and leaves Cargo.toml untouched on rejection.
#    - Only when `cargo metadata --locked` fails, cargo prunes the lockfile.
#    - Cargo.toml and Cargo.lock may only LOSE lines. Any added or changed
#      line (a version bump, a new package) fails the build. Never relax this.
#    - No other file may change, and the result must pass
#      `cargo metadata --locked`.
set -eu

die() {
  echo "apply-upstream-lock-patch: $*" >&2
  exit 1
}

if [ "$#" -ne 1 ]; then
  die "expected exactly one argument: the 40-character upstream commit"
fi
commit=$1
case $commit in
  *[!0-9a-f]* | '') die "commit must be 40 lowercase hex characters" ;;
esac
if [ "${#commit}" -ne 40 ]; then
  die "commit must be 40 lowercase hex characters"
fi

patch_dir="${UPSTREAM_LOCK_PATCHES_DIR:-/upstream-lock-patches}/$commit"
if [ -d "$patch_dir" ]; then
  sha256sum --check "$patch_dir/before.sha256"
  git apply --check --whitespace=error-all "$patch_dir/Cargo.lock.patch"
  git apply --whitespace=error-all "$patch_dir/Cargo.lock.patch"
  test "$(git diff --name-only)" = Cargo.lock
  sha256sum --check "$patch_dir/after.sha256"
  exit 0
fi

git diff --quiet --no-ext-diff HEAD -- Cargo.toml Cargo.lock ||
  die "Cargo.toml or Cargo.lock differs from HEAD before normalization"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Member names are validated against [A-Za-z0-9._/-]+ before system() sees
# them, so no shell metacharacter can reach the shell.
if ! awk -v sq="'" '
  function fail(msg) {
    print "apply-upstream-lock-patch: " msg > "/dev/stderr"
    failed = 1
    exit 2
  }
  function plain_comment(text) {
    return index(text, "\"") == 0 && index(text, sq) == 0 &&
      index(text, "[") == 0 && index(text, "]") == 0
  }
  inblock {
    if ($0 ~ /^[ \t]*\][ \t]*$/) {
      inblock = 0
      if (kept == 0) fail("no default member would remain")
      print
      next
    }
    if ($0 ~ /^[ \t]*$/) { print; next }
    if ($0 ~ /^[ \t]*#/) {
      if (!plain_comment($0)) fail("unsupported comment in default-members: " $0)
      print
      next
    }
    if ($0 ~ /^[ \t]*"[A-Za-z0-9._\/-]+",?[ \t]*(#.*)?$/) {
      rest = $0
      sub(/^[ \t]*"[A-Za-z0-9._\/-]+",?[ \t]*/, "", rest)
      if (!plain_comment(rest)) fail("unsupported comment in default-members: " $0)
      name = $0
      sub(/^[ \t]*"/, "", name)
      sub(/".*$/, "", name)
      if (name !~ /^[A-Za-z0-9._\/-]+$/) fail("invalid default member: " $0)
      if (system("test -f \"" name "/Cargo.toml\"") != 0) {
        print "apply-upstream-lock-patch: dropped missing default member: " name > "/dev/stderr"
        next
      }
      kept++
      print
      next
    }
    fail("unsupported default-members line: " $0)
  }
  /^[ \t]*\[/ {
    table = ($0 ~ /^\[workspace\][ \t]*$/) ? "workspace" : "other"
  }
  index($0, "default-members") > 0 && $0 !~ /^[ \t]*#/ {
    if ($0 !~ /^default-members[ \t]*=[ \t]*\[[ \t]*$/) fail("unsupported default-members layout: " $0)
    if (table != "workspace") fail("default-members outside [workspace]: " $0)
    if (seen) fail("duplicate default-members")
    seen = 1
    inblock = 1
    print
    next
  }
  { print }
  END {
    if (failed) exit 2
    if (inblock) {
      print "apply-upstream-lock-patch: unterminated default-members" > "/dev/stderr"
      exit 2
    }
  }
' Cargo.toml > "$tmp/Cargo.toml"; then
  die "Cargo.toml left unchanged; manual review required"
fi
if ! cmp -s Cargo.toml "$tmp/Cargo.toml"; then
  cat "$tmp/Cargo.toml" > Cargo.toml
fi

# Every line removed from Cargo.toml must be a member entry whose
# directory is missing. No line may be added.
git diff --no-ext-diff --no-color -U0 -- Cargo.toml > "$tmp/toml.diff"
awk '
  /^@@/ { inhunk = 1; next }
  !inhunk { next }
  /^\+/ { print "apply-upstream-lock-patch: added Cargo.toml line: " $0 > "/dev/stderr"; bad = 1; next }
  /^-/ {
    if ($0 !~ /^-[ \t]*"[A-Za-z0-9._\/-]+",?[ \t]*(#.*)?$/) {
      print "apply-upstream-lock-patch: removed non-member line: " $0 > "/dev/stderr"
      bad = 1
      next
    }
    name = $0
    sub(/^-[ \t]*"/, "", name)
    sub(/".*$/, "", name)
    print name
    next
  }
  { print "apply-upstream-lock-patch: unexpected diff line: " $0 > "/dev/stderr"; bad = 1 }
  END { exit bad }
' "$tmp/toml.diff" > "$tmp/removed-members" ||
  die "Cargo.toml change is not a pure member removal"
while IFS= read -r name; do
  if [ -f "$name/Cargo.toml" ]; then
    die "removed existing default member: $name"
  fi
done < "$tmp/removed-members"

if cargo metadata --locked --format-version 1 > /dev/null; then
  echo "apply-upstream-lock-patch: Cargo.lock already matches the workspace" >&2
else
  echo "apply-upstream-lock-patch: pruning stale Cargo.lock entries" >&2
  cargo metadata --format-version 1 > /dev/null
fi

git status --porcelain=v1 --untracked-files=all > "$tmp/status"
awk '$0 != " M Cargo.toml" && $0 != " M Cargo.lock" { bad = 1 } END { exit bad }' \
  "$tmp/status" || {
  cat "$tmp/status" >&2
  die "normalization changed a file other than Cargo.toml or Cargo.lock"
}

git diff --numstat --no-ext-diff -- Cargo.toml Cargo.lock > "$tmp/numstat"
awk '$1 != "0" { bad = 1 } END { exit bad }' "$tmp/numstat" || {
  cat "$tmp/numstat" >&2
  die "normalization added or changed lines; manual review required"
}

cargo metadata --locked --format-version 1 > /dev/null
git diff --stat --no-ext-diff -- Cargo.toml Cargo.lock >&2
