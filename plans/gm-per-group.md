# One GM agent per group

Pending remaining implementation and verification; not a completed plan.
Done: Developer Mode's history in layers on the server (`store/chat_history.rs`: a
player, NPC or role agent's one chat; `store/history_path.rs`: a GM's path across
chats, composed on it) and in the browser (`ui/history.rs`'s list and linear view,
`ui/gm_history.rs`'s junction rows), with both-end paging, scroll anchoring, a deep
link to an entry, and an open history updating in place when the world changes; the
stacked sections and the old per-agent raw-history API are removed; from a GM chat's
history, "Show in graph" scrolls the graph to where that chat is, loading older pages
with progress. Remaining: see Open items.

## Open items

Not done, as of 2026-11-23. Everything else in this plan is implemented and checked in a real browser.

- The graph's time in the browser grows with the square of the chats loaded: 3000 chats take 13.5 s to load down to the
  oldest, and each page arriving at that size freezes the browser for 100-290 ms (profiled 2026-11-24, in "Bounded
  work" above). A fix needs the user's decision on whether it is worth it: a link to a chat 3000 chats back is rare.
  Proposal if so: append the new page's rows to the drawing instead of building every chat again.
- The evidence for each Verification row was checked on 2026-11-24 (table at the end of this plan); its Gap column
  lists what is not covered: seam cases with summaries, failed inferences and equal text, line colours across page
  edges in a browser, a merge arrow's drawn direction, and the older game tests' assertions not re-read.
- Deferred by the user on 2026-11-24 until they decide whether groups keep names: deleting a group's row when its
  last character leaves. The user declared deletion on 2026-11-09 (user_exerpts.md); the code retires the row
  instead (`retired_at`, name suffixed). Readers checked on 2026-11-24: the graph, history and agent list need
  only the group id and the name, and closed chats already record the name; the object browser lists retired
  groups with their notes. User, 2026-11-24: groups should not hold GM or storyteller notes, so those two
  columns are also to go. To settle when this is picked up: the group id is reused by SQLite when the newest
  group is deleted (no `AUTOINCREMENT`), which would make two groups look like one in the graph; `chat`,
  `npc_response_collection` and `presence_narration` reference the id; the world dump (`store.rs`
  "SELECT interaction_group.name, location.name, gm_notes, storyteller_notes … deleted = 0") includes retired
  groups. A database whose group chats have no characters (made by earlier code) is dealt with by that
  migration, not by a constraint.

## Scheduling and scope

The user prioritized game time over waiting for the graph on 2026-11-17.
Finish verification of the existing GM ownership implementation in the main
sequence in [todo.md](todo.md), then proceed through Character builder and the
[chat, interaction-group and turn renames](archive/chat-interaction-group-and-turn-names.md)
to Unified game time. The graph and continuous history view are independent
inspector work: neither is a prerequisite for that sequence. Keep the current
chat browser usable until the complete replacement is verified; no temporary
replacement interface is required.

The inspector can be implemented in a separately assigned worktree without GPU
inference, after the [chat, interaction-group and turn rename plan](archive/chat-interaction-group-and-turn-names.md)
is completed, verified and committed. The inspector worktree must include those
commits before parallel inspector work starts. That plan owns the shared chat/source
renames; this plan uses its target names. Reuse the existing chat records and IDs
after renaming, not another representation. Apply the final names to all new
schema/API/UI work from the start; do not retain
old-name aliases. This work does not add `world_id` to `chat`, a composite
agent/world foreign key, or a replacement chat ID. Those are excluded changes,
not optional prerequisites or later steps in this plan.

## Goal and authority

The declarations ([GM interaction](../user_declarations.md#gm-interaction)) ask
for multiple GMs, each with context for one group of characters: a group's GM has
one chat. A group keeps its identity while it has characters; characters who leave
form a new group or join another existing one, and a group whose characters join gains
the earlier context of the group they come from ([group identity](#group-identity)). A group's own chat
contains only messages produced for that group. Developer Mode displays the
relationships between groups in a git-style graph and opens the selected group's
GM chat. Authority also includes the graph and history navigation requirements
in [Developer Mode](../user_declarations.md#developer-mode).

The remaining inspector work uses the existing one-agent-per-chat ownership and
source-chat references. Replace the stacked-section interface with the declared
graph and continuous history navigation. Keep history inheritance and compaction;
the graph visualizes those relationships, not another model-context or transcript
store. Do not reimplement the completed ownership slices described below.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Target model

- An interaction group's GM is the agent of its current chat (`interaction_group.chat_id`); `chat.interaction_group_id`
  names the group each of its chats belongs to. `world_gm` is gone. A GM is an ordinary agent with
  an `agent_history` chat; nothing but a group's GM is called a GM.
- A group keeps its identity while it has characters. Changing its participants
  closes its chat and starts its new GM agent's chat, continuing the source chats
  through their settled positions. Leavers form a new group or join another
  existing group. A group is retired when its last
  character leaves (its row is kept for Developer Mode); its GM agent/chat retains the participant IDs, labels and source
  relationships needed for inspection. Only GMs attached to existing groups take
  gameplay turns; recorded inferences and compaction belong to stored chats.
- Preserve each chat's own messages separately from its inherited context.
  Inference assembly follows bounded source references, includes shared ancestry
  once and uses the existing compaction policy. Selecting a group in the
  inspector initially loads only its selected chat's own entries. Continuous
  scrolling extends that history along a chosen path through adjacent chats;
  it neither replaces the loaded history at each boundary nor flattens all DAG
  ancestry into the selected agent's history. Prompts and extra context stay in the
  inference view; chat summaries remain expandable inline where made.
- Compaction, budgets, invocation roles and tool surfaces work per chat as for
  every other agent; the merge-compaction preference in the declarations is
  unchanged.
- Developer Mode provides an infinitely scrolling split/merge DAG, with one
  node per stored chat/GM agent. Represent the containing group separately when
  several chats belong to it. Show each name on the object storing it, following
  the user's 2026-11-16 clarification. Clicking a chat opens its own history.
- At a chat's beginning/end, scrolling can continue to a predecessor/successor
  group's chat. Choose the adjacent group with the most player characters, then
  the most characters in total; a remaining tie may take either path. Use the
  participant IDs recorded on the source chats when the groups were replaced,
  not a separately maintained preference or current-membership approximation. Split/merge boundary
  entries name and link the other related groups so every alternative path is
  accessible. Preserve paging and links to a message or inference during navigation.

## History representation

| Option | Benefit | Cost / decision |
| --- | --- | --- |
| Bounded references to source chats | Reuses stored messages, provenance and ancestry-aware compaction | Change the current same-agent parent constraint to authorized same-world GM ancestry; selected. |
| Materialize inherited message references into each new chat | Linear reads | Requires copying/reference expansion and shared-ancestor/summary deduplication at each transition; no demonstrated simplification. |
| Summarize every source into a fresh chat | Small initial context | Forces lossy compaction even when histories are small, contrary to the declaration; rejected. |

Use the existing same-world source references (renamed `chat_source`) and their
immutable cuts and acyclic ancestry. Do not remove foreign-history checks: arbitrary agents and
foreign-world chats must remain inaccessible. Reuse the existing traversal,
shared-ancestor deduplication and captured input ranges with corrected ownership.
Derive graph edges and history boundaries from these same transition records;
do not maintain another graph or duplicate the transcripts.

An emptied group is retired, not deleted (user, 2026-11-17: Developer Mode needs its identity and its one name
for the container that holds its chats). Its row stays with `retired_at` set, and gameplay queries
filter on it. Chats keep their participant IDs, labels and source relationships.

Existing development saves are not a compatibility requirement for this change
(user clarification, recorded in user_exerpts.md). Target fresh databases, retain
SQLx migrations, and leave existing database files untouched. Do not reconstruct
missing historical membership or rewrite recorded inference authorship.

## Group identity

user_declarations.md (Groups): characters who join "become part of the group, share
chat history and compaction"; characters who leave "form a new group" which "takes a
copy of the history of the previous group so far". The user's 2026-11-09 clarification
(user_exerpts.md) adds: a group's identity does not change when a character joins, a
group is deleted only when its last character leaves, the grouping calls of one GM
reply are worked out as a whole (so two characters moved into one group by two calls
both join it, and a group emptied then refilled in one reply continues), and a GM
needs the arriving characters' earlier history, whatever it holds (typically a compaction
summary and the messages since), to resolve their interaction with the group.

Retain the implemented representation: each membership change closes one chat
and creates the group's next GM agent/chat with immutable source references.
Closed chats retain participant IDs in `chat_participant` and their recorded
labels. Those IDs determine who observed their messages and the inspector's
preferred path; names cannot identify participants. Do not add join-entry
expansion as another context-assembly mechanism or recreate `world_gm`.

The user called the storage representation an implementation detail on
2026-11-10 and specified authentic group containers/chat nodes on 2026-11-16
(user_exerpts.md). Earlier alternative discussions remain in that decision log;
they are not instructions to replace this representation. The remaining work
replaces the existing stacked sections and implements continuous paging through
the renamed `gm_chat_graph` inspection API.
Keep existing source compaction and context privacy; this inspector work does
not introduce a new summarization or history-filtering policy.

## Inspector implementation decision (library evidence, 2026-11-17)

An earlier version of this plan required saved layout checkpoints, because it had judged the
layout libraries by whether they could save and resume their own state. Other infinite-scrolling
commit graphs do not need that: Dolt Workbench and VS Code Git Graph fetch pages of commit metadata,
keep the loaded metadata in the browser and redraw the graph, and fetch the contents separately
([Dolt Workbench's component](https://github.com/dolthub/dolt-workbench/blob/81397f7b505eea32424ca40d5f5fc3decebbcab5/web/renderer/components/CommitGraph/Inner.tsx),
[VS Code Git Graph's automatic loading](https://github.com/mhutchie/vscode-git-graph/blob/d7f43f429a9e024e896bac9fc65fdc530935c812/web/main.ts#L2008)).
Our server pages by keyset on the chat ID rather than their OFFSET or growing limit, and keeps no layout
state. The browser keeps the loaded nodes and one streaming renderer.

Both libraries were built and run in a scratch project, for the server target and for
`wasm32-unknown-unknown`.

| Approach | Evidence | Decision |
| --- | --- | --- |
| `sapling-renderdag` 0.3.0 (MIT, Meta) | Generic over the node ID. `GraphRowRenderer::next_row(node, parents, ..)` streams rows of abstract lane, node and link geometry that "the actual rendering logic (svg, box drawing, etc) can decide"; `Ancestor::Anonymous` marks a link to a node that is not loaded. Dependencies: `bitflags` and `sapling-small-set`. Builds for `wasm32-unknown-unknown`. A diamond, a split and merge, independent heads and a multi-parent merge fed in page sizes 1, 2 and 3 produced rows identical to one page. | Selected. Library source: [render.rs](https://docs.rs/crate/sapling-renderdag/0.3.0/source/src/render.rs). |
| `vix-git-graph` 2.0.2 | Built around parsing `git log` output (`Commit`, `parse_log`). `assign_lanes` recomputes from the start on each call. Depends on `vix-authority` (about thirty crates, including `ignore` and `trash`); its default build fails for `wasm32-unknown-unknown`. | Rejected. |
| Our own lane algorithm | More code to write and test than the library, which already does it. | Rejected. |

The streaming renderer lives in the browser (WebAssembly) next to the loaded nodes. Rows are small, and
are kept as pages load. Do not add eviction, caching or saved state unless a measurement on a long and a
wide graph shows a need.

### Graph pages and layout

- The network is the world's GM chats, not just one selected chat's ancestry.
  Return chat IDs, owning group IDs, recorded participant counts and ordered
  `(source_chat_id, through_position)` edges. The names of the groups in a page are returned
  once per group ID, from the group objects that store them. A shared ancestor is one node with
  several edges. Message text is fetched only in the history pane.
- Page by descending chat ID with keyset predicates and LIMIT (existing inspection default 50,
  maximum 200), under a snapshot: the highest chat ID when the view opened, which the browser
  sends back with each page request. `chat_source` requires source IDs smaller than the continuing
  chat's ID, so this is already child-before-source order. Filter to the authorized world's GM
  chats in SQL. Fetch the page's edges and counts in bounded set queries, not a recursive
  all-ancestor expansion or one query per node. Reuse `chat.id` as the chat ID and join through
  `chat.agent_id` to filter by `agent.world_id`. There is no new chat identifier or copied world
  field. Record EXPLAIN QUERY PLAN and page timings on interleaved multi-world fixtures. LIMIT bounds
  returned nodes, not rows examined by SQLite; do not assume the join sorts all chats, or promise
  constant database work per page. A measured performance problem needs a separate concrete
  proposal; it is not authorization for the excluded schema changes above.
  This inspector task adds the reverse lookup index on `chat_source(source_chat_id, chat_id)` unless
  that exact index already exists. It finds chats that continue a selected source chat.
  An emptied interaction group is retired, not deleted: its row keeps its name and identity, and its
  chats keep `interaction_group_id`.
- The browser keeps the loaded nodes and one `GraphRowRenderer`, and feeds each arriving page to it
  newest first. A source whose node has not loaded leaves its lane open until the node arrives. Nothing
  about the layout is stored on the server.
- Draw from the renderer's structured lane data (`node_line`, `link_line`, `pad_lines`), never from its
  text output: the text glyphs can lose a line that the lane data keeps (a four-chat graph in
  `chat_graph_layout.rs`'s tests shows a lane drawn as if it stopped). Each column of a row becomes a cell
  that holds its joins separately: a lane passing straight through, a line passing across, a fork (from a
  side to the bottom) and a merge (from the top to a side). Each join is an SVG path, straight for a lane
  or a crossing line and a curve through the cell's centre for a fork or a merge, as in Sapling's own
  interface (`facebook/sapling`, `addons/isl`: `linkLineToEdges` turns the link flags into edges and
  `TileInner` draws them). Where a line crosses a lane, the lane is broken around the crossing, which
  Sapling draws the same way, so two edges are not mistaken for a junction. Every cell writes its joins
  onto its SVG group, so the lanes can be traced from the page itself.
- Groups are shown by colour (user, 2026-11-23): every chat's dot is grey and each line is in the colour of
  the group that travels along it (`chat_graph_state::edge_group`), found by following each chat's lanes
  down the drawn cells (`chat_graph_layout::trace`), so a group can be followed across page edges and
  interleaved chats. There is no strip of group bars. A name belongs only to the object storing it: each
  chat's label names its group.
- A page response is drawn only if no refresh happened since it was asked for. Each refresh counts a
  generation, so an older page still in flight when the developer refreshes cannot be drawn into the new
  graph.
- Preserve the visible row's ID and pixel offset when rows are added or content expands. Graph and
  message lists have separate loading state. Discard late responses for a replaced selection or snapshot
  and prevent duplicate requests per direction.
- New chats appear as they are made: the graph asks for the chats newer than the newest it holds and for the state of
  the chats it holds that were current, merges them by chat ID, and draws every row again from the chats held (a row's
  lanes depend on the rows above it; measured 2026-11-22 on a chain-and-branch graph and on a merge of two held branches,
  no chat already drawn changed lane). A running inference completing updates its existing
  message/history row by stable ID; it does not allocate a second visible row.
- Measure SQL work separately from the loaded rows' memory and the SVG size, on a long narrow graph and
  a wide one, before deciding whether any limit or eviction is needed.

### Continuous message history and opening a chat from a link

- Open a chat or message from a link directly with its own indexed entries, even
  if the graph has not reached that node. Graph layout cannot start halfway
  through and claim the same lanes: to show where the chat is, advance through bounded
  metadata pages to it, showing cancellable progress. Scrolling the graph to a chat far down can be
  proportional to the graph nodes before it; do not hide that as constant-time access or load their
  messages.
- The history window has an independent continuation at each end. Each records
  the selected chat/position, direction, immutable cuts and chosen transition
  edges. Capture upper chat and history-entry IDs in one short read transaction
  when opening that window; subsequent pages exclude later chat transitions and
  entries and retain each chosen source cut. Within a chat,
  page its own `history_entry` positions; across a source edge, honor
  `through_position`. The inference-context union is not this path.
- At a fork choose the adjacent chat with the most recorded PC participants,
  then most participants, with a stable choice for any remaining tie. Record the
  chosen edge so reverse paging retraces it. Use `chat_participant` IDs; capture
  current participants for any live candidate when making the choice. Other
  edges remain named links that select an alternative path explicitly. Read
  participants from the closed chat or live membership as appropriate; an open
  chat whose `chat_participant` rows have not been frozen is not an empty group.
- Crossing a split/merge appends/prepends a marker and the adjacent chat's rows
  in the same scroll list; there is no button required to continue, pane reset
  or replacement of all loaded entries. Markers link alternative groups/chats.
  Markers and empty-chat transitions count against the response work budget so
  a chain of empty chats still makes bounded progress with a continuation.
  Use chat/entry identity, never equal text, to reconcile overlapping pages.
- Every initial, continuation and target-entry request rechecks
  membership, Developer Mode and world ownership. A cursor/cache hit does not
  grant access; changing a world/chat key cannot expose foreign content.

Implement the paging query first, then the browser graph (the streaming renderer
and SVG) consuming that exact response, and finally connect message-path
scrolling and links to a message. This is one complete inspector slice; its prerequisite
checks are not permission to ship a disconnected library demo as the feature.

## Build order

Ownership verification and inspector implementation are separate work below.
The graph is not part of the completion gate for ownership verification.

### Ownership verification in the main sequence

1. Verify the existing group/GM selectors, split/merge, history validation and
   compaction against the aligned design. Correct demonstrated gaps rather than
   reimplementing completed ownership work.
2. Preserve the implemented ownership: the group's current-chat field selects its chat;
   that chat's agent is its GM. Reuse same-world source references and
   `chat_participant` IDs. Verify the group-lifetime constraints specified above.
   Keep recorded provenance and exact reconstruction; do not rewrite
   old inputs or introduce another group-to-GM selector.
3. Verify gameplay: the grouping calls of a reply are worked out together; a split creates a
   new group with its own GM agent/chat, a join adds the arriving history to the
   destination's chat, and a group is retired when its last character leaves; GM turns select
   the group's GM agent. Successor work uses its actual agent's invocation under
   the same trigger/budget, not a source invocation reassigned to another agent.
   Shutdown, replay and admission retain their existing behaviour.
4. Run the existing ownership scenarios and the first four verification cases
   below, then self-review. Record the verified ownership in
   implementation_reference.md and remove only the ownership item from todo.md.
   Keep this plan and the independent inspector item pending. No graph/browser
   pagination result is required to finish ownership verification.

### Independent inspector implementation

1. Implement the paging queries using the existing chat ID and agent/world join,
   the browser graph and continuous history path specified
   above as one inspector slice. Reuse ordinary message rendering and scroll
   anchoring, not the old all-ancestor raw-history selector. Remove stacked
   sections and obsolete selection plumbing when this lands. Retained/new
   selection fields and URLs use the agreed `chat`/`chat_id` names.
2. Exercise the graph, paging, navigation and authorization cases below through
   the real inspection endpoints and browser using stored scenario data; GPU
   inference is not needed for inspector changes. Keep ownership regression
   tests passing. Remove obsolete selectors/UI/tests as their replacement
   lands, rather than shipping both systems or compatibility fallbacks.
3. Update implementation_reference.md with implemented inspection behavior and
   check design.md remains aligned. After self-review and verification, remove
   the inspector todo item and archive this plan once both parts are verified,
   including that every view updates when there is new data (see the layered and
   incremental views section).

### Layered and incremental views (design.md "Developer navigation", user 2026-11-21)

Two separate objects composed from shared components, and views that update in place. Follow
AGENTS.md's checklist and coding_standards.md; each defect below is reproduced by a failing test
before its fix.

- Linear history (player, NPC, role agent) and GM history are siblings: `store/chat_history.rs` and
  `store/history_path.rs` on the server, `AgentHistoryView` and `GmHistoryView` in the browser. They
  share the entry reads, `HistoryList`, `EntryRow`, the heading and `watch_sentinel`. No object has
  an arm or a flag for the other's case. Done in 584a2b5 and 1f3a463.
- An open history is updated in place by reading from its last entry on, not reloaded. Done.
- Graph paging. `ChatGraphState` owns the older page on its way (one at a time) and takes only the response to
  that request; the view derives "loading" from it. The Refresh button and its ordering rules are gone: chats made
  since are merged in by the graph's own reads.
- Every history entry is addressable. The shared `EntryRow` puts `history-entry-{entry id}` and the
  selection highlight on each entry, whatever its kind, and its content is the message, summary,
  inference status, or nothing. Browser check: opening a history from an inference's link scrolls to
  and highlights that entry for an ordinary, a running and a failed inference (a side inference is the same row; the fixture cannot make one).
- Agent identities arrive with the pages that need them. A window or page carries the `AgentInfo` of
  every chat its rows name (entry chats and crossing chats) and the browser adds them to what it
  knows, so a chat made after the inspector opened is never shown as "Loading agent…". Browser check:
  a chat made after the inspector loaded shows its agent in its heading.
- The sentinel owns its observer and the observer's callback together: disconnecting drops both, so
  no callback outlives its observer (no `forget`).
- Every view updates when there is new data (design.md; the user called a graph that does not
  "unacceptable", 2026-11-21). This item is not finished, and the plan is not archived, until every
  view below has its own check that new data appears without a reload or button, with the scroll
  position and the rest of the view untouched. First list every view of the web UI (the inspector and
  the pages outside Developer Mode) with how it learns of new data today; an unlisted view is a gap.
  Known gaps found 2026-11-21: the chat graph and the agent list never update, and the object browser
  replaces itself whole on any change. The chat graph asks for the chats newer than the newest it
  holds, keeps its older pages, and adds the new chats above; the layout is recomputed from the nodes it
  holds, and a measurement must show how far existing lanes move.
- Inventory of the web UI's views and how each learns of new data, read from the handlers and components
  on 2026-11-21 (each row still needs its own check, per the verification table):

  | View | Learns of new data today | Needed |
  | --- | --- | --- |
  | Game chat messages and party presence | live connection | already live |
  | Generation progress panel (world page) | live connection | already live |
  | Developer Mode on/off | live event | already live |
  | Inspector: turn view, inference view | live events | already live |
  | Inspector: history | `DataChanged`, read in place | already live |
  | Inspector: agent list | live: `DataChanged`, merged by id | already live |
  | Inspector: chat graph | live: `DataChanged`, newer chats and held current chats merged by id | already live |
  | Inspector: object browser | live: `DataChanged`, rows keyed by content | already live |
  | World page: member list, invitation list (owner), status badge | live: change socket, `/world/{id}/page` | already live (the page also no longer reloads itself when generation finishes; the fixture cannot finish a world, so that moment is not exercised by a check) |
  | Landing page: the signed-in user's worlds | live: change socket, `/worlds/list` | already live |
  | World page: the developer pane beside it | mounted at render only; the "Developer Mode is on" notice is live | open: appear and disappear with Developer Mode, with no reload |
  | Loading page (the model starting) | was a separate page that reloaded into the game page | removed: the game page is the real page at once, says the game is starting, and takes input when the model is ready (user, 2026-11-22) |
  | Invitation page | live: its own change socket (`/invite/{token}/changes/ws`, ended at once for a link that is gone) and `/invite/{token}/status` | already live |

- How a view learns of new data (a design choice, 2026-11-22; the alternatives were checked against
  coding_standards.md): the server cannot announce a change today unless a model call finishes
  (`DevEvent::Changed` is published only there), so a new chat, an edited object, a new member or a message
  added without a model call reaches no page.
  1. **Chosen: the database reports every commit.** sqlx's `set_commit_hook` on every pooled connection counts
     commits; a task waits until the write lock is free, so the data is visible (the hook runs before the commit
     completes), then sends one content-free "data changed" event to the open views. Nothing that writes has to remember to
     announce, so a new feature that writes data updates the views with no further work. Costs: the signal is not per
     world (the hook sees no world), so a view in another world makes one cheap request that finds nothing; bursts of
     commits are coalesced to one request in flight and one more.
  2. Rejected: announce at each write. There are about 66 commit sites, 68 transaction starts and plain single-statement
     writes; one missed leaves a view silently stale, which is the bug being fixed, and every new write has to remember.
  3. Rejected: views ask every few seconds. coding_standards.md prefers callbacks to polling; it shows new data late
     and makes requests when nothing changed.
  A view asks only for what is new: the agent list asks for the agents and merges them by id; the graph asks for the
  chats newer than the newest it holds and for the state of the chats it holds that were current; the object browser
  merges the objects it shows by id; the world page and the landing page do the same for members, invitations and
  worlds. Each view is its own slice with its own check; the signal is the first slice.
- The game page is never a loading page. `game_page` always renders the real page; the game socket upgrades at
  once, sends the "starting" activity while the model loads, then runs the session; if the model failed to load it
  sends the error and closes. The loading page, its `/game-status` route and its reload are removed. Checks (server
  tests): the real page opens while the game is loading, and the socket says starting and then reports the model's
  failure. The chat's display of the starting activity is the same activity line every other activity uses.
- The graph shows where a chat is. From a chat's history, a control scrolls the graph to that chat,
  loading older pages until it is drawn and showing progress. The user expects this to be easy; if it is
  hard, the graph's foundations are wrong and are refactored first (user, 2026-11-21).

### Bounded work, measured 2026-11-22

Method (a temporary test, not kept): a narrow chain of N GM chats, each continuing the one before and holding three
entries, with a chat of another world made between each; and a wide graph of 300 heads plus 10 chats each merging 30.
Pages of 50, median of 15 runs, on a development machine, with the real queries on the real schema.

| | graph page (50 chats) | history page (50 rows, about 12 crossings) |
| --- | --- | --- |
| 6000-chat chain, before indexes | 16-19 ms | 226-235 ms |
| 6000-chat chain, after indexes | 4-5 ms (newest, middle, oldest alike) | 25 ms (from the first chat and from the middle alike) |
| 600-chat chain, after indexes | 1.6-1.9 ms | 21-22 ms |
| wide graph, after indexes | 4-6 ms (the page of merges is 20.7 KB, others 9 KB) | 6.5-6.8 ms |

- The cost of a page does not depend on where it is, and grew about 3x for 10x the chats before the fix. The plan showed why:
  the count of characters in a group scanned every group and built a temporary index over every membership on each call.
  Migration 0033 adds the two indexes; the plans now search by index everywhere (graph page, sources, successors, entries,
  closed and current participants, group labels), and no page replays a prefix or fetches a transcript.
- A page is about 10.6 KB for 50 chats (about 210 bytes each), and 11.7 KB for 50 history rows.
- In the browser, the fixture's graph of 4 chats is 2.4 KB of SVG, 28 SVG elements and 37 DOM nodes (about 600 bytes, 7
  and 9 per chat). Extrapolated, a graph of 6000 chats scrolled all the way is about 3.6 MB of SVG and 54,000 DOM
  nodes; that is an extrapolation, not a measurement, and it does not show a need for a limit or eviction yet.

Repeated 2026-11-24 after the junction rows, the line tracing and the lazily made chats, with the same method
(a temporary test, not kept; 6000-chat chain with a chat of another world between each, a wide graph of 300 heads
and 10 chats each merging 30, pages of 50, median of 15 runs, same machine):

| | graph page (50 chats) | history page (50 rows, 12 crossings) |
| --- | --- | --- |
| 6000-chat chain | 6.7 ms newest, 9.3 ms middle, 7.3 ms oldest | 54 ms from the first chat, 61 ms from the middle |
| wide graph | 4.2 ms (merges, 18.2 KB), 2.3 ms (heads, 7.2 KB) | 3.1 ms at a 30-way merge (463 bytes) |

- Still independent of where the page is: the first chat and the middle cost the same.
- Slower than before on the chain: the history page about 2.3x (25 ms to 54-61 ms) and the graph page about 1.5-2x
  (4-5 ms to 7-9 ms). Not profiled. The likely cause for the history page is the new work at each crossing: the
  group and the members of every chat it shows. That is bounded by the page, not the chain, so it is left alone
  unless it is felt; if it is, each crossing's later chat is the next crossing's earlier chat, so half of it can
  be reused.
- Page sizes: 9 KB for a graph page of 50 chats, 12.3-12.7 KB for a history page of 50 rows.
- Drawing (host, not the browser): the layout of 6000 chats takes 38 ms and the lane tracing that colours the lines
  75.7 ms, for 18,000 line pieces; for 50 chats the tracing takes 0.47 ms. The graph is drawn again from every loaded
  chat on each live update, so an update costs roughly that, and more in the browser's WebAssembly (not measured).
Browser, measured 2026-11-24 with a temporary fixture (not kept): a world with a chain of chats, headless Chrome opening
`?inspect=chats&chat=<oldest chat>`, so the graph loads pages of 50 one after another until the oldest is drawn. One run
each; a first 1000-chat run took 45 s while another build was using the machine and is discarded. Each run includes
about 4 s of the page starting.

| chats | requests | time to draw the oldest | JS heap | DOM nodes |
| --- | --- | --- | --- | --- |
| 1000 | 21 | 9.5 s | 4.9 MB | 18,092 |
| 3000 | 61 | 28.3 s | 7.7 MB | 54,094 |

Those two runs were taken with the machine busy and are superseded by the profile below (same pages, same chain
shape): 1000 chats took 1.7 s and 3000 chats 13.5 s.

Profile, 2026-11-24, with temporary timing around the graph's redraw (not kept), no other build running, one run each:

| chats loaded | time to draw the oldest | redraw work in Rust per page (layout, lane tracing, view tree) | longest single freeze |
| --- | --- | --- | --- |
| 1000 | 1.7 s (21 pages) | 21 ms at 1000 | 66 ms |
| 3000 | 13.5 s (61 pages) | 30 ms at 1000, 56 ms at 1800, 96 ms at 3000 | 386 ms; about 100-290 ms for the last 30 pages |

- Memory is small: under 8 MB and 18 DOM nodes per chat.
- Time is not bounded: every arriving page builds all loaded chats again, so loading n chats takes time in proportion
  to n squared (3 times the chats took 8 times as long). The Rust part is about 100 ms of the 100-290 ms freeze per
  page at 3000 chats; the rest, which this does not separate, is the browser replacing the 54,000 DOM nodes.
- Reaching a chat far down by a link is the case that loads many pages; scrolling a few pages costs little.

## Verification

| Case | Required outcome |
| --- | --- |
| Group deletion and retained history | Each populated group retains its identity and points at its current GM chat; only emptied groups are retired. Closed chats, participant IDs, recorded responses and inference evidence remain inspectable. |
| Calls in one reply | Two characters moved into one group by two calls both join it, and the group keeps its id. A group whose last character is moved out and into which another character is moved in the same reply continues with that character. A call that cannot be satisfied is refused with a reason while the others apply. |
| Joining brings history | After characters join, the destination GM's captured input contains the arriving chat's history with recorded character-ID provenance and the shared ancestor once. Group names remain developer labels. |
| Split then merge | New own messages appear only in their group's chat; captured GM input contains the required source context, with the shared ancestor once. Expandable compaction and old inference reconstruction remain valid. |
| Graph and selection | Browser displays groups connected by split/merge edges. Selecting either group opens that group's own entries, not all ancestors' messages. |
| Navigation | Scrolling across both kinds of boundary chooses by PC count, then total count, allowing either final tie. Named boundary links reach every other source/result. No messages are lost or duplicated across paged navigation. |
| Layout and page continuation | With page sizes 1, 2 and 50, a diamond, independent heads, repeated split/merge and a multi-parent merge produce the same rows as one page. Also assert the fixture's explicit node/edge IDs independently: full and paged runs agreeing is insufficient if both omit or invent the same edge. Unloaded sources leave their lane open until the node arrives; crossings never invent joins. |
| Bounded work | Compare early/late pages of a long narrow graph and a wide graph, including many interleaved foreign-world chats. Record SQL plans/rows, response bytes, loaded row memory, SVG size and elapsed work. Pages come without prefix replay or transcript fetches. Scrolling the graph to a chat opened from a link is a separate, cancellable operation. |
| History page seams | Use tiny pages through empty chats and both sides of a merge, summary/failed-inference markers and repeated equal text with different IDs. Assert the chosen path/cuts and exactly the expected entry IDs, then reverse direction. No automatic ancestor-union traversal or pane reset. |
| Browser scroll and live data | Scroll far in both directions, expand summaries and choose another fork. Preserve the visible entry and draft, ignore late requests for old selections, and update a running inference in place. New chats appear with no button, no chat already drawn changes lane, and a graph scrolled down keeps what is on screen where it is. |
| Opening from a link, and line colours | Open a message in a chat the graph has not loaded directly, then scroll both ways. The graph scrolls to that chat, loading pages with progress. Line colours and labels continue accurately across page edges; after a split each line is the colour of the group it leads to, into a merge the colour of the group it comes from. |
| Junctions | A split or merge in a history is a barrier: the chat before above it, the chat after below it, an arrow for each other chat listing the characters who go or come (empty only for a group's continuation with other characters), and the first chat lists its starting members. Each arrow opens the other chat at its own side. Hover reacts on every arrow. |
| New data appears | For every view in the inventory (graph, agent list, object browser, history, turn, inference, and the pages outside Developer Mode): make new data while it is open and see it appear with no reload or button, the scroll position and the rest of the view unchanged. A view without this check is not done. |
| Authorization | Wrong-world, malformed and over-limit page requests fail visibly. Every request rechecks membership and Developer Mode. No foreign chat/participant metadata is returned. |
| Scope | Foreign-world or unrelated-agent ancestry and inspection requests fail without exposing private content. |

### Evidence for each row, checked 2026-11-24

Found by reading the test and check names and the assertions of those written for this plan; the older game and
store tests were matched by name, with their assertions not re-read. "Browser" means a `scripts/check_*.cjs`
run by `cargo test browser_checks -- --ignored`.

| Row | Evidence | Gap |
| --- | --- | --- |
| Group deletion and retained history | `moving_everyone_into_a_interaction_group_keeps_that_interaction_group_and_retires_the_one_left_empty` (the retired group's last chat is closed with its name and characters); `a_interaction_group_goes_with_its_last_npc_whether_moved_or_deleted` | Inference evidence of a retired group's chats is not checked specifically |
| Calls in one reply | `a_interaction_group_emptied_by_one_call_can_be_refilled_by_the_next`; `characters_split_off_to_a_new_interaction_group_or_an_existing_one`; `an_invalid_split_is_rejected_and_changes_nothing` | That the other calls still apply when one is refused is not asserted by name |
| Joining brings history | `the_merged_gm_history_holds_both_sides_and_nothing_from_another_world`; `live_prompt_parts_after_a_merge_carries_each_parent_chats_own_summary` | Not re-read |
| Split then merge | `split_then_merge_interaction_groups` (fixture) with `the_gm_keeps_each_side_private_after_a_merge` and `a_merged_gm_history_for_one_character_leaves_out_the_interaction_groups_they_were_not_in` | Not re-read |
| Graph and selection | Browser: `check_chat_graph` (drawn from the real split, a label opens its chat), `check_developer_mode` (the Toma side GM chat opens from the graph) | none |
| Navigation | `the_path_follows_the_most_players_then_the_most_characters_then_the_lowest_chat`, the split and merge path tests (`history_path`), `any_page_size_gives_the_same_rows_with_no_entry_twice`; browser: a junction arrow opens the other chat | none |
| Layout and page continuation | `chat_graph_layout` (a hand-written diamond, 60 random graphs at every page size compared with the generated edges, partly loaded graphs), `chat_graph_state`, `store/chat_graph` paging tests | none |
| Bounded work | Measured on the server and in the browser 2026-11-24 (above) | Browser time is not bounded (open item) |
| History page seams | `a_chain_of_empty_chats_still_makes_progress_a_page_at_a_time`, `any_page_size_...`, `a_window_opened_at_an_entry_reaches_everything_before_it_by_scrolling_back` | No test puts a compaction summary, a failed inference or repeated equal text with different IDs at a page seam |
| Browser scroll and live data | Browser: `check_history_scroll` (deep link, scrolling both ways, a reply added while open), `check_chat_graph` (new chats appear, no chat changes lane, a pane scrolled up stays) | Expanding summaries and choosing another fork while a draft is typed |
| Opening from a link, and line colours | Browser: `check_history_scroll` (deep link), `check_chat_graph` (grey dots, a group's lines one colour, no strip); `a_line_is_in_the_colour_of_the_group_that_travels_along_it` | Line colours across page edges are not checked in a browser |
| Junctions | Browser: `check_chat_graph` (the crossing, the arrow's hover, its link, no arrow without characters, the starting members above the first chat); `a_split_is_followed_...` and `a_chat_beside_a_crossing_with_no_character_from_it_is_still_shown` (who travels) | A merge's arrow direction is asserted only through the server's relation, not as drawn |
| New data appears | Browser: graph, history, agent list, object browser and inference views in `check_developer_mode`, `check_chat_graph`; world page `check_world_detail`; landing page `check_landing`; generation panel `check_generation_progress`; invitation page `check_invitation_page` | None |
| Authorization | `every_request_rechecks_who_may_read_and_which_world_the_chat_is_in`, `every_request_rechecks_who_may_read_and_which_chat_and_entry_it_names`, `only_an_active_member_with_developer_mode_on_can_read_the_graph` | none |
| Scope | `pages_of_any_size_list_the_same_chats_with_their_sources_and_no_foreign_chats`, `held_chats_are_read_as_the_graph_page_shows_them_and_other_worlds_chats_are_not` and the foreign-chat case in `history_path` | none |

Reuse existing split/merge/presence tests and the Developer Mode browser check.
Ownership or model-context changes require actual requests from a real GM scene
across a split and merge and the prompt-standards review. Inspector-only changes
exercise the inspection endpoints and browser without new inference. Complete
AGENTS.md's self-review and respect the five-minute testing budget.
