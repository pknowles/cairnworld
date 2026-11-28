# GM chat graph: incremental layout, scrolling and direct navigation

Status 2026-11-26: steps 1 and 2 of the implementation order are done and committed: the placement rule, migration 0034,
writer integration, startup backfill, the window read and route, and the browser view that uses only it (the old
paging API, the Sapling layout and its dependency are removed). Checked: the full gate, including
`scripts/check_chat_graph.cjs` (the drawing against the real route), `scripts/check_chat_graph_window.cjs` (a
400-chat world: the window never passes 150 rows, a link makes one request, dots are where the server placed
them, what was on screen stays put), `scripts/check_chat_graph_live.cjs` (the socket activation event, reconnect,
a change during an in-flight request and a resync, each shown to fail without its fix) and two counting tests. Not done, so this plan is not complete:
- The acceptance table's large-fixture rows: 10k/100k/300k chats, sustained live load, 100-window browser
  traversal, latency distributions, backfill time. The counting tests compare 300/500 chats with 3000 only.
- Saving the chat and pixel offset for back-navigation.
- Verify that the window covers the supported viewport sizes and can extend in both directions while preserving the visible anchor.
- At the newest end, live additions can evict the visible chat from a full window while the reader is scrolled up.
- A retained SVG stroke can keep its previous colour after the server returns a new group for that edge.
- Verify clipping of a long edge in the hydrated graph across adjacent windows.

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

