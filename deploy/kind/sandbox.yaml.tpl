# One sandbox: one pod running one Rex server, with its home on its own volume.
# __NAME__ is replaced by scripts/yard. __RUNTIME_CLASS__ is a runtimeClassName line or nothing.
apiVersion: agents.x-k8s.io/v1beta1
kind: Sandbox
metadata:
  name: __NAME__
  namespace: yard
  labels:
    yard.dev/sandbox: __NAME__
spec:
  operatingMode: Running
  service: true               # headless Service __NAME__.yard.svc: the gateway's upstream
  shutdownPolicy: Retain
  volumeClaimTemplates:
    - metadata:
        name: home
      spec:
        accessModes: [ReadWriteOnce]
        resources:
          requests:
            storage: 2Gi
  podTemplate:
    metadata:
      annotations:
        # gVisor: make /run/rex one tmpfs for the whole pod, so deckhand can reach Rex's socket.
        # Without it each container gets its own view of the volume and the socket isn't there.
        # (runc ignores these.)
        dev.gvisor.spec.mount.run.share: pod
        dev.gvisor.spec.mount.run.type: tmpfs
        dev.gvisor.spec.mount.run.options: rw,rprivate
      labels:
        yard.dev/role: sandbox
        yard.dev/sandbox: __NAME__
    spec:
__RUNTIME_CLASS__
      automountServiceAccountToken: false
      enableServiceLinks: false
      terminationGracePeriodSeconds: 60   # SIGTERM: Rex saves its sessions, then exits
      securityContext:
        runAsNonRoot: true
        runAsUser: 1000
        runAsGroup: 1000
        fsGroup: 1000
      containers:
        - name: rex
          image: yard-base:dev
          imagePullPolicy: Never
          args: [__REX_ARGS__]        # extra `rex server run` flags, such as built-in Tailscale
          env:
            - { name: YARD_SANDBOX, value: __NAME__ }
            # Out through yard-egress only (the NetworkPolicy drops anything else). Agents inherit these.
            - { name: HTTPS_PROXY, value: "http://yard-egress.yard.svc.cluster.local:3128" }
            - { name: https_proxy, value: "http://yard-egress.yard.svc.cluster.local:3128" }
            - { name: HTTP_PROXY, value: "http://yard-egress.yard.svc.cluster.local:3128" }
            - { name: http_proxy, value: "http://yard-egress.yard.svc.cluster.local:3128" }
            - { name: NO_PROXY, value: "localhost,127.0.0.1,::1,.svc,.cluster.local" }
            - { name: no_proxy, value: "localhost,127.0.0.1,::1,.svc,.cluster.local" }
            # Claude Code: no telemetry or error reports (the proxy would refuse them anyway).
            - { name: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, value: "1" }
            # claude.ai connectors go through mcp-proxy.anthropic.com, which the allowlist leaves out
            - { name: ENABLE_CLAUDEAI_MCP_SERVERS, value: "false" }
          ports:
            - { name: rex, containerPort: 7297 }
          readinessProbe:
            exec:
              command: [rex, --autostart=false, -S, "unix:///run/rex/server.sock", server, status]
            periodSeconds: 5
            timeoutSeconds: 5
          resources:
            requests: { cpu: 250m, memory: 512Mi }
            limits: { memory: 3Gi }
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: home, mountPath: /home/agent }
            - { name: run, mountPath: /run/rex }
            - { name: llm, mountPath: /var/run/yard/llm, readOnly: true }
            - { name: ts, mountPath: /var/run/yard/ts, readOnly: true }
        - name: deckhand            # types into agents only after reading their screen
          image: yard-base:dev
          imagePullPolicy: Never
          command: [/usr/bin/tini, --, /usr/local/bin/deckhand]
          ports:
            - { name: deckhand, containerPort: 7298 }
          readinessProbe:
            httpGet: { path: /healthz, port: 7298 }
            periodSeconds: 5
          resources:
            requests: { cpu: 20m, memory: 32Mi }
            limits: { memory: 128Mi }
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: home, mountPath: /home/agent }
            - { name: run, mountPath: /run/rex }
      volumes:
        - name: run
          emptyDir: { medium: Memory, sizeLimit: 16Mi }
        - name: llm                 # a model token, if a Secret yard-llm-<name> exists; else sign in by hand
          secret: { secretName: yard-llm-__NAME__, optional: true }
        - name: ts                  # a Tailscale auth key, if a Secret yard-ts-<name> exists (--tailnet)
          secret: { secretName: yard-ts-__NAME__, optional: true }
