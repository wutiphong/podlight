# 53. Start view from the config file

Status: done · Roadmap: #53 · Branch: `feat/start-view`

## Goal

podlight always opens on the overview, unless `-c` names another view on each run. Someone who goes straight to the same place every time has to type it every time: pods, the xray tree of a namespace, Helm releases, the pulses, the doctor report. A `start:` line in the config file makes that the first view, and `-c` takes the same values for one run.

## Behavior

### `start:` in the config file

```yaml
start: xray            # any : command that opens a view
# start: pods
# start: workloads all
# start: helm
# start: pulses
# start: doctor
# start: "xray deploy shop"
```

- The value is a `:` command, written as it would be typed after `:` (without the colon). Arguments and config aliases work as they do at the prompt.
- At startup the overview opens first, as today. The command runs on top of it as if typed, once discovery has finished (a moment after startup), so a name means what it means at the prompt: a CRD's short name, not a built-in resource it happens to be a prefix of. If discovery fails, it still runs (built-in views need no discovery) and a resource gets the usual error.
- The start command is dropped if the user presses a key or clicks before it runs, or switches context: it never replaces a view the user opened. A key press says so in the flash.
- What the flash showed before (the web UI's URL, the config file ignored, a theme warning) stays, unless the start command has something more important to say (an error over a warning or a note).
- The command is logged to the activity history (`:history`) as a typed one is, with the read of its view. `esc` from the start view goes back to the overview, as it does for a command typed later. `[` `]` and `-` history see it as the first command.
- No `start:` line means the overview, as today.
- The namespace in use (`-n`, `-A`, or the context's) applies to the start view unless the command names its own, as `:pods all` does.

### `-c`

- `-c` / `--command` takes the same values, `-c "xray shop"`. It wins over `start:` for that run.
- `-c overview` (or `home`) opens only the overview, even when the config file has a `start:`.
- Today `-c pods` makes the pod list the bottom of the stack, so `esc` does nothing there. From now on it works like any start command: the overview sits underneath, and `esc` goes to it. This is one rule for both ways.

### Commands that are refused or wrong

- A command that does not open a view is refused when it would run (after discovery, so a cluster resource named `mouse` or `xray` wins over those commands, as at the prompt), so that podlight cannot quit or change something on its own the moment it opens. The overview stays and the flash says, for example, `start: "quit" does not open a view, showing the overview`. The refused commands:
  - `quit`, `q`, `help` (`h`, `?`)
  - `ctx` with a context name (switching contexts); `:ctx` alone opens the contexts view and is fine
  - `theme` with a name, `mouse`, `web` (`webui`), `mcp`, `kubectl` (`how`)
  - `pf` (`portforward`) with arguments
  - `new`
- An unknown command, or a resource the cluster does not have, gets the same error as at the prompt, in the flash, over the overview.
- A `start:` that is not a string (a list, a number) makes the config file fail to load, as other wrong types do today.

## Surfaces

- [x] Terminal UI: the start command, the `-c` change, and the refusal flash.
- [x] `ctrl-p` palette: none. It is a startup setting.
- [x] `draw_help`: none. The help lists keys and commands, not config lines.
- [x] `ctrl-k` explain: none. The start view's own entry applies.
- [x] Read-only mode: nothing new. Commands run under the same `denied()` checks as when typed, and the refused list keeps anything that changes the cluster from running on its own.
- [x] Web UI: none. The page has its own landing page and the config editor already shows the whole file. Perhaps later as a separate item.
- [x] MCP: none. MCP has no views.
- [x] README: the config example (`start:`), the `-c` line in Usage, and the `--help` text.
- [x] Config file: `start` (string, optional).

## Acceptance criteria

1. Unit tests for which start commands are allowed:
   - `pods`, `xray`, `workloads all`, `helm`, `pulses`, `doctor`, `ctx` and `overview` are allowed.
   - `quit`, `ctx kind-x`, `theme dark`, `mouse`, `web` and `new` are refused.
2. A unit test that the config file reads `start: "xray demo"`.
3. On kind, with `start: xray` in the config: podlight opens on the xray tree of the namespace given by `-n`, and `esc` goes to the overview.
4. With `-c pods` and `start: xray`: the pod list opens. With `-c overview`: only the overview opens.
5. With `start: quit`: podlight stays open on the overview and shows the refusal flash.
6. With `start: nosuch`: the overview and the usual unknown-command error.
7. With `start:` naming a CRD's plural: its list opens once discovery finishes.

## Edge cases

- `start: overview` is the same as no `start:`.
- `start:` with an alias: the alias expands as at the prompt. When it expands to a refused command, it is refused.
- The context switches later (`:ctx`): the start command does not run again. It is only for startup.
- `-c` given an empty string: the same as no `-c`, so `start:` applies.

## Out of scope

- A start view for the web UI.
- Several start views, or one per context.
- Setting `start:` from inside the TUI (like `:theme` saving the theme).

## Notes

- `App::new` keeps opening the overview. After the config file is loaded and the servers have started, `main` hands the start command (from `-c`, else `start:`) to `App::start`, which checks it against the refused list and keeps it until `Msg::Discovered`, where it runs through `run_command`.
- The `--help` text for `-c` changes from "overview (default), or a resource such as pods" to "the first view, as a : command (pods, xray, helm...); overrides the config's start".