[gitk's `drawvisible`, revision 6fc42f7](https://github.com/j6t/gitk/blob/6fc42f7a53b37e33b7334fe0729fb1b025b44ee4/gitk#L6557)
computes the row range from the viewport and keeps a commit/pixel anchor when
that range changes. Carry those two operations into `ChatGraphView` using its
bounded window and chat ID. In the same source, `updatecommits` excludes known
history where possible and `addnewchild`/`splitarc` modify retained topology.
Use the existing committed-data notifications to request the current window
automatically. See the limits below for the placement rule.

**Limits of that evidence:** gitk's `modify_arc`/`undolayout` invalidate a layout
suffix, `update_arcrows` can revisit later arcs, and splitting a retained arc
can relabel its old tail. Its row layout can replace long connections with
arrows. It is incremental topology maintenance and visible
drawing, not proof of bounded full-line layout for our append workload. Do not
copy its invalidation, truncation, Tcl global state or ordering machinery.

[Gitamine's `drawNodes` and `drawEdges`](https://github.com/pvigier/gitamine/blob/master/src/renderer/components/graph-canvas.tsx#L110)
slice positioned nodes to the visible range and draw the results of
`edges.search(start, end)`, including edges with neither endpoint visible.
The corresponding operations are the `graph_node` world/row range seek and
`graph_edges_across_window.sql` R*Tree overlap query. Draw just that response. Its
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

## Delta from the current project

Baseline inspected 2026-11-25: commit `02d5b7e` plus the implementing agent's
uncommitted window changes. Those changes hold at most 150 chats and request a
target's page directly. They still create a fresh Sapling layout from each
window (`ChatGraphState::redraw`); off-window edges are incomplete and common
nodes can move columns. The window improvements are not acceptance of those
layout semantics. Do not overwrite the agent's work while reviewing this plan.

| Existing code | Required change / reuse |
| --- | --- |
| `store/interaction_group.rs`: `new_interaction_group_chat`, `attach_chat`, `spawn_interaction_group_chat`, `open_chat`; `store/authoring.rs::insert_interaction_group` | Sources are recorded before attachment; inspected production creation/continuation/import paths converge on `attach_chat`. Append geometry there through one private transaction-borrowing operation, also callable by startup backfill. Do not position player/NPC/role chats in `create_agent_history`, which creates every agent's chat before its kind is known. |
| `store.rs::Store::open`, `migrations/`, `.sqlx/` | Add only the projection schema, run/resume backfill after migrations and before returning the Store, and update offline SQLx metadata. No new world-creation lifecycle or layout-version subsystem is needed. |
| `store/chat_graph.rs` | Replace graph-specific page/update queries with one positioned-window read. Reuse label and participant queries with a borrowed connection. Reuse/factor `access_for`/`inspecting` SQL for that connection instead of duplicating authorization or reacquiring the single-connection pool. |
| `inspection.rs::ChatGraphPage/ChatGraphUpdate`, `web.rs::ChatGraphQuery/ChatGraphUpdatesQuery` and handlers | Replace these together with one typed window response and request. Keep `/inspect/chats`; remove `/inspect/chats/updates` and snapshot/current-ID inputs. Explicit requests open latest, around a chat ID, or from an ordinal; reject conflicting modes. Distinguish the 1,000-row active-window limit from the existing 200-row `page_limit` helper. |
| `ui.rs::InspectData::Chats`, `fetch_selection`, `LiveInspector::refetch/on_resync` | Make Chats a view marker, like Agents, and let its component own the initial/window reads. Pass the selected chat into the first request, avoiding an initial latest-page fetch before a target jump. Resync invalidates that local window; it must not replace the component or reset the pane. |
| `chat_graph_state.rs` | Keep plain, bounded window/navigation/request state and the useful colour/participant/label helpers (`gm_history.rs` also uses `group_color`). Replace the renderer, snapshot state and redraw counters. Keep stale-response rejection; one state owns all initial, navigation, paging and change reads. |
| `chat_graph_layout.rs`, `ui/chat_graph.rs` | Keep pure coordinate/route/clipping data separate from SQL and browser effects. Replace Sapling/cell/grid/trace production drawing with positioned SVG layers and keyed labels. Reuse fixed drawing units and group colours, not the old newest-first rendering reversal. No new graph manager or generic rendering framework. |
| `ui/refresh.rs`, `ui/sentinel.rs`, inspection socket | Reuse bounded DOM anchoring, bottom-follow, sentinel lifetimes and coalesced change handling. Ensure the graph's one request queue also covers navigation and initial reads. Preserve the existing visible socket-error/reconnect flow; add no timer, parallel transport or manual graph Refresh control. |
| Store/browser graph tests, including `scripts/check_chat_graph_window.cjs` | Keep authorization, labels, participants, navigation, anchor and live-update coverage. Replace hard-coded `WINDOW=150`, old wire-shape/request assertions and client-layout work counters with the new contract. Add stable-coordinate and outside-to-outside edge assertions; a bounded count alone would accept the current incorrect window layout. |

Keep the declaration -> design -> plan -> implementation-reference flow. This
increment includes inspection label loading because the pane mounts with the
graph. Preserve history traversal, message cuts/compaction, the GM lifecycle,
character creation rules and game time.
Use the existing test chat/group writers, which already use the common attachment
path, rather than teaching fixtures a second geometry algorithm.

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
   Never move old coordinates or rewrite old routes. Columns become reusable for
   subsequent non-overlapping intervals. A late child of an ancient source uses
   another clear rail; it does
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

Keep the existing `edge_group` colour rule. Source/child group IDs come from
canonical metadata. The rule needs only whether each degree exceeds one: read
at most two canonical source rows through the primary/reverse source indexes,
then count that bounded subquery. Do not compute an uncapped historical COUNT
or store degree counters that every writer must maintain. A new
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

Self-review query probe (2026-11-25):
`target/tmp/gm-graph-plan-review-queries-verified.py` and `.log` verified deriving
row/column totals with indexed MAX seeks (47 VM instructions at 100k), and the
degree threshold with a two-row subquery (33 instructions at 100k successors).
The joined 50-row spatial window used about 3,900 instructions at both 10k and
100k, including endpoint and threshold-degree lookups. The retained unsuffixed
query probe/log records the failed ordinary JOIN variant: SQLite reordered it
to scan later chats, growing to 1.9 million instructions at 100k. Explicit
spatial-first join order fixes that demonstrated cause. These remain SQLite
experiments, not acceptance results for the application's linked SQLite/API.
`target/tmp/gm-graph-plan-review-interleaved.py`/`.log` adds the realistic
continuation case: 100k nodes with 4-12 active groups, repeated splits/merges and
terminal roots used 17 columns for a peak of 16 crossing edges (16 columns at
1k/10k). This exercises column reuse beyond the original chain/diamond probes.

## Storage and transactional ownership

Keep the canonical `chat` and `chat_source` model. Add one derived layout, not
complete generations of geometry for each update:

- Positioned chats reference `chat.id`, with world, row and column. Index
  uniquely by `(world_id, row)` and by chat ID. Derive next row with indexed
  `COALESCE(MAX(row) + 1, 0)` inside the writing transaction; SQLite serializes
  writers. Derive drawing extent from indexed `MAX(column) + 1` in column-use
  rows. These are end-of-index seeks, not COUNT scans. An empty authorized world
  has zero rows/columns without an extra initialized world-layout record.
- Routed edges reference the canonical `(chat_id, source ordinal)` key, with
  their rail. Derive exact bounds/endpoints from positioned source/child chats;
  only the spatial index needs its copy of bounds. Keep `(chat_id, ordinal)`
  unique and preserve actual stored ordinals, not re-enumerated vector offsets.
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
the positioned endpoints so rounding cannot leak another world or fabricate an edge.
Do not store a whole i64 world ID in one floating-point coordinate: the review
probe showed 51,227 VM instructions with 9,999 adjacent large foreign-world IDs,
versus 68 with the exact three-part key, for the same one returned edge.
Use overlap predicates, not contained-within queries. Backing-row insert/delete
triggers maintain its R*Tree entry from those endpoints. Follow the existing
canonical deletion policy; do not introduce a world-deletion feature or change
canonical foreign keys to accommodate the projection. Confirm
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

One ordinary append changes one node, its incident source-edge geometry,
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
Track schema/representation changes through the existing SQLx migrations, not
per-world format-version dispatch. Normal application operations append history;
individual history-node deletion/reordering is not an operation to add here.

## Indexed windows and browser composition

Every request rechecks membership, Developer Mode and world identity, including
target-chat links and continuations. The browser loads 50 rows at a time within
its bounded window, and the server limits requests to 1,000 rows. Size the
browser window to cover the visible rows plus enough overlap to extend or
recycle it without losing the anchor. Verify coverage at supported viewport
sizes. Add prefetch only if measured scrolling shows a visible loading delay. Consume that window in one short
SQLite read transaction, finishing all R*Tree reads before network delivery.
Run authorization and window queries on that same borrowed connection, without
nested pool acquisition. Complete the read promptly so game writes can proceed.

1. A chat-ID lookup finds its positioned row directly. Otherwise start at the
   world's latest rows or the retained visible anchor. Read the requested
   ordinal range through `(world_id, row)`, with at most one look-ahead row.
   Use the existing `Latest`, `Around { chat_id }` and `From { row }` requests.
   The returned first, end and latest rows determine which ranges can follow.
2. Query the R*Tree for **all edges intersecting the window**, even if neither
   endpoint is returned. Fetch their endpoint coordinates/colour metadata by
   indexed IDs. The read is proportional to the selected rows and crossing
   edges, subject to the index search. An edge contributes one record regardless
   of its length. Do not load endpoint transcripts, replay prior pages, scan
   all edges or expand a long edge into historical cells.
   Drive the joined query from the constrained R*Tree. Use SQLite's documented
   [CROSS JOIN ordering](https://www.sqlite.org/optoverview.html#manual_control_of_query_plans_using_cross_join)
   through routed-edge, canonical-source and endpoint tables, with explicit key
   equalities, so metadata predicates cannot make a chat range the outer loop.
   Require the virtual range search followed by primary-key lookups in the
   final query plan, including label/colour joins. Check this before declaring
   the read API complete. The review experiment
   proved that merely writing the R*Tree first in an ordinary JOIN is insufficient.
3. Return the rows, crossing edges with fixed endpoint positions and rails,
   and the world's latest row/width from that same snapshot. Spatial-query work depends on the index
   and matching output; do not call it a strict worst-case O(1) guarantee.

`ChatGraphView` owns the bounded row window and selected/visible chat. A pure
SVG layer converts each returned route into at most five straight segments
and its junction ports, then clips them at the SVG viewport for the returned
row range. The path element count and viewport height do not depend on edge
length. Keep one route definition. Keyed label rows compose existing chat
navigation. Reuse the shared sentinel and anchoring components. The browser
receives fixed placement and performs no lane allocation or topology walk.

Read the complete bounded window on extension or a relevant change, and merge
unchanged row/edge components by canonical key. This avoids stitching edge
pages from different snapshots while commits arrive. Recycle rows beyond the
overscan band; payload, DOM and edge storage never accumulate with scrolling.
Keep the SVG and local scroll range only as tall as the loaded window. A
translated viewBox can retain the same path coordinates as the window moves.
Verify dot alignment and clipping at large row numbers. Keep fixed drawing
units and the left origin as width grows.

The existing store change signal is the notification; there is no separate
graph rebuild or refresh task. Its SQLite commit hook fires during commit,
not afterward. The current one-connection pool makes a woken reader wait for
commit/rollback completion. Keep the write, geometry and subsequent read on
that ordering; do not present the hook itself as a post-commit callback.
Fetch the current bounded window around its visible chat; a newly added long
edge may cross that window even though the new chat is off-screen. Patch common
components in place and preserve selection and pixel offset. Capture the first
visible chat and its pixel offset before selecting the response range. If the
reader is away from the bottom, retain the current range on live updates. Keep
that chat in any subsequent range replacement and restore its offset. A window
containing the latest chat is insufficient to infer that the reader is following
it. Use Latest for a reader at the bottom of the newest window, including when
several additions arrive together. When at the lower end of a historical window,
show its newer-page continuation. Apply returned colours to retained strokes as
well as new ones. Labels and current status are read canonically in the same
bounded response, so a rename or close needs no geometry rewrite.
Reject stale responses by navigation/request identity. Save chat ID and pixel
offset for back-navigation, not a bare scrollTop from the recycled range.
Allow one window request in flight per view; changes during it request one
subsequent latest read, not an unbounded queue and not repeated cancellation
that prevents any response being displayed. The view marker owns its initial
read, so it cannot adopt an older parent-fetched page after ignoring a newer
change counter. Reuse `refresh_when_changed`'s coalescing contract; navigation
and initial loading must feed the same graph request state rather than bypass it.

Close the initial/reconnect subscription race explicitly. On inspection socket
activation, subscribe to `Store::changes` before the access snapshot and send
one initial `DataChanged` through the same fresh authorization check as other
events. It is the existing content-free event, not a new transport or refresh
protocol. Whether the graph mounts before or after that event, it reads current
data; later commits are already subscribed. A successful existing reconnect and
`ResyncRequired` invalidate the local graph window, preserving the component and
anchor. Keep the current visible disconnection/error UI; do not add silent retry
timers. Test commits during initial fetch, mounting, reconnect and in-flight
navigation, not only updates after the view has settled.

## Inspector data ownership

`WindowChat` already carries the labels, status and participant counts used
by the graph. Remove the pane-wide agent list preload and change listener in
`inspect_pane`. Have the mounted Agents view own its list and refresh it with
the existing coalesced change handler. Dispose its state when leaving the view.

- Reuse `AgentInfo` in history, turn and inference inspection responses. History
  pages supply agents for their entries and crossings. The opening response
  also supplies the selected chat for the heading, including an empty chat with
  a source. Resolve the distinct chat IDs named in a turn response in one
  lookup, including any causal nodes included in that response. Use the
  recorded chat for a standalone inference. Keep labels keyed by agent ID
  within each view, update them from its authorized responses and release them
  with the view. Preserve live labels for newly started inferences: the start
  event follows the recorded write. Refresh the matching open turn through its
  existing in-flight invalidation guard, reading the record and its name. Verify running and
  completed states with the browser's existing recorded fixtures.
- Change `agents_of_chats` to take explicit chat IDs. Start at
  `json_each(?)`, then `CROSS JOIN` to `chat.id` and `agent.id` by primary
  key, as in the graph's indexed window joins. Keep the world check and existing role/name projection. An empty ID set means
  zero results. Verify lookup cost with populated databases before and after
  `ANALYZE`.
- Give the Agents endpoint its own read. Use a partial index on
  `chat(agent_id) WHERE interaction_group_id IS NULL`. Drive the query
  from the indexed non-GM chats through `agent.id`. Preserve authorization,
  world scoping and the existing role/name projection. Filtering the old agent scan only
  changes response size. The partial index keeps GM history out of the read
  even when the Agents tab is open. Its work can grow with the non-GM agent
  population. Keep the canonical names and the existing list order.

The migration-built schema probe used 10k, 100k and 300k GM chats per world,
with two interleaved worlds and a fixed number of non-GM agents. At 300k per
world, one scoped lookup used about 9.6 million SQLite VM steps in the old
query and 110–130 with the ID-first query. The partial-index Agents read also
used 110–130. These are query experiments. Verify the actual Store endpoints
and hydrated browser below.

## Implementation order and acceptance gate

Implement one complete replacement, preserving chat browsing until the switch.
Do not layer this alongside another live layout implementation. Coordinate the
store/UI/API files with the implementing agent; this plan change edits no code.

1. Implement and test the append coordinates/routes, projection migration and
   transactional writer integration together. Include direct SQLx window reads
   and target lookup, rollback/restart/backfill and actual linked R*Tree checks.
   Keep SQLx's compile-time checks: regenerate the tracked `.sqlx` metadata
   against the migration-built scratch database used by `scripts/check-quality.sh`.
   Choose the next unused migration number after the current `0033`; preserve
   existing migrations and the source/reverse-source/member indexes.
2. Consume those positioned windows in the bounded SVG/label view; switch normal
   scrolling, jumps and live changes together. Remove the accumulated renderer,
   independent-window layout, graph-wide colour tracing and superseded API paths. Preserve
   existing message-history traversal and all authorization boundaries.
3. Implement the inspector data ownership change as one slice. Verify labels
   and authorization while switching among the graph, history, turn, inference
   and Agents views. Measure the new Store queries before rerunning the full
   browser fixture.
4. Exercise the real endpoints and browser with stored data, no inference.
   Update `implementation_reference.md` only to describe verified code. Run the
   `AGENTS.md` pre-commit checklist, including standards and completeness review.
   Run the existing `scripts/check-quality.sh` native/hydrate checks and
   `scripts/run-tests.sh` suite with retained logs at the feature checkpoint;
   prototypes do not replace them. Avoid parallel builds against another
   agent's active target directory.

| Case | Required evidence |
| --- | --- |
| Incremental writes | At 10k, 100k and 300k existing chats, add chains, forks, multi-source merges and a late child of an ancient chat. Only new positions/routes and affected column-use records change. Count rows read/written and allocation checks; historical geometry must remain byte-for-byte unchanged. Cover scenario import, generated/empty worlds, first-character groups and normal GM continuations through real writers. |
| Geometry | Chains, 1,000 repeated diamonds, interleaved independent groups, 16/30-way merges and randomized DAGs. No vertical route crosses an unrelated dot or shares an unrelated vertical rail. Trace rendered paths back to canonical edges, treating crossings as crossings. Verify source/destination colours and shared stems visually. Width must be reused after merges, not grow with each diamond. |
| Navigation and edges | Open oldest/middle/latest directly and scroll both ways at page sizes 1, 2 and 50. In the hydrated browser, a long edge across the whole fixture paints through a middle window without either endpoint. Assert the rail reaches both viewport boundaries and paints outside neither. Across adjacent windows and after eviction/revisit, the line remains on the same rail, dots align to labels and clipped boundaries add no junctions. Check that the number of SVG paths for the edge is independent of its span. No prefix requests, transcript reads or full-table edge scans. |
| Database scale | Inspect node B-tree and spatial-first joined query plans, VM steps and returned/output rows at 10k/100k/300k, with 300k interleaved foreign-world records. Check plans with and without statistics and keep width/output comparable. Assert capped degree reads at a source with 100k successors. Include adjacent large i64 world IDs for indexed exclusion and large row bounds for exact overlap filtering. `SCAN ... VIRTUAL TABLE INDEX` can denote a spatial search; an outer loop over later chats is a failure even if all returned edges are correct. |
| Live load | Feed ten chat additions per second for 60 seconds into a 100k/300k history while scrolling and jumping; include forks/merges and an ancient-source edge crossing the current view. No growing backlog, pane reset, column movement or lost anchor. Fill the newest window, put its first chat on screen, then append and verify that exact chat and offset remain. Separately verify bottom-follow after a large batch and a retained merge edge recolouring when its source gains a second successor. Add messages/rename/close chats too: only genuine new graph nodes/edges allocate routes. |
| Browser bounds | Traverse/revisit at least 100 windows and append while away from the bottom. At fixed viewport/width/output, retained rows, paths, DOM and heap plateau. At a 50-row viewport and up to 300 graph lanes, keep graph DOM below 10,000 elements; explain output-size growth for wider fixtures rather than dropping edges. |
| Inspector requests | Assert zero `/inspect/agents` requests and no other history-sized payload on latest open, direct links, scroll, live writes and reconnect in the graph. Switch from Agents and History to the graph during a request and verify their responses cannot update the mounted graph. On the other tabs verify canonical labels, new running and completed inferences, empty chat headings, history crossings and filtering GM chats from the Agents list. Compare SQLite VM steps and response rows/bytes for fixed chat IDs and a fixed non-GM population at 10k/100k/300k, with and without statistics. |
| Practical latency | At 100k and 300k on an otherwise idle machine run the hydrated pane with its real live socket and endpoint traffic. Require p95 window API <100 ms and append projection <100 ms including its committed transaction, p95 visible update <200 ms and no browser task attributable to inspector work >50 ms. Count ancillary effects as inspector work. Compare latest open, oldest/middle links, scroll and live appends at the newest end and deep in history. Measure navigation through first graph paint, separating generic page startup from inspector requests and rendering. Keep viewport and output comparable across sizes. Retain raw profiles for long tasks and verify behavior under the sustained live-load case. |
| Startup backfill | Verify cold upgrade, warm open and interrupted resume. Keep the <10 s target at 300k and report the total rows across worlds separately. The retained 300k-per-world fixture took 526 s for about 600k chats. Profile query/round-trip, placement, index and commit costs separately before changing the bulk path. If per-chat SQL calls dominate, batch source/column reads and projection writes within the existing restartable transactions and run the same placement function in chat-ID order. Require identical positions/routes and atomic publication. Measure this gate separately from live inspection. |
| Integrity and access | Fail/rollback during positioning and restart during backfill. Verify ordinals and R*Tree entries agree with canonical sources; no partial graph is served. Check empty worlds, wrong world, revoked membership/Developer Mode, non-GM/missing target, malformed/conflicting window requests and stale replies. Hold the initial fetch across mounting/commit, and exercise socket activation/reconnect and `ResyncRequired` while scrolled up. Neither a missed update nor a component/pane reset is acceptable. |

Respect `AGENTS.md`'s five-minute budget for the changed complete suite without
adding a global timeout, relaxing coverage, or treating an unchanged tree's
slower run on another machine as a failure.
Use fast representative cases in routine checks and one retained large-fixture
browser run at the acceptance checkpoint. A source audit and feasibility probe
do not mark this feature complete; all production gates above remain required.
