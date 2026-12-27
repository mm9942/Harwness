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
| Queue and viewport | Compilation is synchronous. A frame borrows the latest reduced state and retains no pending events. Tail-follow drops fully covered bands as each new band arrives. When reading older output, the current frame keeps its geometry and mutable bands until anchor resolution. Only intersections paint. | The port still visits cell IDs and remeasures mutable cells. A very long individual line uses the existing grapheme-aware wrapper. Key routing still uses a 16-bit total. Coordinated changes to `app/ui.rs`, `app/ui_reducer.rs`, `app/state_access/mod.rs` and input callers are needed to reach every row in larger transcripts. |
| Authority and lifecycle | Presentation has no command dispatch or transport access. The answer port applies `sanitize_display` to the whole preview before splitting lines. This strips completed multi-line terminal escapes. Incomplete escapes follow the existing visible-marker policy. | The personal hosted view has its own reset. The generic `hosted/driver.rs::revoke` stops delivery and `app/hosted.rs` 459–475 clears target and approvals but retains existing chat. Coordinate a separate lifecycle review of transcript, draft, outstanding replies, export and reattach on revoke. No new authorization or stale-delivery guarantee is claimed. |
| Startup | The three source blobs of the earlier startup change are present unchanged in the base. This patch touches neither registry nor lowering. | Prior paired results are recorded in `../pr183-coordination.md`. They apply to the earlier local fixture. No timing rerun or claim about new frame time, live inference or Tor. |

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
4. Recheck all seven paths against the integration head before applying.
   Combined branch verification and live acceptance remain separate.
