{{- define "sycophant.renderKyverno" -}}
{{- if not (.Capabilities.APIVersions.Has "policies.kyverno.io/v1/ValidatingPolicy") -}}
{{- fail "the Kyverno CRDs are absent (policies.kyverno.io/v1/ValidatingPolicy not found). Install the kyverno-crds chart (or run `sycoadm setup`, which installs Kyverno) before installing sycophant-cluster." -}}
{{- end -}}
true
{{- end -}}

{{- define "sycophant.commandLabel" -}}sycophant.md/command{{- end -}}
{{- define "sycophant.provisionCommandName" -}}provision-tenant{{- end -}}
{{- define "sycophant.agentProvisionCommandName" -}}provision-agent{{- end -}}
{{- define "sycophant.userProvisionCommandName" -}}provision-user{{- end -}}
{{- define "sycophant.toolsetProvisionCommandName" -}}provision-toolset{{- end -}}
{{- define "sycophant.inferenceProvisionCommandName" -}}provision-inference{{- end -}}
{{- define "sycophant.channelProvisionCommandName" -}}provision-channel{{- end -}}
{{- define "sycophant.instructionsProvisionCommandName" -}}provision-instructions{{- end -}}
{{- define "sycophant.suspendCommandName" -}}suspend-tenant{{- end -}}
{{- define "sycophant.cleanupTtlLabel" -}}cleanup.kyverno.io/ttl{{- end -}}
{{- define "sycophant.tenantNsPrefix" -}}tenant-{{- end -}}
{{- define "sycophant.targetAnnotation" -}}sycophant.md/target{{- end -}}
{{- define "sycophant.ownerMarkerName" -}}provision-tenant-owner{{- end -}}

{{- define "sycophant.capabilityJobGateIdentity" -}}
matchConditions:
  {{- include "sycophant.harnessCreatorCondition" . | nindent 2 }}
  - name: job-kind-is-not-dispatch
    expression: >-
      object.spec.template.metadata.?labels["sycophant.md/job-kind"].orValue("") != "dispatch"
variables:
  - name: agent
    expression: >-
      parseServiceAccount(request.userInfo.username).Name.substring(3)
  - name: pod
    expression: "object.spec.template.spec"
  - name: containers
    expression: "variables.pod.containers"
  - name: initContainers
    expression: "variables.pod.?initContainers.orValue([])"
  - name: allContainers
    expression: "variables.containers + variables.initContainers"
{{- end -}}

{{- define "sycophant.dispatchJobGateIdentity" -}}
matchConditions:
  {{- include "sycophant.harnessCreatorCondition" . | nindent 2 }}
  - name: job-kind-is-dispatch
    expression: >-
      object.spec.template.metadata.?labels["sycophant.md/job-kind"].orValue("") == "dispatch"
variables:
  - name: agent
    expression: >-
      parseServiceAccount(request.userInfo.username).Name.substring(3)
  - name: pod
    expression: "object.spec.template.spec"
  - name: serviceAccount
    expression: 'variables.pod.?serviceAccountName.orValue("")'
  - name: sub
    expression: >-
      variables.serviceAccount.startsWith("ag-") ? variables.serviceAccount.substring(3) : ""
  - name: hostname
    expression: 'variables.pod.?hostname.orValue("")'
  - name: id
    expression: >-
      variables.sub != "" && variables.hostname.startsWith(variables.sub + "-")
        ? variables.hostname.substring(size(variables.sub) + 1) : ""
{{- end -}}

{{- define "sycophant.tenantJobCreateMatch" -}}
matchConstraints:
  namespaceSelector:
    matchLabels:
      app.kubernetes.io/part-of: sycophant-tenant
  resourceRules:
    - apiGroups: ["batch"]
      apiVersions: ["v1"]
      operations: ["CREATE"]
      resources: ["jobs"]
{{- end -}}

{{- define "sycophant.harnessCreatorCondition" -}}
- name: creator-is-a-harness-in-this-namespace
  expression: >-
    request.userInfo.username.startsWith("system:serviceaccount:")
      && parseServiceAccount(request.userInfo.username).Namespace == request.namespace
      && parseServiceAccount(request.userInfo.username).Name.startsWith("ag-")
{{- end -}}

