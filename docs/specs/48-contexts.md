# 48. Manage kubeconfig contexts

Status: done · Roadmap: #48 · Branch: `feat/contexts`

## Goal

`:ctx` lists the kubeconfig's contexts and switches between them, but to rename one, remove an old one, or add a cluster from a kubeconfig file someone sent you (a cloud console download, a kind or k3s file), you leave podlight and run `kubectl config ...` or edit `~/.kube/config` by hand. This lets you do those from the contexts view, without kubectl.

## Behavior

All of it is in the contexts view (`:ctx`). The current context keeps its `(*)` mark, and a new **DEFAULT** mark shows the kubeconfig's `current-context` (what kubectl uses), which can differ from the one podlight is on.

- **Rename (`R`)**: a prompt pre-filled with the name. On enter, the context entry is renamed in the file that defines it. Every file whose `current-context` names it is changed too (kubectl falls through to the next file that sets one). If podlight is on that context, it connects again under the new name (as a switch does), so the header, kubectl commands and history use it; the web UI does the same for its own context. Refused: an empty name, a name another context has, or the same name.
- **Delete (`ctrl-d`)**: a confirm naming the context and its file: `Delete context NAME from ~/.kube/config? (its cluster CLUSTER and user USER are used by no other context and go too)`. Only the context entry goes, plus its cluster and user entries when no other context uses them (so no credentials are left behind with nothing pointing at them). Refused for the context podlight is on ("switch to another context first"). Every file whose `current-context` names it has that line cleared.
- **Set as default (`D`)**: writes `current-context: NAME`, as `kubectl config use-context` does, so kubectl and new shells use it: in the file that sets it now, else the first file that exists, else (none exists) the last one, which is created. Switching with enter stays podlight-only, as today.
- **Add from a file (`a`, or `:ctx add PATH`)**: a prompt for a path (`~` works; no tab completion). podlight reads the file as a kubeconfig and copies its contexts, clusters and users into the main kubeconfig:
  - The confirm lists what comes in: `Add 1 context (kind-dev: cluster kind-dev, user kind-dev) from ~/Downloads/dev.yaml to ~/.kube/config?`
  - A name that is already there with different content is renamed by appending `-2`, `-3`... (contexts point at the renamed cluster and user), and the confirm says so. An entry identical to one already there is not copied twice.
  - File paths inside the added file (`certificate-authority`, `client-certificate`, `client-key`, `tokenFile`) are made absolute, relative to the added file, so they still work from `~/.kube/config`. `exec` credential plugins are copied as they are.
  - Its `current-context` is ignored. The view reloads with the new contexts, and the cursor goes to the first one added.
- Every write re-reads the file just before writing (another kubectl may have changed it), checks the entry is still as shown (else "the kubeconfig changed meanwhile; look again"), and writes atomically (a temporary file in the same folder, renamed over it), keeping the file's mode. Before its first change in a session, podlight saves a copy as `FILE.podlight-backup` (mode 0600), and the flash after each change names it.
- **Several kubeconfig files** (`KUBECONFIG=a:b`): a context is renamed or deleted in the file that defines it. `current-context` and added contexts go to the first file, as kubectl does. A NAME that two files define is changed in the first file only, since that is the one kubectl uses.
- **Errors**: a file that is not a kubeconfig ("not a kubeconfig: no contexts, clusters or users"), a file that cannot be read or written, or a kubeconfig podlight cannot parse is refused with a flash, and nothing is written.

## Surfaces

- [x] Terminal UI: `R`, `ctrl-d`, `D`, `a` in the contexts view; `:ctx add PATH`. User hotkeys and plugin keys still win, as everywhere.
- [x] `ctrl-p` palette: "Rename context", "Delete context", "Set as kubectl's default context", "Add contexts from a kubeconfig file"
- [x] `draw_help` line and the view's key hints
- [x] `ctrl-k` explain: the kubectl equivalents: `kubectl config rename-context OLD NEW`, `kubectl config delete-context NAME` (plus `delete-cluster` and `delete-user` for the orphans), `kubectl config use-context NAME`, `KUBECONFIG=~/.kube/config:FILE kubectl config view --flatten`. No API request: these only touch local files.
- [x] Read-only mode: allowed. `--readonly` guards the cluster, and these change only local files, as saving the theme or columns does. The README `--readonly` paragraph says so.
- [x] Web UI: a **Manage…** button beside the context dropdown opens a dialog listing the contexts (kubectl's default and the page's own context marked) with Rename, Delete and Set as default per row, **Add from kubeconfig…** taking pasted kubeconfig text (the page cannot read a path on your disk; relative file paths in pasted text are refused, naming the field, since there is nothing to resolve them against), and **How** with the kubectl equivalents. Endpoints: `GET /api/contexts`, and `POST /api/contexts/{rename,delete,default,add}` taking the context as the page saw it (name, cluster, user, file: "changed meanwhile" is a 409); delete and add take `plan: true` for the confirm's text. The POSTs are refused in read-only mode on the web for now (the page can be reached by anything holding its token, so writing credentials stays off there); the dialog then only lists. Deleting the page's own context is refused; renaming it keeps the page on it.
- [x] MCP: none. An agent rewriting your kubeconfig, which holds your credentials, is not something to offer; `list_contexts` and `use_context` stay as they are.
- [x] README Features/Keys sections
- [x] Config file options: none

