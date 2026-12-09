{{- define "messaging.principals" }}
{{- range . }}
{{- $parts := splitList "/" . }}
{{- if ne (len $parts) 2 }}{{ fail (printf "%q must be namespace/serviceaccount" .) }}{{ end }}
- {{ printf "cluster.local/ns/%s/sa/%s" (index $parts 0) (index $parts 1) | quote }}
{{- end }}
{{- end }}

{{- define "messaging.dryRun" }}
{{- if .Values.dryRun }}
  annotations:
    istio.io/dry-run: "true"
{{- end }}
{{- end }}
