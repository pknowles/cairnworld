# GM chat graph: bounded scrolling and direct navigation

Pending implementation and verification. This replaces the graph loading/layout
recipe in `gm-per-group.md`; it does not mark that plan or this feature complete.

## Required result

For comparable page size and graph width, interactive reads and browser work for
opening a chat anywhere, scrolling either way, and displaying an update must not
grow with the history already traversed. Reading more of one graph revision never changes
an existing chat's column. Preserve all edges, including a line crossing a window
whose two endpoints are outside it. Keep the declared oldest-at-top presentation,
group line colours, grey chat dots, hover behaviour and automatic live updates.

Authority: `user_declarations.md`, Developer Mode; the graph clarifications in
`user_exerpts.md`, including 2026-11-24; `design.md`, Developer navigation.
Follow `AGENTS.md`'s implementation loop and pre-commit self-review,
`coding_standards.md` and `prompt_standards.md`. No model-facing change or GPU
inference is needed. Keep game-time implementation independent.

## Decision and evidence

| Approach | Result |
| --- | --- |
| Keep one browser streaming renderer and virtualize its output | Fixes drawing already-computed rows, but a first jump still needs the earlier lane state. Not the complete solution. |
| Lay out each fetched window independently | Fast local reads, but incompatible columns at its boundaries and missing through-lines without additional context. Rejected. |
| Index the complete layout once per topology revision; read and display windows of that index | Selected. Global layout context is computed outside page requests. Pages and jumps read existing geometry; no independent window layout, prefix replay or server-side renderer checkpoint codec is needed. |

The earlier references were evidence of infinite loading, not proof of all these
guarantees. Do not repeat that claim:

