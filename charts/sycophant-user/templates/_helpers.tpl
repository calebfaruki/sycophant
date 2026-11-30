{{- define "sycophant.labels" -}}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/part-of: sycophant
{{- end -}}

{{- define "sycophant-user.hash" -}}
{{- with .Values.command }}{{ with .user }}{{ sha256sum . | trunc 10 }}{{ end }}{{ end -}}
{{- end -}}
