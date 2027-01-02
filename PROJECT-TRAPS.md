# Project traps

- CONSTRAINT: Never purge `<session_dir>/.session` merely because `pass-cli test`
  and a subsequent `login` fail. A transient DNS or connection outage makes
  `test` fail while `login` correctly returns `Already authenticated`; deleting
  the still-valid session then converts a network blip into a forced re-login.
  Purge only after pass-cli explicitly reports local AEAD/session-decryption
  corruption, and retain the transient-network regression test
  (`broker/src/main.rs`).
- CONSTRAINT: Validate the broker against the exact pinned pass-cli command
  surface, not only `pass-cli --version`. Pass CLI 2.2 removed the former `test`
  command, so an image could pass identity checks while every broker healthcheck
  remained unhealthy. Use the authenticated `info --output json` probe and keep
  `info --help` in the image-runtime CI check (`broker/src/main.rs`,
  `.github/workflows/container.yml`).
- CONSTRAINT: Keep `PROTON_PASS_SESSION_DIR` as the normal parent root when
  calling `proton-pass-broker scoped`; pass the generated child only through
  `--session-dir`. The Infra role previously passed the isolated child through
  the environment for direct `pass-cli` calls. Reusing that invocation selects
  the wrong parent and must fail closed. Never remove either session to work
  around validation (`broker/src/scoped.rs`, Infra `roles/native-ai/tasks/pass-scope.yml`).
- CONSTRAINT: Bound metadata delivery with nonblocking writes inside the same
  scoped deadline. A timeout around Tokio stdout does not stop its blocking
  write task, so runtime shutdown can hang after the CLI was reaped. The real
  CLI regression keeps a pipe reader open without draining it; preserve that
  test (`broker/src/scoped.rs`, `broker/tests/scoped.rs`).
- CONSTRAINT: Keep `--locked` when building pinned Pass 2.4.2. Its source
  commit `7ae51e52818bca8df905988e4b149d43d31d4c83` omits SDK workspace members
  still present in its committed lockfile. Cargo therefore requests pruning
  even without dependency upgrades. Apply only the reviewed commit-keyed patch
  with exact before/after hashes; never regenerate dependencies in the shipping
  build (`Dockerfile`, `upstream-lock-patches`, `scripts/apply-upstream-lock-patch.sh`).
- CONSTRAINT: Keep the generic upstream normalization in
  `scripts/apply-upstream-lock-patch.sh`. Upstream Pass `Cargo.toml` (2.5.0 to
  2.8.1) lists `pass-uniffi-bindgen` in `default-members` but the directory
  is gone, so `cargo build --locked` fails with "listed in default-members but
  is not a member". The script drops missing default members, lets cargo prune
  the lockfile, and fails if either diff ADDS a line (a version bump). Never
  relax that guard. No image was published after 2.4.2-2 until this was fixed.
  Renovate failures were this, not dependency bumps (`Dockerfile`,
  `.github/workflows/container.yml`).
  The generic step now also narrows the Pass 2.4.2 bullet above: it runs the
  unlocked `cargo metadata` only after `cargo metadata --locked` fails, and
  only behind the deletion-only guard (`git diff --numstat` must report zero
  added lines for Cargo.toml and Cargo.lock; any changed line counts as
  added). Never relax that guard, the strict `default-members` parser, or the
  removed-line check; `scripts/test-apply-upstream-lock-patch.sh` covers them.
- CONSTRAINT: Test lockfile pruning with a non-path package. Cargo accepts a
  lockfile with stale path-only `[[package]]` entries under `--locked`, so a
  path-only fixture never exercises the pruning path. The regression test
  replaces crates.io with a local directory source for that reason
  (`scripts/test-apply-upstream-lock-patch.sh`).
- CONSTRAINT: A merge, push or tag made with `GITHUB_TOKEN` starts no other
  workflow (only `workflow_dispatch` and `repository_dispatch` do), and a PR
  opened with it gets no `pull_request` checks. The `Upstream release` flow
  therefore dispatches `container.yml` on the PR branch for the gates, and on
  main with `release=true` after its own merge. Never replace these
  dispatches with a push or tag (`.github/workflows/upstream-release.yml`).
- CONSTRAINT: Never create a release tag before the image exists. Only the
  `release` job of `container.yml` creates the tag, after publish and
  attestation. A published `<version>` image is never rebuilt: a re-run reuses
  it only when its revision label equals the commit, else it fails
  (`.github/workflows/container.yml`, `scripts/release-notes.sh`).
- CONSTRAINT: Keep `PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS=true` in the
  Helm chart and never relax the default `0o077` check for it. Kubernetes
  Secret volumes with `fsGroup` mount files as `0440` even with
  `defaultMode: 0400`, and without `fsGroup` UID 1001 cannot read the
  root-owned file. The opt-in admits only group read; group write, group
  execute and other access stay rejected (`broker/src/main.rs`
  `check_private_file`, `charts/pass-broker/templates/deployment.yaml`).
- CONSTRAINT: Label every Secret that an ESO webhook store references with
  `external-secrets.io/type: webhook`. ESO v3.0.0 hard-codes
  `EnforceLabels = true` in the webhook provider, so an unlabelled bearer-token
  Secret fails every sync before any request reaches the broker
  (`providers/v1/webhook/webhook.go` in ESO, `charts/pass-broker/README.md`).
- CONSTRAINT: Keep `| trim` on the token in the ESO webhook `Authorization`
  header template. `kubectl create secret --from-file` keeps a trailing
  newline, ESO copies the Secret value into the header unchanged, and
  Go's `net/http` then refuses to send the request (`invalid header field
  value`), so no request reaches the broker. The broker trims its own token
  file, which hides the fault in broker-side tests
  (`charts/pass-broker/templates/clustersecretstore.yaml`).
- CONSTRAINT: Acquire the command gate before detaching `/v1/resolve`. A
  disconnected request then leaves the queue without running its lookup.
  hyper drops the request future when the client disconnects; a lookup that
  started a session recovery then kills its `pass-cli login` child and never
  records the failure, so every client retry (ESO `timeout`) starts a new
  login and the backoff never engages. Regression test:
  `client_disconnect_does_not_cancel_session_recovery_or_its_backoff`
  (`broker/src/main.rs`, `broker/tests/network.rs`).
- CONSTRAINT: Wake the background session check when a request records a
  failed login. Kubernetes sends no Service traffic to unready pods, so
  relying on a new request or the regular session check can leave all
  replicas unready long after the login backoff expires
  (`broker/src/main.rs`, `broker/tests/network.rs`).
