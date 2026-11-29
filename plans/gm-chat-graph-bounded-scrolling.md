# GM chat graph: incremental layout, scrolling and direct navigation

Status: in progress. The transactional layout, indexed windows, direct links,
and scoped inspector reads are implemented. The routine gate passed at
`1804126`. At 300k chats, the Store read 50-row windows in 5–8 ms p95 and
appended in 10 ms p95 on the measured fixture. The 300k browser run failed
because a 464 px SVG left its labels zero width in a 448 px pane. Startup
backfill took 526 s for approximately 600k chats across two worlds.

Use [remaining implementation order](#remaining-implementation-order) to
finish the feature. Follow `AGENTS.md`'s implementation loop and pre-commit
self-review, `coding_standards.md`, and `prompt_standards.md`. No inference or
GPU is required.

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

## Reference and application algorithm

The implementation has one graph pipeline. A chat creation transaction
appends a fixed node and its routes. A read looks up the requested row range
and the edges that overlap it in the same snapshot. The browser draws that
bounded result and preserves the reader's anchor. The Store notification
triggers the same read on live changes.

- [gitk `drawvisible`](https://github.com/j6t/gitk/blob/6fc42f7a53b37e33b7334fe0729fb1b025b44ee4/gitk#L6557)
  takes the visible row interval and compensates the scroll position when the
  anchored commit's row changes. Here the first visible chat ID and its pixel
  offset carry that intent across window replacement.
- [Gitamine `drawNodes` and `drawEdges`](https://github.com/pvigier/gitamine/blob/master/src/renderer/components/graph-canvas.tsx#L110)
  slice the positioned nodes and query `edges.search(start, end)`. Here
  `graph_node` supplies the indexed row range and
  `graph_edges_across_window.sql` supplies the overlapping edges through the
  R*Tree, including edges with both endpoints outside the range.
- The fixed oldest-first placement rule below is specific to this application.
  We own the writes and know every source before its child is inserted. gitk
  can invalidate a layout suffix and Gitamine builds its positions in bulk.
  Those operations would require reordering or redoing old work here. The
  installed layout and window queries already meet the measured Store budget.
  Keep them and finish the browser, ordinary append, and startup paths below.

Keep the canonical chats and source links, existing message-history traversal,
and the current Developer Mode access checks. Store owns the projection and
queries, `chat_graph_geometry.rs` owns placement and drawing geometry,
`ChatGraphState` owns range/request state, and `ChatGraphView` owns browser
effects. Preserve those boundaries.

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

### Evidence for this layout

The 100k interleaved feasibility fixture stayed at 17 columns with 4–12
concurrent groups. The capped degree probe counted 33 SQLite instructions
at 100k successors. An ordinary joined window once scanned later chats
and used 1.9M instructions at 100k, so the window query starts at the
constrained R*Tree and pins its join order. Retained evidence is in
`target/tmp/gm-graph-plan-review-interleaved.log`,
`gm-graph-plan-review-queries-verified.log`, and `acceptance_scale.log`.
The production startup and browser budgets have their own acceptance cases.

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

One append changes its node, incident edges, and columns they occupy.
Persistent data is proportional to nodes, edges and allocated columns.
`position_chat` currently fetches every column and clones and walks that vector
even for an ordinary continuation. Fix that common path using the existing
`(world_id, column_no)` key:

- A root writes column zero directly. For one source, look up that column's
  last occupied row. When `last_row <= source.row`, use that column for the dot and rail. This requires a fixed number of indexed operations,
  independent of historical width.
- For an obstructed source or several sources, apply the existing preferred
  column and leftmost free column rules over one world-local column read.
  Update only the distinct columns selected by the placement, including the
  root's column. The search here can depend on the number of columns and
  sources. A large fan has real overlapping edges, so it also increases the
  amount of output at the fan. Measure that separately from a straight
  continuation following a wide historical region.

Use the same placement rule in the live writer and startup backfill.
`backfill_batch` currently calls the live writer separately for each old
chat inside a 500-chat transaction. The batch already amortizes commits.
Run a small timed backfill with SQL call counts and time spent in reads,
placement, writes (including R*Tree triggers) and commit. Compare it with
the following batching using the same fixture and SQLite settings.

1. Seek the next eligible batch in global chat-ID order after
   `MAX(graph_node.chat_id)`. Read its chat/world pairs and ordered source
   IDs/ordinals in bounded set queries. Use an indexed lookup of source
   positions already committed. Read the next row and column state once
   for each world represented in the batch.
2. Pass those rows through the existing placement rule in chat-ID order.
   Keep positions produced within this batch in a lookup by chat ID for
   later sources in the batch. Advance each world's row and column state
   in memory. A missing source is an error.
3. Insert positions first, insert routes second so the existing triggers
   can see both endpoint positions, and upsert the changed columns.
   Bind batched records using the project's set-query pattern with
   `json_each`. Commit the whole batch. Restart seeks after the highest
   committed chat ID, and warm open exits after the first empty seek.

Keep this path inside Store startup before readers or writers can use the
projection. Keep the R*Tree triggers and durability settings during the
comparison. Compare identical positions, routes and spatial entries after
a failed batch and restart. The existing triggers remain the single way to
maintain the spatial index. If measured backfill still misses the target after removing the
per-chat calls, report the measured remaining cost and keep the startup
gate open. Preserve SQLx checks and the existing migration history.

## Indexed windows and browser composition

Every request rechecks membership, Developer Mode and world identity, including
target-chat links and continuations. The server limits a window to 1,000 rows.
Consume the window in one short SQLite read transaction, finishing all
R*Tree reads before network delivery.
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

## Browser window and position

Use one scrollport inside the graph, sized to the available pane height
below its controls. It owns horizontal and vertical overflow. Keep the
SVG at its fixed drawing scale. The drawing and labels are one horizontal
row with intrinsic content width and a minimum of the scrollport width.
A graph can be many lanes wide: while it shows, give the pane 60% of a wide
screen. Give labels a basis of 16rem (half a narrow scrollport), let them
take unused space when the drawing is narrow, and pin them with
`position: sticky; right: 0` and the pane background. Opening at, or linking
to, a chat scrolls sideways until its dot is out from under the labels. The scrollport always exposes its native
horizontal scrolling when the SVG is wide. The two columns share the same
fixed row height and vertical scroll offset. A Chrome probe of this
composition kept labels 160 px wide in a 320 px viewport and 224 px in a
448 px viewport at both 29 and 300 lanes, with zero row offset through
horizontal scrolling. Confirm in the hydrated view that a label remains
clickable and a far rail can be reached while mid-way down the window.

Use this scrollport for graph sentinels, anchor measurements, and bottom
detection. Pass the actual element into the existing scroll helpers where
needed. The other inspector views keep their current scroll owner. Measure
the graph scrollport on mount and resize with `ResizeObserver`. Keep the
50-row extension step. Compute visible rows as the ceiling of height
divided by row height, plus one for a partial row. Use the larger of
visible rows plus 100 and twice the visible rows, capped at 1,000. The
second term keeps enough rows beyond a centred anchor on tall viewports.
Resize uses the same one-request path as navigation and live changes.
Reuse the sentinel for extension. The overlap keeps the visible rows
within the replacement window during ordinary paging.

Use one anchor for replacement and browser navigation: first visible chat
ID and its signed pixel offset from the scrollport's top. Capture it from
the rendered rows. The pane's browser-history state stores this graph
anchor separately from the existing scroll offset for other views. Save
the graph anchor on the scrollport's [scrollend](https://developer.mozilla.org/en-US/docs/Web/API/Element/scrollend_event)
and before pane navigation writes a new history entry. Write only if the
capture belongs to the current entry and the saved position changed. On Back/Forward, give the restored graph
anchor to the view with the selection. Its first read is `Around` that ID
with the current viewport size. After the response renders, restore its
offset if that navigation is still current. A link without a saved anchor
uses its selected chat; opening without either uses Latest. Keep the
selected chat separate from the anchor so restoring a scroll position
does not change the highlighted link target.

Keep at most one request in flight. Give a pending navigation priority
over a refresh. For a reader away from the bottom, refresh the current
range to include new crossing edges. For one at the bottom of the newest
window, request Latest. At reply time, recheck the view generation and
capture the reader's current anchor and bottom intent before replacing the
window. If the reader scrolled up and the reply would omit their current
anchor, retain the displayed window and issue one read that contains that
anchor. If it is present, apply the window and restore the current offset.
Follow the bottom only while the reader is still following it. Apply the
same anchor check to range extension and resize. Keep the current request
and its next intent in `ChatGraphState`; the view owns DOM reads and
post-paint scroll restoration. Guard scheduled restores by navigation so
a frame from an older view cannot scroll the replacement.

Update the colour of retained strokes when the response changes it. Keep
draw work bounded by the requested rows and matching edges. Remove
`ChatGraphState::Work`'s test-only set construction from the hydrated
path. Count received rows and edges at the test boundary and check node
reuse in the real DOM. Validate identity and anchor before constructing a
drawing for a response.

## Inspector data ownership

`1804126` removed the pane-wide agent fetch. The Agents tab owns the
non-GM list, `agent_list_chats` selects it via the partial index, and
`agents_of_chats` starts with the supplied IDs and primary-key joins.
Preserve these query shapes and the graph's zero dependency on
`/inspect/agents`. The separate Agents endpoint depends on the number of
non-GM agents, and the graph depends only on the names in `WindowChat`.

Finish applying names with their view data. Put turn/inference names in
the selection response and check its generation before applying either,
including a change to no selection. Scope history's name index to the
mounted history view and key lookups by chat ID (turn and inference by
agent ID). Apply each page's names without scanning the names already
loaded. For an initial GM-history response always include the requested
chat, even when an empty chat with sources produces no visible rows.
Refresh the matching open turn on `InferenceStarted` using its existing
in-flight invalidation guard so a newly running agent is named from its
record. The event is published after that record is written. Ensure a
retained Agents-tab row reads its updated name. Exercise those paths with
recorded browser fixtures.

## Remaining implementation order

1. Reproduce the browser defects in the small fixture. A 29-lane
   fan fits the current writer and reproduces the zero-width labels without
   creating a large database. In the existing window and live checks, also
   cover a wide graph at a narrow viewport, resize, Back/Forward from a
   deep window and a held Latest response while the reader scrolls up.
   Implement the scrollport, viewport sizing and anchor flow together.
2. Finish the scoped labels and remove the test-only sets from browser
   updates. Use existing Developer Mode fixtures to hold an old response
   while switching views, open a blank GM chat with a source, rename an
   agent and start a previously unseen agent in an open turn.
3. Measure and fix the append and backfill paths in Store. First use
   narrow/wide fixtures with equivalent new chat sources and output, and
   compare the startup batches on a small stored database. Run correctness
   checks on the real writer, batch rollback and resume before measuring
   the large upgrade.
4. Run the acceptance cases below. Generate the scale databases once per
   fixture size using the existing Store writers; retain a SQLite snapshot
   and fixture IDs in ignored `target/tmp`. Reopen a fresh copy for each
   mutating run and keep the baseline snapshot. Use the existing browser
   server, authorized endpoints and inspection socket. Keep fixture setup,
   cold upgrade, warm reopen and measured live operations as separate
   timings. Retain the logs by size. Run `scripts/check-quality.sh`,
   `scripts/run-tests.sh`, and the normal hydration checks within the
   `AGENTS.md` test budget. Keep the large measurements as explicit
   acceptance runs. Update `implementation_reference.md` from verified
   code and complete the `AGENTS.md` self-review before marking done.

## Acceptance

| Case | Required evidence |
| --- | --- |
| Geometry and integrity | Keep the real writers, rollback/restart, source ordinals, stable coordinates and fixed-route browser checks. Cover repeated diamonds, independent groups, multi-source merges and ancient-source edges that cross a window without endpoints. Across window seams, check colours, real junctions, clipping and dot/label alignment. Record equivalent visible output when comparing sizes. |
| Navigation and width | Open oldest/middle/latest without earlier-window replay and assert the target is visibly clickable. Use the small real-endpoint fixture at 29 and 300 allocated lanes, with narrow and tall viewports. Check reachable far rails, usable labels, preserved row alignment, correct click targets and visible rows after resize. Recycle in both directions. Leave a deep window, visit history, and use Back/Forward after new chats arrive to recover the same visible chat and pixel offset. Hold a Latest reply, scroll away, and release it. The old anchor must remain visible at its offset and follow mode must reflect the reader's current intent. |
| Indexed work | At 10k/100k/300k, compare SQLite work and response size for a fixed-size window and comparable matching edges, including 300k interleaved foreign-world rows. Verify the row and spatial-first plans with and without statistics. Keep adjacent large world IDs and row precision cases. Test the 100k-degree cap on the indexed two-row subquery in isolation with real SQLite and canonical source rows. Use the existing 1k/5k fan window tests to check per-edge work with large output. This tests the cap without requiring a 100k-lane rendered graph. Compare root and one-source clear appends in narrow and historically wide worlds at the same degree. Their reads/writes must stay bounded without loading the column table. Existing positions/routes stay fixed. |
| Browser and live load | At 100k and 300k, traverse and revisit 100 windows and exercise ten appends/sec for 60 s while scrolling and jumping. Include forks/merges and off-screen appends with an edge crossing the current window. Require stable row/edge counts for equivalent output, stable DOM/heap, correct latest-follow and historical anchors, and no request backlog. Keep the representative 50-visible-row, up-to-300-lane fixture below 10,000 elements. Record matching edges and verify each contributes only a fixed number of elements in denser cases. Probes must retain only active samples and must avoid scanning every label per mutation while measuring. |
| Inspector requests and access | Graph open, jump, scroll, live update, and reconnect make zero agent-list requests and transfer no history-sized side payload. Hold a turn/inference response across navigation. Check scoped labels, empty-history headings, running and completed inferences, rename and the non-GM list. Keep authorization, revocation, wrong-world, missing-target, reconnect and in-flight invalidation checks. |
| Practical latency | Measure Store window reads and committed appends (each p95 <100 ms), time to visible browser updates (p95 <200 ms), and inspector-attributable main-thread tasks (each ≤50 ms). Include direct-link graph paint after hydration and report full navigation separately. Revert the one-in-ten stall allowance. Use long-task entries to locate outliers and a browser trace to attribute them, including CPU time and the stage that blocked. Classify a run disrupted by suspension or unrelated load as invalid and rerun it. One inspector-attributable task over 50 ms fails the run. Verify the check catches a single injected slow update. |
| Startup backfill | Time the real cold upgrade, warm reopen, and interrupted resume. Keep the existing under-10-second target and report the total canonical chats, including the second world in the 300k-per-world fixture. Compare projection content and bounded batch rates. The 526 s baseline is a failing measurement. Record the optimized result separately from live performance. |

Use the `AGENTS.md` five-minute routine testing budget. These scale measurements
are required at the feature checkpoint. Record their results and any failed
budget before changing the plan status.
