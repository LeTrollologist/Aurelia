# Multi-document tabs: session design

**Status:** Phase 0 (design) and Phase 1 (single-session refactor) implemented; tab UI not yet.
**Scope:** make the application hold more than one open document without changing the AUR
format, the renderer, or single-document behaviour.

## Model

A `DocumentSession` owns everything whose lifetime is tied to one open document:

| Field | Why it belongs to the session |
| :--- | :--- |
| `document` | The artwork itself. |
| `history` | Undo is per document; one stack shared by two tabs would corrupt both. |
| `pan`, `zoom` | A tab keeps its own viewport when you switch to it. |
| `document_path` | Save/autosave/recent-file identity. |
| `saved_generation`, `editor_dirty`, `autosave_pending` | Dirty tracking compares *that* document's history generation with the generation at its last save. |

`AppState` keeps a `session: DocumentSession` (Phase 1) and will keep
`sessions: Vec<DocumentSession>` plus `active: usize` (Phase 2). Application-wide state stays on
`AppState`: tools, brush and presets, clipboard, colour slots, preferences, windows/panels, the
autosave *policy* (enabled/interval), and the recent-files list.

In Phase 1 the field is singular and no behaviour changed; the whole 454-test suite passes against
the same code paths because every access became `state.session.<field>` and the borrows are
disjoint field paths.

## Invariants

1. Only the active session is composited, painted and written to the window title.
2. Undo/redo, dirty state and the saved generation are per session. Saving or undoing in one tab
   must not change another tab's dirty marker.
3. File actions (Open, Save, Save As, Export, Import) always target the active session.
4. Closing a dirty tab prompts for *that* tab only; quitting with several dirty tabs prompts once
   per tab, in tab order, and cancelling any prompt cancels the whole quit.
5. Recovery happens before sessions exist: the startup scan offers the newest snapshot per path;
   accepting a snapshot creates a session for it. Opening all pending snapshots is not automatic.
6. Autosave naming is already path-hashed, so two tabs can never overwrite each other's snapshot;
   a session without a path is not autosaved (current single-document rule).
7. Memory: each session's undo stack keeps its own byte budget; the tab count is capped (16) and
   the close path warns when the combined estimated document memory is large. No background
   rendering of inactive tabs.

## Phase plan

**Phase 1 — single session (done).** Introduce `DocumentSession`, move `document`, `history`,
`pan`, `zoom`, `document_path`, `saved_generation`, `autosave_pending` and `editor_dirty` into it,
preserve behaviour. Gate: workspace tests unchanged (454 passing).

**Phase 2 — tab bar and lifecycle.** `sessions: Vec<DocumentSession>`, `active: usize`, tab strip
with title/dirty dot/close, Ctrl+T new, Ctrl+W close, middle-click close, drag reorder, activate
by click, per-tab viewport and undo. Open reuses an existing tab when the same path is already
open (focuses it) instead of a second session.

**Phase 3 — persistence and dialogs.** Autosave, recovery, save-as, recents and the title bar
follow the active session; closing a tab clears its pending autosave; quit iterates sessions.

**Phase 4 — hardening.** Tab cap and memory accounting, close-all, recovered-session tests,
multi-document soak (several 4K documents), session-isolation regression suite.

## Gates for each phase

- Full workspace suite green at every phase; Phase 1 specifically must not change any test.
- New tests: `undo_in_one_tab_does_not_touch_another`, `saving_one_tab_leaves_the_other_dirty`,
  `closing_a_dirty_tab_prompts_once`, `reopening_a_path_focuses_its_tab`,
  `recovery_creates_one_session_per_snapshot`.
- Serialization: no AUR change at any phase; a single-document project remains a plain AUR file.

## Non-goals

- No split-window or multi-window editing; one window, one tab strip.
- No background compositing or thumbnails for inactive tabs (the tab shows the title, not a live
  preview).
- No change to the Win32 host model: the same single `AppState` is driven by the same message
  loop; tabs are a UI-level concept.