## Acceptance criteria

On kind with a throwaway `KUBECONFIG` (a copy of the real one in the scratchpad):

1. `R` on a context not in use: renamed in the file; `kubectl config get-contexts` shows the new name, and `current-context` follows when it pointed at it.
2. `R` on the context podlight is on: header shows the new name, and listing pods still works.
3. `ctrl-d` on another context: the confirm names the orphaned cluster and user; after it, all three are gone and other contexts are untouched. `ctrl-d` on the current one is refused.
4. `D`: `kubectl config current-context` prints that name.
5. `a` with the file `kind get kubeconfig --name X` writes: the context appears and enter switches to it. Adding it again adds nothing ("already there"). Adding a file whose names clash with different content adds `-2` names, and they work.
6. An added file with `certificate-authority: ca.crt` beside it works from the main kubeconfig (path made absolute).
7. Changing the file with `kubectl config rename-context` while the view is open, then `R` on that context: refused with "changed meanwhile".
8. `FILE.podlight-backup` exists after the first change, mode 0600, holding the file as it was.
9. With `KUBECONFIG=a:b`, renaming a context defined in `b` changes `b` only.
10. Unit tests: rename/delete/add on kubeconfig YAML text (orphans, `-2` renaming, identical entries, relative paths, unknown fields kept).

## Edge cases

- Unknown fields, `preferences`, `extensions` and the order of entries are kept: the file is edited as YAML, not rebuilt from kube-rs's typed `Kubeconfig`. Comments are lost, as with kubectl.
- Deleting a context whose cluster another context still uses: only the context goes; the confirm says the cluster and user stay because CTX uses them.
- Deleting the last context: allowed (the file keeps its other sections); podlight is still connected and says so.
- A context whose cluster or user entry is missing (a broken kubeconfig): rename and delete still work; the confirm leaves out what is not there.
- Adding a file with `exec` plugins (EKS, GKE): copied as is; whether the plugin is installed is checked only on switching.
- A path that is a folder, or a file over 1 MiB: refused.
- A file whose sections are not lists of named entries (`users: [alice]`), or not a mapping at all: refused as not a kubeconfig, before anything is changed. The same check applies to the kubeconfig files themselves.
- Entry names kubectl reads as text (`name: 2024`) are names here too; an entry with no name is skipped.
- The web UI's context renamed in the terminal UI (or the other way round): the other keeps its connection under the old name until it switches. The page refuses to delete a context with its cluster and user while its own name is gone from the kubeconfig.
- Changes from the terminal UI and the web UI in one process are made one at a time (a lock from reading the file to renaming the new one over it).
- The web UI and the MCP server have their own connection: a rename or delete there does not move the terminal UI's, and vice versa. Each re-reads the kubeconfig when it lists contexts.

## Out of scope

- Editing a context's cluster, user or namespace fields (use `kubectl config set-context`, or `$EDITOR` on the file).
- Creating a context from scratch (server URL, token) by hand.
- Several clusters open at once.
- Merging from a URL or from a cloud CLI (`aws eks update-kubeconfig` and the like do that already).

## Notes

- kube-rs `Kubeconfig::read()` merges `KUBECONFIG`; for writing, each file is read on its own as `serde_yaml::Value` (with the config file's size and nesting caps) to find which defines what.
- `ContextInfo` gains the file that defines the context and whether it is the kubeconfig default.
- The connection podlight holds (`Kube`) keeps its parsed copy; after a change it reloads the list from disk, and only a rename of the current context updates `Kube::context` (the connection itself does not change).
