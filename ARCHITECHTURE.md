# Stage — architecture notes

A GTK4 (gtk4-rs + libadwaita + git2/libgit2) Magit-like UI for git. One big
`TextView` shows the repo status; git operations are issued from it. Everything
below describes how status data flows from git to screen.

## Modules map

- `main.rs` — app setup, `Event` enum, the single event loop
  (`glib::spawn_future_local` + async channel). One `StatusRenderContext`
  (`ctx`) is created per received event.
- `git.rs` — all git2 work: diff building, staging, HEAD, upstream, blame,
  stash, merge/rebase helpers. Also the data model:
  `Diff → File → Hunk → Line`.
- `status_view/`
  - `status_view.rs` — `Status`: the model of what is displayed
    (`head`, `upstream`, `state`, `untracked`, `conflicted`, `unstaged`,
    `staged`, branches, stashes). Holds all `update_*` methods and `render`.
  - `monitor.rs` — gio `FileMonitor` per directory, debounced events.
  - `render.rs` — `ViewContainer` trait: rendering/erasing/cursor logic for
    each model type.
  - `view.rs` — `View`: per-node render state machine (`Display`, `Switch`,
    `State`).
  - `context.rs` — `StatusRenderContext`, the per-event render scratchpad.
  - `tags.rs` — named `TextTag`s; `View.tag_indexes` is a bitmask of tags
    applied to the node's buffer range.
  - `stage_view.rs` — the actual GTK widget wrapper.
  - `reconciliation.rs` — expansion-state snapshot/apply (see below).

## The rendering pipeline (post-reconciliation removal)

### 1. Change detection (monitor.rs)

Monitors are installed per directory (`get_directories`). On file events
(Changed/Created/Deleted), events are filtered (patterns like `flycheck_`,
`.goutputstream`), checked against the monitor lock (`monitor_lock`,
`monitor_global_lock` — git ops set locks so their own side effects do not
retrigger refresh), then debounced in a 300 ms `timeout_add_local`:

- multiple distinct files within the window → **full refresh**
  (`get_current_repo_status`);
- a single file → `track_changes(path, file_path)` — computes just the
  relevant diff.

### 2. Data building (git.rs, background threads)

- `get_current_repo_status` spawns `gio::spawn_blocking` tasks that compute
  and send each piece separately as an `Event`:
  `State`, `Head`/`Upstream`, `Branches`, `Staged`, `Stashes`, `Untracked`,
  `Conflicted`, `Unstaged`, `CurrentRepo`, ...
- `get_staged`: `diff_tree_to_index`. `get_unstaged`:
  `diff_index_to_workdir`. Untracked comes from a
  `diff_tree_to_workdir_with_index` foreach scan (`Delta::Untracked`).
- `make_diff` walks `git_diff.print(DiffFormat::Patch, ...)` and assembles
  `File`/`Hunk`/`Line`. Per hunk it keeps `buf` (all line contents as one
  string), per-line `content_idx` (offset+len into `buf`), syntax
  `keyword_ranges`/`identifier_ranges` (parsed once, at diff-build time, by
  `syntax::choose_parser`), and `search_ranges` (filled later by search).
