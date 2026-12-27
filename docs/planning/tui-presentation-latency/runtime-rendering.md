# Runtime presentation acceptance

The continuing TUI goal is a typed session and live-agent projection with
incremental Ratatui paint, no new execution authority and unchanged startup.
The review base is `coop/harwness-next` at
`7c5a5051cdd60bcc6c3c2e27626c7ac252218d18`. The TUI workstream claims
`harw-tui/src/presentation.rs`, `presentation/runtime.rs`,
`app/history_projection.rs`, `app/history_projection/window.rs`, only the
history paths in `app/live_slots.rs` and `app/viewport/mod.rs`, and this
document. No files overlap the model administration diff at
`2407e89405b0ed8bb01e254ecbdcc416f3c78284`.

The follow-up was checked against Co-Op commit
`f32362471f83fdb718dc2ca2ca93bc908c4c1b27`. Its complete `harw-tui`
tree and the original review base both have tree ID
`438fbf540a9890f70cb6c5ff38187ce43d0c8bd6`. The integration head did
not yet contain the renderer patch at that check. The changed paths remain
disjoint from model administration at `3df7cd088843f3b023b14ce88f82ae96853edfc1`.

Acceptance requires typed ordering with canonical identities, latest preview
and child updates, native wrap and scroll parity, bounded retained state,
clear-before-ID-reuse and inert terminal controls. The integration owner
coordinates the single test slot and the subsequent shared-branch review.

## Implementation and proof ledger

All line references in this table refer to the base above. The new files
and tests are source changes. Compilation and execution are pending.

| Requirement | Source path and behavior | Evidence and remaining work |
| --- | --- | --- |
| Typed runtime input | `app/turn_events/mod.rs` 340–366, 428–453 and 477–560 already reduce protocol events into previews and canonical cells. `app/history_access/mod.rs` 22–59 appends role-specific cells. `app/live_slots.rs` now passes the reduced snapshot through `presentation/runtime.rs`. | The compiler emits canonical indices, home pointers, ranked run references, aggregate counts and separate literal answer and reasoning nodes. The host still owns all effects. Unit coverage targets two same-role children and both preview kinds. |
| Agent and session rendering | `app/viewport/mod.rs` 671–737 previously flattened the entire transcript. The production viewport now calls `app/history_projection/window.rs` on each history draw. The same ranker supplies frozen order, live bodies, detail expansion and the root exception. | Three new live-slot tests exercise native buffer parity across widths and scroll positions, agent bus updates, canonical child progress and completion, draft and export preservation, and a split Unicode and OSC stream through commentary and reset. |
| Incremental layout | Only the immutable opt-in at `history_cell.rs` 320–323 is eligible. Width and theme are part of each entry. The existing 64-position content cache is unchanged. A separate 4,096-position height index stores numbers and theme only. `app/ui_reducer.rs` 78–82 and 144–154 drops both on clear. | New window tests count offscreen display calls, check resize and reset, bound the index and draw the tail of a single cell longer than 65,535 rows. Reuse assumes append-only identity for the lifetime of one transcript. Edits, prepends or recycling would require explicit source revisions. |
| Queue and viewport | Compilation is synchronous. A frame borrows the latest reduced state and retains no pending events. Only intersections paint. Tail-follow and anchored reading discard prepared bodies outside the possible view. Geometry stores canonical starts only. | The port still visits cell IDs and remeasures mutable cells. The separate navigation change below shares the full transcript height with input routing. |
| Authority and lifecycle | Presentation has no command dispatch or transport access. The answer port sanitizes ordinary lines individually. Escapes and carriage returns use the whole-snapshot sanitizer before splitting to preserve multiline escape stripping and CRLF behavior. Incomplete escapes follow the existing visible-marker policy. | The personal hosted view has its own reset. The generic `hosted/driver.rs::revoke` stops delivery and `app/hosted.rs` 459–475 clears target and approvals but retains existing chat. Coordinate a separate lifecycle review of transcript, draft, outstanding replies, export and reattach on revoke. No new authorization or stale-delivery guarantee is claimed. |
| Startup | The three source blobs of the earlier startup change are present unchanged in the base. This patch touches neither registry nor lowering. | Prior paired results are recorded in `../pr183-coordination.md`. They apply to the earlier local fixture. No timing rerun or claim about new frame time, live inference or Tor. |

