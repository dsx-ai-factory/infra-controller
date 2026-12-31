{{/*
Expand the name of the chart.
*/}}
{{- define "nico-otelcol.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "nico-otelcol.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- /* DPF names the helm release <dpu-cluster>-<dpu-service>-<hash>; */}}
{{- /* use it verbatim so resource names stay short and don't get a   */}}
{{- /* redundant chart-name suffix appended.                          */}}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "nico-otelcol.serviceHost" -}}
{{- $name := .name -}}
{{- $namespace := "dpf-operator-system" -}}
{{- if dig "multiClusterSupport" false .context.Values.AsMap -}}
{{- $namespace = dig "dpf" "dpuService" "namespace" "" .context.Values.AsMap | default .context.Release.Namespace -}}
{{- else -}}
{{- $name = printf "carbide-dpf-cluster-%s" $name -}}
{{- if gt (len $name) 63 -}}
{{- fail (printf "legacy service name %q exceeds the 63-character DNS label limit; DPF v30 shortens the Service names it generates, so the rendered endpoint would not resolve. Enable multiClusterSupport so DPF supplies the full Service names." $name) -}}
{{- end -}}
{{- end -}}
{{- printf "%s.%s.svc.cluster.local" $name $namespace -}}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "nico-otelcol.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "nico-otelcol.labels" -}}
helm.sh/chart: {{ include "nico-otelcol.chart" . }}
{{ include "nico-otelcol.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "nico-otelcol.selectorLabels" -}}
app.kubernetes.io/name: {{ include "nico-otelcol.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Prometheus scrape port (must match DPUServiceConfiguration configPorts in NICo dpf_services).
*/}}
{{- define "nico-otelcol.prometheusPort" -}}
{{- default 9999 .Values.prometheusPort -}}
{{- end -}}

{{/*
transceiver-exporter sidecar image.

Repository: transceiverExporter.image.repository, else the sibling
`transceiver-exporter` path next to image.repository.
Tag: transceiverExporter.image.tag, else image.tag, else the chart appVersion.
*/}}
{{- define "nico-otelcol.transceiverExporterImage" -}}
{{- $repository := .Values.transceiverExporter.image.repository -}}
{{- if not $repository -}}
{{- $repository = regexReplaceAll "[^/]+$" .Values.image.repository "transceiver-exporter" -}}
{{- end -}}
{{- $tag := .Values.transceiverExporter.image.tag | default .Values.image.tag | default .Chart.AppVersion -}}
{{- printf "%s:%s" $repository $tag -}}
{{- end -}}
