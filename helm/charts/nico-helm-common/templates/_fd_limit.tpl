{{/*
Set the file descriptor soft limit before starting the service. Accepts the chart
root context; a missing or null fileDescriptorLimit uses 65536.
*/}}
{{- define "nico-helm-common.fdLimitWrapper" -}}
{{- /* Native Kubernetes ulimits support: https://github.com/kubernetes/kubernetes/pull/137023 */ -}}
{{- $fdLimit := 65536 }}
{{- if not (kindIs "invalid" .Values.fileDescriptorLimit) }}
{{- $fdLimit = .Values.fileDescriptorLimit | int }}
{{- end }}
{{- if le $fdLimit 0 }}
{{- fail "fileDescriptorLimit must be a positive integer" }}
{{- end -}}
FD_LIMIT={{ $fdLimit }}
FD_REQUESTED="$FD_LIMIT"
FD_HARD="$(ulimit -Hn)"
if [ "$FD_HARD" != "unlimited" ] && [ "$FD_LIMIT" -gt "$FD_HARD" ]; then
  echo "fileDescriptorLimit ${FD_LIMIT} exceeds the hard limit ${FD_HARD}; clamping" >&2
  FD_LIMIT="$FD_HARD"
fi
ulimit -Sn "$FD_LIMIT" || { echo "ulimit -Sn ${FD_LIMIT} failed (requested ${FD_REQUESTED}, hard limit ${FD_HARD})" >&2; exit 1; }
{{- end -}}
