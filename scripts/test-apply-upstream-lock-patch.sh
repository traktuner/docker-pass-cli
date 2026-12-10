#!/bin/sh
# Regression tests for scripts/apply-upstream-lock-patch.sh.
# Synthetic path-only Cargo workspaces in a temp directory; no network.
# Usage: sh scripts/test-apply-upstream-lock-patch.sh
# Set TEST_SHELL to choose the shell that runs the script (default: sh).
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
script="$script_dir/apply-upstream-lock-patch.sh"
shell=${TEST_SHELL:-sh}
commit=0123456789abcdef0123456789abcdef01234567

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

export CARGO_NET_OFFLINE=true
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
# Point the patch directory at an empty location unless a test sets it.
export UPSTREAM_LOCK_PATCHES_DIR="$root/no-patches"

failures=0
case_no=0

pass() { echo "ok   - $1"; }
fail() {
  echo "FAIL - $1" >&2
  failures=$((failures + 1))
}

new_crate() {
  mkdir -p "$1/src"
  printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' \
    "$1" > "$1/Cargo.toml"
  : > "$1/src/lib.rs"
}

# A local directory source replaces crates.io, so the workspace can lock a
# non-path package without network access. Cargo ignores stale path-only
# lock entries under --locked, so pass-gone needs this dependency to make
# the lock really stale.
mkdir -p "$root/vendor/helper/src"
printf '[package]\nname = "helper"\nversion = "0.1.0"\nedition = "2021"\n' \
  > "$root/vendor/helper/Cargo.toml"
: > "$root/vendor/helper/src/lib.rs"
printf '{"files":{},"package":null}' > "$root/vendor/helper/.cargo-checksum.json"

# Create a workspace with pass, pass-cli, pass-db and pass-gone, lock it,
# then copy $root/input to Cargo.toml. Arguments: gone-dir (drop),
# lock (full: lock includes pass-gone and helper; lean: it does not).
workspace() {
  case_no=$((case_no + 1))
  ws="$root/case-$case_no"
  mkdir "$ws"
  cd "$ws"
  git init -q
  mkdir .cargo
  printf '[source.crates-io]\nreplace-with = "vendored"\n\n[source.vendored]\ndirectory = "%s"\n' \
    "$root/vendor" > .cargo/config.toml
  new_crate pass
  new_crate pass-cli
  new_crate pass-db
  new_crate pass-gone
  printf '[dependencies]\nhelper = "0.1"\n' >> pass-gone/Cargo.toml
  printf '[workspace]\nmembers = ["pass", "pass-*"]\nresolver = "2"\n' > Cargo.toml
  if [ "$2" = lean ]; then
    rm -r pass-gone
  fi
  cargo generate-lockfile --quiet
  if [ "$1" = drop ] && [ -d pass-gone ]; then
    rm -r pass-gone
  fi
  cp "$root/input" Cargo.toml
  git add -A
  git -c user.name=test -c user.email=test@example.invalid commit -q -m fixture
  cp Cargo.toml "$root/expected-toml"
  cp Cargo.lock "$root/expected-lock"
}

run_script() {
  set +e
  (cd "$ws" && "$shell" "$script" "$@") > "$root/out" 2>&1
  status=$?
  set -e
}

unchanged() {
  cmp -s "$ws/Cargo.toml" "$root/expected-toml" &&
    cmp -s "$ws/Cargo.lock" "$root/expected-lock"
}

expect_reject() {
  run_script "$commit"
  if [ "$status" -eq 1 ] && unchanged && [ ! -e "$ws/PWNED" ] && [ ! -e PWNED ] &&
    grep -q "Cargo.toml left unchanged" "$root/out"; then
    pass "$1 (exit $status)"
  else
    cat "$root/out" >&2
    fail "$1 (exit $status, files or PWNED changed?)"
  fi
}

locked_ok() {
  (cd "$ws" && cargo metadata --locked --format-version 1 > /dev/null 2>&1)
}

default_toml() {
  cat <<'EOF'
[workspace]
members = ["pass", "pass-*"]
default-members = [
    "pass-cli",
    "pass-db",
    # a plain comment survives
    "pass-gone"
]
resolver = "2"
EOF
}

clean_toml() {
  cat <<'EOF'
[workspace]
members = ["pass", "pass-*"]
default-members = [
    "pass-cli",
    "pass-db",
]
resolver = "2"
EOF
}