- Known libgit2 quirks worked around here: killed-hunk staging
  (libgit2#6643, #6232).

### 3. Events (main.rs)

The event loop creates a fresh `StatusRenderContext::new(&txt)` per event and
dispatches `status.update_*`. Each `update_*` ends in `status.render(...)`.
Note: update_head, update_upstream, update_state always render; diff updates
render only when the section changed presence/content (`render_required`).

### 4. Applying updates (status_view.rs)

Two patterns:

- **Head / Upstream / State** — single-line blocks, replaced in place: new
  object's `view.display` is set to `Display::Pending`; during the next
  `render` pass `View::render` turns that into `RenderOp::Rewrite` (line
  deleted and re-written at the walking position).
- **Diff sections** (`update_untracked/conflicted/staged/unstaged`) —
  *erase then render*:
  1. `reconciliation::snapshot(&rendered)` — harvest which files/hunks were
     expanded;
  2. `rendered.erase(buffer, context)` — removes the section's lines from the
     buffer (see erase details below);
  3. `reconciliation::apply(new, &expansions)` — restore expansion state on
     the fresh diff;
  4. `self.section = diff` and `render`.

  If the section did not exist before and the new diff is not empty,
  `auto_expand()` expands its first file.

This replaced the old "reconciliation" (enrich_view) machinery, which tried
to reuse rendered hunks (matching by `old_start`/`new_start`, adopting view
state, zipping lines positionally). It was removed as buggy and complex —
its only benefit was `RenderOp::Skip` for unchanged hunks, while the
full-refresh path was already exercised for every multi-file change.

### 5. Rendering (render.rs `ViewContainer::render`, status_view.rs `Status::render`)

`Status::render` walks the buffer strictly top-to-bottom: head, upstream,
state, untracked, conflicted, unstaged, staged — rendering each rendered
`Diff` node with `ViewContainer::render`. The walker keeps one `iter` moving
forward through the buffer; nothing is ever re-scanned.

Each node consults its `View` state machine (`view.rs`):

- `Display::None` → `Insert` (write content + `\n` + apply tags), display
  becomes `Settled(line_no, tags_ok=true)`.
- `Display::Settled(_, tags_ok)` → `Skip` (just advance the iter, keeping
  line numbers in sync) or `UpdateTags` (re-apply tags without rewriting
  text; used by search).
- `Display::Pending` → `Rewrite` (delete line text, rewrite, advance).
- `Display::Trashed` → `Delete` (remove line, become `Hidden`).
- `Hidden` → nothing.

After the node itself: `view.needs_child_render()` — true when `Switch` is
`Expanded` (or a pending expand/collapse, which it consumes). If true,
children render recursively. `Switch::Collapsed` skips the whole subtree.
Then `after_render` hooks (e.g. Diff wraps its whole rendered range in the
`STAGED`/`UNSTAGED` tag — this is what click routing uses).

Key invariant: **all erase and render passes go strictly top-to-bottom**,
because `StatusRenderContext.erase_counter` compensates stale line numbers of
views below already-erased views; the single forward-walking `iter` makes
later views' `Settled(line_no)` refresh as the walk passes them.

- `ViewContainer::write_content` inserts markup/content per node type. For
  `Line` it writes the line margin + content and records the rendered line
  number; line-number gutter labels are widgets inserted via child anchors
  (see `collect_line_highlights` / linenos in context, opacity toggling in
  `Line::apply_tags` → `TagChanges::BecomeCurrent`).
- Tags: `apply_tags(TagChanges::Render, ...)` applies per-node tags
  (`DIFF`, `FILE`, `HUNK`, `POINTER`, `BOLD`, `ADDED`/`REMOVED`/`CONTEXT`,
  syntax tags `SYNTAX[_1][_ADDED|_REMOVED]`, `SPACES_ADDED/REMOVED`,
  search highlight tags). `View.tag_indexes` bitmask tracks which tags are
  on the node's range so `remove_tag` can clear precisely.
- `fill_syntax_tags` uses ranges computed at diff-build time — no re-parsing
  during render.

### 6. Cursor / active state

After inserting content: `cursor_to_line_offset` restores the cursor's line
offset, then `choose_cursor_position` picks where the cursor goes (used for
keyboard-driven navigation between sections) and `Status::cursor` runs a
full walk (`search_cursor_position` → `fill_selected` → `cursor`) that:

- fills `context.selected_diff/file/hunk/line` for the view under the cursor;
- calls `get_is_active` per node (parent-aware: a hunk is active when the
  cursor is on its line, its hunk, its file, or its diff);
- applies `TagChanges::BecomeActive(bool)`/`BecomeCurrent(_)` — the
  "enhanced" tag variants (e.g. `ADDED.enhance()`) highlight the active
  hunk/file/diff.

Cursor position kinds are in `CursorPosition` (status_view.rs).

### 7. Erase (render.rs `ViewContainer::erase`)

`erase` removes a node's rendered lines. It uses the node's
`Settled(line_no)` **minus `context.erase_counter`** (lines already deleted
above it in this pass), plus one line per rendered child when expanded
(`walk_down`). It preserves the cursor's line offset. It only mutates the
buffer, not the model — callers then replace the model objects.

### 8. Expansion state (reconciliation.rs)

`snapshot(diff)` → `Expansion { files: path→bool, hunks: (path, hunk
header)→bool }`; `apply(diff, snapshot)` sets `set_switch(true)` on
files that were expanded, and forces `Switch::Collapsed` **directly** (not
via `set_switch(false)`) on hunks that were collapsed — because
`PendingCollapsion` on a fresh (`Display::None`) view would still render
children once, inserting lines of a hunk that must be hidden.

Expansion keyed by hunk header means a header change (line-count shift)
re-expands that hunk to the default (expanded). File-level expansion is
keyed by path and always survives.

## Gotchas / important details

- **`Display`/`Switch` interplay**: `needs_child_render` consumes pending
  expand/collapse; `apply_child_expand_op` (from `toggle()` during click/
  expand events) marks children `Trashed`/revives them. `ExpandOp` events
  flow: click → `Event::Expand` → `Status::expand` → `ViewContainer::expand`
  → `View::toggle` → walk_down children.
- **Search** reuses the render machinery with `RenderOp::UpdateTags`: views'
  `display` is flipped to `Settled(_, false)` via `update_tags()` so tags are
  re-applied without rewriting text. `hunk.search_ranges` drive the
  highlight ranges; `search_matched_lines` collects gutter line numbers.
- **`hunk.buf` + `line.content_idx`**: line content lives inside the hunk's
  string; `Line::content(hunk)` slices it. Never compare `Line`s without
  their hunk.
- **ViewContainer impls live in render.rs** for every model type
  (`Diff`, `File`, `Hunk`, `Line`, `Label`, `Head`, `State` as `GitState`).
  Adding a node type = implement the trait + add to the parent's
  `get_children`.
- **`State` name collision**: the app-level `git::State` (repo state, banner
  text) vs `status_view::view::State` (Active/Current/None render state). In
  render.rs the git one is imported as `GitState`.
- **Context lifetime**: `StatusRenderContext` borrows `&Diff`/`&File`...
  from `Status` — update/render must borrow carefully
  (`&self.section` while mutating `self` is avoided by snapshot/erase before
  assignment).
- **Monitor locks**: `monitor_global_lock` (all events ignored) and
  `monitor_lock` (set of files) are manipulated around git ops; `DeferRefresh`
  (git.rs) unlocks on drop to re-enable monitoring after operations.
- **`force_forward`**: render may hit the buffer's end mid-walk; it inserts
  a newline to keep the invariant `current_line + 1 == iter.line()`.
- **Binary/conflict/commit diffs**: `make_diff` handles `Delta::Modified`,
  `Deleted`, `Added`, `Conflicted` specially per `DiffKind`; `DiffKind::Commit`
  content (commit preview) renders under the same pipeline.
- **Tests**: `status_view/tests.rs` (gtk4 tests build a real TextBuffer and
  render into it), `git/test_conflict.rs`.gtk4 tests render sections and
  assert on buffer content and per-node `get_line_no()` values.

## Remote operations (git/remote.rs)

- All remote auth goes through `make_authorized_remote`: it builds
  credentials (ssh agent or user/password with a UI prompt round-trip
  through `Event::UserInputRequired`) and connects. Common callbacks are
  assembled in `set_remote_callbacks` (sideband progress, push negotiation,
  certificate check, error collection into `RemoteResponse`).
- `update_remote` — prune + fetch for every configured remote.

### Push and the shallow-clone trick

`push(path, remote_name, remote_ref, tracking_remote, is_tag, sender)`:

- **Tags** are pushed directly via libgit2 (`remote.push`) — no deep history
  beneath them, so the slow pack walk does not hurt.
- **Branches on large repos** go through `shallow_push` first:

  1. *Why*: libgit2's direct push spends minutes on huge repos — to build
     the pack it walks from the branch tip down to the merge base and
     inflates the boundary commit's root tree recursively (megabytes of
     tree entries in a monorepo, objects spread over many packs behind
     alternates).
  2. *Gate*: only when `git count-objects -v` reports `size-pack >=
     SHALLOW_PUSH_MIN_PACK_KIB` (512 MiB) — small repos push directly,
     which is faster than any clone round-trip.
  3. *Depth*: `shallow_depth` walks the local commit graph to the first
     commit reachable from `refs/remotes/<remote>/*` (i.e. already present
     on the remote) and uses that distance as the clone depth, so the
     shallow boundary lands exactly on a commit the remote has.
  4. *Clone*: `git clone --depth N --single-branch --no-checkout file://<repo>`
     into a temp dir (`TempDirGuard` cleans up). Two hard requirements
     here:
     - the clone **must** be done by the `git` cli, not libgit2 — libgit2's
       local transport cannot do shallow fetch ("shallow fetch is not
       supported by the local transport"), and a plain-path clone ignores
       `--depth` (hardlinks the odb). `file://` forces the smart transport;
     - it is purely local: no network, no credentials involved.
  5. *Push*: from the shallow clone, libgit2 (`remote.push` with the same
     callbacks) over ssh to the real remote URL (the clone's `origin` is
     retargeted via `remote_set_url`). The pack now contains only the
     local-only commits + their snapshot — seconds instead of minutes.
     Requires server-side git >= 1.9; libgit2 handles shallow repos during
     push since 1.9 (libgit2#6973).
  6. *Fallback*: any preparation failure (`ShallowPushError::Setup`) —
     small repo, git cli missing, no remote base commit — falls back to
     the direct libgit2 push. A real push failure
     (`ShallowPushError::Push`) is reported, not retried.
  7. *Side effects*: because the push ran in the temp clone, the
     remote-tracking ref and upstream are created in the **original**
     repo afterwards: `refs/remotes/<remote>/<branch>` is created via
     `repo.reference`, upstream is set (logged, non-fatal), then `Toast`
     and `Upstream` events are sent. The shallow-path `update_tips`
     callback must stay a no-op for the same reason.

## History / why things look the way they do

- The original design kept an incremental per-hunk "reconciliation"
  (`enrich_view`/`adopt_view`): it matched new hunks against rendered ones by
  start line, adopted their `View` state (including `tag_indexes` and stale
  line numbers) and zipped lines positionally. It caused buffer/model
  desyncs (zip truncation, wrong pairings, stale tags) and its speedup was
  mostly theoretical — matching hunks were usually rewritten anyway because
  headers (which include the `@@ ... @@ context` suffix) churn on real edits.
  Removed in favor of erase-then-render per section with a small
  expansion-state snapshot; the full-refresh path was already in use for
  multi-file monitor events, so worst-case behavior did not regress.

