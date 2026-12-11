# pass-broker Helm chart

Runs `proton-pass-broker` as a Deployment with several replicas. External
Secrets Operator (ESO) reads Proton Pass fields through the broker's
authenticated HTTP endpoint.

## How it works

- Each pod logs in with the same Proton Pass agent token and keeps its own
  session in a memory-backed `emptyDir`. Pods share no state.
- The broker listens on TCP only with `PROTON_PASS_LISTEN_ADDR` and
  `PROTON_PASS_AUTH_TOKEN_FILE`. Every TCP request needs
  `Authorization: Bearer <token>`. A missing or unusable token file stops the
  broker at start; a token file that becomes unusable later denies every
  request with `503`.
- Probes run `proton-pass-broker healthcheck` over the local Unix socket.
  Liveness (`--live`) checks only the process. Readiness also requires a valid
  Proton session, so a pod without a session leaves the Service.
- On termination the pod leaves the Service (`preStop` sleep), finishes open
  requests for up to 15 s, and logs out of its own Proton session for up to
  15 s. Other pods keep their sessions.
- A failed login backs off exponentially (5 s doubling to 300 s, 20% jitter),
  so many replicas do not retry together.

## Requirements

- Kubernetes 1.30 or later (native `preStop` sleep action). Set
  `preStopSleepSeconds: 0` for older clusters.
- A broker image with the TCP listener. Releases up to `2.8.1-2` do not have
  it. Set `image.tag` or `image.digest`.
- ESO 1.x with the `external-secrets.io/v1` API for the optional store.

## Install

Create both Secrets first. Never put the tokens in values files.

```bash
kubectl create namespace pass-broker
kubectl -n pass-broker create secret generic pass-broker-agent-token \
  --from-file=token=./agent-token
# One or two lines; each token has at least 32 characters.
openssl rand -hex 32 > ./client-token
kubectl -n pass-broker create secret generic pass-broker-auth \
  --from-file=token=./client-token

helm install pass-broker ./charts/pass-broker -n pass-broker \
  --set image.tag=<broker version> \
  --set agentToken.existingSecret=pass-broker-agent-token \
  --set auth.existingSecret=pass-broker-auth
```

## External Secrets Operator

ESO needs the client token in a Secret with the label
`external-secrets.io/type: webhook`. ESO v1.3.2 rejects an unlabelled Secret.

```bash
kubectl -n external-secrets create secret generic pass-broker-client \
  --from-file=token=./client-token
kubectl -n external-secrets label secret pass-broker-client \
  external-secrets.io/type=webhook
```

Enable the store with `externalSecrets.clusterSecretStore.enabled=true`, or
apply this equivalent manifest:

```yaml
apiVersion: external-secrets.io/v1
kind: ClusterSecretStore
metadata:
  name: proton-pass
spec:
  provider:
    webhook:
      url: "http://pass-broker.pass-broker.svc:8080/v1/resolve"
      method: POST
      timeout: 30s
      headers:
        Content-Type: application/json
        Authorization: 'Bearer {{ index .auth "token" }}'
      body: '{"reference":{{ .remoteRef.key | toJson }},"reason":{{ printf "%s %s" "External Secrets Operator sync for namespace" .remoteRef.namespace | toJson }}}'
      result:
        jsonPath: $.value
      secrets:
        - name: auth
          secretRef:
            name: pass-broker-client
            namespace: external-secrets
            key: token
---
apiVersion: external-secrets.io/v1
kind: ExternalSecret
metadata:
  name: karakeep
  namespace: apps
spec:
  refreshInterval: 1h
  secretStoreRef:
    kind: ClusterSecretStore
    name: proton-pass
  target:
    name: karakeep
  data:
    - secretKey: NEXTAUTH_SECRET
      remoteRef:
        key: proton://docker-secrets/karakeep/NEXTAUTH_SECRET
```

ESO fills the body template without URL encoding, so `proton://` references
pass unchanged. `toJson` keeps the body valid JSON for every key. Use
`conditions` to limit the namespaces that may use the store: every allowed
namespace can read every item that the agent token can read.

## Security notes

- Traffic between ESO and the broker is plain HTTP inside the cluster. The
  NetworkPolicy admits only the ESO pods by default. Use a service mesh with
  mTLS if the cluster network is not trusted.
- On TCP the bearer token protects every path, including `/healthz`. The
  local Unix socket keeps its filesystem permissions as its boundary.
- Kubernetes mounts Secret files with mode `0440` when `fsGroup` is set. The
  chart therefore sets `PROTON_PASS_ALLOW_GROUP_READABLE_SECRETS=true`. Group
  write and any access for others stay forbidden.
- Rotate the client token without downtime: add the new token as a second
  line, update the ESO Secret, then remove the old line. The broker reads the
  file for each request.

## Known risks

These limits of Proton agent sessions are not verified:

- more than 10 concurrent sessions from one agent token;
- rate limits for login bursts, for example after a node failure;
- session lifetime (one community report says about 2 hours) and token expiry.

The broker checks its session every `broker.sessionCheckSeconds` and logs in
again when the session is gone. Watch the broker logs for login failures and
`suppressed` messages after a rollout.

## Values

See [`values.yaml`](values.yaml); [`values.schema.json`](values.schema.json)
rejects unknown keys. The chart fails to render without `image.tag` or
`image.digest`, `agentToken.existingSecret`, and `auth.existingSecret`.
