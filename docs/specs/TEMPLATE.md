# NN. Feature name

Status: draft · Roadmap: #NN · Branch: `feat/...`

## Goal

The problem it solves for the user, in two or three sentences.

## Behavior

What the user does and what happens, view by view: keys, `:` commands, the views it opens, the confirm and flash messages, what it shows while loading and on error.

## Surfaces

Each one is either covered or says why not.

- [ ] Terminal UI: keys and commands (check for collisions with hotkeys and plugin keys)
- [ ] `ctrl-p` palette entry
- [ ] `draw_help` line and key hints
- [ ] `ctrl-k` explain entry: the API request and the kubectl/helm equivalent
- [ ] Read-only mode: what it refuses (`denied()`), and the README `--readonly` list
- [ ] Web UI: endpoint, page, explain and the read-only check
- [ ] MCP tool (marked `write` if it changes the cluster)
- [ ] README Features/Keys sections
- [ ] Config file options, if any

## Acceptance criteria

Numbered, each one checkable by a unit test or by a step on the kind cluster:

1. ...

## Edge cases

The cases decided now, each with its answer, so review does not reopen them:

- ...

## Out of scope

What it deliberately does not do (perhaps later):

- ...

## Notes

Open questions, the API calls it needs, older clusters, permissions.
