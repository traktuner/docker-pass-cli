# docker-pass-cli

Minimal Unix-socket broker around the open-source
[Proton Pass CLI](https://github.com/protonpass/pass-cli). It is intended for
automation systems that must resolve scoped `pass://` or `proton://` references
without receiving the Proton Pass token or session.

The image contains two binaries:

- upstream `pass-cli`, built from a pinned commit with unchanged Rust source
  (see [Build](#build) for the workspace normalization);
- `proton-pass-broker`, a small Rust HTTP server listening on a Unix socket.

The SSH agent in `pass-cli` only implements the SSH agent protocol. This broker
is the separate interface for arbitrary Proton Pass item fields.

## Image

```text
ghcr.io/traktuner/docker-pass-cli:<pass-cli-version>-<broker-revision>
```

The image version follows Proton Pass CLI:

- `<version>-1`: first broker release for a Pass CLI version;
- `<version>-N`: later broker, dependency or build revision while Pass CLI
  remains unchanged;
- `<version>`: moving alias for the newest broker revision on that Pass CLI;
- `latest`: newest supported Pass CLI and broker combination.

The initial pilot release supports `linux/amd64`. An arm64 release will follow
after the pilot uses a native arm64 CI runner instead of compiling the Rust
workspace through QEMU. The runtime uses Chainguard's
`cgr.dev/chainguard/glibc-dynamic`, runs as `1001:0`, and contains no shell or
package manager.

## Configuration

| Variable | Default |
| --- | --- |
| `PROTON_PASS_SOCKET` | `/run/proton-pass/broker.sock` |
| `PROTON_PASS_SESSION_DIR` | `/var/lib/proton-pass/session` |
| `PROTON_PASS_TOKEN_FILE` | `/run/secrets/proton_pass_agent_token` |
| `PROTON_PASS_CLI` | `/usr/local/bin/pass-cli` |
| `PROTON_PASS_COMMAND_TIMEOUT_SECONDS` | `60` |
| `PROTON_PASS_SESSION_CHECK_SECONDS` | `300` (`0` disables periodic checks) |
| `PROTON_PASS_LISTEN_ADDR` | unset (no TCP listener) |
| `PROTON_PASS_AUTH_TOKEN_FILE` | unset |
| `PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS` | `false` |
| `PROTON_PASS_LOGOUT_ON_SHUTDOWN` | `false` |
| `PROTON_PASS_LOGIN_BACKOFF_SECONDS` | `0` (no backoff) |
| `PROTON_PASS_LOGIN_BACKOFF_MAX_SECONDS` | `300` |

The token file must contain only a scoped Proton Pass agent token and must not
be accessible by group or others (`0400` or `0600`).
`PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS=true` also accepts group read
(`0440`), as Kubernetes Secret volumes with `fsGroup` use it.

The broker stops on `SIGTERM` or `SIGINT`. It finishes open requests for up to
15 seconds. With `PROTON_PASS_LOGOUT_ON_SHUTDOWN=true` it then logs out of its
session. The broker authenticates at startup even with periodic checks disabled.
A login backoff delays the next login after a failed session recovery.
During the delay, periodic checks can still detect a usable session. If the
session is still unusable when the delay expires, the broker retries in the
background. The delay doubles from `PROTON_PASS_LOGIN_BACKOFF_SECONDS` up to
the maximum and is shortened by up to 20% jitter. The maximum must be at least
the initial delay.

## API

By default the broker listens only on its Unix socket. The same API is
available on TCP when you set both `PROTON_PASS_LISTEN_ADDR` (for example
`0.0.0.0:8080`) and `PROTON_PASS_AUTH_TOKEN_FILE`. Every TCP request then
needs `Authorization: Bearer <token>`. The file holds one or more tokens, one
per line, each at least 32 characters. The broker refuses to start the TCP
listener without a usable file, and denies every TCP request when the file
becomes unusable later. It reads the file for each request, so a rotation
needs no restart.

```http
POST /v1/resolve
Content-Type: application/json

{
  "reference": "proton://VAULT_NAME/ITEM_TITLE/FIELD",
  "reason": "Semaphore deploy karakeep on slvpdocker01"
}
```

Response:

```json
{"value":"resolved-secret"}
```

### Reference formats

| Scheme | Form | Resolution |
| --- | --- | --- |
| `proton://` | `proton://VAULT_NAME/ITEM_TITLE/FIELD` | pass-cli resolves the names at runtime (`--vault-name/--item-title/--field`). Recommended. |
| `pass://` | `pass://SHARE_ID/ITEM_ID/FIELD` | Forwarded as a positional URI. Legacy. |

Prefer `proton://`: vault names and item titles are stable across sessions,
while Share IDs are keyset-bound and differ between the user session and an
agent session, and change when the agent token is rotated. Vault names and item
titles used in a reference must be unique within their scope and contain no
whitespace or `/` (the reference is split on `/`).

Health:

```http
GET /healthz
```

The built-in Docker healthcheck client is:

```bash
proton-pass-broker healthcheck
```

`proton-pass-broker healthcheck --live` checks only that the broker answers
(`GET /livez`), not the Proton session. Both use the Unix socket.

## Isolated native scope verification

Trusted provisioning controllers can run the current native token scope checks
inside this existing image:

```bash
proton-pass-broker scoped \
  --session-dir /var/lib/proton-pass/session/infra-native-pass-scope-GENERATED \
  -- share list --output json
```

`PROTON_PASS_SESSION_DIR` remains the **normal parent session root**. Supply the
isolated directory through `--session-dir`. Never replace the parent environment
variable with the isolated directory for this command.

The command accepts only these exact argument lists:

- `info`
- `login`
- `share list --output json`
- `item list --vault-name t3-agents --output json`
- `logout --force`

The root and generated direct child must be owned by the executing UID with
mode `0700`. Paths must be canonical. The child name must start with
`infra-native-pass-scope-`. Existing child contents must not contain symlinks,
hardlinked files, foreign owners, or special files. These checks prevent mistaken
session selection. They do not sandbox malicious writers with the same UID.

Set `PROTON_PASS_AGENT_REASON` for every call. Supply the candidate token through
`PROTON_PASS_PERSONAL_ACCESS_TOKEN` only for `login`. The executor clears the
child environment and forwards that token only to the login child. It never
reads the normal broker token file or invokes automatic session recovery.

The internal deadline defaults to 60 seconds. Set
`PROTON_PASS_COMMAND_TIMEOUT_SECONDS` to an integer from 1 through 60 to shorten
it. After a deadline or output error, the executor signals its own child process
group and waits up to five additional seconds to reap the CLI process. Exit
`124` means that the deadline expired and termination was confirmed. Other
failures exit `1`. A process stuck in uninterruptible kernel sleep can prevent
confirmation; the executor reports failure and retains the session.

Metadata output is capped at 1 MiB. Its delivery uses nonblocking writes within
the same deadline. A failed delivery can leave partial metadata in stdout;
consumers must reject output after any nonzero exit. Authentication output and
all CLI stderr are discarded. Failed commands print only generic errors. The command never removes
session data. The controller must require successful inspection and logout
before it removes only its own generated directory.

`serve`, `healthcheck`, and the Unix-socket API keep their existing behavior.
This command adds no service, socket, dependency, or host namespace operation.

## Compose example

```yaml
services:
  proton-pass:
    image: ghcr.io/traktuner/docker-pass-cli:latest
    user: "1001:0"
    read_only: true
    cap_drop: [ALL]
    security_opt:
      - no-new-privileges:true
    environment:
      PROTON_PASS_SESSION_DIR: /var/lib/proton-pass/session
      PROTON_PASS_KEY_PROVIDER: fs
      PROTON_PASS_TOKEN_FILE: /run/secrets/proton_pass_agent_token
      PROTON_PASS_SOCKET: /run/proton-pass/broker.sock
    volumes:
      - ./proton-pass/session:/var/lib/proton-pass/session
      - ./proton-pass/run:/run/proton-pass
      - ./proton-pass/agent-token:/run/secrets/proton_pass_agent_token:ro
    tmpfs:
      - /tmp:size=16m,mode=1777
    healthcheck:
      test: ["CMD", "/usr/local/bin/proton-pass-broker", "healthcheck"]
      interval: 30s
      timeout: 10s
      retries: 3
```

No TCP port, Docker socket, token, or session directory should be shared with
the consuming automation container. Share only `/run/proton-pass`.

## Kubernetes

The Helm chart in [`charts/pass-broker`](charts/pass-broker/README.md) runs
several replicas across nodes. Each pod keeps its own in-memory session from
the same agent token. External Secrets Operator reads secrets through the
authenticated TCP endpoint with its webhook provider.

## Agent setup

Create an audited agent with viewer access to the required item:

```bash
pass-cli agent create semaphore-infra --expiration 3m
pass-cli agent access grant semaphore-infra \
  --vault-name docker-secrets \
  --item-title karakeep \
  --role viewer
pass-cli agent renew semaphore-infra --expiration 3m
```

Use the renewed token. With `proton://` references no Share ID handling is
required: pass-cli resolves the vault name and item title against whatever
session is active, so the same reference works for the user session and the
agent session, and survives token rotation.

Legacy `pass://` references are keyset-bound: for an item-scoped grant, logging
in as the agent and running `pass-cli share list --output json` shows that
Proton creates a direct Item share with its own Share ID, and the reference must
use that agent Item share ID plus the unchanged Item ID, not the user's original
vault Share ID. This is exactly the fragility `proton://` avoids.

## Security properties

- Fixed `pass-cli` argument list per reference scheme; requests cannot execute
  arbitrary commands. Each reference is validated, then mapped to either
  `item view <pass-uri>` or `item view --vault-name … --item-title … --field …`.
- No secret cache.
- HTTP/API errors are generic. Child-process stderr is logged broker-side for
  diagnostics (expired token, undecryptable session, network) but never the
  secret value, which is read from stdout and is never logged.
- Request, reference, output, reason, and timeout limits.
- Agent reason is required for every read.
- CLI calls are serialized.
- Session and Proton connectivity are checked every five minutes through
  `pass-cli info --output json` and recreated from the scoped token when needed.
- A stale or undecryptable local session is purged only when pass-cli reports
  explicit local corruption (for example an AEAD/session-decryption error) or
  explicit server-side invalidation, then rebuilt from the token automatically.
  Transient DNS, connection, and timeout failures preserve the existing session
  instead of turning an outage into a forced re-login.
- The token is supplied only through `PROTON_PASS_PERSONAL_ACCESS_TOKEN` to the
  short-lived login child process and is never logged.

## Build

```bash
cargo test
docker build -t ghcr.io/traktuner/docker-pass-cli:dev .
```

The build compiles the configured Proton Pass CLI release from its exact
release-tag commit with `cargo build --locked`. The Rust source is not
changed. Upstream sometimes ships a workspace that Cargo refuses with
`--locked`: Pass 2.5.0 to 2.8.1 list the removed `pass-uniffi-bindgen` in
`default-members`, and Pass 2.4.2 keeps removed SDK members in its lockfile.
`scripts/apply-upstream-lock-patch.sh` therefore normalizes the workspace
before the build:

- It removes `default-members` entries whose directory upstream no longer
  ships from `Cargo.toml`, and their orphaned packages and feature edges
  from `Cargo.lock`.
- It never adds or changes a dependency version, source or checksum. Any
  added or changed line in either file fails the build.
- It rejects every `default-members` layout that it does not parse, and it
  requires that the result passes `cargo metadata --locked`.

A reviewed commit-keyed patch in `upstream-lock-patches/<commit>` takes
precedence over the generic step and checks exact SHA-256 hashes before and
after. Only Pass 2.4.2 has one.

## Releasing

Every release is a GitHub Release whose tag equals the broker version in
`Cargo.toml`. The `Container` workflow creates the tag and the release only
after the image was built, tested, scanned, pushed and attested. Its `guard`
job checks the version and classifies the run:

- It requires the broker version `<upstream>-<N>`, and `<upstream>` equal to
  `PROTON_PASS_VERSION` in the `Dockerfile`. A pushed tag must equal the
  broker version.
- `release`: a tag push, or a main push whose broker version has no tag yet.
  It publishes `<version>`, and moves `<upstream>` and `latest` only when no
  higher version tag exists.
- `edge`: a main push whose broker version is already tagged. Build and test
  only.
- `preview`: pull requests and manual runs. Build and test only.

A re-run of a release reuses the image that is already published from the
same commit. It fails if that version was published from another commit.

Release paths:

1. **New Proton Pass CLI release (automatic).** The daily `Upstream release`
   workflow prepares `<upstream>-1` on branch `deps/proton-pass-<version>`,
   runs the `Container` gates on it and opens a pull request. Green gates:
   the workflow merges the PR and starts the release on main. A red gate
   leaves a draft PR and a failed run.
2. **Dependency or broker patch release.** Run the `Upstream release`
   workflow manually with `patch_release` checked. It raises
   `<upstream>-N` to `<upstream>-(N+1)` and follows the same PR flow.
   Renovate PRs only change dependencies; they do not release. A broker
   change merged by hand with a raised version releases on its main push.
3. **Manual tag.** Push tag `<broker version>` on the commit to release. The
   same checks apply. Prefer paths 1 and 2, so the tag never exists before
   the image.

The old flow pushed each tag before its build. The builds for `2.4.2-1` and
`2.5.0-1` to `2.8.1-1` failed, so these tags have no image. Tags before this
flow have no GitHub Release. Keep all of them; never move or reuse a tag.
The first release after them needs a new broker version (for example
`2.8.1-2`).

### Staying alive

GitHub disables scheduled workflows of a public repository after 60 days
without repository activity. The weekly `Keepalive` workflow enables every
workflow again through the API and fails when `Upstream release` has not run
successfully on schedule for more than three days. `Upstream release` enables
`Keepalive` on each run, so each one revives the other. GitHub does not
document whether an enable call resets the 60-day counter. Merged Renovate and
Proton Pass update PRs are the real activity; Renovate also opens a monthly
lock file maintenance PR. If both workflows are ever disabled, enable them in
the Actions tab (or `gh workflow enable keepalive.yml`).
