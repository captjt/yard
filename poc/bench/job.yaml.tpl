# One benchmark run. __RUNTIME__ is runc or gvisor; __RUNTIME_CLASS__ is a runtimeClassName line or nothing.
apiVersion: batch/v1
kind: Job
metadata:
  name: bench-__RUNTIME__
  namespace: yard-bench
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 86400
  template:
    spec:
__RUNTIME_CLASS__
      restartPolicy: Never
      securityContext: { runAsUser: 1000, runAsGroup: 1000, fsGroup: 1000 }
      containers:
        - name: bench
          image: yard-bench:dev
          imagePullPolicy: Never
          command: [/usr/local/bin/yard-bench]
          env:
            - { name: RUNTIME, value: __RUNTIME__ }
            - { name: JOBS, value: "4" }
          resources:
            requests: { cpu: "4", memory: 2Gi }
            limits: { cpu: "4", memory: 4Gi }
          volumeMounts:
            - { name: work, mountPath: /work }
            - { name: bench, mountPath: /bench, readOnly: true }
      volumes:
        - name: work
          emptyDir: {}
        - name: bench
          hostPath: { path: /var/local/yard-bench, type: Directory }
