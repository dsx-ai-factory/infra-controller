{{/*
Resolve a container image from repository + tag, falling back to image.
Arguments: container (the values entry), path (its chart-qualified values path).
*/}}
{{- define "nico.containerImage" -}}
{{- if and .container.repository .container.tag -}}
{{- printf "%s:%v" .container.repository .container.tag -}}
{{- else -}}
{{- required (printf "%s requires either non-empty repository and tag or a non-empty image" .path) .container.image -}}
{{- end -}}
{{- end -}}