{{- define "sycophant.provisionCommandSystemMatchConstraints" -}}
matchConstraints:
  namespaceSelector:
    matchLabels:
      kubernetes.io/metadata.name: sycophant-system
  objectSelector:
    matchLabels:
      {{ include "sycophant.commandLabel" . }}: "true"
  resourceRules:
    - apiGroups: [""]
      apiVersions: ["v1"]
      operations: ["CREATE", "UPDATE"]
      resources: ["configmaps"]
matchConditions:
  - name: command-name-is-a-tenant-command
    expression: >-
      object.metadata.name.startsWith('{{ include "sycophant.provisionCommandName" . }}-')
{{- end -}}

{{- define "sycophant.labels" -}}
{{ include "sycophant.baseLabels" . }}
app.kubernetes.io/part-of: sycophant
{{- end -}}

{{- define "sycophant.baseLabels" -}}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "sycophant.idpUserPrefix" -}}{{ .Values.idp.issuer }}#{{- end -}}

{{- define "sycophant.selfService" -}}
{{- if .Values.selfService.enabled -}}
{{- $sysadmin := .Values.selfService.sysadmin | default "" -}}
{{- if not (hasPrefix (include "sycophant.idpUserPrefix" .) $sysadmin) -}}
{{- fail (printf "selfService.sysadmin must be set and start with the IdP issuer prefix %s" (include "sycophant.idpUserPrefix" .)) -}}
{{- end -}}
true
{{- end -}}
{{- end -}}

{{- define "sycophant.tenantAdminGroup" -}}sycophant:tenant-admins{{- end -}}

{{- define "sycophant.provisionInstallerMatch" -}}
{{- $ctx := .ctx -}}
{{- if eq .kind "tenant" -}}
{{ include "sycophant.provisionCommandSystemMatchConstraints" $ctx }}
{{- else -}}
{{- $prefix := .prefix | default (include (printf "sycophant.%sProvisionCommandName" .kind) $ctx) -}}
matchConstraints:
  namespaceSelector:
    matchLabels:
      app.kubernetes.io/part-of: sycophant-tenant
  objectSelector:
    matchLabels:
      {{ include "sycophant.commandLabel" $ctx }}: "true"
  resourceRules:
    - apiGroups: [""]
      apiVersions: ["v1"]
      operations: {{ .operations | default (list "CREATE" "UPDATE") | toJson }}
      resources: ["configmaps"]
matchConditions:
  - name: command-name-is-a-{{ .prefix | default .kind }}-command
    expression: >-
      object.metadata.name.startsWith('{{ $prefix }}-')
{{- end }}
variables:
  - name: tenant
{{- if eq .kind "tenant" }}
    expression: '"{{ include "sycophant.tenantNsPrefix" $ctx }}" + object.data["tenant"]'
{{- else }}
    expression: 'object.metadata.namespace'
{{- end }}
  - name: uid10
    expression: 'object.metadata.uid.replace("-", "").substring(0, 10)'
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

{{- define "sycophant.provisionerJob" -}}
{{- $ctx := .ctx -}}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: (( "{{ .name }}-" + variables.uid10 ))
  namespace: sycophant-system
  labels:
    {{- include "sycophant.labels" $ctx | nindent 4 }}
    app.kubernetes.io/component: {{ .name }}
    {{ include "sycophant.cleanupTtlLabel" $ctx }}: 30m
---
apiVersion: batch/v1
kind: Job
metadata:
  name: (( "{{ .name }}-" + variables.uid10 ))
  namespace: sycophant-system
  labels:
    {{- include "sycophant.labels" $ctx | nindent 4 }}
    app.kubernetes.io/component: {{ .name }}
