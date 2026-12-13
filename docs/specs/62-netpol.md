# 62. NetworkPolicy map

Status: approved · Roadmap: #62 · Branch: `feat/insights`

## Goal

When a request between two pods is dropped, NetworkPolicies are a usual suspect and hard to read: a pod is isolated by any policy that selects it, and allowed traffic is the union of all their rules. This shows, for a pod, which policies apply and what they let in and out, and answers "may pod A reach pod B on this port", worked out from the policies.

## Behavior

### Policy rules, as Kubernetes defines them

- A pod is **isolated for ingress** when any policy in its namespace selects it (`podSelector`) and has `Ingress` in `policyTypes`. It is isolated for egress the same way. A policy without `policyTypes` counts as Ingress, plus Egress when it has egress rules.
- An isolated direction allows only what some rule of some selecting policy allows (the union). A direction that is not isolated allows everything.
- **Peers**:
  - `podSelector` alone means pods in the policy's namespace;
  - `namespaceSelector` alone means all pods in matching namespaces;
  - both means pods matching both;
  - `ipBlock` means a CIDR with `except`s, matched against pod IPs.
- **Ports**: a number or a named port (resolved against the destination pod's container ports), with an optional `endPort`, and the protocol (TCP by default).
- A connection from A to B on port P is allowed when **A's egress** allows B:P and **B's ingress** allows A:P.

### Terminal UI

- `:netpol` on a selected pod, or `:netpol POD [-n NS]`, opens a text view `NetPol(pod/web-1)`:
  - **Ingress**: isolated or not; each selecting policy by name, with its rules written out, e.g. `from pods app=frontend in namespaces team=shop, on TCP 8080`.
  - **Egress**: the same.
  - A warning when a selecting policy allows nothing in a direction (`policyTypes: [Ingress]` with no rules): `denies all ingress`.
- `:reach A B PORT[/PROTO]` asks whether pod A may reach pod B. Pods are named as `ns/name` or `name` in the current namespace. The answer is a text view:
  - `allowed` or `denied`;
  - for each direction, the policies that decide it, and on denial what is missing, e.g. `B's ingress: policy api-allow allows only app=frontend; A has app=batch`.
- On the policy list (`:netpol` with no pod selected, or `:networkpolicies`), `enter` on a policy lists the pods it selects.

### Web UI

- A pod's page gets a **Network** tab with the same text.
- A **Reach** form on the NetworkPolicies list page: pod A, pod B, port. It shows the answer.

### MCP

Two read tools:
- `network_policies`: arguments namespace and pod. It returns the policies, isolation and rules.
- `can_reach`: arguments `from` (ns/pod), `to` (ns/pod), port, protocol. It returns allowed or denied and the reasons.

## Surfaces

- [ ] Terminal UI: `:netpol`, `:reach`, `enter` on a policy. No single-key binding; both are in the palette.
- [ ] `ctrl-p` palette: "Network policies of this pod", "Can this pod reach…".
- [ ] `draw_help`: both commands.
- [ ] `ctrl-k` explain:
  - the requests (NetworkPolicies of the namespace, the Namespaces with their labels, the pods);
  - `kubectl get networkpolicy -n NS -o yaml`;
  - `kubectl describe networkpolicy`.
- [ ] Read-only mode: only reads.
- [ ] Web UI: the Network tab, the Reach form, and the endpoints `GET /api/netpol` and `GET /api/reach`.
- [ ] MCP: `network_policies`, `can_reach` (read).
- [ ] README: Features.
- [ ] Config file: none.

## Acceptance criteria

1. Unit tests for the rules above:
   - no policy means allowed;
   - an isolating policy with no rules denies;
   - the union of two policies;
   - each of the three peer kinds;
   - `podSelector` with `namespaceSelector` together;
   - `matchExpressions` (In, NotIn, Exists, DoesNotExist);
   - `ipBlock` with `except` against a pod IP;
   - named ports and `endPort`;
   - UDP against TCP;
   - egress denied while ingress is allowed;
   - `policyTypes` defaulting.
2. On kind (kindnet enforces NetworkPolicy), in a test namespace: a deny-all policy and an allow from `app=frontend` on 80. `:reach` gives `allowed` from a frontend pod and `denied` from another pod, and `kubectl exec ... wget` agrees in both cases.
3. The web Network tab, the Reach form and the MCP tools give the same answers.

## Edge cases

- **A CNI that does not enforce NetworkPolicy** (it cannot be detected reliably): the views say at the top that the result is what the policies say, and that the network plugin must enforce them.
- **A pod without an IP yet**: `ipBlock` rules cannot match it, and this is said.
- **Host-network pods**: policies do not apply to them, and this is said.
- **Traffic to Services**: `:reach` takes pods, not Services. A Service name gives a hint to pick one of its pods.

## Out of scope

- AdminNetworkPolicy and CNI-specific policies (Cilium, Calico CRDs).
- Sending real traffic to test.
- A graph drawing of the whole namespace.

## Notes

- A selector's `matchLabels` and `matchExpressions` are evaluated by podlight; the logic goes in `src/netpol.rs` with its tests.
