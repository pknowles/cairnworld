# One GM agent per group

Pending implementation and verification.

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

- A group's GM is the agent of its current chat (`group.branch_id`); `history_branch.group_id`
  names the group each of its chats belongs to. `world_gm` is gone. A GM is an ordinary agent with
  an `agent_history` chat; nothing but a group's GM is called a GM.
- A group keeps its identity while it has characters. Changing its participants
  closes its chat and starts its new GM agent's chat, continuing the source chats
  through their settled positions. Leavers form a new group or join another
  existing group. A group is deleted when its last
  character leaves; its GM agent/chat retains the participant IDs, labels and source
  relationships needed for inspection. Only GMs attached to existing groups take
  gameplay turns; recorded inferences and compaction belong to durable chats.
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
  accessible. Preserve paging and message/inference deep links during navigation.

## History representation

| Option | Benefit | Cost / decision |
| --- | --- | --- |
| Bounded references to source chats | Reuses stored messages, provenance and ancestry-aware compaction | Change the current same-agent parent constraint to authorized same-world GM ancestry; selected. |
| Materialize inherited message references into each new chat | Linear reads | Requires copying/reference expansion and shared-ancestor/summary deduplication at each transition; no demonstrated simplification. |
| Summarize every source into a fresh chat | Small initial context | Forces lossy compaction even when histories are small, contrary to the declaration; rejected. |

Use the existing same-world `history_parent` source references and their
immutable cuts and acyclic ancestry. Do not remove foreign-history checks: arbitrary agents and
foreign-world chats must remain inaccessible. Reuse the existing traversal,
shared-ancestor deduplication and captured input ranges with corrected ownership.
Derive graph edges and history boundaries from these same transition records;
do not maintain another graph or duplicate the transcripts.

Gameplay groups and recorded chats have different lifetimes. Keeping retired
gameplay groups would require active/retired filtering and name-reuse handling
throughout gameplay. Keeping transcripts alone would lose the participants and
relationships required for context privacy and navigation. Retain that metadata
with the chats and delete replaced gameplay groups; no separate historical-group
system is needed.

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

The existing implementation and the earlier design did the opposite: every split,
move and merge created new groups and deleted the old ones. The split/move code
(`store/topology.rs`) validates each call against the database before applying it and
applies calls one after another; it becomes one validation of the whole reply's calls
followed by one application.

Alternatives for what a join adds to the destination group's stored chat:

| Option | Benefits | Costs | Decision |
| --- | --- | --- | --- |
| A. A join entry in the group's chat: a new kind of history entry names the arriving group's chat and the position it is included through; a group keeps one chat for its whole life | Group, GM agent and chat stay one-to-one as declared; the graph is a literal git graph, with join entries as merge points; group id and chat are stable; no new chat per join | A new entry kind; context assembly expands join entries in order; the acyclicity rule changes from "a parent has a smaller id" to "a join names only earlier entries" | Selected by the user, 2026-11-09 |
| B. The group keeps its id but each join starts a new chat for it, with source references (immutable chats; the group points at its current one) | Keeps the stored rule that a chat's sources are fixed when it is created | A group has a chain of chats, so graph nodes and groups are no longer one-to-one; more chats and rows per join | Alternative |
| C. A new group and chat for every split, move and merge (the previous design) | No change to the stored model | The user rejected it: a group's identity should not change when a character joins | Rejected |

Who observed what (user_declarations.md: "a message implies a group of characters",
"this needs some thought"): under option A a join entry records who was in the group
before it and who arrives, so the characters who observed any message follow from the
nearest join (or split) entry before it, with no metadata on each message. The user has
not yet settled this; it is a reason to prefer A, not a decision.

The user's idea (user_declarations.md, same place): greedily summarise and/or filter the
history of characters joining a group, to reduce the context load on the new GM. Not part
of the first version; compaction of the sources before a join already exists.

The user chose option A (user_exerpts.md, 2026-11-09), then on 2026-11-10 called how a join is
stored an implementation detail: build a composable Group Chat (chats, links between them, and
their composition) and keep the code able to summarise separate histories together. It also removes the reason for a
separate chat identifier distinct from the group's GM agent (every agent then has one
chat), which folds into step 2. The user noted that option B could be done without an
explicit group table, with only an id that combines chats; groups and chats stay one-to-one
until something needs them separated.

