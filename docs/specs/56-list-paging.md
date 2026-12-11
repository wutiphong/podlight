# 56. Lists in pages

Status: done · Roadmap: #56 (known limitation: "List views load the whole collection") · Branch: `feat/list-paging`

## Goal

A list view asks the API server for the whole collection in one response. In a namespace with tens of thousands of objects (events, pods of a big job, CRDs written by an operator), that response is tens of MB: nothing shows until it has all arrived and been parsed, and the API server builds it in one piece. Lists are watched (#49), so this happens on the first load and on each resync (every 5 minutes). Reading the list in pages shows the first rows at once and keeps each response small.

## Behavior

### Terminal UI

- A list is read in pages of 500 (`limit=500`, then `continue` with the token each page returns), in the Table format as today.
- The first page shows as soon as it arrives; the cursor, the filter and the keys work on it. Each later page adds its rows.
- While pages are still coming, the title says so after the row count: `Pods(big)[1500] loading 1500 of ~12000`. The total comes from the server's `remainingItemCount` when it sends one, else it reads `loading…`. The sort and filter apply to the rows so far.
- When the last page is in, the title reads as today, and the watch starts from the list's `resourceVersion` (all pages are one snapshot of that version), so nothing between pages is missed.
- A list of one page (500 or fewer) behaves exactly as today.
- Leaving the view, or loading it again (`ctrl-r`, a new filter by label), stops the pages still to come.
- Only a view's first load shows its pages as they come. A reload of a list already on screen (a poll, the watch's resync every 5 minutes) keeps the rows it shows until the new list is whole, rather than shrinking to a page.

### When a page fails

- The `continue` token has expired (`410 Gone`, after the server's compaction window, about 5 minutes): the list starts over once, without `limit`, as today, and says so in the flash ("the list took too long to page through; read it whole").
- Any other error on a later page: the rows so far stay, the title says `incomplete`, the flash says why, and no watch starts. The view polls instead, as lists that cannot be watched do today, so the next load tries again.

### Several namespaces, the web UI and MCP

- A namespace set (`:pods a,b`) reads each namespace in pages and shows the merged list when all are in, as today. The first-page display is for one namespace, all namespaces, or a cluster-scoped kind.
- The web UI and MCP read lists in pages too, so each response stays small. They show the list when it is whole, as today. For the web UI's live lists, the watch starts as above.

## Surfaces

- [x] Terminal UI: pages, the first page at once, the `loading … of ~N` title, `incomplete` on a failed page.
- [x] `ctrl-p` palette: none.
- [x] `draw_help`: none; nothing new to press.
- [x] `ctrl-k` explain: the list request shows `?limit=500` and a note that later pages follow with `continue`, and the kubectl line stays `kubectl get` (kubectl pages the same way, with `--chunk-size=500`).
- [x] Read-only mode: nothing; lists only read.
- [x] Web UI: pages on the server, no change on the page.
- [x] MCP: pages on the server, no change to the tools.
- [x] README: a line in the lists section.
- [x] Config file: none.

## Acceptance criteria

1. Unit tests on the page loop (a fake fetch returning pages):
   - pages are joined in order;
   - the `resourceVersion` is the first page's;
   - a `410` on a later page starts over once without `limit`;
   - another error keeps the rows so far and marks the list incomplete;
   - the progress callback sees each page and the remaining count.
2. On kind, a namespace with 3,000 ConfigMaps:
   - `:cm` shows rows at once with `loading … of ~3000` in the title, and the full 3,000 shortly after;
   - creating a ConfigMap while the pages load shows it once the watch starts;
   - `ctrl-k` shows `limit=500`.
3. The web UI and MCP list the same 3,000.
4. A namespace with under 500 objects looks as today.

## Edge cases

- An API server that ignores `limit` (old aggregated APIs): the first page is the whole list, with no `continue`, so it is one page.
- The resource changes a lot while paging: pages are one consistent snapshot, so nothing is listed twice; changes arrive through the watch afterwards.
- `remainingItemCount` is not sent (with a field selector, for example): the title reads `loading…` without a total.
- The user scrolls or marks rows on the first page while later ones arrive: the cursor stays on its row, as when a watch event adds rows.

## Out of scope

- Loading pages only as the user scrolls down (lazy loading): the filter, sort and doctor need the whole list.
- A setting for the page size.

## Notes

- `list_table_one` becomes a loop over pages with a callback for each one, used by the TUI loader to send the rows so far; the web UI and MCP pass no callback.
- kubectl reads lists with `--chunk-size=500` by default, so the API server's cost is the same as `kubectl get`.
