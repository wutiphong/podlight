# 62. NetworkPolicy map

Status: done · Roadmap: #62 · Branch: `feat/insights`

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
- A namespace's labels always include `kubernetes.io/metadata.name` (the API server sets it), so a namespace podlight may not read still matches by name, and this is said. Namespaces are read only when a policy has a namespaceSelector.
- A connection from A to B on port P is allowed when **A's egress** allows B:P and **B's ingress** allows A:P.

### Terminal UI

- `:policies` on a selected pod (or the pod whose containers are listed), or `:policies POD [-n NS]` (`ns/name` too), opens a text view `NetPol(pod/web-1)`:
  - **Ingress**: isolated or not; each selecting policy by name, with its rules written out, e.g. `from pods app=frontend in namespaces team=shop, on TCP 8080`.
  - **Egress**: the same.
  - A warning when a selecting policy allows nothing in a direction (`policyTypes: [Ingress]` with no rules): `denies all ingress`.
- `:reach A B PORT[/PROTO]` asks whether pod A may reach pod B. Pods are named as `ns/name` or `name` in the current namespace. The port may also be the name of one of B's container ports (`http`), resolved before the policies are read. The answer is a text view:
  - `allowed` or `denied`;
  - for each direction, the policies that decide it, and on denial what is missing, e.g. `B's ingress: policy api-allow allows only app=frontend; A has app=batch`.
- On the policy list (`:policies` with no pod selected, `:netpol` or `:networkpolicies`), `enter` on a policy lists the pods it selects: the pod list with its podSelector as the label selector (`app=api`, `tier in (a,b)`, `!debug`), so it stays live.
- `netpol` stays kubectl's short name for NetworkPolicies: `:netpol NS` lists a namespace's policies as before. The pod view is `:policies`, which comes before any resource of that name (a policy engine's `policies` stays reachable by its short or full name); `:policies all` and `:policies -n NS` list the policies of every namespace or of one.
- Both views refresh with `ctrl-r`. In the palette, "Network policies of this pod" runs `:policies`, and "Can this pod reach…" opens the `:` prompt with `reach NS/POD ` for the rest. With no pod selected they read "Network policies of this namespace" and "Can pod A reach pod B…". Completion offers the pods of the pod list on screen for both commands.

### Web UI

- A pod's page gets a **Network** tab with the same text.
- A **Reach** form on the NetworkPolicies list page: pod A, pod B, port. It shows the answer in a dialog, with a **kubectl…** button for its explain.
- `GET /api/netpol` without a pod gives the namespace's policies, as the MCP tool does.

### MCP

Two read tools:
- `network_policies`: arguments namespace and pod. It returns the policies, isolation and rules. Without a pod: every policy of the namespace, the pods it selects now, its rules, and the pods no policy selects.
- `can_reach`: arguments `from` (ns/pod), `to` (ns/pod), port, protocol. It returns allowed or denied and the reasons.

## Surfaces

- [x] Terminal UI: `:policies`, `:reach`, `enter` on a policy. No single-key binding; both are in the palette.
- [x] `ctrl-p` palette: "Network policies of this pod", "Can this pod reach…".
- [x] `draw_help`: both commands.
- [x] `ctrl-k` explain:
  - the requests (NetworkPolicies of the namespace, the Namespaces with their labels, the pods);
  - `kubectl get networkpolicy -n NS -o yaml`;
  - `kubectl describe networkpolicy`.
- [x] Read-only mode: only reads.
- [x] Web UI: the Network tab, the Reach form, and the endpoints `GET /api/netpol` and `GET /api/reach`.
- [x] MCP: `network_policies`, `can_reach` (read).
- [x] README: Features.
- [x] Config file: none.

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
2. On kind (kindnet enforces NetworkPolicy), in a test namespace: a deny-all policy and an allow from `app=frontend` on 80. `:reach` gives `allowed` from a frontend pod and `denied` from another pod, and `kubectl exec ... wget` agrees in both cases. (Checked on kind 1.37 with kindnet: both wgets worked before the policies, then only the frontend's; an egress policy towards `team=db` namespaces on 5432 also stopped the frontend's wget, and `:reach` said why.)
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
