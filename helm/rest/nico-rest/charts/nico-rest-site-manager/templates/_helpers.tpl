{{- define "nico-rest-site-manager.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-rest-site-manager.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-site-manager.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-site-manager.labels" -}}
helm.sh/chart: {{ include "nico-rest-site-manager.chart" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: nico-rest
app.kubernetes.io/name: nico-rest-site-manager
app.kubernetes.io/component: site-manager
{{- end }}

{{- define "nico-rest-site-manager.selectorLabels" -}}
app: nico-rest-site-manager
app.kubernetes.io/name: nico-rest-site-manager
app.kubernetes.io/component: site-manager
{{- end }}

{{/*
Endpoint for nico-rest-cert-manager. Built from the release namespace rather
than this chart's, because nico-rest-cert-manager has its own independent
namespaceOverride and does not move when site-manager's is set. The hostname
has to be a SAN on that service's certificate, so when cert-manager is the
subchart being relocated, set args.credsManagerUrl explicitly.
*/}}
{{- define "nico-rest-site-manager.credsManagerUrl" -}}
{{- if .Values.args.credsManagerUrl -}}
{{- .Values.args.credsManagerUrl -}}
{{- else -}}
{{- printf "https://nico-rest-cert-manager.%s:8000" .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{- define "nico-rest-site-manager.image" -}}
{{ .Values.global.image.repository }}/{{ .Values.image.name }}:{{ .Values.global.image.tag }}
{{- end }}

{{/*
The SPIFFE identities allowed to call the Site routes. A subchart cannot read
its siblings' values, so an empty allowedIdentities derives the nico-rest-api
and nico-rest-workflow identities the same way those charts do. The parent
chart cross-checks the two derivations against each other. Callers from other
releases that this chart cannot place belong in additionalIdentities.
*/}}
{{- define "nico-rest-site-manager.allowedIdentities" -}}
{{- $identities := list -}}
{{- if .Values.authorization.allowedIdentities -}}
{{- $identities = concat $identities .Values.authorization.allowedIdentities -}}
{{- else -}}
{{- $trustDomain := default "nico.local" (.Values.global.spiffe | default dict).trustDomain -}}
{{- range $caller := list "nico-rest-api" "nico-rest-workflow" -}}
{{- $identities = append $identities (printf "spiffe://%s/%s/sa/%s" $trustDomain $.Release.Namespace $caller) -}}
{{- end -}}
{{/*
The site-agent bootstrap hook is a separate release, but it reads the Site CR
from its own namespace while Site Manager writes it to this one, so a hook that
works at all runs here. That makes the namespace derivable rather than a guess.
*/}}
{{- if .Values.authorization.allowSiteAgentBootstrap -}}
{{- $identities = append $identities (printf "spiffe://%s/%s/sa/nico-rest-site-agent-bootstrap" $trustDomain $.Release.Namespace) -}}
{{- end -}}
{{- end -}}
{{- if .Values.operatorCertificate.enabled -}}
{{- $identities = append $identities (include "nico-rest-site-manager.operatorIdentity" .) -}}
{{- end -}}
{{- $identities = concat $identities (.Values.authorization.additionalIdentities | default list) -}}
{{/*
Deduplicated because Site Manager refuses to start on a repeated identity.
Mitigates naming a derived caller in additionalIdentities.
*/}}
{{- toYaml (uniq $identities) -}}
{{- end -}}

{{/*
The identity the operator tooling presents. Not an /sa/ path, because no
ServiceAccount presents it; it is read from a Secret by a script.
*/}}
{{- define "nico-rest-site-manager.operatorIdentity" -}}
{{- default (printf "spiffe://%s/%s/operator/site-roll" (default "nico.local" (.Values.global.spiffe | default dict).trustDomain) (include "nico-rest-site-manager.namespace" .)) .Values.operatorCertificate.spiffeID -}}
{{- end -}}

{{- define "nico-rest-site-manager.clientIdentity" -}}
{{- default (printf "spiffe://%s/%s/sa/%s" (default "nico.local" (.Values.global.spiffe | default dict).trustDomain) (include "nico-rest-site-manager.namespace" .) (include "nico-rest-site-manager.name" .)) .Values.clientCertificate.spiffeID -}}
{{- end -}}

{{/*
GOMEMLIMIT value for the container's resources: 85 percent of limits.memory,
rounded down to whole MiB. Empty unless the limit is a whole number of Mi or
Gi, of at most nine digits, and the result is at least 1 MiB.
*/}}
{{- define "nico-rest-site-manager.goMemLimit" -}}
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
