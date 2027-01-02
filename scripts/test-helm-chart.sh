#!/bin/sh
# Lint, render and validate charts/pass-broker.
#
# Needs helm and kubeconform. Set KUBECONFORM to another kubeconform binary.
set -eu

chart="$(cd "$(dirname "$0")/../charts/pass-broker" && pwd)"
kubeconform="${KUBECONFORM:-kubeconform}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

render() {
  helm template pb "$chart" --namespace pass-broker "$@"
}

for values in "$chart"/ci/*.yaml; do
  name="$(basename "$values" .yaml)"
  helm lint --strict "$chart" -f "$values" >/dev/null || fail "helm lint $name"
  render -f "$values" > "$work/$name.yaml" || fail "helm template $name"
  for version in 1.30.0 1.34.0; do
    # ESO CRDs are not in the Kubernetes schemas; only that kind is skipped.
    "$kubeconform" -strict -summary -kubernetes-version "$version" \
      -skip ClusterSecretStore "$work/$name.yaml" \
      || fail "kubeconform $name on Kubernetes $version"
  done
done

# Settings that must stay in the default rendering.
default="$work/default-values.yaml"
for expected in \
  'name: PROTON_PASS_LISTEN_ADDR' \
  'value: "0.0.0.0:8080"' \
  'name: PROTON_PASS_AUTH_TOKEN_FILE' \
  'readOnlyRootFilesystem: true' \
  'runAsNonRoot: true' \
  'allowPrivilegeEscalation: false' \
  'automountServiceAccountToken: false' \
  'medium: Memory' \
  'defaultMode: 0400' \
  'kind: PodDisruptionBudget' \
  'kind: NetworkPolicy' \
  'topologyKey: kubernetes.io/hostname' \
  'nodeTaintsPolicy: Honor' \
  'unhealthyPodEvictionPolicy: AlwaysAllow' \
  'maxSurge: 1' \
  'command: ["/usr/local/bin/proton-pass-broker", "healthcheck", "--live"]' \
  'command: ["/usr/local/bin/proton-pass-broker", "healthcheck"]'; do
  grep -qF -- "$expected" "$default" || fail "default rendering lacks: $expected"
done
grep -q 'kind: ClusterSecretStore' "$default" \
  && fail "default rendering must not create a ClusterSecretStore"
grep -qF 'value: "[::]:9443"' "$work/custom-values.yaml" \
  || fail "IPv6 listen address must use brackets"
grep -qF 'kind: ClusterSecretStore' "$work/custom-values.yaml" \
  || fail "custom rendering lacks the ClusterSecretStore"
# --from-file keeps a trailing newline; Go's HTTP client rejects it in a header.
grep -qF 'index .auth \"bearer-token\" | trim' "$work/custom-values.yaml" \
  || fail "ESO Authorization header must trim the token"
grep -qF 'maxSurge: 0' "$work/custom-values.yaml" \
  || fail "required anti-affinity must roll out without a surge pod"

# Renderings that must fail with a specific message.
must_fail() {
  label="$1"
  expected="$2"
  shift 2
  if render "$@" >/dev/null 2>"$work/error"; then
    fail "rendering must fail: $label"
  elif ! grep -qF -- "$expected" "$work/error"; then
    fail "rendering failed for another reason: $label: $(head -n 1 "$work/error")"
  fi
}
must_fail "no image" "Set image.tag or image.digest" \
  --set agentToken.existingSecret=a --set auth.existingSecret=b
must_fail "no agent token Secret" "Set agentToken.existingSecret" \
  --set image.tag=x --set auth.existingSecret=b
must_fail "no client auth Secret" "Set auth.existingSecret" \
  --set image.tag=x --set agentToken.existingSecret=a
set -- --set image.tag=x --set agentToken.existingSecret=a --set auth.existingSecret=b
must_fail "grace period below drain and logout" "terminationGracePeriodSeconds must be" \
  "$@" --set terminationGracePeriodSeconds=30
must_fail "unknown value" "additional properties 'unknownKey' not allowed" \
  "$@" --set unknownKey=1
must_fail "malformed digest" "/image/digest" "$@" --set image.digest=sha256:abc
must_fail "probe timeout below the client timeout" "/probes/readiness/timeoutSeconds" \
  "$@" --set probes.readiness.timeoutSeconds=5
must_fail "backoff above the broker limit" "/broker/loginBackoffMaxSeconds" \
  "$@" --set broker.loginBackoffMaxSeconds=86401
must_fail "backoff start above its maximum" "loginBackoffSeconds must not exceed" \
  "$@" --set broker.loginBackoffSeconds=600

if [ "$failures" -ne 0 ]; then
  echo "$failures chart check(s) failed" >&2
  exit 1
fi
echo "Helm chart checks passed"
