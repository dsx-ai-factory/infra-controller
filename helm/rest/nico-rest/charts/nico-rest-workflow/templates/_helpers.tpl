{{- define "nico-rest-workflow.namespace" -}}
{{- default .Release.Namespace .Values.namespaceOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "nico-rest-workflow.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-workflow.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "nico-rest-workflow.labels" -}}
helm.sh/chart: {{ include "nico-rest-workflow.chart" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: nico-rest
app.kubernetes.io/name: nico-rest-workflow
{{- end }}

{{- define "nico-rest-workflow.image" -}}
{{ .Values.global.image.repository }}/{{ .Values.image.name }}:{{ .Values.global.image.tag }}
{{- end }}

{{/*
The SPIFFE identity this service presents to Site Manager, which authorizes its
callers by the workload URI in their client certificate. Derived from the
shared trust domain so it matches the allowlist the parent chart builds.
*/}}
{{- define "nico-rest-workflow.clientIdentity" -}}
{{- default (printf "spiffe://%s/%s/sa/%s" (default "nico.local" (.Values.global.spiffe | default dict).trustDomain) (include "nico-rest-workflow.namespace" .) (include "nico-rest-workflow.name" .)) .Values.clientCertificate.spiffeID -}}
{{- end -}}

{{/*
Server trust and client identity come from separate Secrets, so a deployment
can verify Site Manager without presenting an identity to it. Both are mounted
only into the cloud worker: it is the one that configures a Site Manager
client, and the site worker runs the same binary without ever reading either
path.
*/}}
{{- define "nico-rest-workflow.siteManagerCaVolumeMount" -}}
{{- if .Values.siteManagerCa.secretName -}}
- name: site-manager-ca
  mountPath: {{ dir .Values.config.siteManager.tls.caPath }}
  readOnly: true
{{- end }}
{{- end -}}

{{- define "nico-rest-workflow.siteManagerCaVolume" -}}
{{- if .Values.siteManagerCa.secretName -}}
# The CA that signs Site Manager's listener, which is what verifies that
# endpoint. Only the certificate is projected.
- name: site-manager-ca
  secret:
    secretName: {{ .Values.siteManagerCa.secretName }}
    items:
      - key: {{ .Values.siteManagerCa.key }}
        path: {{ base .Values.config.siteManager.tls.caPath }}
{{- end }}
{{- end -}}

{{- define "nico-rest-workflow.siteManagerClientVolumeMount" -}}
{{- if .Values.clientCertificate.enabled -}}
- name: site-manager-client
  mountPath: {{ dir .Values.config.siteManager.tls.certPath }}
  readOnly: true
{{- end }}
{{- end -}}

{{- define "nico-rest-workflow.siteManagerClientVolume" -}}
{{- if .Values.clientCertificate.enabled -}}
# This service's identity for Site Manager, under the names
# config.siteManager.tls reads.
- name: site-manager-client
  secret:
    secretName: {{ .Values.clientCertificate.secretName }}
    items:
      - key: tls.crt
        path: {{ base .Values.config.siteManager.tls.certPath }}
      - key: tls.key
        path: {{ base .Values.config.siteManager.tls.keyPath }}
{{- end }}
{{- end -}}

{{- define "nico-rest-workflow.dbCredsVolumeMount" -}}
{{- if .Values.secrets.dbCreds }}
- name: db-creds
  mountPath: /var/secrets/db
  readOnly: true
{{- end }}
{{- end }}

{{- define "nico-rest-workflow.dbCredsVolume" -}}
{{- if .Values.secrets.dbCreds }}
- name: db-creds
  secret:
    secretName: {{ .Values.secrets.dbCreds }}
    items:
      - key: password
        path: password
{{- end }}
{{- end }}

{{/*
GOMEMLIMIT value for a worker's resources: 85 percent of limits.memory, rounded
down to whole MiB. Empty unless the limit is a whole number of Mi or Gi, of at
most nine digits, and the result is at least 1 MiB.
*/}}
{{- define "nico-rest-workflow.goMemLimit" -}}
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
