{{/*
Name, namespace and label helpers for Core component charts. Each takes the
consuming chart's root context, so .Chart, .Values and .Release are the caller's.
*/}}
{{- define "nico-helm-common.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-helm-common.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-helm-common.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Arguments: context (the chart root context), component (the
app.kubernetes.io/component value).
*/}}
{{- define "nico-helm-common.labels" -}}
helm.sh/chart: {{ include "nico-helm-common.chart" .context }}
app.kubernetes.io/managed-by: {{ .context.Release.Service }}
app.kubernetes.io/part-of: site-controller
{{ include "nico-helm-common.selectorLabels" . }}
{{- end -}}

{{/*
Arguments: context (the chart root context), component (the
app.kubernetes.io/component value).
*/}}
{{- define "nico-helm-common.selectorLabels" -}}
app.kubernetes.io/name: {{ include "nico-helm-common.name" .context }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}
