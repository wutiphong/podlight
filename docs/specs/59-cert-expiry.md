# 59. Certificates about to expire

Status: approved · Roadmap: #59 · Branch: `feat/troubleshoot`

## Goal

An expired TLS certificate takes a site down at once, and nothing in the cluster warns before it happens. Doctor already checks that an Ingress's TLS Secret exists. It should also say when the certificate inside is expired or about to expire, and when cert-manager is failing to renew it.

## Behavior

### TLS Secrets

Doctor already lists the Secrets of the scanned namespaces, data included. For each Secret of type `kubernetes.io/tls`, it reads the first certificate in `tls.crt` (the leaf) and its validity dates, and reports:

| Case | Severity | Check id | Message |
|---|---|---|---|
| expired | Error | `cert-expired` | `certificate expired 3 days ago (CN=shop.example.com, used by Ingress shop)` |
| expires within 14 days | Warn | `cert-expiring` | `certificate expires in 9 days (2026-12-22)` |
| expires within 30 days | Info | `cert-expiring` | as above |
| not valid yet | Warn | `cert-not-yet-valid` | `certificate is valid from 2027-01-01` |
| `tls.crt` missing or not PEM/X.509 | Info | `cert-unreadable` | `tls.crt is not a readable certificate` |

- The message names the subject's CN (or the first DNS SAN when there is no CN).
- It also names the Ingresses that use the Secret (doctor already collects them).
- When cert-manager manages the Secret (annotation `cert-manager.io/certificate-name`), it adds `managed by cert-manager Certificate X`. cert-manager renews ahead of expiry, so its Info-level `expires within 30 days` is left out: renewal is expected then. Expired or within 14 days still shows, because by then renewal has failed.

### cert-manager Certificates

When the `certificates.cert-manager.io` kind exists (found through discovery), doctor lists Certificates in the scanned namespaces. A Certificate whose `Ready` condition is `False` is a Warn, `cert-not-ready`, with the condition's reason and message, for example `Issuing certificate as Secret does not exist` or an ACME failure. When the kind does not exist, nothing is said.

### Where it shows

- The doctor report (`:doctor`, `podlight doctor`, the web Doctor page and the MCP `doctor` tool) under the Secret, or under the Certificate kind. The grade counts these findings like any other finding.
- The details pane (`i`) on a Secret row shows its findings, as it does for other kinds.
- The Secret list's wide columns (`w`) add `EXPIRES` (`in 9d`, `3d ago`) for TLS Secrets.

The certificate is parsed by podlight's own small DER reader, about 80 lines. It walks `Certificate → TBSCertificate → validity` and the subject's CN, and reads UTCTime and GeneralizedTime. There is no new dependency.

## Surfaces

- [ ] Terminal UI: no new keys; doctor findings and the `EXPIRES` wide column.
- [ ] `ctrl-p` palette: none, nothing new to open.
- [ ] `draw_help`: none.
- [ ] `ctrl-k` explain: doctor's entry adds the Certificate list request, and an `openssl x509 -enddate` line for a TLS Secret (`kubectl get secret X -o jsonpath='{.data.tls\.crt}' | base64 -d | openssl x509 -noout -enddate`).
- [ ] Read-only mode: only reads.
- [ ] Web UI: the Doctor page shows the findings, and the Secret list's wide column too.
- [ ] MCP: covered by `doctor`; its description lists the certificate checks.
- [ ] README: doctor's list of checks.
- [ ] Config file: none. The 14- and 30-day thresholds are fixed.

## Acceptance criteria

1. Unit tests:
   - the DER reader on certificates made with `openssl` (RSA and ECDSA, UTCTime and GeneralizedTime, with and without CN), embedded as test fixtures;
   - garbage, an empty `tls.crt` and a PEM private key in `tls.crt` give `cert-unreadable` without a panic;
   - the severity for -1, 0, 13, 14, 29, 30 and 31 days;
   - a cert-manager Secret at 20 days gives nothing, and at 10 days gives a Warn.
2. On kind, TLS Secrets with certificates that are expired, expire in 5 days, and expire in 1 year give Error, Warn and nothing. The `EXPIRES` column shows them.
3. With cert-manager installed on kind, a Certificate whose Issuer does not exist shows `cert-not-ready`.
4. `podlight doctor -o json` carries the new check ids.

## Edge cases

- **A chain in `tls.crt`**: only the first certificate (the leaf) is read. An intermediate that expires sooner is not checked.
- **Secrets doctor cannot list** (forbidden): doctor already reports the kind as not listed.
- **The time on the machine running podlight is wrong**: the days are counted from it, as everything else in doctor is.
- **System namespaces** in an all-namespace scan: expired or expiring certificates there still show (an expired webhook certificate breaks the cluster), and `cert-unreadable` is left out, like other hygiene findings.

## Out of scope

- Certificates outside Secrets: webhook `caBundle`s, the API server's own certificate, kubeconfig client certificates.
- Checking the chain, revocation, or that the certificate matches the Ingress's hosts.
- Renewing anything.

## Notes

- Opaque Secrets that happen to hold a certificate are not read. Only the `kubernetes.io/tls` type is.
