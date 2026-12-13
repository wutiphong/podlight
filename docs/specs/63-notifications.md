# 63. Notifications

Status: done · Roadmap: #63 · Branch: `feat/insights`

## Goal

podlight is often left open in a terminal tab while the user works elsewhere. When a pod starts crash-looping or a warning shows up in the namespace being watched, the user should hear about it without looking.

## Behavior

### What notifies

- New Warning events in the namespace scope of the view on top: one namespace, a set, or all. A list, `:workloads`, `:xray` or `:events` on top gives its own namespace; other views (the overview, YAML, logs) the current namespace, the same scope as `:warnings`. The scope is followed when the user changes namespace.
- Read through a watch on events with field selector `type=Warning`. Only events newer than when notifications were turned on count.
- Only these reasons notify:
  - `BackOff` (crash loop and image pull back-off);
  - `Failed`;
  - `FailedScheduling`;
  - `FailedMount`;
  - `Unhealthy`;
  - `Evicted`;
  - `OOMKilling`;
  - `FailedCreate`;
  - `NodeNotReady`.
  Others are too frequent to be useful.
- **Grouping**:
  - one notification per object and reason every 10 minutes;
  - at most one notification every 15 seconds overall; more in that time are joined: `3 new problems in shop: web-1 BackOff, …`.

### How it notifies

The config file's `notify:` takes:

- `off`, the default;
- `bell`: the terminal bell (BEL). Most terminals mark the tab or bounce the dock.
- `terminal`: the terminal's notification escape, OSC 9 (`ESC ] 9 ; text BEL`). iTerm2, WezTerm, Ghostty, Windows Terminal and kitty show it as a desktop notification. It works over SSH because the terminal shows it, and terminals that do not know it ignore it.
- `desktop`: the local system's notifier, `osascript -e 'display notification …'` on macOS or `notify-send` on Linux.
  - When it is missing, a flash says so once, and `terminal` is used instead.
  - Under SSH (`SSH_CONNECTION` set), `desktop` would notify the remote machine, so `terminal` is used and a flash says why.

The notification text is `podlight: web-1 in shop: BackOff — Back-off restarting failed container app`, cut to 200 characters.

### Terminal UI

- `:notify [off|bell|terminal|desktop]` changes it for this run. With no argument, it shows the current value.
- `:notify save` writes it to the config, rewriting only the `notify:` line, as `:theme` does with its line.
- When on, the footer shows `🔔` (and `N` in the `mono`, `green-screen` and `amber-screen` themes, which avoid emoji). A flash also shows the text while podlight is on screen.
- `notify` is a new key in the config file. The config check accepts only the four values.

## Surfaces

- [x] Terminal UI: `:notify`, the footer mark and the flash.
- [x] `ctrl-p` palette: "Notifications: on" (`:notify desktop`, which falls back to `terminal` as above) or "Notifications: off".
- [x] `draw_help`: `:notify`.
- [x] `ctrl-k` explain: while notifications are on, every view's explanation ends with the watch request (`events?fieldSelector=type=Warning&watch=1`) and `kubectl get events --field-selector type=Warning -w`.
- [x] Read-only mode: only reads.
- [x] Web UI: out of scope (see below).
- [x] MCP: none. An agent asks for events itself.
- [x] README: Features and the config file section (`notify:`).
- [x] Config file: `notify: off|bell|terminal|desktop`.

## Acceptance criteria

1. Unit tests:
   - the reason filter;
   - grouping per object and reason for 10 minutes;
   - joining within 15 seconds;
   - events older than the start ignored;
   - the 200-character cut;
   - choosing `terminal` under SSH or when the notifier is missing;
   - the OSC 9 bytes, with control characters in the event text removed;
   - the config check.
2. On kind, with `notify: desktop` on macOS: a pod whose command exits 1, created in the namespace on screen, gives one notification within a minute and no second one for its next back-offs within 10 minutes. `terminal` shows the same through the terminal, and `bell` rings.
3. `:notify off` stops them at once. `:notify save` writes the line and keeps the rest of the file.

## Edge cases

- **The watch ends** (a timeout, a resync): it is started again from the last resourceVersion. A `410 Gone` starts from now, and nothing is replayed.
- **Changing namespace**: the old watch stops and a new one starts from now. What was told in the last 10 minutes stays told, so coming back to a namespace does not repeat it. Problems still waiting to be joined into the next notification are dropped and not held as told, so their next event is told. Changing the mode keeps the watch.
- **No access** (403 on events): a flash says so, and that watch stops until the namespace or context changes, or `:notify off` and on again.
- **podlight suspended** for a shell or an editor: events during that time are not replayed.
- **The text** comes from the cluster, so control characters are stripped before writing it to the terminal or passing it to `osascript` (as an argument, never through a shell).

## Out of scope

- Browser notifications in the web UI.
- Rules chosen by the user (reasons, namespaces, objects).
- Sending to Slack or other services.

## Notes

- Notifications are off by default, because a sound or a popup the user did not ask for is worse than none.
