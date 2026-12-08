# Feature specs

A new feature starts as a spec in this folder, and code is written only once the spec is approved. The spec records what the feature does and the decisions taken before the code: how it behaves in each view, which edge cases matter and how they are handled, and what it deliberately leaves out.

- One file per feature, named after its roadmap number: `44-helm-install.md`. Copy [TEMPLATE.md](TEMPLATE.md).
- The spec goes on its own `docs/spec-...` branch, or as the first commit of the feature's branch. The maintainer approves it before any code is written.
- When the code shows that the spec is wrong, the spec is changed on the same branch, so it always describes what was merged.
- The review reads the spec with the diff. A finding the spec lists under "Out of scope" or decides under "Edge cases" is not a defect unless the code differs from the spec.
- Bug fixes, refactors, docs and release changes need no spec.
- Features finished before this folder existed have none; the README and the code describe them. Such a feature gets a spec when its behavior is changed substantially, written for the new behavior.
- The ROADMAP row of a planned feature links to its spec once there is one.

Status, at the top of each spec: `draft` (being written), `approved` (code may start), `done` (merged; the ROADMAP Done row has the commit).