spec:
  backoffLimit: 4
  podFailurePolicy:
    rules:
      - action: FailJob
        onExitCodes:
          operator: In
          values: [42]
  activeDeadlineSeconds: 900
  ttlSecondsAfterFinished: 600
  template:
    metadata:
      labels:
        {{- include "sycophant.labels" $ctx | nindent 8 }}
        app.kubernetes.io/component: {{ .name }}
    spec:
      restartPolicy: Never
      serviceAccountName: (( "{{ .name }}-" + variables.uid10 ))
      automountServiceAccountToken: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: helm
          image: "{{ $ctx.Values.provisioner.image }}:{{ $ctx.Values.provisioner.tag }}"
          imagePullPolicy: {{ $ctx.Values.provisioner.pullPolicy }}
          securityContext:
            readOnlyRootFilesystem: true
            allowPrivilegeEscalation: false
            capabilities:
              drop: [ALL]
          resources:
            requests: { cpu: "50m", memory: "128Mi" }
            limits:   { cpu: "500m", memory: "256Mi" }
          env:
            - name: HOME
              value: /tmp
            - name: HELM_DRIVER
              value: configmap
            - name: TENANT
              value: (( variables.tenant ))
            - name: COMMAND
              value: (( object.metadata.name ))
            - name: COMMAND_UID
              value: (( object.metadata.uid ))
            {{- if eq .name "provision-tenant" }}
            - name: HS_ENABLED
              value: '(( "headscale.enabled" in object.data ? object.data["headscale.enabled"] : "" ))'
            - name: HS_SERVER_URL
              value: '(( "headscale.serverUrl" in object.data ? object.data["headscale.serverUrl"] : "" ))'
            - name: HS_MAGIC_DNS
              value: '(( "headscale.magicDns" in object.data ? object.data["headscale.magicDns"] : "" ))'
            - name: HS_BASE_DOMAIN
              value: '(( "headscale.baseDomain" in object.data ? object.data["headscale.baseDomain"] : "" ))'
            - name: HS_STORAGE_CLASS
              value: '(( "headscale.storageClass" in object.data ? object.data["headscale.storageClass"] : "" ))'
            - name: HS_ACME_ENABLED
              value: '(( "headscale.acme.enabled" in object.data ? object.data["headscale.acme.enabled"] : "" ))'
            - name: HS_ACME_EMAIL
              value: '(( "headscale.acme.email" in object.data ? object.data["headscale.acme.email"] : "" ))'
            {{- end }}
          volumeMounts:
            - name: tmp
              mountPath: /tmp
            {{- include "sycophant.projectedKubeApiToken.mount" . | nindent 12 }}
          command: [sh, -c]
          args:
            - |
              refuse() { echo "$1" >&2; exit 42; }
              {{- .script | trim | nindent 14 }}
      volumes:
        - name: tmp
          emptyDir: {}
        {{- include "sycophant.projectedKubeApiToken.volume" . | nindent 8 }}
{{- end -}}

{{- define "sycophant.releasePrefix" -}}
{{- get (dict "agent" "ag" "toolset" "ts" "inference" "inf" "user" "user" "channel" "ch") . -}}
{{- end -}}

{{- define "sycophant.commandFetch" -}}
CM="$(kubectl get configmap "$COMMAND" -n "$TENANT" -o json --ignore-not-found)" \
  || { echo "could not read command $COMMAND; this attempt is retried" >&2; exit 1; }
CM_UID="$(printf '%s' "$CM" | jq -r '.metadata.uid')"
[ "$CM_UID" = "$COMMAND_UID" ] || refuse "command $COMMAND was deleted or replaced (uid '$CM_UID' != $COMMAND_UID); this attempt is stale"
{{- end -}}

{{- define "sycophant.commandTarget" -}}
TARGET="$(printf '%s' "$CM" | jq -r '.metadata.annotations["{{ include "sycophant.targetAnnotation" . }}"] // ""')"
[ -n "$TARGET" ] || refuse "command $COMMAND carries no {{ include "sycophant.targetAnnotation" . }}; nothing was changed"
{{- end -}}

{{- define "sycophant.releaseName" -}}
{{- if eq .kind "user" -}}
NAME="${COMMAND##*-}"
{{- else -}}
{{ include "sycophant.commandTarget" . }}
NAME="$TARGET"
{{- end }}
{{- end -}}

{{- define "sycophant.provisionInstallScript" -}}
{{- $ctx := .ctx -}}
{{- $kind := .kind -}}
set -eu
{{- if eq $kind "tenant" }}
for i in $(seq 1 60); do
  kubectl get namespace "$TENANT" >/dev/null 2>&1 && break
  sleep 2
