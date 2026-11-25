# GM chat graph: incremental layout, scrolling and direct navigation

Pending implementation and verification. This is the authoritative graph recipe
for `gm-per-group.md`. Gameplay and continuous message-history traversal remain
independent. Follow `AGENTS.md`'s implementation loop and pre-commit self-review,
`coding_standards.md` and `prompt_standards.md`. No inference or GPU is required.

## Required result

Developer Mode browses the complete GM chat DAG, oldest at the top, with grey
chat dots, group-coloured connections, existing labels/hover behaviour and links
to chat history. Open at the newest chats or directly at a requested chat.
Scrolling either way never moves existing nodes to different columns. Preserve
connections through a window even when both endpoints are outside it.

Chats continuously arrive. Adding a chat must not rebuild historical layout,
renumber historical rows, duplicate a long connection into every row it crosses,
or leave a queue of whole-world rebuilds. No refresh button, polling loop or
user-triggered reload is involved. Message-only changes do no layout work.

Measure practical responsiveness at 100,000 and 300,000 chats, including ongoing
insertions, rather than claiming every operation is mathematically constant
time. Work may depend on actual lane width, new sources and visible output;
scroll distance and an already traversed history must not grow browser work.

Authority: `user_declarations.md`, Developer Mode; the graph and incremental UI
clarifications in `user_exerpts.md`, including 2026-11-24; `design.md`, Developer
navigation. This plan describes desired code, not a claim that it exists.

## Reference audit and choice