Implemented in two slices. Slice 1: a group persists while it has
characters, and its chat is replaced whenever its characters change. Slice 2: each chat has its own
GM agent (one chat per agent), so replacing a chat also replaces the group's GM agent; `world_gm`,
the same-agent parent constraint and the per-agent selection of a GM's chat were removed (migration
0024, 0025). Still to do: step 4's group graph and navigation, which also replace the inspector's
`gm_branch_graph`/stacked-section code (now always one section) and its `branch` request parameter. The closed chat records its
group name and its characters' IDs (`history_branch.group_name`, `chat_participant`); the new chat continues
it, plus the source's chat when characters join. This is option B's stored form, chosen because
the existing immutable source references and ancestry-aware context assembly already express it,
and because a chat then has fixed participants, so who observed what follows from the chat
without metadata on each message. A join entry inside one chat (option A) would need a new kind
of history entry and a second way to assemble context for no behavioural difference. The chat
replacement is the only place that must change if the user wants A. The calls of one reply are
applied one after another against the groups as they then stand, and a group left with nobody is
deleted only after the last call, so a later call can refill it.

## Inspector implementation decision (API review, 2026-11-17)

This is source/API review, not a claim of compilation, browser testing or
implemented pagination. No library was installed and no application code was run.

| Approach | API evidence and fit | Decision |
| --- | --- | --- |
| `vix-git-graph` 2.0.2 | `assign_lanes(&[Commit])` initializes its lanes for each call; `Panel::append_page` retains and recomputes the full prefix. No public layout checkpoint/resume API. Prefix-stability tests are useful, but do not establish bounded incremental work. | Reject as a dependency. |
| `sapling-renderdag` 0.1.0 | `GraphRowRenderer<N>::next_row` streams arbitrary node IDs and returns structured `GraphRow` geometry. However, `columns` and `Column` are private, and neither renderer checkpoint export nor restoration is exposed. The `serialize` feature serializes output rows, not renderer state. | Reject as a dependency; do not prescribe a fork or synthetic-node workaround. |
| Application-owned streaming lane state | Store the small lane frontier explicitly with the page continuation. Follow the inspected row-at-a-time algorithms, with domain chat IDs and serializable state instead of Git CLI/TUI dependencies. | Selected because the required continuation API is absent from both candidates. |

References, including exact infinite-scrolling DAG implementations:

