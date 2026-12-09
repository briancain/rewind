{{- define "wait-for-webhooks.container" }}
- name: wait-{{ .i }}
  image: {{ .Values.kubectlImage }}
  args:
    - wait
    - --for=jsonpath={.webhooks[0].clientConfig.caBundle}
    - --timeout=300s
    - {{ .kind }}/{{ .name }}
  resources:
    requests: {cpu: 10m, memory: 32Mi}
    limits: {cpu: 100m, memory: 64Mi}
  securityContext:
    allowPrivilegeEscalation: false
    readOnlyRootFilesystem: true
    capabilities:
      drop: [ALL]
{{- end }}
