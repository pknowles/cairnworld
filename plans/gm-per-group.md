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

The current implementation uses one world GM agent (`world_gm`) with several
group-specific history branches. Its inspector stacks those branches as chat
sections; it does not draw the declared graph. Correct the ownership and replace
that stacked interface. Keep history inheritance and compaction where they serve
the declared split/merge behaviour; the graph is a view of those relationships,
not another model-context or message-storage system.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Target model

- A group's GM is the agent of its current chat (`group.branch_id`); `history_branch.group_id`
  names the group each of its chats belongs to. `world_gm` is gone. A GM is an ordinary agent with
  an `agent_history` chat; nothing but a group's GM is called a GM.
- A group that characters leave keeps its GM agent and chat with those who remain.
  Leavers form a new group, whose GM agent/chat continues the old chat through its
  settled position, or join another group, whose chat gains the old chat (the history
  they bring) through its settled position. A group is deleted when its last
  character leaves; its GM agent/chat retains the participant IDs, labels and source
  relationships needed for inspection. Only GMs attached to existing groups take
  gameplay turns; recorded inferences and compaction belong to durable chats.
- Preserve each chat's own messages separately from its inherited context.
  Inference assembly follows bounded source references, includes shared ancestry
  once and uses the existing compaction policy. Selecting a group in the
  inspector initially loads only its own GM chat entries. Navigating to another
  group changes which chat is being viewed, rather than flattening the whole DAG
  into one agent's history. Prompts and extra inference context stay in the
  inference view; chat summaries remain expandable inline where made.
- Compaction, budgets, invocation roles and tool surfaces work per chat as for
  every other agent; the merge-compaction preference in the declarations is
  unchanged.
- Developer Mode provides a group/GM graph with split and merge edges. Every
  graph node identifies a group and its GM agent/chat, one-to-one. Clicking it
  opens that group's history. A name such as "Game Master - <group>" can label
  its agent in the ordinary agent list as well.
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

The existing `history_parent` schema enforces one agent for both endpoints.
Replace that assumption with validated source-chat relationships between the
groups' GM agents in the same world, preserving immutable cuts and acyclic
ancestry. Do not simply remove foreign-history checks: arbitrary agents and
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

## Build order

The NPC gameplay and Storyteller branches are merged. Coordinate changes to
groups, split/move and inspection with the other plans in todo.md; the
Storyteller plan's later steps depend on this ownership correction.

1. Trace the group/GM selectors, split/merge, history validation, compaction and
   inspector against the aligned design. The declarations and this task authorize
   the ownership/graph correction; do not implement the old world-GM model again.
2. Schema and store: `group.gm_agent_id`; one chat
   per agent everywhere (add the constraint the schema now lacks), and same-world
   source-chat references. Store source participant IDs and labels with their
   chats before deleting replaced groups. Historical NPC response records must
   refer to durable chat identity; live presence state must end with its group.
   Remove `world_gm` and the special selectors for choosing among several
   chats of one GM. Keep recorded inference provenance and exact reconstruction;
   do not rewrite old inputs to pretend another agent produced them.
3. Game: the grouping calls of a reply are worked out together; a split creates a
   new group with its own GM agent/chat, a join adds the arriving history to the
   destination's chat, and a group is deleted when its last character leaves; GM turns select
   the group's GM agent. Successor work uses its actual agent's invocation under
   the same trigger/budget, not a source invocation reassigned to another agent.
   Shutdown, replay and admission retain their existing behaviour.
4. Inspector: replace stacked multi-chat GM sections with the declared group/GM
   graph, one-group history selection, scroll navigation and named clickable
   boundaries. Share ordinary chat rendering/paging with other agents. The graph
   is graphical, not merely a list of headings saying "continues from".
   Decisions on step 4 (user, 2026-11-16; quotes in user_exerpts.md): show the stored data as it is. A name is shown on the object that stores it and not repeated elsewhere, so a group with several chats is drawn as one container carrying the group's name with its chats as nodes inside it; a name recorded on each chat (`history_branch.group_name`) is shown on that chat. There is no boundary to click or hop across: the graph shows the network and the history scrolls on through the chats along a path, like a git graph. The preferred-path rule (most player characters, then most characters) only chooses the direction where the path forks. The inline item that marks a split or merge names the other group(s) and jumps to them. Participant IDs are recorded on each closed chat (`chat_participant`, migration 0027) and the preferred-path rule counts them; a text list of names could not identify characters and was removed.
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
| Group deletion and durable history | Each resulting group has one GM agent/chat; replaced group rows and live presence are gone, while their chats, participant IDs, recorded responses and inference evidence remain inspectable. |
| Calls in one reply | Two characters moved into one group by two calls both join it, and the group keeps its id. A group whose last character is moved out and into which another character is moved in the same reply continues with that character. A call that cannot be satisfied is refused with a reason while the others apply. |
| Joining brings history | After characters join, the destination GM's captured input contains the arriving group's history, labelled with that group, and the shared ancestor once. |
| Split then merge | New own messages appear only in their group's chat; captured GM input contains the required source context, with the shared ancestor once. Expandable compaction and old inference reconstruction remain valid. |
| Graph and selection | Browser displays groups connected by split/merge edges. Selecting either group opens that group's own entries, not all ancestors' messages. |
| Navigation | Scrolling across both kinds of boundary chooses by PC count, then total count, allowing either final tie. Named boundary links reach every other source/result. No messages are lost or duplicated across paged navigation. |
| Scope | Foreign-world or unrelated-agent ancestry and inspection requests fail without exposing private content. |

Reuse existing split/merge/presence tests and the Developer Mode browser check.
Inspect actual requests from a real GM scene across a split and merge. Keep
unchanged game outcomes, complete the prompt-standards review for affected model
context and AGENTS.md's self-review, and respect the five-minute testing budget.
