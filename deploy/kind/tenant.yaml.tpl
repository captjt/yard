# One tenant: its namespace, the templates it may use, what Yard may do there, and how its
# sandboxes are walled in. deploy/kind/up fills in __NS__ and __TEMPLATES__ for each.
apiVersion: v1
kind: Namespace
metadata:
  name: __NS__
---
apiVersion: yard.dev/v1alpha1
kind: YardTenant
metadata:
  name: __NS__
spec:
  templates: __TEMPLATES__
---
# The controller, in this namespace only: its records, each sandbox's pod, volume and files, and
# the network policies of its templates' services.
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: { name: yard-controller, namespace: __NS__ }
rules:
  - apiGroups: [yard.dev]
    resources: [yardsandboxes, yardtasks]
    verbs: [get, list, watch, create, update, patch, delete]
  - apiGroups: [agents.x-k8s.io]
    resources: [sandboxes]
    verbs: [get, list, watch, create, delete]
  - apiGroups: [""]
    resources: [pods]
    verbs: [get, list, watch]
  - apiGroups: [""]
    resources: [persistentvolumeclaims]
    verbs: [get, list, watch, create, delete]
  - apiGroups: [""]
    resources: [secrets]
    verbs: [get, list, watch, create, update, delete]
  - apiGroups: [networking.k8s.io]
    resources: [networkpolicies]
    verbs: [get, list, watch, create, update, patch, delete]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: yard-controller, namespace: __NS__ }
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: Role, name: yard-controller }
subjects: [{ kind: ServiceAccount, name: yard-controller, namespace: yard-system }]
---
# yard-egress: which pod an address is, and which hosts its template allows.
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: { name: yard-egress, namespace: __NS__ }
rules:
  - apiGroups: [""]
    resources: [pods]
    verbs: [get, list, watch]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: yard-egress, namespace: __NS__ }
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: Role, name: yard-egress }
subjects: [{ kind: ServiceAccount, name: yard-egress, namespace: yard-system }]
---
# In: only the controller (the gateway, and the idle check's deckhand calls) reaches a sandbox.
# Rex's listener admits anyone who reaches it.
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: { name: yard-sandbox-ingress, namespace: __NS__ }
spec:
  podSelector:
    matchLabels: { yard.dev/role: sandbox }
  policyTypes: [Ingress]
  ingress:
    - from:
        - namespaceSelector:
            matchLabels: { kubernetes.io/metadata.name: yard-system }
          podSelector:
            matchLabels: { app: yard-controller }
      ports:
        - { port: 7297, protocol: TCP }   # Rex
        - { port: 7298, protocol: TCP }   # deckhand
---
# Out: DNS and the egress proxy, nothing else: no other sandbox, not Yard, not the node or the
# API server. A template's egress.services add rules of their own (yard-services-<template>).
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: { name: yard-sandbox-egress, namespace: __NS__ }
spec:
  podSelector:
    matchLabels: { yard.dev/role: sandbox }
  policyTypes: [Egress]
  egress:
    - to:
        - namespaceSelector:
            matchLabels: { kubernetes.io/metadata.name: kube-system }
          podSelector:
            matchLabels: { k8s-app: kube-dns }
      ports:
        - { port: 53, protocol: UDP }
        - { port: 53, protocol: TCP }
    - to:
        - namespaceSelector:
            matchLabels: { kubernetes.io/metadata.name: yard-system }
          podSelector:
            matchLabels: { app: yard-egress }
      ports:
        - { port: 3128, protocol: TCP }
