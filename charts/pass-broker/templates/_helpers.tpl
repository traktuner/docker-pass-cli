{{- define "pass-broker.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "pass-broker.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "pass-broker.selectorLabels" -}}
app.kubernetes.io/name: {{ include "pass-broker.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "pass-broker.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "pass-broker.selectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "pass-broker.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "pass-broker.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* Image reference. A digest wins over a tag; one of them is required. */}}
{{- define "pass-broker.image" -}}
{{- if .Values.image.digest }}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else if .Values.image.tag }}
{{- printf "%s:%s" .Values.image.repository .Values.image.tag }}
{{- else }}
{{- fail "Set image.tag or image.digest to a broker release with the TCP listener (PROTON_PASS_LISTEN_ADDR)." }}
{{- end }}
{{- end }}

{{/* In-cluster URL of the broker Service. */}}
{{- define "pass-broker.url" -}}
{{- printf "http://%s.%s.svc:%v" (include "pass-broker.fullname" .) .Release.Namespace .Values.service.port }}
{{- end }}

{{/* Socket address for PROTON_PASS_LISTEN_ADDR; IPv6 hosts need brackets. */}}
{{- define "pass-broker.listenAddr" -}}
{{- if contains ":" .Values.broker.listenHost }}
{{- printf "[%s]:%v" .Values.broker.listenHost .Values.broker.port }}
{{- else }}
{{- printf "%s:%v" .Values.broker.listenHost .Values.broker.port }}
{{- end }}
{{- end }}
