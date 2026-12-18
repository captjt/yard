{{/* An image reference: (dict "root" $ "image" .Values.images.system "name" "yard-system") */}}
{{- define "yard.image" -}}
{{- $repo := .image.repository | default (printf "%s/%s" .root.Values.registry .name) -}}
{{- $tag := .image.tag | default .root.Chart.AppVersion -}}
{{- if .image.digest -}}
{{ printf "%s:%s@%s" $repo $tag .image.digest }}
{{- else -}}
{{ printf "%s:%s" $repo $tag }}
{{- end -}}
{{- end }}

{{- define "yard.systemImage" -}}
{{ include "yard.image" (dict "root" . "image" .Values.images.system "name" "yard-system") }}
{{- end }}

{{- define "yard.baseImage" -}}
{{ include "yard.image" (dict "root" . "image" .Values.images.base "name" "yard-base") }}
{{- end }}

{{- define "yard.labels" -}}
app.kubernetes.io/name: yard
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
{{- end }}

{{- define "yard.pullSecrets" -}}
{{- with .Values.imagePullSecrets }}
imagePullSecrets:
{{- range . }}
  - name: {{ . }}
{{- end }}
{{- end }}
{{- end }}