# (a) missing default member plus stale lock.
default_toml > "$root/input"
workspace drop full
run_script "$commit"
if [ "$status" -eq 0 ] && locked_ok &&
  ! grep -q pass-gone "$ws/Cargo.toml" "$ws/Cargo.lock" &&
  ! grep -q "name = \"helper\"" "$ws/Cargo.lock" &&
  grep -q '# a plain comment survives' "$ws/Cargo.toml" &&
  [ "$(cd "$ws" && git diff --numstat -- Cargo.toml | cut -f1,2)" = "$(printf '0\t1')" ]; then
  pass "(a) missing member and stale lock (exit $status)"
else
  cat "$root/out" >&2
  fail "(a) missing member and stale lock (exit $status)"
fi

# (b) stale lock only; Cargo.toml is clean (the Pass 2.4.2 shape).
clean_toml > "$root/input"
workspace drop full
run_script "$commit"
if [ "$status" -eq 0 ] && locked_ok && cmp -s "$ws/Cargo.toml" "$root/expected-toml" &&
  ! grep -q "name = \"helper\"" "$ws/Cargo.lock" &&
  ! grep -q pass-gone "$ws/Cargo.lock"; then
  pass "(b) stale lock only (exit $status)"
else
  cat "$root/out" >&2
  fail "(b) stale lock only (exit $status)"
fi

# (c) missing default member; the lock is already clean.
default_toml > "$root/input"
workspace drop lean
run_script "$commit"
if [ "$status" -eq 0 ] && locked_ok && cmp -s "$ws/Cargo.lock" "$root/expected-lock" &&
  ! grep -q pass-gone "$ws/Cargo.toml"; then
  pass "(c) missing member, clean lock (exit $status)"
else
  cat "$root/out" >&2
  fail "(c) missing member, clean lock (exit $status)"
fi

# (d) nothing to fix.
clean_toml > "$root/input"
workspace drop lean
run_script "$commit"
if [ "$status" -eq 0 ] && unchanged; then
  pass "(d) nothing to fix (exit $status)"
else
  cat "$root/out" >&2
  fail "(d) nothing to fix (exit $status)"
fi

# Added-line guard: cargo would ADD the missing pass-db lock entry.
clean_toml > "$root/input"
workspace drop lean
awk '/^\[\[package\]\]$/ { blk = $0; getline; if ($0 == "name = \"pass-db\"") { skip = 1; next } print blk }
  skip && /^$/ { skip = 0; next } !skip { print }' Cargo.lock > Cargo.lock.tmp
mv Cargo.lock.tmp Cargo.lock
git -c user.name=test -c user.email=test@example.invalid commit -q -am "drop pass-db lock entry"
cp Cargo.lock "$root/expected-lock"
if grep -q '"pass-db"' Cargo.lock; then
  fail "fixture: pass-db lock entry still present"
fi
run_script "$commit"
if [ "$status" -ne 0 ] && grep -q 'added or changed lines' "$root/out"; then
  pass "added lock line is rejected (exit $status)"
else
  cat "$root/out" >&2
  fail "added lock line is rejected (exit $status)"
fi

# Hostile and unsupported default-members layouts.
printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = ["pass-gone", "pass-cli"]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "single-line array"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    "pass-gone"]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "member and ] on one line"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    # "pass-gone",\n    "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "quoted name in comment"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    "pass-gone", # see [x]\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "] in trailing comment"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    # see ]\n    "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "] in comment line"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-db",\n    "pass-*",\n    "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "glob entry"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    "$(touch PWNED)x",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "command substitution entry"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    "a`touch PWNED`",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "backtick entry"

printf "[workspace]\nmembers = [\"pass\", \"pass-*\"]\ndefault-members = [\n    \"pass-db\",\n    'pass-cli',\n    'pass-gone',\n]\nresolver = \"2\"\n" > "$root/input"
workspace drop full
expect_reject "single-quoted entries"

printf '[workspace]\nmembers = ["pass", "pass-*"]\n  default-members = [\n    "pass-cli",\n    "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "indented key"

printf 'workspace.default-members = [\n    "pass-cli",\n    "pass-gone",\n]\n[workspace]\nmembers = ["pass", "pass-*"]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "dotted key"

