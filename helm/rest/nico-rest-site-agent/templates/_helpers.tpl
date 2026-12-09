{{- define "nico-rest-site-agent.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-rest-site-agent.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-site-agent.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-site-agent.labels" -}}
helm.sh/chart: {{ include "nico-rest-site-agent.chart" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: nico-rest
app.kubernetes.io/name: nico-rest-site-agent
app.kubernetes.io/component: site-agent
{{- end }}

{{- define "nico-rest-site-agent.selectorLabels" -}}
app: nico-rest-site-agent
app.kubernetes.io/name: nico-rest-site-agent
app.kubernetes.io/component: site-agent
{{- end }}

{{- define "nico-rest-site-agent.image" -}}
{{ .Values.global.image.repository }}/{{ .Values.image.name }}:{{ .Values.global.image.tag }}
{{- end }}

{{/*
The SPIFFE workload identity the bootstrap hook presents to Site Manager. The
trust domain default matches the one nico-rest-site-manager derives its
allowlist with, so the two agree without either chart seeing the other.
*/}}
{{- define "nico-rest-site-agent.bootstrapIdentity" -}}
{{- default (printf "spiffe://%s/%s/sa/%s-bootstrap" (default "nico.local" (.Values.global.spiffe | default dict).trustDomain) (include "nico-rest-site-agent.namespace" .) (include "nico-rest-site-agent.name" .)) .Values.bootstrap.clientCertificate.spiffeID -}}
{{- end -}}