done
{{- if $ctx.Values.idp.certificateAuthority }}
cat > /tmp/idp-ca.pem <<'IDPCA'
{{ $ctx.Values.idp.certificateAuthority }}
IDPCA
{{- end }}
jq -n \
  --arg enabled    "$HS_ENABLED" \
  --arg serverUrl  "$HS_SERVER_URL" \
  --arg magicDns   "$HS_MAGIC_DNS" \
  --arg baseDomain "$HS_BASE_DOMAIN" \
  --arg storageClass "$HS_STORAGE_CLASS" \
  --arg acmeEnabled "$HS_ACME_ENABLED" \
  --arg acmeEmail   "$HS_ACME_EMAIL" \
  '{headscale: (
    (if $enabled    != "" then {enabled:   ($enabled   == "true")} else {} end) +
    (if $serverUrl  != "" then {serverUrl: $serverUrl}             else {} end) +
    (if $magicDns   != "" then {magicDns:  ($magicDns  == "true")} else {} end) +
    (if $baseDomain != "" then {baseDomain: $baseDomain}           else {} end) +
    (if $storageClass != "" then {storageClass: $storageClass}     else {} end) +
    (if $acmeEnabled != "" or $acmeEmail != "" then
      {acme: (
        (if $acmeEnabled != "" then {enabled: ($acmeEnabled == "true")} else {} end) +
        (if $acmeEmail   != "" then {email: $acmeEmail}                else {} end)
      )}
    else {} end)
  )}' > /tmp/hs-values.yaml
helm upgrade --install "$TENANT" {{ $ctx.Values.provisioner.chartsDir }}/sycophant-tenant \
  --namespace "$TENANT" \
  --reset-then-reuse-values \
  --set namespace.create=false \
  --set-string idp.issuer={{ $ctx.Values.idp.issuer }} \
  --set-string idp.audience={{ $ctx.Values.idp.audience }} \
{{- if $ctx.Values.idp.certificateAuthority }}
  --set-file idp.certificateAuthority=/tmp/idp-ca.pem \
{{- end }}
  -f /tmp/hs-values.yaml \
  --take-ownership \
  --timeout 10m
kubectl delete configmap {{ include "sycophant.ownerMarkerName" $ctx }} -n "$TENANT" --ignore-not-found --wait
kubectl create configmap {{ include "sycophant.ownerMarkerName" $ctx }} -n "$TENANT"
kubectl delete configmap "$COMMAND" -n sycophant-system
{{- else }}
{{ include "sycophant.commandFetch" . }}
{{ include "sycophant.releaseName" (dict "kind" $kind) }}
DATA="$(printf '%s' "$CM" | jq -c '.data // {}')"
printf '{"command":%s}' "$DATA" > /tmp/values.yaml
{{- if eq $kind "user" }}
CREATED="$(printf '%s' "$CM" | jq -r '.metadata.creationTimestamp')"
{{- end }}
helm upgrade --install "{{ include "sycophant.releasePrefix" $kind }}-$NAME" {{ $ctx.Values.provisioner.chartsDir }}/sycophant-{{ $kind }} \
  --namespace "$TENANT" \
  --set-string name="$NAME" \
{{- if eq $kind "user" }}
  --set-string commandCreated="$CREATED" \
{{- end }}
  -f /tmp/values.yaml \
  --timeout 10m
kubectl delete configmap "$COMMAND" -n "$TENANT"
{{- end }}
{{- end -}}

{{- define "sycophant.provisionInstaller" -}}
{{- $ctx := .ctx -}}
{{- $kind := .kind -}}
{{- $component := printf "provision-%s" $kind -}}
{{- $script := .script | default (include "sycophant.provisionInstallScript" (dict "ctx" $ctx "kind" $kind)) -}}
{{- $role := .role | default "provision-write" -}}
apiVersion: policies.kyverno.io/v1
kind: GeneratingPolicy
metadata:
  name: {{ ternary "provision-tenant-stack" $component (eq $kind "tenant") }}
  labels:
    {{- include "sycophant.labels" $ctx | nindent 4 }}
spec:
  evaluation:
    generateExisting:
      enabled: false
    synchronize:
      enabled: false
  {{- include "sycophant.provisionInstallerMatch" (dict "ctx" $ctx "kind" $kind) | nindent 2 }}
  generate:
    - template:
        interpolate: cel
        value: |
          {{- include "sycophant.provisionerJob" (dict "ctx" $ctx "name" $component "script" $script) | nindent 10 }}