printf '[workspace]\nmembers = ["pass", "pass-*"]\nresolver = "2"\n[workspace.metadata]\ndefault-members = [\n    "pass-gone",\n    "pass-cli",\n]\n' > "$root/input"
workspace drop full
expect_reject "default-members outside [workspace]"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-cli",\n    "pass-gone",\n' > "$root/input"
workspace drop full
expect_reject "unterminated block"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "every default member missing"

printf '[workspace]\nmembers = ["pass", "pass-*"]\ndefault-members = [\n    "pass-db",\n    "pass-cli", "pass-gone",\n]\nresolver = "2"\n' > "$root/input"
workspace drop full
expect_reject "two entries on one line"

# Defense in depth: a parser that deletes a non-member line must be caught.
default_toml > "$root/input"
workspace drop full
awk '$0 == "  { print }" && !done { print "  /^resolver/ { next }"; done = 1 } { print }' \
  "$script" > "$root/broken-parser.sh"
if cmp -s "$script" "$root/broken-parser.sh"; then
  fail "fixture: parser mutation did not apply"
fi
(cd "$ws" && "$shell" "$root/broken-parser.sh" "$commit") > "$root/out" 2>&1 && status=0 || status=$?
if [ "$status" -ne 0 ] && grep -q 'removed non-member line' "$root/out"; then
  pass "removed non-member line is rejected (exit $status)"
else
  cat "$root/out" >&2
  fail "removed non-member line is rejected (exit $status)"
fi

# Defense in depth: a parser that deletes an existing member must be caught.
default_toml > "$root/input"
workspace drop full
sed 's|/Cargo.toml\\"") != 0) {|/Cargo.toml\\"") == 0) {|' "$script" > "$root/broken-test.sh"
if cmp -s "$script" "$root/broken-test.sh"; then
  fail "fixture: member-test mutation did not apply"
fi
(cd "$ws" && "$shell" "$root/broken-test.sh" "$commit") > "$root/out" 2>&1 && status=0 || status=$?
if [ "$status" -ne 0 ] && grep -q 'removed existing default member' "$root/out"; then
  pass "removed existing member is rejected (exit $status)"
else
  cat "$root/out" >&2
  fail "removed existing member is rejected (exit $status)"
fi

# Argument validation: each invalid argument list exits 1 before any work.
clean_toml > "$root/input"
workspace drop lean
for bad in "" "0123456789ABCDEF0123456789abcdef01234567" \
  "0123456789abcdef0123456789abcdef0123456" \
  "0123456789abcdef0123456789abcdef012345678" \
  "../../../../tmp/x" "0123456789abcdef0123456789abcdef0123456g"; do
  run_script "$bad"
  if [ "$status" -eq 1 ] && grep -q 'commit must be 40 lowercase hex' "$root/out"; then
    pass "invalid argument '$bad' (exit $status)"
  else
    cat "$root/out" >&2
    fail "invalid argument '$bad' (exit $status)"
  fi
done
run_script
if [ "$status" -eq 1 ] && grep -q 'exactly one argument' "$root/out"; then
  pass "no argument (exit $status)"
else
  fail "no argument (exit $status)"
fi
run_script "$commit" "$commit"
if [ "$status" -eq 1 ] && grep -q 'exactly one argument' "$root/out"; then
  pass "two arguments (exit $status)"
else
  fail "two arguments (exit $status)"
fi

# A commit-keyed patch directory wins over the generic path.
clean_toml > "$root/input"
workspace drop full
patches="$root/patches"
mkdir -p "$patches/$commit"
sha256sum Cargo.lock > "$patches/$commit/before.sha256"
cargo metadata --format-version 1 > /dev/null 2>&1
git diff -- Cargo.lock > "$patches/$commit/Cargo.lock.patch"
sha256sum Cargo.lock > "$patches/$commit/after.sha256"
git checkout -q -- Cargo.lock
UPSTREAM_LOCK_PATCHES_DIR=$patches
run_script "$commit"
UPSTREAM_LOCK_PATCHES_DIR="$root/no-patches"
if [ "$status" -eq 0 ] && locked_ok && ! grep -q 'pruning stale' "$root/out"; then
  pass "commit-keyed patch directory wins (exit $status)"
else
  cat "$root/out" >&2
  fail "commit-keyed patch directory wins (exit $status)"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures test(s) failed" >&2
  exit 1
fi
echo "all apply-upstream-lock-patch tests passed"