- [Vix published layout and paging API](https://docs.rs/crate/vix-git-graph/2.0.2/source/src/lib.rs),
  [prefix-stability property test](https://docs.rs/crate/vix-git-graph/2.0.2/source/tests/lanes.rs).
- Sapling published [renderer](https://docs.rs/crate/sapling-renderdag/0.1.0/source/src/render.rs)
  and [private column state](https://docs.rs/crate/sapling-renderdag/0.1.0/source/src/column.rs).
- Dolt Workbench's actual [infinite DAG component](https://github.com/dolthub/dolt-workbench/blob/81397f7b505eea32424ca40d5f5fc3decebbcab5/web/renderer/components/CommitGraph/Inner.tsx),
  [page fetching](https://github.com/dolthub/dolt-workbench/blob/81397f7b505eea32424ca40d5f5fc3decebbcab5/web/renderer/hooks/useCommitListForCommitGraph/index.ts)
  and [SQL](https://github.com/dolthub/dolt-workbench/blob/81397f7b505eea32424ca40d5f5fc3decebbcab5/graphql-server/src/queryFactory/dolt/queries.ts#L83).
  This proves database-backed DAG infinite scroll, but its OFFSET/full-prefix
  accumulation is not our continuation strategy.
- VS Code Git Graph's [automatic loading](https://github.com/mhutchie/vscode-git-graph/blob/d7f43f429a9e024e896bac9fc65fdc530935c812/web/main.ts#L2008)
  and [unloaded-parent edges](https://github.com/mhutchie/vscode-git-graph/blob/d7f43f429a9e024e896bac9fc65fdc530935c812/web/graph.ts#L384).
  It reloads a growing prefix; reuse the behavior as a reference, not that query strategy.

### Graph pages and layout

- The network is the world's GM chats, not just one selected chat's ancestry.
  Return chat IDs, owning group IDs/available labels, recorded participant counts
  and ordered `(parent_chat_id, through_position)` edges. A shared ancestor is
  one node with several edges. Message text is fetched only in the history pane.
- Capture a world-scoped snapshot upper chat ID and page by descending chat ID,
  using keyset predicates and LIMIT (existing inspection default 50, maximum 200).
  `history_parent` requires parent IDs smaller than child IDs, so this is already
  child-before-parent topological order. Filter to the authorized world's GM
  chats in SQL. Fetch the page's parent edges/counts in bounded set queries, not
  a recursive all-ancestor expansion or one query per node. The current chat
  obtains its world through `agent`, so a plain global chat-ID scan could walk
  arbitrarily many other worlds. Add immutable `history_branch.world_id`, enforced
  against its agent by a composite foreign key to `agent(id, world_id)` and the
  corresponding unique key. Index `(world_id, id)` for GM chats (`group_id IS NOT
  NULL`), and `(parent_branch_id, branch_id)` for reverse-edge lookup. Populate
  chat ownership from the validated agent at construction, not a caller-supplied
  world claim. Preserve `group_id` as durable chat provenance when an empty live
  group is deleted: its foreign key must not require that live row to survive or
  clear the chat's GM classification. Follow the current fresh-schema policy.
- `GraphFrontier` owns the ordered lane slots waiting for parent chat IDs.
  For each node, record all incoming lanes waiting for it, join those at the
  node, reuse a vacant lane for a new head, then continue to its ordered parents,
  reusing a lane already waiting for the same parent. Preserve other lanes as
  through-lines. Emit explicit node/link/padding geometry so a crossing is not
  mistaken for a junction. Keep vacant slots until their routing is emitted;
  trim trailing vacancies afterwards. This is layout state, not another graph
  ownership model. Do not implement force-directed/general DAG optimization.
- Persist the frontier at page boundaries as an inspection-derived checkpoint,
  keyed by snapshot, layout-version and next chat key. Return the checkpoint ID
  as the opaque continuation. Older-page requests resume that frontier and
  process only the next page. Save the entering and exiting checkpoint for each
  page so revisiting newer pages reconstructs identical geometry without
  reversing the algorithm or keeping SQLite cursors/transactions open. The
  checkpoint cache contains layout state only, never transcripts or another
  canonical edge table; it is disposable and isolated from gameplay.
- Bound active snapshots, checkpoint storage, page payload/edge count and lane
  frontier memory explicitly before enabling this endpoint. Use bounded cache
  eviction; expired continuations return a visible refresh requirement. Never
  drop an edge/lane silently to meet a limit. Measure wide graphs as well as
  long ones. A page's work may scale with the open frontier and its own edges,
  not all earlier pages or message count.
- Leptos renders the returned geometry as SVG alongside clickable chat rows.
  An unloaded parent continues to the viewport edge and connects when loaded;
  it is not a root or a terminated edge. Group containers continue across page
  edges and are keyed by the stored group ID, even if their chats are interleaved.
  A name belongs only to the object storing it; do not duplicate group labels
  onto every chat or invent container names for deleted group rows.
- Keep a bounded window of rendered pages, using measured spacer heights and
  the saved checkpoint IDs to reload evicted pages. Preserve the visible row's
  ID/pixel offset when prepending, evicting or expanding content. Graph and
  message lists have separate continuation state. Discard late responses for a
  replaced selection/snapshot and prevent duplicate requests per direction.
- New chat nodes are announced as newer data; refresh starts a new snapshot
  instead of inserting nodes above a partially consumed layout. Running
  inference completion updates its existing message/history row by stable ID.
  It does not allocate a second visible row or silently move a snapshot's cuts.

### Continuous message history and deep links

- Open a chat or message deep link directly with its own indexed entries, even
  if the graph has not reached that node. Graph layout cannot start halfway
  through with an empty frontier and claim the same lanes: locate a cached
  checkpoint or advance through bounded metadata pages to the target, showing
  cancellable progress. A cold graph seek can be proportional to preceding
  graph nodes; do not hide that as constant-time access or load their messages.
- The history window has an independent continuation at each end. Each records
  the selected chat/position, direction, immutable cuts and chosen transition
  edges. Capture an upper history-entry ID when opening that window; subsequent
  pages exclude later inserts and retain each chosen source cut. Within a chat,
  page its own `history_entry` positions; across a source edge, honor
  `through_position`. The inference-context union is not this path.
- At a fork choose the adjacent chat with the most recorded PC participants,
  then most participants, with a stable choice for any remaining tie. Record the
  chosen edge so reverse paging retraces it. Use `chat_participant` IDs; capture
  current participants for any live candidate when making the choice. Other
  edges remain named links that select an alternative path explicitly.
- Crossing a split/merge appends/prepends a marker and the adjacent chat's rows
  in the same scroll list; there is no button required to continue, pane reset
  or replacement of all loaded entries. Markers link alternative groups/chats.
  Markers and empty-chat transitions count against the response work budget so
  a chain of empty chats still makes bounded progress with a continuation.
  Use chat/entry identity, never equal text, to reconcile overlapping pages.
- Every initial, continuation, checkpoint and target-entry request rechecks
  membership, Developer Mode and world ownership. A cursor/cache hit does not
  grant access; changing a world/chat key cannot expose foreign content.

Implement the paging query/frontier codec and deterministic geometry first,
then consume that exact response in Leptos, and finally connect message-path
scrolling and deep links. This is one complete inspector slice; its prerequisite
checks are not permission to ship a disconnected library demo as the feature.

## Build order

The NPC gameplay and Storyteller branches are merged. Coordinate changes to
groups, split/move and inspection with the other plans in todo.md; the
Storyteller plan's later steps depend on this ownership correction.

1. Trace the group/GM selectors, split/merge, history validation, compaction and
   inspector against the aligned design. The declarations and this task authorize
   the ownership/graph correction; do not implement the old world-GM model again.
2. Preserve the implemented schema: `group.branch_id` selects its current chat;
   that chat's agent is its GM. Reuse same-world source references and
   `chat_participant` IDs. Add the indexed world ownership, inspection checkpoints
   and lifetime constraints specified above. Keep recorded provenance and exact reconstruction; do not rewrite
   old inputs or introduce another group-to-GM selector.
3. Game: the grouping calls of a reply are worked out together; a split creates a
   new group with its own GM agent/chat, a join adds the arriving history to the
   destination's chat, and a group is deleted when its last character leaves; GM turns select
   the group's GM agent. Successor work uses its actual agent's invocation under
   the same trigger/budget, not a source invocation reassigned to another agent.
   Shutdown, replay and admission retain their existing behaviour.
4. Implement the graph pages, layout state and continuous history path specified
   above as one inspector slice. Reuse ordinary message rendering and scroll
   anchoring, not the old all-ancestor raw-history selector. Remove stacked
   sections and their obsolete branch-selection parameter when this lands.
5. Tests: split and merge produce the right agents and chat references; replaced
   group rows are absent and their GMs take no new gameplay turns; existing GM scenario tests pass unchanged in
   behaviour. Include shared ancestry, cross-world rejection and the navigation
   cases below. Remove obsolete multi-chat selectors/UI/tests as their replacement
   lands, rather than shipping both systems or compatibility fallbacks.
6. Documentation: design.md, implementation_reference.md, remove this plan once
   archived. Update only implemented behaviour in implementation_reference.md.

## Verification

| Case | Required outcome |
| --- | --- |
| Group deletion and durable history | Each populated group retains its identity and points at its current GM chat; only emptied groups disappear. Closed chats, participant IDs, recorded responses and inference evidence remain inspectable. |
| Calls in one reply | Two characters moved into one group by two calls both join it, and the group keeps its id. A group whose last character is moved out and into which another character is moved in the same reply continues with that character. A call that cannot be satisfied is refused with a reason while the others apply. |
| Joining brings history | After characters join, the destination GM's captured input contains the arriving group's history, labelled with that group, and the shared ancestor once. |
| Split then merge | New own messages appear only in their group's chat; captured GM input contains the required source context, with the shared ancestor once. Expandable compaction and old inference reconstruction remain valid. |
| Graph and selection | Browser displays groups connected by split/merge edges. Selecting either group opens that group's own entries, not all ancestors' messages. |
| Navigation | Scrolling across both kinds of boundary chooses by PC count, then total count, allowing either final tie. Named boundary links reach every other source/result. No messages are lost or duplicated across paged navigation. |
| Layout and page continuation | With page sizes 1, 2 and 50, a diamond, independent heads, repeated split/merge and a multi-parent merge produce the same graph edges and page geometry as uninterrupted traversal. Serialize/restore every frontier, reopen a saved page and verify identical incoming/outgoing lines. Unloaded parents remain continuations. Crossings never invent joins. |
| Bounded work | Compare early/late pages of a long narrow graph and a wide graph. Record SQL plans/rows, response bytes, lane-state size, resident UI pages and elapsed work. Later pages do not replay the prefix or fetch transcripts. Cache eviction and cold seeking are explicit, bounded-progress operations. |
| History page seams | Use tiny pages through empty chats and both sides of a merge, summary/failed-inference markers and repeated equal text with different IDs. Assert the chosen path/cuts and exactly the expected entry IDs, then reverse direction. No automatic ancestor-union traversal or pane reset. |
| Browser scroll and live data | Scroll far enough to evict/reload pages in both directions, expand summaries and choose another fork. Preserve the visible entry and draft, ignore late requests for old selections, and update a running inference in place. New graph nodes require a refreshed snapshot; no changed lanes in the old snapshot. |
| Deep links and containers | Open a message in an unloaded chat directly, then scroll both ways. Graph seeking shows progress when needed. Group containers/labels continue accurately across page edges without repeating a group name on each chat. |
| Checkpoint authorization | Wrong-world, expired, malformed and over-budget continuations fail visibly. Cached layout never bypasses current membership or Developer Mode checks. No foreign chat/participant metadata is returned. |
| Scope | Foreign-world or unrelated-agent ancestry and inspection requests fail without exposing private content. |

Reuse existing split/merge/presence tests and the Developer Mode browser check.
Inspect actual requests from a real GM scene across a split and merge. Keep
unchanged game outcomes, complete the prompt-standards review for affected model
context and AGENTS.md's self-review, and respect the five-minute testing budget.
