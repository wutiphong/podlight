# 70. Why it does not scale

Status: approved · Roadmap: #70 · Branch: `feat/gateway-and-autoscaling`

## Goal

A HorizontalPodAutoscaler that stays at its size shows `<unknown>/70%` or nothing at all, and the reason is in its conditions, the metrics API, the pods' requests or the KEDA object above it. This says the reason.

## Behavior

### `!` on a HorizontalPodAutoscaler or a KEDA ScaledObject

The findings view of `!`. First what it does now: `3 replicas, wants 3 (1 to 10); CPU 82% of 70%`. Then, worst first:

- **cannot work**: the target does not exist or has no scale; `ScalingActive` False with its reason in words: no metrics (metrics-server missing or not answering, checked directly), a missing CPU or memory request on a named container, a custom or external metric nobody serves, a selector shared with another autoscaler;
- **two autoscalers on one target**;
- **held**: at the maximum (`ScalingLimited`), with how many replicas the metric asks for; at the minimum; a scale-down waiting for its stabilization window; scaling down or up turned off in `behavior`; the metric within the tolerance (10%, or the one set);
- **wants more but cannot have them**: replicas asked for but pods not ready, which leads to `why` on those pods;
- **scaled to zero**: by the autoscaler (`ScaledToZero`), or by hand, which turns an autoscaler off until someone scales up.

For a ScaledObject: the Ready, Active, Fallback and Paused conditions, the paused annotations, each trigger's health, a TriggerAuthentication that does not exist, then the autoscaler it made.

`!` on a Deployment or StatefulSet adds a line when an autoscaler holds it at its maximum or cannot work.

### List

`:hpa` stays the API server's table.

### Scaling by hand

`s` on a workload an autoscaler controls says so in the prompt: `HorizontalPodAutoscaler web (2 to 10) will change this`. When the new count is 0 it says that this turns the autoscaler off.

### Doctor

`hpa-broken` (warn): an autoscaler with `ScalingActive` or `AbleToScale` False, unless it is scaled to zero.

## Surfaces

- [ ] Terminal UI: `!` on both kinds, the line in the scale prompt
- [ ] `ctrl-p` palette entry
- [ ] `draw_help` line and key hints
- [ ] `ctrl-k` explain
- [ ] Read-only mode: only reads
- [ ] Web UI: the **Why** tab on both kinds, the line in the scale dialog
- [ ] MCP tool: `why` takes both kinds; `scale` returns the line
- [ ] README Features/Keys sections
- [ ] Config file options: the doctor's

## Acceptance criteria

1. Unit tests for each finding above, from real objects' conditions.
2. Unit tests for the numbers: what each metric type asks for (utilization, average value, value), with the tolerance, and which metric decides.
3. On kind with metrics-server: an autoscaler without CPU requests, one at its maximum under load, one whose target is missing, one within the tolerance, and one scaled to zero by hand. Each gives its finding.
4. On kind with KEDA: a cron trigger that scales from zero, a paused ScaledObject, and one with a missing TriggerAuthentication.
5. The web tab and MCP give the same findings.

## Edge cases

- **KEDA is not installed**: nothing about it is read or shown.
- **An autoscaler made by KEDA**: `!` on it names the ScaledObject, where changes belong.
- **The numbers are the controller's** from the status; podlight does not ask the metrics API for other values than the controller saw, except to say whether it answers.
- **A target kind other than Deployment, StatefulSet and ReplicaSet** (a custom resource with a scale): followed through its scale subresource.

## Out of scope

- Changing an autoscaler other than by YAML, and pausing a ScaledObject.
- VerticalPodAutoscaler, and node autoscalers (Karpenter, Cluster Autoscaler).
- ScaledJob.

## Notes

Conditions and reasons read from the v1.38.0 controller source and KEDA v2.21.2's types on 2026-12-20. Scale to zero is beta and on by default since 1.37; on older clusters `minReplicas: 0` is refused by the API server.
