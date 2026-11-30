{{- define "commands.tenantNs" -}}tenant-{{ . }}{{- end -}}

{{- define "commands.name" -}}
{{- printf "%s-%s-%s" .verb .kind (.target | toString | sha256sum | trunc 10) -}}
{{- end -}}

{{- define "commands.command" -}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ .name }}
  namespace: {{ .namespace }}
  labels:
    sycophant.md/command: "true"
    app.kubernetes.io/part-of: sycophant
{{- with .target }}
  annotations:
    sycophant.md/target: {{ . | toString | quote }}
{{- end }}
{{- with .data }}
data:
  {{- range $k, $v := . }}
  {{- if and (kindIs "float64" $v) (eq $v (float64 (int64 $v))) }}{{ $v = int64 $v }}{{ end }}
  {{ $k | quote }}: {{ $v | toString | quote }}
  {{- end }}
{{- end }}
{{- end -}}

{{- define "commands.reap" -}}
{{ include "commands.command" (dict "name" (include "commands.name" (dict "verb" "reap" "kind" .kind "target" .v.name)) "target" .v.name "namespace" (include "commands.tenantNs" .v.tenant)) }}
{{- end -}}
