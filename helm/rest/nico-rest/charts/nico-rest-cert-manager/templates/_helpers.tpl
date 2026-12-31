{{- define "nico-rest-cert-manager.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-rest-cert-manager.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-cert-manager.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-cert-manager.labels" -}}
helm.sh/chart: {{ include "nico-rest-cert-manager.chart" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: nico-rest
app.kubernetes.io/name: nico-rest-cert-manager
app.kubernetes.io/component: cert-manager
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "nico-rest-cert-manager.selectorLabels" -}}
app: nico-rest-cert-manager
app.kubernetes.io/name: nico-rest-cert-manager
app.kubernetes.io/component: cert-manager
{{- end }}

{{/*
SANs for the HTTPS listener's self-issued certificate. Clients reach the
Service by both its short name and its namespace-qualified forms, so all of
them have to be present or hostname verification fails for the ones that are
not.
*/}}
{{- define "nico-rest-cert-manager.dnsNames" -}}
{{- if .Values.config.dnsNames -}}
{{- toYaml .Values.config.dnsNames -}}
{{- else -}}
{{- $namespace := include "nico-rest-cert-manager.namespace" . -}}
{{- toYaml (list
    "nico-rest-cert-manager"
    (printf "nico-rest-cert-manager.%s" $namespace)
    (printf "nico-rest-cert-manager.%s.svc" $namespace)
    (printf "nico-rest-cert-manager.%s.svc.cluster.local" $namespace)
    "localhost") -}}
{{- end -}}
{{- end -}}

{{- define "nico-rest-cert-manager.image" -}}
{{ .Values.global.image.repository }}/{{ .Values.image.name }}:{{ .Values.global.image.tag }}
{{- end }}

{{- define "nico-rest-cert-manager.allowedIdentities" -}}
{{- if .Values.authorization.allowedIdentities -}}
{{- toYaml .Values.authorization.allowedIdentities -}}
{{- else -}}
{{- toYaml (list (printf "spiffe://%s/%s/sa/nico-rest-site-manager" (default "nico.local" (.Values.global.spiffe | default dict).trustDomain) .Release.Namespace)) -}}
{{- end -}}
{{- end -}}

{{/*
GOMEMLIMIT value for the container's resources: 85 percent of limits.memory,
rounded down to whole MiB. Empty unless the limit is a whole number of Mi or
Gi, of at most nine digits, and the result is at least 1 MiB.
*/}}
{{- define "nico-rest-cert-manager.goMemLimit" -}}
{{- $limit := ((. | default dict).limits | default dict).memory | default "" | toString -}}
{{- if regexMatch "^[0-9]{1,9}(Mi|Gi)$" $limit -}}
{{- $mib := regexFind "^[0-9]+" $limit | atoi -}}
{{- if hasSuffix "Gi" $limit -}}
{{- $mib = mul $mib 1024 -}}
{{- end -}}
{{- $value := div (mul $mib 85) 100 -}}
{{- if gt $value 0 -}}
{{- printf "%dMiB" $value -}}
{{- end -}}
{{- end -}}
{{- end }}
