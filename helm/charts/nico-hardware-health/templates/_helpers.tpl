{{/*
Allow the release namespace to be overridden for multi-namespace deployments.
*/}}
{{- define "nico-hardware-health.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Expand the name of the chart.
*/}}
{{- define "nico-hardware-health.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "nico-hardware-health.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "nico-hardware-health.labels" -}}
helm.sh/chart: {{ include "nico-hardware-health.chart" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: site-controller
app.kubernetes.io/name: {{ include "nico-hardware-health.name" . }}
app.kubernetes.io/component: hardware-health
{{- end }}

{{/*
Selector labels
*/}}
{{- define "nico-hardware-health.selectorLabels" -}}
app.kubernetes.io/name: {{ include "nico-hardware-health.name" . }}
app.kubernetes.io/component: hardware-health
{{- end }}

{{/*
Global image reference
*/}}
{{- define "nico-hardware-health.image" -}}
{{ .Values.global.image.repository }}:{{ .Values.global.image.tag }}
{{- end }}

{{/*
Certificate spec
*/}}
{{- define "nico-hardware-health.certificateSpec" -}}
duration: {{ .global.certificate.duration }}
renewBefore: {{ .global.certificate.renewBefore }}
commonName: {{ printf "%s.%s.svc.cluster.local" (.cert.serviceName | default .svcName) (.cert.identityNamespace | default .namespace) }}
dnsNames:
{{- if .cert.dnsNames }}
{{- range .cert.dnsNames }}
  - {{ . }}
{{- end }}
{{- else }}
  - {{ printf "%s.%s.svc.cluster.local" (.cert.serviceName | default .svcName) (.cert.identityNamespace | default .namespace) }}
{{- if ne (toString .cert.includeShortDnsName) "false" }}
  - {{ printf "%s.%s" (.cert.serviceName | default .svcName) (.cert.identityNamespace | default .namespace) }}
{{- end }}
{{- range .cert.extraDnsNames | default list }}
  - {{ . }}
{{- end }}
{{- end }}
uris:
{{- if .cert.uris }}
{{- range .cert.uris }}
  - {{ . }}
{{- end }}
{{- else }}
  - {{ printf "spiffe://%s/%s/sa/%s" .global.spiffe.trustDomain (.cert.identityNamespace | default .namespace) (.cert.spiffeServiceName | default .cert.serviceName | default .svcName) }}
{{- range .cert.extraUris | default list }}
  - {{ . }}
{{- end }}
{{- end }}
privateKey:
  algorithm: {{ .global.certificate.privateKey.algorithm }}
  size: {{ .global.certificate.privateKey.size }}
issuerRef:
  kind: {{ .global.certificate.issuerRef.kind }}
  name: {{ .global.certificate.issuerRef.name }}
  group: {{ .global.certificate.issuerRef.group }}
secretName: {{ .name }}
{{- end }}

{{/*
Service monitor spec
*/}}
{{- define "nico-hardware-health.serviceMonitorSpec" -}}
endpoints:
  - honorLabels: false
    interval: {{ .monitor.interval }}
    port: {{ .port }}
    path: /metrics
    scheme: http
    scrapeTimeout: {{ .monitor.scrapeTimeout }}
namespaceSelector:
  matchNames:
    - {{ .namespace }}
selector:
  matchLabels:
    app.kubernetes.io/metrics: {{ .name }}
{{- end }}

{{/*
Telemetry service monitor spec (/telemetry — Prometheus sink sensor gauges).
*/}}
{{- define "nico-hardware-health.telemetryServiceMonitorSpec" -}}
endpoints:
  - honorLabels: false
    interval: {{ .monitor.interval }}
    port: {{ .port }}
    path: /telemetry
    scheme: http
    scrapeTimeout: {{ .monitor.scrapeTimeout }}
namespaceSelector:
  matchNames:
    - {{ .namespace }}
selector:
  matchLabels:
    app.kubernetes.io/metrics: {{ .name }}
{{- end }}

{{/* Fail unless terminationGracePeriodSeconds exceeds hardware-health's shutdown_timeout. */}}
{{- define "nico-hardware-health.validateTerminationGracePeriod" -}}
{{- $shutdownTimeout := "20s" -}}
{{- if and (kindIs "map" .Values.env) (hasKey .Values.env "CARBIDE_HEALTH__SHUTDOWN_TIMEOUT") -}}
{{- $shutdownTimeout = toString (index .Values.env "CARBIDE_HEALTH__SHUTDOWN_TIMEOUT") -}}
{{- end -}}
{{- if and (regexMatch "^[0-9]+s$" $shutdownTimeout) (le (int .Values.terminationGracePeriodSeconds) (int (trimSuffix "s" $shutdownTimeout))) -}}
{{- fail (printf "terminationGracePeriodSeconds (%v) must exceed hardware-health's shutdown_timeout (%s)" .Values.terminationGracePeriodSeconds $shutdownTimeout) -}}
{{- end -}}
{{- end -}}

{{/* Number of shards. A missing or null value means 1. */}}
{{- define "nico-hardware-health.shards" -}}
{{- if kindIs "invalid" .Values.shards -}}
1
{{- else if and (kindIs "float64" .Values.shards) (eq .Values.shards (floor .Values.shards)) -}}
{{- printf "%.0f" .Values.shards -}}
{{- else -}}
{{- .Values.shards -}}
{{- end -}}
{{- end -}}

{{/*
Require a whole shard count from 1 through 2147483647. Above 1, require replicas
to be 1. Reject the exact env key POD_NAME and any case variant of the four
application shard keys.
*/}}
{{- define "nico-hardware-health.validateShards" -}}
{{- $shards := include "nico-hardware-health.shards" . -}}
{{- if or (not (regexMatch "^[1-9][0-9]*$" $shards)) (lt (int $shards) 1) -}}
{{- fail (printf "nico-hardware-health: shards (%s) must be a whole number of 1 or more" $shards) -}}
{{- end -}}
{{- if gt (int64 $shards) 2147483647 -}}
{{- fail (printf "nico-hardware-health: shards (%s) exceeds the StatefulSet replica limit of 2147483647" $shards) -}}
{{- end -}}
{{- if gt (int $shards) 1 -}}
{{- if ne (toString .Values.replicas) "1" -}}
{{- fail (printf "nico-hardware-health: replicas (%v) must be 1 when shards (%s) is above 1, the chart runs one pod per shard" .Values.replicas $shards) -}}
{{- end -}}
{{- $shardKeys := list "NICO_HEALTH__SHARD" "NICO_HEALTH__SHARDS_COUNT" "CARBIDE_HEALTH__SHARD" "CARBIDE_HEALTH__SHARDS_COUNT" -}}
{{- if kindIs "map" $.Values.env -}}
{{- range $name, $_ := $.Values.env -}}
{{- if or (eq $name "POD_NAME") (has (upper $name) $shardKeys) -}}
{{- fail (printf "nico-hardware-health: env.%s must not be set when shards (%s) is above 1, the chart sets the shard variables" $name $shards) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* Directory and file that the config value is mounted at. */}}
{{- define "nico-hardware-health.configMountPath" -}}
/etc/nico-hardware-health
{{- end -}}

{{/*
Render "true" when config holds TOML text. Fail when it is set to anything
other than a string, or when extraVolumes uses the config volume name.
*/}}
{{- define "nico-hardware-health.configEnabled" -}}
{{- if not (kindIs "invalid" .Values.config) -}}
{{- if not (kindIs "string" .Values.config) -}}
{{- fail (printf "nico-hardware-health: config must be a string of TOML, got %s" (kindOf .Values.config)) -}}
{{- end -}}
{{- if ne (trim .Values.config) "" -}}
{{- range .Values.extraVolumes -}}
{{- if eq (toString .name) "hardware-health-config" -}}
{{- fail "nico-hardware-health: extraVolumes must not use the name hardware-health-config when config is set, the chart adds that volume" -}}
{{- end -}}
{{- end -}}
true
{{- end -}}
{{- end -}}
{{- end -}}

{{/* Pod template shared by the Deployment and the StatefulSet. */}}
{{- define "nico-hardware-health.podTemplate" -}}
{{- $shards := include "nico-hardware-health.shards" . | int -}}
{{- $config := include "nico-hardware-health.configEnabled" . -}}
metadata:
  labels:
    {{- include "nico-hardware-health.labels" . | nindent 4 }}
  {{- if $config }}
  annotations:
    checksum/config: {{ .Values.config | sha256sum }}
  {{- end }}
spec:
  serviceAccountName: {{ include "nico-hardware-health.name" . }}
  terminationGracePeriodSeconds: {{ .Values.terminationGracePeriodSeconds }}
  {{- with .Values.global.imagePullSecrets }}
  imagePullSecrets:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  containers:
    - name: {{ include "nico-hardware-health.name" . }}
      image: "{{ include "nico-hardware-health.image" . }}"
      imagePullPolicy: {{ .Values.global.image.pullPolicy }}
      securityContext:
        allowPrivilegeEscalation: false
        {{- with .Values.containerSecurityContext }}
        {{- $ctxOverrides := omit . "allowPrivilegeEscalation" }}
        {{- with $ctxOverrides }}
        {{- toYaml $ctxOverrides | nindent 8 }}
        {{- end }}
        {{- end }}
      command:
        - /bin/sh
        - -c
        - |
          {{- include "nico-helm-common.fdLimitWrapper" . | nindent 10 }}
          {{- if gt $shards 1 }}
          # The shard is the StatefulSet ordinal at the end of the pod name.
          case "${POD_NAME##*-}" in
            ''|*[!0-9]*)
              echo "nico-hardware-health: pod name '${POD_NAME}' does not end in -<ordinal>, cannot set the shard" >&2
              exit 1
              ;;
          esac
          # Builds before the NICO_ prefix read only the CARBIDE_ names.
          export NICO_HEALTH__SHARD="${POD_NAME##*-}"
          export CARBIDE_HEALTH__SHARD="${POD_NAME##*-}"
          {{- end }}
          if [ -x /opt/nico/nico-hw-health ]; then
            exec /opt/nico/nico-hw-health{{ if $config }} {{ include "nico-hardware-health.configMountPath" . }}/config.toml{{ end }}
          else
            exec /opt/carbide/forge-hw-health{{ if $config }} {{ include "nico-hardware-health.configMountPath" . }}/config.toml{{ end }}
          fi
      env:
        {{- if gt $shards 1 }}
        - name: POD_NAME
          valueFrom:
            fieldRef:
              fieldPath: metadata.name
        - name: NICO_HEALTH__SHARDS_COUNT
          value: {{ $shards | quote }}
        - name: CARBIDE_HEALTH__SHARDS_COUNT
          value: {{ $shards | quote }}
        {{- else if $config }}
        {{- /* One pod must cover every endpoint, whatever the file says. A shard and count pair in env keeps control. */}}
        {{- $shardDefaults := dict "NICO_HEALTH__SHARD" "0" "NICO_HEALTH__SHARDS_COUNT" "1" "CARBIDE_HEALTH__SHARD" "0" "CARBIDE_HEALTH__SHARDS_COUNT" "1" }}
        {{- $hasShardIndex := false }}
        {{- $hasShardCount := false }}
        {{- if kindIs "map" .Values.env }}
        {{- range $key, $_ := .Values.env }}
        {{- $normalizedKey := upper $key }}
        {{- if hasKey $shardDefaults $normalizedKey }}
        {{- if hasSuffix "__SHARD" $normalizedKey }}
        {{- $hasShardIndex = true }}
        {{- else }}
        {{- $hasShardCount = true }}
        {{- end }}
        {{- end }}
        {{- end }}
        {{- end }}
        {{- if ne $hasShardIndex $hasShardCount }}
        {{- fail "nico-hardware-health: with config set, provide both shard and shards_count in env or leave both unset" }}
        {{- end }}
        {{- if not $hasShardIndex }}
        {{- range $key, $value := $shardDefaults }}
        - name: {{ $key }}
          value: {{ $value | quote }}
        {{- end }}
        {{- end }}
        {{- end }}
        {{- range $key, $value := .Values.env }}
        - name: {{ $key }}
          value: {{ $value | quote }}
        {{- end }}
      ports:
        - name: metrics
          containerPort: {{ .Values.service.port }}
      livenessProbe:
        {{- toYaml .Values.livenessProbe | nindent 8 }}
      resources:
        {{- toYaml .Values.resources | nindent 8 }}
      volumeMounts:
        - mountPath: "/var/run/secrets/spiffe.io"
          name: spiffe
          readOnly: true
        {{- if $config }}
        - mountPath: {{ include "nico-hardware-health.configMountPath" . | quote }}
          name: hardware-health-config
          readOnly: true
        {{- end }}
    {{- range $index, $entry := .Values.extraContainers }}
    {{- $container := omit $entry "repository" "tag" }}
    {{- $_ := set $container "image" (include "nico.containerImage" (dict "container" $entry "path" (printf "%s.extraContainers[%d]" $.Chart.Name $index))) }}
    {{- toYaml (list $container) | nindent 4 }}
    {{- end }}
  volumes:
    - name: spiffe
      secret:
        secretName: {{ include "nico-hardware-health.name" . }}-certificate
    {{- if $config }}
    - name: hardware-health-config
      configMap:
        name: {{ include "nico-hardware-health.name" . }}-config
    {{- end }}
    {{- with .Values.extraVolumes }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
{{- end -}}
