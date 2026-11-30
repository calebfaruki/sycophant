{{- define "sycophant.labels" -}}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/part-of: sycophant
{{- end -}}

{{- define "sycophant.agentLabels" -}}
{{ include "sycophant.labels" .context }}
app.kubernetes.io/component: harness
app.kubernetes.io/name: {{ .name }}
{{- end -}}

{{- define "sycophant.commandSecrets" -}}
{{- $secrets := dict -}}
{{- range $k, $v := . -}}
{{- if hasPrefix "secret." $k -}}
{{- $parts := splitn "." 3 $k -}}
{{- if not (hasKey $secrets $parts._1) }}{{ $_ := set $secrets $parts._1 (dict) }}{{ end -}}
{{- $_ := set (get $secrets $parts._1) $parts._2 $v -}}
{{- end -}}
{{- end -}}
{{- toYaml $secrets -}}
{{- end -}}

{{- define "sycophant.commandEgress" -}}
{{- $egress := dict -}}
{{- range $k, $v := . -}}
{{- if hasPrefix "egress." $k -}}
{{- $domains := compact (splitList "," $v) -}}
{{- if $domains }}{{ $_ := set $egress (trimPrefix "egress." $k) $domains }}{{ end -}}
{{- end -}}
{{- end -}}
{{- toYaml $egress -}}
{{- end -}}

{{- define "sycophant.projectedKubeApiToken.volume" -}}
- name: kube-api-token
  projected:
    defaultMode: 420
    sources:
      - serviceAccountToken:
          path: token
          expirationSeconds: 3600
      - configMap:
          name: kube-root-ca.crt
          items:
            - key: ca.crt
              path: ca.crt
      - downwardAPI:
          items:
            - path: namespace
              fieldRef:
                fieldPath: metadata.namespace
{{- end -}}

{{- define "sycophant.projectedKubeApiToken.mount" -}}
- name: kube-api-token
  mountPath: /var/run/secrets/kubernetes.io/serviceaccount
  readOnly: true
{{- end -}}

{{- define "sycophant.dnsEgress" -}}
- toEndpoints:
    - matchLabels:
        io.kubernetes.pod.namespace: kube-system
        k8s-app: kube-dns
  toPorts:
    - ports:
        - port: "53"
          protocol: UDP
        - port: "53"
          protocol: TCP
{{- end -}}

{{- define "sycophant.harnessEnv" -}}
{{- $name := .Values.name -}}
{{- $m := .Values.command -}}
{{- $secrets := dict -}}
{{- range $k, $v := $m }}{{ if hasPrefix "secret." $k }}{{ $_ := set $secrets $k $v }}{{ end }}{{ end -}}
AGENT_NAME: {{ $name | quote }}
INSTRUCTIONS_ROOT: "/etc/instructions"
TOOLSET_NAMESPACE: {{ .Release.Namespace | quote }}
MODEL: {{ $m.model | default "" | quote }}
ARCHIVES: {{ $m.archives | default "10" | quote }}
TOOLSETS: {{ $m.toolsets | default "" | quote }}
TOOLSET_SECRETS: {{ toJson $secrets | quote }}
TOOLSET_SCHEDULING_FILE: "/etc/sycophant/scheduling/scheduling.yaml"
CAPABILITY_SERVICE_NAME: "ag-{{ $name }}-capability"
{{- with $m.parent }}
PARENT: {{ . | quote }}
{{- end }}
{{- end -}}

{{- define "sycophant.syncEnv" -}}
{{- $i := .Values.harness.instructions -}}
HOME: /tmp
RCLONE_CONFIG: /tmp/rclone.conf
RCLONE_CONFIG_OS_TYPE: s3
RCLONE_CONFIG_OS_PROVIDER: Other
RCLONE_CONFIG_OS_ENV_AUTH: "true"
RCLONE_CONFIG_OS_ENDPOINT: "http://{{ $i.endpoint }}"
RCLONE_CONFIG_OS_NO_CHECK_BUCKET: "true"
AWS_WEB_IDENTITY_TOKEN_FILE: /var/run/secrets/objectstore/token
AWS_ROLE_ARN: "arn:aws:iam::role/agent-instructions-read"
AWS_ENDPOINT_URL_STS: "http://{{ $i.endpoint }}"
AWS_REGION: us-east-1
INSTRUCTIONS_SOURCE: "os:{{ $i.bucket }}/system:serviceaccount:{{ .Release.Namespace }}:ag-{{ .Values.name }}/"
{{- end -}}
