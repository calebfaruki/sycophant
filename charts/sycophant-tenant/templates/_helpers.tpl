{{- define "sycophant.labels" -}}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/part-of: sycophant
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

{{- define "sycophant.headscale" -}}
{{- $hs := .Values.headscale | default dict -}}
{{- toYaml (dict
  "enabled" (eq ($hs.enabled | default false | toString) "true")
  "image" ($hs.image | default "headscale/headscale")
  "tag" ($hs.tag | default "0.28.0")
  "pullPolicy" ($hs.pullPolicy | default "IfNotPresent")
  "serverUrl" ($hs.serverUrl | default "")
  "magicDns" (dig "magicDns" true $hs)
  "baseDomain" ($hs.baseDomain | default "ts.local")
  "storageClass" ($hs.storageClass | default "")
  "acme" (dict
    "enabled" (eq (($hs.acme | default dict).enabled | default false | toString) "true")
    "email" (($hs.acme | default dict).email | default ""))) -}}
{{- end -}}
