#!/usr/bin/env bash
# Create or update the GitHub Release for an image that is already published.
# Called by the `release` job of .github/workflows/container.yml.
#
# Environment:
#   VERSION, UPSTREAM_VERSION, UPSTREAM_COMMIT  from the guard job
#   DIGEST                                      published image digest
#   LATEST                                      true: mark as latest release
#   GITHUB_SHA, GITHUB_REPOSITORY, GH_TOKEN     from GitHub Actions
#   DRY_RUN=1                                   print the notes only; no
#                                               GitHub write or generate call
# Needs the full git history and tags (checkout with fetch-depth: 0).
set -euo pipefail

image="ghcr.io/traktuner/docker-pass-cli"
: "${VERSION:?}" "${UPSTREAM_VERSION:?}" "${UPSTREAM_COMMIT:?}" "${DIGEST:?}"
: "${LATEST:?}" "${GITHUB_SHA:?}" "${GITHUB_REPOSITORY:?}"
dry_run="${DRY_RUN:-0}"
sha="${GITHUB_SHA}"

if [[ ! "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+-([1-9][0-9]*)$ ]]; then
  echo "Invalid broker version: ${VERSION}" >&2
  exit 1
fi
revision="${BASH_REMATCH[1]}"
if [[ "${VERSION%-*}" != "${UPSTREAM_VERSION}" ]]; then
  echo "Broker version ${VERSION} does not match Proton Pass CLI ${UPSTREAM_VERSION}" >&2
  exit 1
fi
if [[ ! "${DIGEST}" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo "Invalid image digest: ${DIGEST}" >&2
  exit 1
fi

remote_tag_commit() {
  git ls-remote --tags origin "refs/tags/$1" "refs/tags/$1^{}" |
    awk '$2 ~ /\^\{\}$/ { d = $1 } { p = $1 } END { print (d != "" ? d : p) }'
}
tagged="$(remote_tag_commit "${VERSION}")"
if [[ -n "${tagged}" && "${tagged}" != "${sha}" ]]; then
  echo "Tag ${VERSION} points at ${tagged}, not ${sha}" >&2
  exit 1
fi

# Previous release: the highest published release below VERSION. Without
# one, fall back to the nearest older version tag in the history.
gh release list --limit 1000 --json tagName,isDraft,isPrerelease \
  > "${RUNNER_TEMP:-/tmp}/releases.json"
existing="$(jq -r --arg v "${VERSION}" \
  '.[] | select(.tagName == $v) | if .isDraft then "draft" else "published" end' \
  "${RUNNER_TEMP:-/tmp}/releases.json")"
previous="$(jq -r '.[] | select(.isDraft | not) | select(.isPrerelease | not) | .tagName' \
  "${RUNNER_TEMP:-/tmp}/releases.json" |
  { grep -E '^[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$' || true; } |
  { printf '%s\n' "${VERSION}"; cat; } | sort -uV |
  awk -v v="${VERSION}" '$0 == v { print prev; exit } { prev = $0 }')"
previous_source="release"
if [[ -z "${previous}" ]]; then
  previous_source="tag"
  previous="$(git tag --merged "${sha}" --list '[0-9]*' |
    { grep -E '^[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$' || true; } |
    { printf '%s\n' "${VERSION}"; cat; } | sort -uV |
    awk -v v="${VERSION}" '$0 == v { print prev; exit } { prev = $0 }')"
fi

notes="${RUNNER_TEMP:-/tmp}/release-notes.md"
{
  echo "## docker-pass-cli ${VERSION}"
  echo
  echo "| | |"
  echo "| --- | --- |"
  echo "| Broker version | \`${VERSION}\` |"
  echo "| Proton Pass CLI | [${UPSTREAM_VERSION}](https://github.com/protonpass/pass-cli/releases/tag/${UPSTREAM_VERSION}), commit [\`${UPSTREAM_COMMIT:0:12}\`](https://github.com/protonpass/pass-cli/commit/${UPSTREAM_COMMIT}) |"
  echo "| Image | \`${image}:${VERSION}\` |"
  echo "| Digest | \`${image}@${DIGEST}\` |"
  echo "| Source commit | [\`${sha:0:12}\`](https://github.com/${GITHUB_REPOSITORY}/commit/${sha}) |"
  echo "| Platform | \`linux/amd64\` |"
  echo

  if [[ -n "${previous}" ]]; then
    previous_upstream="$(git show "${previous}:Dockerfile" 2>/dev/null |
      sed -n 's/^ARG PROTON_PASS_VERSION=//p' || true)"
    if [[ "${revision}" -gt 1 ]]; then
      echo "Patch release ${revision} for Proton Pass CLI ${UPSTREAM_VERSION}: the upstream CLI is unchanged."
      echo "This release ships broker, dependency or build changes."
    elif [[ -n "${previous_upstream}" && "${previous_upstream}" != "${UPSTREAM_VERSION}" ]]; then
      echo "Proton Pass CLI update: ${previous_upstream} → ${UPSTREAM_VERSION}."
    fi
    echo
    echo "Changes since ${previous_source} \`${previous}\`:" \
      "[compare](https://github.com/${GITHUB_REPOSITORY}/compare/${previous}...${sha})."
    echo

    lock_versions() {
      awk '/^\[\[package\]\]/ { name = "" }
        /^name = / { name = $3; gsub(/"/, "", name) }
        /^version = / && name != "" && name != "proton-pass-broker" {
          v = $3; gsub(/"/, "", v); print name, v }' | sort -u
    }
    { git show "${previous}:Cargo.lock" 2>/dev/null || true; } | lock_versions > "${RUNNER_TEMP:-/tmp}/lock-old"
    lock_versions < Cargo.lock > "${RUNNER_TEMP:-/tmp}/lock-new"
    deps="$(awk '
      FNR == NR { old[$1] = (old[$1] == "" ? $2 : old[$1] ", " $2); next }
      { new[$1] = (new[$1] == "" ? $2 : new[$1] ", " $2) }
      END {
        for (n in new) if (!(n in old)) print "| `" n "` | added | " new[n] " |"
          else if (old[n] != new[n]) print "| `" n "` | " old[n] " | " new[n] " |"
        for (n in old) if (!(n in new)) print "| `" n "` | " old[n] " | removed |"
      }' "${RUNNER_TEMP:-/tmp}/lock-old" "${RUNNER_TEMP:-/tmp}/lock-new" | sort)"
    if [[ -n "${deps}" ]]; then
      echo "### Broker dependency changes (Cargo.lock)"
      echo
      echo "| Crate | Before | After |"
      echo "| --- | --- | --- |"
      echo "${deps}"
      echo
    fi

    build_inputs() { grep -E '^(# syntax=|ARG [A-Z_]+=|FROM )' || true; }
    inputs="$(diff <({ git show "${previous}:Dockerfile" 2>/dev/null || true; } | build_inputs) \
      <(build_inputs < Dockerfile) | sed -n 's/^< /- /p; s/^> /+ /p' || true)"
    if [[ -n "${inputs}" ]]; then
      echo "### Build input changes (Dockerfile)"
      echo
      echo '```diff'
      echo "${inputs}"
      echo '```'
      echo
    fi
  fi

  echo "### Upgrade"
  echo
  echo '```sh'
  echo "docker pull ${image}:${VERSION}"
  echo '```'
  echo
  echo "Pin the digest for reproducible deployments: \`${image}@${DIGEST}\`."
  echo "Verify provenance: \`gh attestation verify oci://${image}@${DIGEST} --repo ${GITHUB_REPOSITORY}\`."
  echo
} > "${notes}"

if [[ "${dry_run}" == "1" ]]; then
  cat "${notes}"
  echo "DRY_RUN: previous=${previous:-none} existing=${existing:-none} tagged=${tagged:-none} latest=${LATEST}" >&2
  exit 0
fi

# GitHub's generated notes list the merged pull requests and contributors.
generate_args=(-X POST "repos/${GITHUB_REPOSITORY}/releases/generate-notes"
  -f "tag_name=${VERSION}" -f "target_commitish=${sha}")
if [[ -n "${previous}" ]]; then
  generate_args+=(-f "previous_tag_name=${previous}")
fi
gh api "${generate_args[@]}" --jq '.body' >> "${notes}"

if [[ -n "${existing}" ]]; then
  edit_args=(release edit "${VERSION}" --title "${VERSION}" --notes-file "${notes}")
  if [[ "${existing}" == "draft" ]]; then
    edit_args+=(--draft=false)
  fi
  gh "${edit_args[@]}"
else
  create_args=(release create "${VERSION}" --title "${VERSION}" --notes-file "${notes}")
  if [[ -n "${tagged}" ]]; then
    create_args+=(--verify-tag)
  else
    create_args+=(--target "${sha}")
  fi
  if [[ "${LATEST}" == "true" ]]; then
    create_args+=(--latest)
  else
    create_args+=(--latest=false)
  fi
  gh "${create_args[@]}"
fi

final="$(remote_tag_commit "${VERSION}")"
if [[ "${final}" != "${sha}" ]]; then
  echo "Tag ${VERSION} points at '${final}', expected ${sha}" >&2
  exit 1
fi
echo "Release ${VERSION}: https://github.com/${GITHUB_REPOSITORY}/releases/tag/${VERSION}"
