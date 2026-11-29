# Multi-document tabs: session design

**Status:** Phases 0-3 are implemented (design, single-session refactor, tab strip/lifecycle,
session-aware autosave/recovery/quit) and ship in v3.20.0; Phase 4 hardening ships in v3.21.0.
**Scope:** hold more than one open document without changing the AUR format, the renderer, or
single-document behaviour.

## Model

A `DocumentSession` owns everything whose lifetime is tied to one open document:

| Field | Why it belongs to the session |
| :--- | :--- |
| `document` | The artwork itself. |
| `history` | Undo is per document; one stack shared by two tabs would corrupt both. |
| `pan`, `zoom` | A tab keeps its own viewport when you switch to it. |
| `document_path` | Save/autosave/recent-file identity. |
| `saved_generation`, `editor_dirty`, `autosave_pending` | Dirty tracking compares *that* document's history generation with the generation at its last save. |

`AppState` keeps the **active** session in `session: DocumentSession` and the inactive tabs in
`parked_tabs: Vec<ParkedTab>`, ordered by `tab_order: Vec<u64>`; activating a tab swaps the two
sessions in place. Keeping the active session as a direct field is deliberate: it preserves the
thousands of existing document-bound accesses (`state.session.document`, ...) without an accessor
per field or a borrow-checker rewrite, and the swap is O(1). Application-wide state stays on
`AppState`: tools, brush and presets, clipboard, colour slots, preferences, windows/panels, the
autosave *policy* (enabled/interval), and the recent-files list.

## Invariants

1. Only the active session is composited, painted and written to the window title.
2. Undo/redo, dirty state and the saved generation are per session. Saving or undoing in one tab
   must not change another tab's dirty marker.
3. File actions (Open, Save, Save As, Export, Import) always target the active session.
4. Closing a dirty tab prompts for *that* tab only; quitting with several dirty tabs prompts once
   per tab, in tab order, and cancelling any prompt cancels the whole quit.
5. Recovery happens before sessions exist: the startup scan offers the newest snapshot per path;
   accepting a snapshot creates a session for it.
6. Autosave naming is path-hashed, so two tabs can never overwrite each other's snapshot; a
   session without a path is autosaved under `untitled` (single-document rule preserved).
7. Memory: each session's undo stack keeps its own byte budget; the tab count is capped at 16 and
   the close path warns when the combined estimated document memory is large. No background
   rendering of inactive tabs.

## Phase plan

**Phase 1 - single session (done).** Introduce `DocumentSession`, move `document`, `history`,
`pan`, `zoom`, `document_path`, `saved_generation`, `autosave_pending` and `editor_dirty` into it,
preserve behaviour. Gate: workspace tests unchanged (454 passing).

**Phase 2 - tab bar and lifecycle (done).** Tab strip with title/dirty dot/close, new-tab button,
Ctrl+T / Ctrl+W, middle-click close, drag-and-drop reorder (with right-click Move left/right as the keyboard-free alternative), per-tab viewport and undo. A
pristine untitled tab is reused when a document is opened into it; a dirty one gets a new tab.
Closing a dirty tab asks the host for confirmation. Closing the last tab resets it to a blank
document rather than closing the window. Re-opening an already-open path focuses its tab.

**Phase 3 - persistence and dialogs (done).** Autosave snapshots every dirty tab; closing a tab
removes its snapshot; startup recovery opens each snapshot in its own tab; quit prompts once per
dirty tab (Save/Discard/Cancel, cancelling aborts the quit); New Canvas opens a tab instead of
replacing the current one; the strip is capped at 16 tabs.

**Phase 4 - hardening (done).** Per-tab estimated memory in the tab tooltip, a total-open-memory
warning in the strip at 2 GiB, Close other/Close all commands with per-tab Save/Discard/Cancel
prompts, a recovery test that opens one tab per snapshot, a session-isolation suite, and an ignored
multi-document soak over 4K documents.

## Gates for each phase

- Full workspace suite green at every phase; Phase 1 specifically must not change any test.
- New tests: `switching_tabs_keeps_undo_and_viewport_per_session`,
  `a_pristine_untitled_tab_is_reused_when_opening_a_document`,
  `closing_the_active_tab_activates_a_neighbour`, `closing_the_last_tab_resets_it_instead_of_leaving_nothing`,
  `closing_a_parked_tab_keeps_the_active_one`, `moving_tabs_changes_only_the_display_order`,
  `autosave_writes_every_dirty_tab_and_closing_removes_its_snapshot`,
  `an_open_path_is_found_for_focusing`, `tab_count_is_capped_at_the_documented_limit`.
- Serialization: no AUR change at any phase; a single-document project remains a plain AUR file.

## Non-goals

- No split-window or multi-window editing; one window, one tab strip.
- No background compositing or thumbnails for inactive tabs (the tab shows the title, not a live
  preview).
- No change to the Win32 host model: the same single `AppState` is driven by the same message
  loop; tabs are a UI-level concept.