- [VS Code Git Graph's renderer](https://github.com/mhutchie/vscode-git-graph/blob/d7f43f429a9e024e896bac9fc65fdc530935c812/web/graph.ts)
  redraws the loaded graph. It is not a bounded-rendering example.
- [Git-Vista's viewport](https://github.com/tom2025b/git-vista/blob/main/crates/git-vista/src/viewport.rs)
  restricts rendered rows; its [render components](https://github.com/tom2025b/git-vista/blob/main/crates/git-vista/src/render/mod.rs)
  consume positioned graph data. This is a concrete Rust/Leptos/SVG example of
  separating layout from visible rendering. Its [history server](https://github.com/tom2025b/git-vista/blob/main/crates/git-vista-server/src/history.rs)
  explicitly replays from seeds for offset pages: do not copy that paging rule.
- The installed `sapling-renderdag` 0.3.0 provides
  `pipeline::GraphRowShaper::with_line_id_allocator`, `next_row_shape`,
  `GraphRowShape::line_ids` and `GraphRowLineIds`. Use its existing lane algorithm
  and per-segment line identities, rather than reconstructing identities by
  tracing all previously drawn rows. The compatibility `GraphRowRenderer` output
  does not expose these identities. The crate's default `coloring` feature is
  already enabled in this project's resolved dependency.

API probe executed on 2026-11-24 with the installed library, without a Cargo
build: page sizes 1, 2 and 50 give identical geometry and identities; the rows
for chats 4 and 3 retain the line 6 -> 1 with neither endpoint present. Source
and passing output are `target/tmp/graph-layout-index-probe.rs` and `.log`.
This verifies the library mechanism, not the unimplemented database or browser.

A separate SQLite query experiment used 3,000- and 30,000-row worlds alongside
30,000 foreign-world rows. Equivalent cold requests at the newest, middle and
oldest positions each used 35 VM instructions for the chat lookup and 386 for
the 50-row range, with indexed SEARCH plans. Source/data and passing output are
`target/tmp/graph-index-read-probe.py`, `.sqlite3` and
`target/tmp/graph-index-read-probe-verified.log`. This tests the proposed index
keys, not production endpoints; VM instructions are not physical B-tree reads.

## Layout index and its cost

Add a derived SQLite index in the existing database, not another canonical graph:

- One world index record holds its requested topology revision, published
  revision, row/line totals, maximum column, layout format version and the
  revision/error of a failed build. Revision 0
  is a complete empty layout. A world with existing chats and no built index is
  explicitly preparing its graph, not silently empty.
- Layout rows hold `(world_id, revision, ordinal, chat_id, line_start,
  line_count, geometry)`. Ordinals and line offsets count from the newest end,
  matching Sapling's input order. Geometry contains finished cell joins, node
  stubs and segment colour identities. It contains no transcript, copied group
  name, member list or independently maintained source relationship.
- Use primary key `(world_id, revision, ordinal)` and unique index
  `(world_id, revision, chat_id)`. `chat_id` remains the existing chat ID. A
  world's page must not scan other worlds' chats to find 50 matching records.
  This does not require adding `world_id` to canonical `chat`.

The migration seeds empty worlds at revision 0 and worlds with existing GM
chats as awaiting their first build. Create the empty index record with each
new world, and remove derived rows with their world. A layout-format change
requires preparation of a compatible index, not decoding old geometry as if it
were current or rebuilding it inside a page request.

Constructing this index is graph-sized work. It is **not constant time** and must
not be charged to each page or hidden behind a page endpoint. Measure build
work separately. Initial preparation and a real topology change may require a
complete pass; repeated scrolling and jumps against a published index never do.
This is the explicit maintenance cost of the selected design, not a claim that
the entire system's work is independent of its stored graph.

1. Advance the world's requested revision transactionally when its GM chats or
   source edges are inserted/deleted/changed. Use database triggers at these
   canonical tables so callers cannot forget it. Names, current-status labels
   and participant-only metadata changes do not require recalculating geometry.
2. One notification-driven background task builds pending world indexes. Reuse
   the existing post-commit notification mechanism; no timer polling, inference
   queue, generic job framework or work on the game world's execution thread.
   Coalesce changes to the newest requested revision. A revision already being
   built finishes and publishes; continuing writes must not starve publication.
3. Read a consistent SQLite snapshot of canonical graph metadata using the
   database's existing WAL mode (required so the reader can coexist with staged
   writes). Stream chats
   newest first and load each batch's ordered sources and group/degree metadata
   in set queries. Feed this to `GraphRowShaper` once. Each node key carries its
   chat ID, group ID and successor count from that same snapshot; the allocator
   can use the existing `edge_group` rule and `LineIdContext::parent_count`.
4. Line IDs are palette indices in `0..360`, matching the existing deterministic
   group hue calculation, not sparse database IDs: Sapling stores them in
   bitsets. Persist the IDs on each segment. Shared geometry retains its set of
   contributing colours; where one stroke needs one colour, select the lowest
   palette index consistently. Distinct joins/edges must not be collapsed.
5. Reuse the existing cell-to-SVG adapter. Finalize node stubs with one row of
   look-behind/look-ahead, then write completed geometry in bounded batches.
   Carry provenance from Sapling; remove production calls to the whole-graph
   `trace` function. Keep tracing as an independent test oracle. Builder memory
   is its current batch and active lanes, not all emitted SVG or all row bodies.
6. Stage rows under the captured revision while the previous index remains
   readable. Use short write transactions with yields between batches. Derived
   writes use one owned writer connection, configured from the same database
   options without the canonical commit-broadcast hook. Staging and cleanup
   must not cause an update storm or recursively schedule builds.
7. Publish totals and the complete revision with one short transaction, then
   send the existing change signal once. No request observes a half-built
   revision. Clean obsolete and abandoned staging rows in bounded transactions;
   finish cleanup before starting another build for that world. Keep at most the
   published layout and one build/cleanup generation. A crash retains the last
   published index; restart discards incomplete staging and resumes preparation.
8. Persist and expose build failures with context and emit one change signal
   for that failure. Keep an existing published
   graph usable with a visible failure notice. Do not retry continuously with
   the same failed inputs; a new topology revision or explicit retry is needed.

## Page and jump contract

Use the existing authenticated inspection boundary. Every initial, continuation,
target-chat and revision request rechecks membership, Developer Mode and world
ownership. Validate page limits and cursor fields before database work.
Read the published header, target lookup, rows and metadata in one short read
transaction. Publication/cleanup racing that read must not produce half a page;
WAL retains that reader's consistent version until its transaction finishes.
Finish the bounded read transaction before waiting on network delivery.

- Default page size is 50 chat rows, maximum 200. Initial open reads the newest
  page. A target-chat open first finds its ordinal using the unique index, then
  reads the containing page directly. It never asks for intervening pages.
- Older/newer cursors carry `(world_id, revision, ordinal, direction)`. Both
  directions use indexed ordinal ranges and `LIMIT`, never `OFFSET`. Fetch at
  most one look-ahead row to indicate another page. Fetch metadata for returned
  chats in one set query through the canonical records; do not send every agent
  or group in the world.
- A response includes revision/totals, absolute line offsets, finished geometry,
  chat metadata and the two continuations. A line crossing the page is already
  present in its cells even if neither endpoint is returned. Page boundaries
  neither terminate lines nor invent junctions.
- Requests for a superseded revision return an explicit revision-changed
  response. They never mix geometry from two revisions. If a requested new chat
  is awaiting indexing, return that preparation state, not not-found and not a
  walk from the newest chat. Chat history remains directly available meanwhile.
- The read bound is B-tree lookup plus the requested rows/geometry and their
  metadata: `O(log N + P*W + E_page)`, with page size P, actual lane width W and
  relevant edge metadata E_page. Do not claim literal O(1) for arbitrary width,
  edge count or database size. There is no work proportional to earlier pages.

## Browser composition and live updates

`ChatGraphView` owns selection, requests and a **bounded deque of pages**.
Drawing components consume finished rows and contain no layout or graph-walk
algorithm. A small page component owns keyed chat row components; each row
composes its SVG geometry and existing label. Keep loading observation and its
callback in the existing shared, lifetime-owned sentinel component.

- Retain enough pages to cover the viewport plus two pages of overscan on each
  side, calculated from viewport height and the 24px minimum row height. Recycle
  pages outside that band. Do not retain every page or render a document whose
  DOM grows with scroll distance. Adjacent requests prefetch before the visible
  band reaches an edge. A resize adjusts the budget to the new viewport.
- Prepend/append only incoming pages; keep existing row DOM keys. Before removal
  or insertion capture the visible chat ID and pixel offset, then restore that
  anchor using the known row heights. Recycle the local scroll range rather than
  creating a full-history spacer of unbounded pixel height. No whole-world scan
  is needed to find the visible rows.
- Convert stored newest-first line offsets to oldest-at-top coordinates. Use
  the index's fixed horizontal extent for this revision, not the widest page
  loaded so far. Neighbouring pages use identical cell sizes and boundary ports.
- A jump replaces the active window around the target, cancels its previous
  selection generation, and highlights/scrolls to the target directly. Leaving
  and returning to an evicted region rereads indexed rows, never layout state.
  Navigation away/back retains the anchor chat ID and its pixel offset in the
  existing navigation state, not just a scrollTop from a recycled local range;
  returning reopens that indexed window directly.
- On a published revision change, read the active bounded window around the
  visible anchor (or newest chat if already following the bottom). Update common
  chat components in place and preserve expansions, selection and pixel anchor.
  A genuine topology change can change geometry; merely loading another part of
  the **same** revision cannot change columns. No independent per-window layout.
  Drop stale successes and failures by selection, revision and request identity.
- Use the current change socket to check the small index header. Ordinary
  metadata changes update only visible rows; publication updates the bounded
  window. Do not send all historically loaded chat IDs on each change. Never
  replace the pane or auto-scroll a reader who was away from the bottom.

## Implementation order and verification gate

Build the index and indexed read contract first, then consume it with the bounded
browser view. Switch the existing graph path as one complete feature; remove the
superseded prefix-seeking and whole-graph rendering paths, rather than maintaining
two implementations. Leave continuous message-history traversal and gameplay
unchanged. Update `implementation_reference.md` only after the code exists.

Verify through the actual SQLite queries and real browser, with stored fixture
data and no GPU. Follow the `AGENTS.md` self-review before committing; do not mark
this plan complete until these outcomes are demonstrated:

| Case | Required evidence |
| --- | --- |
| Shape and colours | Diamond, repeated split/merge, independent heads, multi-parent merge, long edge 3000 -> 1 through a middle window, and shared coloured segments. Trace the stored geometry back to canonical edges; compare pixel/port continuity across pages of sizes 1, 2 and 50. |
| Direct jump | Open the oldest and middle chats in graphs of 3,000 and 30,000 chats, including many interleaved foreign-world records. Only the target window's rows are returned; no prefix page requests, recursive graph walk, layout calls or transcript reads. |
| Both-way scrolling | Repeatedly scroll forward/backward past more pages than the retention budget. Count rows constructed/removed and assert the DOM/page budget. Common chats keep their columns and the visible chat keeps its pixel offset; revisiting evicted rows is identical. |
| Counts, not only timing | Record safe SQLx progress-handler VM-step counts, query plans, returned row counts, layout calls, row/DOM construction counts and retained pages. Compare equivalent cold requests or equivalent prepared requests. Increasing total history or distance traversed must not increase per-page rendering work at equal P/W; database work is indexed lookup plus the page, not a claimed exactly-50 physical reads. |
| Live data | Add a new chat and a split/merge while reading at the bottom and while scrolled up. Publication patches the bounded view without a pane reset; only a view already at the bottom follows new chats. Metadata-only edits do not rebuild the layout. Late replies cannot mix revisions. |
| Build isolation | Measure initial/rebuild cost separately on long, wide and many-shared-ancestor fixtures. No build runs in a page request or blocks game work with a graph-sized write transaction. Staging commits emit no view-update storm; publication emits one update. |
| Recovery and access | Restart during staging; old published reads still work and incomplete data is not served. Exercise visible build failure, revision advancement during a read, missing target, malformed/oversized cursors, wrong world and revoked Developer Mode. No failure becomes an empty graph or an automatic retry loop. |

Also record browser timings on an otherwise idle machine. Operation-count and
connectivity checks establish the intended bounds; timings show whether the
chosen constants make the UI responsive. A fast 50-row screenshot alone is not
evidence that continuous scrolling works.
