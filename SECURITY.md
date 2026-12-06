# Security policy

## Reporting a vulnerability

Please report security problems privately, not in a public issue: open the
repository's **Security** tab and choose **Report a vulnerability**
(<https://github.com/wutiphong/podlight/security/advisories/new>). Only the
maintainer sees the report.

Include what you can of:
- the podlight version (`podlight --version`) and how it was installed
- what an attacker needs (for example: can create pods in some namespace,
  can reach 127.0.0.1, can get you to open a link) and what they gain
- steps or a cluster object that shows it

podlight is maintained by one person, so this is best effort: expect an
acknowledgement within a week. Once a fix is released, the advisory is
published with credit to you, unless you prefer otherwise.

## Supported versions

podlight is in alpha. Only the newest release gets fixes; upgrade with
`brew upgrade podlight`.

## What counts

podlight acts with your kubeconfig credentials and runs on your machine, so
these are in scope:
- anything in a cluster object (names, labels, images, annotations, logs)
  that makes podlight run a command, write or read a local file, or act on
  another object or cluster than the one shown
- the web UI and MCP server: reaching them without the token, from another
  site or from a port-forwarded page; doing more than `--readonly` allows
- secrets or tokens written where they should not be (logs, history, files
  readable by other users)
- the release workflow, the Homebrew formula and the published archives
  (`gh attestation verify` checks where an archive was built)

Out of scope: what your own credentials already allow (podlight deletes what
you tell it to delete), and plugins you configured to run a shell with
cluster values in the script text (see the README on plugins).