[gitk, revision 6fc42f7](https://github.com/j6t/gitk/blob/6fc42f7a53b37e33b7334fe0729fb1b025b44ee4/gitk)
is the principal architecture reference. The source separates topology changes,
layout and drawing. `updatecommits` excludes known history where possible;
`addnewchild`/`splitarc` modify retained topology. `drawvisible` requests visible
rows and maintains a commit/pixel anchor. F5 invokes Update, distinct from Reload.
Those mechanisms do not require an automatic filesystem watcher.

**Limits of that evidence:** gitk's `modify_arc`/`undolayout` invalidate a layout
suffix, `update_arcrows` can revisit later arcs, and splitting a retained arc
can relabel its old tail. Its row layout can replace long connections with
arrows. It is incremental topology maintenance and visible
drawing, not proof of bounded full-line layout for our append workload. Do not
copy its invalidation, truncation, Tcl global state or ordering machinery.

[Gitamine's visible-edge rendering](https://github.com/pvigier/gitamine/blob/master/src/renderer/components/graph-canvas.tsx)
queries an interval index, including edges with neither endpoint visible. Its
[algorithm description](https://pvigier.github.io/2019/05/06/commit-graph-drawing-algorithms.html#optimizations)
explains this separately from node placement. Its full layout rebuild is not
our update algorithm. Use SQLite's existing
[R*Tree range index](https://www.sqlite.org/rtree.html) for the database equivalent.

| Alternative | Decision |
| --- | --- |
| Rebuild the complete Sapling layout on every topology revision, even in a background task | Rejected: recurring work grows with history, and a continuous stream can outpace rebuilding. |
| Copy gitk's lazy row layout and invalidation | Useful architecture reference, but its shortened long edges and suffix invalidation do not satisfy our complete, stable lines. |
| Append fixed node coordinates and routed edges when the application creates a chat; query positioned nodes and intersecting edges | Selected. We own creation, source links are complete then, and source IDs precede their child. Older positions/routes remain fixed; no traversal order repair or renderer checkpoints are required. |

The oldest-first routing below is a **project adaptation**, not an algorithm
claimed to be present in gitk or a ready-made Rust library. It uses greedy free
columns and range-indexed edges. Sapling's newest-first streaming API cannot
append newly created children while leaving earlier coordinates fixed. Do not
force it with synthetic nodes or persist its private state. Replace its graph
path at the complete feature switch; remove the dependency if then unused.

## Positions and routes: the append algorithm

Use world-local ascending row ordinals, one fixed-height row per chat, and the
existing horizontal/vertical drawing units. Coordinates are logical row/column
integers, not absolute browser pixels. Existing chat IDs identify nodes.

Persist, per allocated column, the latest row used by a node or vertical edge.
An edge created now always ends on the new, last row. Therefore a vertical rail
from source row `s` to that row is clear exactly when that column's latest used
row is at most `s`. This reduces searching the occupied interval to checking one
integer per candidate column; no historical row scan is necessary.

For each new GM chat, after its ordered sources are complete:

1. Load source coordinates in one set query, preserving canonical source order.
   Missing/foreign/non-older sources are errors, not omitted edges.
2. For its first source, prefer the source's own column if clear over that span;
   otherwise take the leftmost clear column, allocating one if none is clear.
   Place the new dot on that rail. A root uses column zero.
3. Mark that column used through the new row. For each other source, choose a
   clear rail by the same rule and mark it through the new row. Consequently
   unrelated vertical paths cannot overlap or pass through existing dots.
4. Route each edge from the source dot, down a quarter row, horizontally to its
   rail, vertically to a quarter row before the child, then horizontally and
   vertically into the child dot. Remove zero-length/collinear pieces. Aligned
   edges remain straight. The first source ends in the new dot's column.
   Quarter-row bends keep horizontal crossings clear of unrelated dots.
5. Store only the new dot, new rails/routes and changed column-use values.
   Increment the affected sources' successor counts; never move old coordinates
   or rewrite old routes. Columns become reusable for subsequent non-overlapping
   intervals. A late child of an ancient source uses another clear rail; it does
   not require that source to have remained an active group or graph head.

Horizontal paths may cross unrelated vertical paths, as in a Git graph. Paint
in four layers: vertical segments; horizontal segments with narrow background
halos; short vertical connection ports at real source/destination bends and dot
stems; then grey dots. The ports restore genuine fork/merge joins that a halo
would otherwise erase. A clipped window boundary never creates a new port.
Unrelated crossings lie inside vertical segments, away from these ports, and
retain the crossing gap. Keep each edge's identity even where same-endpoint
stems share pixels; stable canonical edge order determines overlapping colours.
Do not simply halo every complete path: visual review showed dangling forks.
With the existing 24px row unit, 2px coloured strokes, 6px horizontal halos and
4px vertical ports leave room between different rows' connection bands. Keep
these dimensions in the same SVG coordinate units.

Keep the existing `edge_group` colour rule. Source/child group IDs and source
counts come from the canonical metadata plus projection degree counters. A new
successor can change a visible edge's colour under that rule, but cannot move
its route. No accumulated geometry tracing is needed to discover colours.

### Executed feasibility probe, not production acceptance

`target/tmp/gm-graph-append-probe.py`, `.sqlite3` and `.log` retain a Python/SQLite
probe of this exact column-use rule and indexed windows. It constructed a
100,000-chat chain in 1.85 seconds; 50-row windows at either end and the middle
took about 0.6-1.3 ms with the SQLite instruction counter enabled. Appending
1,000 more chats left all earlier positions/routes unchanged. A new edge from
the first chat crossed the middle window with both endpoints absent. One
thousand diamonds reused two columns, and a 16-way merge used 16 columns.
The retained `gm-graph-append-probe-review.py`/`.log` also checked 3,000 randomized
nodes against an independent geometric oracle. The retained sample drawing is
`target/tmp/gm-graph-append-probe.png`; production SVG/clipping still needs its
own visual and connectivity checks.

These are feasibility results: the probe keeps column-use values in memory and
uses batched transactions. Its per-append figures exclude individual commit
durability, Rust integration, authorization, network and browser work. They
are not application latency claims. Production verification below is mandatory.

## Storage and transactional ownership

Keep the canonical `chat` and `chat_source` model. Add one derived layout, not
complete generations of geometry for each update:

- A world layout record owns next row, allocated column count and format version.
  Create its empty record in the world's creation transaction; seed existing
  worlds before startup backfill. An empty world is immediately readable.
- Positioned chats reference `chat.id`, with world, row, column, source count
  and successor count. Index uniquely by `(world_id, row)` and by chat ID.
  Counts avoid recounting all historical successors to colour one visible edge.
- Routed edges reference the canonical `(chat_id, source ordinal)` key, with
  their rail and exact integer row bounds. Their endpoints are positioned chats.
  No transcript, copied name or new public chat identifier is stored.
- Column-use rows have primary key `(world_id, column)` and latest occupied row.
  Load/update the relevant world's column state, not other worlds or all nodes.
- An R*Tree indexes the edge's world identity and first/last row. World is an
  indexed coordinate, not only a post-filter over other worlds' edges. Use three
  exact coordinate pairs for the world's i64 bit pattern: `id & 0xffffff`,
  `(id >> 24) & 0xffffff`, `(id >> 48) & 0xffff`. Every part is exactly
  representable by the R*Tree's 32-bit floats. The fourth pair is the row range;
  this fits SQLite's five-dimension limit. Query all three world parts plus row
  overlap. An internal edge-row key links the virtual table to its backing row;
  it is not another chat ID or a separate world identifier.

Normal SQLite tables retain exact i64 world/row values and foreign keys. R*Tree
row bounds round outward; repeat exact world and overlap predicates against
the backing row so rounding cannot leak another world or fabricate an edge.
Do not store a whole i64 world ID in one floating-point coordinate: the review
probe showed 51,227 VM instructions with 9,999 adjacent large foreign-world IDs,
versus 68 with the exact three-part key, for the same one returned edge.
Use overlap predicates, not contained-within queries. Backing-row insert/delete
triggers maintain its R*Tree entry, including world deletion cascades. Confirm
`ENABLE_RTREE` through the application's SQLx connection; the installed
`libsqlite3-sys` bundled build enables it, but the application smoke test must
exercise the actual linked SQLite. No new database or Rust graph framework.

`new_interaction_group_chat` already inserts all sources before `attach_chat`.
Make positioning part of that common attachment operation, in the **same SQLite
transaction** as the chat/group/source writes. Verify all creation, continuation,
split, merge, character-creation and import paths use it. Multiple chats created
in a transaction are positioned in their existing creation order. SQLite writer
serialization protects the row/column counters. Rollback removes the entire
change. A projection failure fails the write with context; it cannot silently
publish an unpositioned chat. No transaction spans inference.
Use the borrowed transaction for every query in that operation. The Store pool
currently has one connection: acquiring it again inside a transaction deadlocks.
That same serialization ensures a notification-woken reader runs after the
signalling commit finishes. Keep both properties when integrating the read API.

One ordinary append changes one node, its incident source-edge records/counts,
and the rails it uses. Persistent data is `O(N + E + W)`, not a dense `N*W` cell
grid. Greedy rail selection costs at most `O(d*W)` for d sources and allocated
width W; indexed record access and spatial insertions add database costs.
It never processes every old chat just because a node arrived. Measure actual
allocated width on realistic interleaved groups as well as operation counts;
do not substitute ever-new columns for proper reuse.

Existing databases receive a one-time startup backfill, ascending canonical chat
ID, through the same append operation before the Store is exposed to writers.
Read canonical chats globally by ID in batches and derive their world through
their agent; do not repeatedly sort each world's full history. Commit bounded
batches. Resume after the highest projected ID after a crash; completed batches
must contain every eligible earlier chat. A format-changing migration may
explicitly regenerate this derived data at startup. This is the only bulk
construction path; page reads and normal live writes never call it. Record its
time separately. No background rebuild queue, publication generations, stale
layout state or retry UI is needed.

## Indexed windows and browser composition

Every request rechecks membership, Developer Mode and world identity, including
target-chat links and continuations. Default page size is 50, maximum 200. A
bounded active window covers the viewport plus two pages of overscan each side;
validate a maximum of 1,000 requested rows. Consume that window in one short
SQLite read transaction, finishing all R*Tree reads before network delivery.
Run authorization and window queries on that same borrowed connection, without
nested pool acquisition. Complete the read promptly so game writes can proceed.

1. A chat-ID lookup finds its positioned row directly. Otherwise start at the
   world's latest rows or the retained visible anchor. Read the requested
   ordinal range through `(world_id, row)`, with at most one look-ahead row.
   Continuations are world/ordinal/direction; use keyset ranges, never OFFSET.
2. Query the R*Tree for **all edges intersecting the window**, even if neither
   endpoint is returned. Fetch their endpoint coordinates/colour metadata by
   indexed IDs in set queries. Clip each constant-size route to the window's
   vertical bounds. Do not load endpoint transcripts, replay prior pages, scan
   all edges or expand a long edge into historical cells.
3. Return rows, clipped keyed edge paths, continuations and the world's latest
   row/width from that same snapshot. Spatial-query work depends on the index
   and matching output; do not call it a strict worst-case O(1) guarantee.

`ChatGraphView` owns the bounded row window and selected/visible chat. A pure
SVG layer paints positioned paths/dots; keyed label rows compose existing chat
navigation. Reuse the shared sentinel and anchoring components. No layout,
topology walk, graph-wide tracing or retained renderer lives in the browser.

Read the complete bounded window on extension or a relevant change, and merge
unchanged row/edge components by canonical key. This avoids stitching edge
pages from different snapshots while commits arrive. Recycle rows beyond the
overscan band; payload, DOM and edge storage never accumulate with scrolling.
Use window-local coordinates and a recycled local scroll range, not an enormous
full-history SVG or spacer. Keep fixed drawing units and left origin as width
grows, rather than rescaling previously positioned nodes.

The existing post-commit change signal is the notification. Layout is already
committed when it fires: there is no separate graph rebuild or refresh task.
Fetch the current bounded window around its visible chat; a newly added long
edge may cross that window even though the new chat is off-screen. Patch common
components in place and preserve selection and pixel offset. Follow the latest
chats only when already at the bottom. Labels/current status are read canonically
in the same bounded response, so a rename/close needs no geometry rewrite.
Reject stale responses by navigation/request identity. Save chat ID and pixel
offset for back-navigation, not a bare scrollTop from the recycled range.
Allow one window request in flight per view; changes during it request one
subsequent latest read, not an unbounded queue and not repeated cancellation
that prevents any response being displayed. Subscribe before the initial read
and reread on an existing socket's reconnection so no intervening commit is lost.

## Implementation order and acceptance gate

Implement one complete replacement, preserving chat browsing until the switch.
Do not layer this alongside another live layout implementation. Coordinate the
store/UI/API files with the implementing agent; this plan change edits no code.

1. Implement and test the append coordinates/routes, projection migration and
   transactional writer integration together. Include direct SQLx window reads
   and target lookup, rollback/restart/backfill and actual linked R*Tree checks.
2. Consume those positioned windows in the bounded SVG/label view; switch normal
   scrolling, jumps and live changes together. Remove the accumulated renderer,
   prefix-seek loop, graph-wide colour tracing and superseded API paths. Preserve
   existing message-history traversal and all authorization boundaries.
3. Exercise the real endpoints and browser with stored data, no inference.
   Update `implementation_reference.md` only to describe verified code. Run the
   `AGENTS.md` pre-commit checklist, including standards and completeness review.

| Case | Required evidence |
| --- | --- |
| Incremental writes | At 10k, 100k and 300k existing chats, add chains, forks, multi-source merges and a late child of an ancient chat. Only new positions/routes and affected column/count records change. Count rows read/written and allocation checks; historical geometry must remain byte-for-byte unchanged. |
| Geometry | Chains, 1,000 repeated diamonds, interleaved independent groups, 16/30-way merges and randomized DAGs. No vertical route crosses an unrelated dot or shares an unrelated vertical rail. Trace rendered paths back to canonical edges, treating crossings as crossings. Verify source/destination colours and shared stems visually. Width must be reused after merges, not grow with each diamond. |
| Navigation and edges | Open oldest/middle/latest directly and scroll both ways at page sizes 1, 2 and 50. A long edge across the whole fixture remains present through a middle window without endpoints. Repeated eviction/revisit produces the same coordinates, routes and boundary ports. No prefix requests, transcript reads or full-table edge scans. |
| Database scale | Inspect node B-tree and spatial query plans, VM steps and returned/output rows at 10k/100k/300k, with 300k interleaved foreign-world records. Keep actual width/output comparable. Include adjacent large i64 world IDs to verify indexed exclusion, and row bounds beyond exact float integer precision to verify overlap filtering. Query-plan `SCAN ... VIRTUAL TABLE INDEX` denotes a spatial search; verify its constraints and measured visits rather than rejecting the word SCAN. |
| Live load | Feed ten chat additions per second for 60 seconds into a 100k/300k history while scrolling and jumping; include forks/merges and an ancient-source edge crossing the current view. No growing backlog, pane reset, column movement or lost anchor. Add messages/rename/close chats too: only genuine new graph nodes/edges allocate routes. |
| Browser bounds | Traverse/revisit at least 100 windows and append while away from the bottom. At fixed viewport/width/output, retained rows, paths, DOM and heap plateau. At a 50-row viewport and up to 300 concurrent connections, keep graph DOM below 10,000 elements; explain output-size growth for wider fixtures rather than dropping edges. |
| Practical latency | On an otherwise idle machine record distributions, not one screenshot: p95 window API <100 ms and append projection <100 ms including its committed transaction; p95 visible update <200 ms, no graph-attributable browser task >50 ms. Measure startup/backfill separately, targeting <10 s at 300k; record machine, fixture, query/layout/paint breakdown and raw logs. These are implementation acceptance budgets, not measurements already achieved. |
| Integrity and access | Fail/rollback during positioning and restart during backfill. Verify counts, ordinals and R*Tree entries agree with canonical sources; no partial graph is served. Check wrong world, revoked membership/Developer Mode, non-GM/missing target, malformed bounds and stale in-flight replies. |

Keep the complete project suite within `AGENTS.md`'s five-minute testing budget.
Use fast representative cases in routine checks and one retained large-fixture
browser run at the acceptance checkpoint. A source audit and feasibility probe
do not mark this feature complete; all production gates above remain required.
