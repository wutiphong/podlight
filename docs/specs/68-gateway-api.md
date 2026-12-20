# 68. Gateway API: the path of a request

Status: done · Roadmap: #68 · Branch: `feat/gateway-and-autoscaling`

## Goal

ingress-nginx is no longer maintained, and clusters move to the Gateway API. A request there crosses a GatewayClass, a Gateway's listener, a route, a Service and its pods, each written by someone else. When it fails, the cause is in one object's status that nobody looked at. This walks the path and names the first broken step.

## Behavior

### `!` on a Gateway or a route

`!` ("why") also works on Gateway, HTTPRoute, GRPCRoute, TLSRoute, TCPRoute and UDPRoute, and on Ingress. It opens the same findings view: the path drawn as steps, each marked, then a finding for each broken one.

```
✗ HTTPRoute shop/web: some requests do not reach a pod
    ✓ GatewayClass  example  accepted
    ✓ Gateway       infra/public  programmed, 203.0.113.10
    ✓ Listener      https :443  HTTPS *.example.com, 3 routes
    ✓ Attached      infra/public (https)  accepted
    ✗ Backend       rule 2 → cart:8080  Service cart has no port 8080
```

What is checked, in this order:

1. **GatewayClass**: exists; Accepted.
2. **Gateway**: Accepted and Programmed; has an address.
3. **Listener**: Accepted, Programmed, ResolvedRefs, not Conflicted; the TLS Secret exists and its certificate has not expired (the doctor's check).
4. **Attachment**: for each parent of the route, the Accepted condition with its reason (`NotAllowedByListeners`, `NoMatchingListenerHostname`, `NoMatchingParent`...) said in words, with the listener's hostnames and allowed namespaces beside the route's. A parent without a status: no controller has picked it up.
5. **Backends**, per rule: the ResolvedRefs condition; the Service exists and has the port; a Service in another namespace has a ReferenceGrant; its EndpointSlices have a ready endpoint. No ready pod leads to `why` on the pods. Weights of 0 are said.

For a Gateway, the view also lists the routes attached to each listener. For an Ingress: its IngressClass, the Services, ports and endpoints, and the TLS Secrets.

### Doctor

- `ingress-nginx` (warn, once for the cluster): an IngressClass whose controller is `k8s.io/ingress-nginx` exists, with the number of Ingresses using it: it gets no security fixes since March 2026.
- `route-broken` (error): a route whose parent says Accepted or ResolvedRefs False, with the reason.
- `gateway-not-ready` (error): a Gateway that is not Accepted or not Programmed for over 5 minutes.

## Surfaces

- [x] Terminal UI: `!` on those kinds, with the key hint
- [x] `ctrl-p` palette entry
- [x] `draw_help` line
- [x] `ctrl-k` explain
- [x] Read-only mode: only reads
- [x] Web UI: the **Why** tab on those kinds
- [x] MCP tool: `why` takes these kinds
- [x] README Features/Keys sections
- [x] Config file options: none

## Acceptance criteria

1. Unit tests for each check above, and for the order: the first broken step is the headline.
2. Unit tests for ReferenceGrant: the right namespace and kind, a named and an unnamed target, none.
3. On kind with a Gateway API controller: a route that works answers a request from inside the cluster, and the view has no finding. Then, one at a time: a wrong port, a missing Service, no ready pod, a hostname no listener has, and a Service in another namespace without a grant. Each gives its finding, and the request fails.
4. An Ingress with a missing Service and one that works.
5. The web tab and MCP give the same findings.

## Edge cases

- **The Gateway API is not installed**: nothing changes; the doctor skips its checks without a warning.
- **Several parents**: each has its own path; the route is broken when none works, and warned when some do not.
- **A parent that is a Service** (service mesh): named, not followed.
- **A backend that is not a Service**: named, not followed; the ResolvedRefs condition still counts.
- **Conditions older than the object** (`observedGeneration`): said to be out of date, not read as the answer.
- **An ExternalName Service or one without a selector**: endpoints are not required of the first, and are read from EndpointSlices for the second.

## Out of scope

- Sending a test request, live traffic, mesh configuration, and controllers' own policies.
- Converting an Ingress to routes.
- BackendTLSPolicy and the experimental channel's other kinds.

## Notes

Kinds are read in the version discovery gives, as JSON, so `v1` and `v1beta1` both work. Conditions and reasons checked against the Gateway API types (release v1.7.1) on 2026-12-20.