---
apiVersion: policies.kyverno.io/v1
kind: GeneratingPolicy
metadata:
  name: {{ $component }}-grant
  labels:
    {{- include "sycophant.labels" $ctx | nindent 4 }}
spec:
  evaluation:
    generateExisting:
      enabled: false
    synchronize:
      enabled: false
  {{- include "sycophant.provisionInstallerMatch" (dict "ctx" $ctx "kind" $kind) | nindent 2 }}
  generate:
    - template:
        interpolate: cel
        value: |
          {{- include "sycophant.provisionerBinding" (dict "ctx" $ctx "name" $component "namespace" "(( variables.tenant ))" "kind" "ClusterRole" "role" $role) | nindent 10 }}
          {{- if eq $kind "tenant" }}
          ---
          # Lets the install delete its own command once helm succeeds, and no
          # other tenant's.
          apiVersion: rbac.authorization.k8s.io/v1
          kind: Role
          metadata:
            name: (( "{{ $component }}-" + variables.uid10 ))
            namespace: sycophant-system
            labels:
              {{- include "sycophant.labels" $ctx | nindent 14 }}
              app.kubernetes.io/component: {{ $component }}
              {{ include "sycophant.cleanupTtlLabel" $ctx }}: 30m
          rules:
            - apiGroups: [""]
              resources: ["configmaps"]
              resourceNames:
                - (( object.metadata.name ))
              verbs: ["delete"]
          ---
          {{- include "sycophant.provisionerBinding" (dict "ctx" $ctx "name" $component "namespace" "sycophant-system" "kind" "Role" "role" (printf "(( \"%s-\" + variables.uid10 ))" $component)) | nindent 10 }}
          {{- end }}
{{- end -}}

{{- define "sycophant.provisionerBinding" -}}
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: (( "{{ .name }}-" + variables.uid10 ))
  namespace: {{ .namespace }}
  labels:
    {{- include "sycophant.labels" .ctx | nindent 4 }}
    app.kubernetes.io/component: {{ .name }}
    {{ include "sycophant.cleanupTtlLabel" .ctx }}: 30m
subjects:
  - kind: ServiceAccount
    name: (( "{{ .name }}-" + variables.uid10 ))
    namespace: sycophant-system
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: {{ .kind }}
  name: {{ .role }}
{{- end -}}

{{- define "sycophant.provisionUninstallScript" -}}
set -eu
{{ include "sycophant.commandFetch" . }}
{{ include "sycophant.releaseName" (dict "kind" .kind) }}
{{- with .beforeUninstall }}
{{ . }}
{{- end }}
helm uninstall "{{ include "sycophant.releasePrefix" .kind }}-$NAME" -n "$TENANT" --timeout 10m
kubectl delete configmap "$COMMAND" -n "$TENANT"
{{- end -}}

{{- define "sycophant.provisionUninstaller" -}}
{{- $ctx := .ctx -}}
{{- $kind := .kind -}}
{{- $name := printf "uninstall-%s" $kind -}}
{{- $script := .script | default (include "sycophant.provisionUninstallScript" (dict "kind" $kind)) -}}
{{- $role := .role | default "provision-write" -}}
apiVersion: policies.kyverno.io/v1
kind: GeneratingPolicy
metadata:
  name: {{ $name }}
  labels:
    {{- include "sycophant.labels" $ctx | nindent 4 }}
spec:
  evaluation:
    generateExisting:
      enabled: false
    synchronize:
      enabled: false
  {{- include "sycophant.provisionInstallerMatch" (dict "ctx" $ctx "kind" $kind "prefix" (printf "reap-%s" $kind) "operations" (list "CREATE")) | nindent 2 }}
  generate:
    - template:
        interpolate: cel
        value: |
          {{- include "sycophant.provisionerJob" (dict "ctx" $ctx "name" $name "script" $script) | nindent 10 }}
          ---
          {{- include "sycophant.provisionerBinding" (dict "ctx" $ctx "name" $name "namespace" "(( variables.tenant ))" "kind" "ClusterRole" "role" $role) | nindent 10 }}
{{- end -}}