### Frame storage and regression cases

The second patch adds two cases to the seven initial tests. The preview
case checks line order, combining characters, CJK, an oversized line, a
multiline OSC sequence and a single cursor against the native sanitizer.
Batches target 32 logical lines and 8 KiB of styled text. An oversized
line travels alone. Sanitizing escape-bearing snapshots can still require
the whole input. No source text, agent update or approval is discarded.

The anchor case checks shrinking, growing and moving virtual rows. While
following the tail the queue keeps at most one positive-height band per
visible row. For a known anchor, the earliest possible top is the smaller
of its resolved row and the current tail start minus one, saturated at
zero. Before resolving the anchor it cannot precede the current prefix
except for the same tail clamp. Keeping that extra row preserves the
existing minimum scroll offset. An explicit user scroll clears the anchor.
Its first frame still retains the full measurement until the new top is
known. The bound applies to queued bands, not the size of an individual
cell, upstream events or the canonical geometry index.

### Long-line review on #190

All seven source blobs in draft commit
`8d9cbeeb5469cab3c962c63ad53cee230e847c55` match the first handoff.
Review found that a line wider than 32,767 columns could lose indentation
even when it occupied relatively few wrapped rows. The follow-up measures
native wrapped height before selecting a fallback. Ratatui 0.29 evaluates
`area.top() + y` before subtracting scroll. Native bands therefore fit
up to `min(65535, 65536 - area.y)` rows. Recheck the limit when reusing
a height after a layout move. A single logical line exceeding that range
uses hard breaks between graphemes with whitespace, alignment and span
styles retained. Word breaks can differ in this overflow case.

Three additional source regressions cover the 33,000-character transcript
and growing literal preview against a flat paragraph, whitespace and span
styles at hard breaks, and both sides of the scroll limit at a nonzero
origin. The full series now adds twelve tests. Execution is pending.

### Separate navigation change after the renderer review

The seven renderer paths above form the original review scope. The
navigation follow-up additionally owns only the total in `app/ui.rs`,
`ViewportRenderer::measure_history` in `app/ui_reducer.rs` and
`ChatApp::last_history_total_lines` in `app/state_access/mod.rs`.
The projection now records one `usize` total for both scrolling and
painting. Terminal width and visible rows stay `u16`. No key bindings,
model overlays or `app/mod.rs` code change. The existing input callers
already consume `usize`. Some of their conversions are now redundant.

One additional test draws 65,540 rows with a three-row viewport. The
normal key handler must reach the first marker with Ctrl+Home, PageDown
must reach the second page, and the busy mouse and keyboard handlers must
return to the first marker. Ctrl+End restores the latest row with the
draft intact. A clipped total would start five rows too late. The renderer
and navigation series together add thirteen tests, pending execution.

### Next acceptance steps

1. After exclusive slot allocation run one focused invocation under the
   shared build lock, using the existing target and toolchain.

   ```sh
   cargo test --locked --offline -p harw-tui --lib -- presentation:: app::history_projection:: app::live_slots:: --test-threads=1
   ```

2. Record actual exit status, counts and any ignored tests. Separately
   exercise the existing offline PTY chat fixture after an authorized CLI
   build. Preserve approval ordering, final delivery, scroll and draft state.
3. Coordinate active-turn cadence with the owner of `app/mod.rs`. At the
   base, lines 4321–4351 redraw on changed events. Only visual redraw
   requests may coalesce. The reducer still accumulates root answer text
   and the input channel is outside this patch. A generation check belongs
   at the owner of the turn stream before reduction. Delta text alone has
   no reliable replay sequence.
4. Recheck the seven renderer paths and the three additional navigation
   paths against their respective integration heads before applying.
   Combined branch verification and live acceptance remain separate.
