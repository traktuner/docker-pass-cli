#!/bin/sh
# Lint, render and validate charts/pass-broker.
#
# Needs Helm, kubeconform and curl. Set KUBECONFORM to another kubeconform binary.
set -eu

chart="$(cd "$(dirname "$0")/../charts/pass-broker" && pwd)"
kubeconform="${KUBECONFORM:-kubeconform}"
# renovate: datasource=github-releases depName=external-secrets/external-secrets
eso_version=v3.0.0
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

# Convert the versioned upstream CRD's v1 OpenAPI schema with Helm's YAML parser.
mkdir -p "$work/schema-chart/templates" "$work/schemas"
printf 'apiVersion: v2\nname: eso-schema\nversion: 0.1.0\n' > "$work/schema-chart/Chart.yaml"
curl --fail --silent --show-error --location --retry 2 \
  "https://raw.githubusercontent.com/external-secrets/external-secrets/$eso_version/config/crds/bases/external-secrets.io_clustersecretstores.yaml" \
  --output "$work/schema-chart/clustersecretstore.yaml"
cat > "$work/schema-chart/templates/schema.yaml" <<'EOF'
{{- $crd := .Files.Get "clustersecretstore.yaml" | fromYaml }}
{{- range $crd.spec.versions }}
{{- if eq .name "v1" }}
{{ .schema.openAPIV3Schema | toJson }}
{{- end }}
{{- end }}
EOF
helm template "$work/schema-chart" > "$work/schema.yaml"
sed '1,2d' "$work/schema.yaml" > "$work/schemas/clustersecretstore_v1.json"
test -s "$work/schemas/clustersecretstore_v1.json"

for values in "$chart"/ci/*.yaml; do
  name="$(basename "$values" .yaml)"
  helm lint --strict "$chart" -f "$values" >/dev/null || fail "helm lint $name"
  render -f "$values" > "$work/$name.yaml" || fail "helm template $name"
  for version in 1.30.0 1.34.0 1.37.2 1.38.0; do
    "$kubeconform" -strict -summary -kubernetes-version "$version" \
      -schema-location default \
      -schema-location "$work/schemas/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
      "$work/$name.yaml" \
      || fail "kubeconform $name on Kubernetes $version"
  done
done

# Prove the ESO schema rejects an invalid webhook field in the rendered store.
sed 's/^      timeout: .*/      timeout: true/' "$work/custom-values.yaml" > "$work/invalid-store.yaml"
if "$kubeconform" -strict -kubernetes-version 1.38.0 \
  -schema-location default \
  -schema-location "$work/schemas/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
  "$work/invalid-store.yaml" > "$work/schema-error" 2>&1; then
  fail "ESO schema must reject a non-string webhook timeout"
elif ! grep -qE 'ClusterSecretStore .*timeout' "$work/schema-error"; then
  fail "invalid store failed for another reason: $(head -n 1 "$work/schema-error")"
fi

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
must_fail "store without namespace conditions" "Set externalSecrets.clusterSecretStore.conditions" \
  "$@" --set externalSecrets.clusterSecretStore.enabled=true
must_fail "empty namespace selector" "An empty namespaceSelector matches all namespaces" \
  "$@" --set externalSecrets.clusterSecretStore.enabled=true \
  --set-json 'externalSecrets.clusterSecretStore.conditions=[{"namespaceSelector":{}}]'
if render "$@" --set externalSecrets.clusterSecretStore.enabled=true \
  --set externalSecrets.clusterSecretStore.allowAllNamespaces=true > "$work/unrestricted.yaml"; then
  grep -q '^kind: ClusterSecretStore$' "$work/unrestricted.yaml" \
    || fail "explicitly unrestricted rendering lacks the ClusterSecretStore"
  if grep -q '^  conditions:' "$work/unrestricted.yaml"; then
    fail "explicitly unrestricted store must omit namespace conditions"
  fi
else
  fail "rendering must allow an explicitly unrestricted store"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures chart check(s) failed" >&2
  exit 1
fi
echo "Helm chart checks passed"
