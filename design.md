# Design

This document is the desired end state: a structured consolidation of
user_declarations.md plus the implementation-shaped decisions needed to build
it. It contains no progress information - build order and status live in
plans/ (see AGENTS.md). Concrete product proposals
requiring user decisions are collected at the end.

# Architecture overview

One rust binary, one sqlite database file per deployment, an embedded LLM. The
binary has subcommands:

- `cairnworld serve` - run the webserver and game
- `cairnworld chat` - interactive agent REPL (see "Dev CLI: chat, replay")
- `cairnworld replay <inference-id>` - re-run a recorded inference, optionally
  with edited prompts
- `cairnworld import-scenario` / `export-scenario` - reusable checked-in
  scenario templates

Layers, each depending only on those above it:

1. `llm` - inference backends behind one trait; every call recorded
2. `store` - sqlite persistence: chat histories, game objects, inference
   records
3. `agent` - context assembly, the agent loop, per-agent-turn tool lists,
   agent-to-agent call tree
4. `game` - game objects, actions, dice, Cairn rules
5. `web` - axum routes, websocket chat, Leptos frontend, dev mode views
6. `mcp` - RMCP server exposing the same tool surface to coding agents

The database is the single source of truth. Agents hold no in-memory chat
state between inferences; each inference reads the (small) context it needs
from the store. This makes NPC "paging" a non-problem - inactive agents simply
occupy no memory. Committed history and world effects survive restart; active
turns finish during graceful shutdown, while a crash can interrupt a turn.

# Code quality boundaries

Architecture checks cover the runtime and UI/shared Rust module trees. Shared
wire/model data stays independent of web and game execution; persistence does
not depend on web/MCP or game orchestration, and game operations do not depend
on their web/MCP transports. Modules group real feature responsibilities and data
ownership. Static checks complement review of those responsibilities.

Measure maintained source duplication and per-function cyclomatic/cognitive
complexity, retaining tests in the analysis scope. The configured limits are 5%
duplicated lines for fragments of at least 5 lines and 50 tokens, and 15 for each
complexity measure. Correct violations through coherent ownership and behaviour
preserving refactoring. Report tool coverage gaps and disputed findings rather
than silently changing the scope or limits. The
[code-quality checks plan](plans/archive/code-quality-checks.md) specifies measurement,
verification and implementation order, under the user's
[scope clarification](user_exerpts.md#2026-10-22-code-quality-checks).

# Inference layer

## Backend trait

A single trait with one method, roughly:

```rust
trait Backend {
    async fn complete(
        &self,
        request: Request,
        on_token: impl FnMut(&str),
    ) -> Result<Response>;
}

struct Request {
    messages: Vec<Message>,      // system / user / assistant / tool / narration roles
    tools: Vec<ToolDefinition>,  // name, description, JSON schema
    sampling: Sampling,          // temperature + truncation, per model
}

struct Response {
    content: Content,            // Text(String) | ToolCalls(Vec<ToolCall>)
    reasoning: String,           // chain-of-thought, empty when the model emits none
    usage: Usage,                // input tokens, output tokens
}
```

`on_token` fires as generation produces output; mistral.rs streams natively, so
this is not extra machinery, just not discarding what the backend already gives
us. `complete` still
returns the same fully-assembled `Response` at the end - recording, tool-call
parsing and the agent loop all operate on the complete response exactly as
before. Streaming is purely an additional, optional view onto the same
generation; nothing downstream of the backend has to change to support it.

The backend is **mistral.rs, in-process**: a GGUF quantized model on GPU,
loaded once at startup. Failure to load is a startup failure (fail fast).
Model choice is configuration (CLI arg / config), not code.

**Model selection.** Stheno v3.3 is a Llama-3-base RP finetune with no native
tool-call template, so it is out as the primary model. Requirements: reliable
tool calling, good conversational/NPC voice, ~8B GGUF, long context.
The configured candidates are selectable by name from configuration. The
choice between them is deliberately open: comparing them on a single tool with
no GM measures the harness, so it waits for real play (see plans/). Each model
carries its own sampling: a shared block sets sensible truncation and a model
overrides it where its family needs different values.

- **Qwen3 8B** - purpose-built tool template. Its GGUF cannot be split across
  CPU and GPU without the fork's fix.
- **Qwen3.5 4B** - a smaller development candidate requested for evaluation.
  Its native GGUF loader reads configuration, tokenizer, and template assets
  from the original Qwen model.
- **Hermes (NousResearch, Llama 3.1 8B base)** - trained for both function
  calling and RP voice, but its GGUF ships no tool template, so one is supplied
  from `templates/`.
- **Llama 3.1 8B Instruct** - native tool template, largest finetune ecosystem.
  Its template quotes tool results and puts tool definitions in the first user
  message alongside the question.

If no single model does both jobs well, different models per agent relationship
(tool-heavy GM vs voice-heavy NPCs) is possible behind the backend trait, but
is not designed for until evidence demands it. Constrained/JSON-schema
generation remains a fallback mechanism for weak tool callers.

## Recording is not optional

Every inference in every environment is recorded with token counts and wall
time. This is structural rather than a matter of discipline: the only code
that calls a backend is the context assembly function (see Agent loop),
which builds an input from stored messages and text and records the outcome
in the same operation. Recording is therefore not a separate feature layered
over inference - it is a property of the one place that knows an input's
provenance. A wrapper below the backend cannot do this job: handed an
already-assembled request, it knows only opaque bytes, and can do no better
than storing a copy of them.

## Inference scheduling

One loaded mistral.rs model accepts concurrent requests and schedules its
sequences itself. Cairnworld controls admission policy, not model execution:
`limits.max_concurrent_inferences` is configurable, initially 1 for the target GPU. At model load, the paged KV
cache reserves `max_context_tokens` for every admitted chat turn; this fixed
total input-plus-output capacity, not compaction, determines the KV-cache budget.
`max_output_tokens` bounds one generated reply within that capacity. After a
completed turn, its reported input plus output is the starting size of the next
input; reaching `compact_before_next_input_tokens` queues lazy compaction. The
reply is delivered first, but the same agent cannot run another inference until
its queued compaction completes. Foreground player and agent requests take
priority; deferred work uses capacity not needed by them. When the cap is full,
lower-priority work waits rather than increasing player latency. This remains a
policy setting, so measurement can tune it for the available GPU without
duplicating the backend scheduler.

Before the model becomes ready, compute its GPU memory budget from the loaded
model, context limit and concurrency: model/cache allocations, maximum prompt
workspace, allocator retention and safety headroom. Verify that the additional
memory is available and print the breakdown; insufficient capacity fails model
startup. Runtime allocations must stay bounded by those settings. Reserving the
complete working set at launch is preferred where the backend supports it, but
is not required by the bounded-allocation declaration. Other processes can
reduce available memory after this launch check.

Deferred work is persisted before it is admitted. Restarting loads unfinished
jobs again, so a completed reply cannot lose its required compaction merely
because the server exits. A job records the model and sampling of the turn
that created it plus its static prompt/tool prompt parts, and is written atomically
with that reply. A capacity rejection inside a tool loop creates the same job
against the already-persisted tool history, then retries only after it settles.
The final completion atomically stores its developer-visible notice and removes
the job; a capacity fallback retains the job while it persists each rolling
summary. A crash while it runs leaves it eligible to retry. A later request to the
same agent cannot overtake its earlier deferred work, while unrelated agents
continue through available capacity.

# Persistence and recording

## Store choice

`sqlx` with sqlite, WAL mode. Not a full ORM (Diesel's DSL and codegen are
more framework than this project needs), but not raw strings either: sqlx's
`query!`/`query_as!` macros check fixed-shape application SQL and its result types
against a real dev database at compile time, mapping rows into plain rust
structs. Type safety where it matters, SQL stays visible, async-native so it
composes directly with axum and the world tasks, and migrations are built in
(`sqlx migrate`). One `SqlitePool` owned by the application.

Normal builds use committed `.sqlx` metadata with `SQLX_OFFLINE` enabled by
default. The quality check migrates an isolated `target/sqlx-schema.sqlite` and
validates that metadata with the matching SQLx Cargo CLI. It never prepares
queries against the running game database.
Genuinely dynamic query shapes retain bound parameters and tests for their
supported forms.

## One record for chat history and Developer Mode

Authority: user_declarations.md, **Agents** (an agent is a chat history),
**User Interface / World game page** (the player's chat), and **Debugging and
Telemetry / Developer Mode** (complete histories, compaction points, identical
inference input/output and links between them). The user's reconstruction
clarification in user_exerpts.md requires one authoritative copy of content,
with references wherever that content participates in another view.

Recording runs for every game whether Developer Mode is enabled or not.
Enabling Developer Mode changes visibility, not what evidence is retained.
Player chat, raw agent history, inference inspection and CLI replay read the
same durable record through the same server-side content resolution. There is
no separate debug transcript or second saved copy of an assembled conversation.

| View | Reconstruction from the shared record |
| --- | --- |
| Player chat, including reload and scrolling | Resolve that character's ordered message references and player-visible notices. Apply player visibility rules; raw tools, other agents' private context and reasoning remain developer-only. |
| Developer raw agent history | Resolve all message references in original order up to the selected historical cursor. Show summaries as expandable inserts at their actual compaction points, while preserving the raw messages they cover. Link outputs, tool results, failures and summaries to their sources. |
| Developer inference input | Resolve that inference's ordered prompt parts: the exact historical role prompt, dynamic context, tools, selected summary and bounded raw-message ranges, with the original formatting inputs and settings. |
| Developer inference output and turn stack | Resolve the original recorded output or error and its causal links. A reply in chat and its inference output refer to the same content; a summary and its compaction output do too. |

An historical cursor denotes recorded event order, not a guessed timestamp or
matching message text. Preserve both the history range a summary covers and
when it became available/was used: those can differ when compaction is deferred.
The prompt parts identify which summary each inference actually used. Later
messages, compactions, edits to world notes, configuration changes and restarts
cannot change any earlier view. Historical prompts retain the context actually
supplied; rebuilding the entire world's state at every instant is not required
for this chat/inference guarantee. Object inspection labels current state.

## Chat schema

Authority: Agents, Chat compaction, Debugging and Telemetry and Developer Mode.
All tables below live in the existing SQLite store. IDs are ordinary integer
primary keys. Every insert of a history entry and its typed payload is one
transaction; no payload is published before that transaction commits.

| Record | Fields and ownership |
| --- | --- |
| `recorded_content` | `id, body` where body serializes the existing content enum and reasoning once. No uniqueness constraint on body. |
| `text` | Immutable prompt, tool-schema and formatter artifacts, reused by equality. Ordinary conversation text is in recorded_content, not interned here. |
| `chat` | `id, agent_id, next_position`; positions are allocated by UPDATE/RETURNING in the insertion transaction. |
| `chat_source` | Ordered immutable references to source chats through recorded positions; primary key `(chat_id, ordinal)`. A source predates its child. GM chat inheritance connects the agents of related interaction groups in the same world; it does not require one agent to own both chats. Validate authorized GM ancestry and world identity, preserving acyclic relationships and exact cuts. |
| `agent_history` | `agent_id PRIMARY KEY, chat_id UNIQUE`; the single writable chat of a linear player, NPC, Storyteller or sandbox history. GM heads instead belong to interaction groups. |
| `history_entry` | `id, chat_id, position, kind`; unique `(chat_id, position)`, kind is message, inference or summary. This is the raw history index, not a duplicate transcript. |
| `message` | `id` is also its history_entry ID; `role, content, source_inference_id, source_tool_execution_id, trigger_chat_turn_id`. `content` is a plain `recorded_content` reference - every message uses its whole content, so no typed selection is needed. Only applicable provenance fields are set. |
| `inference` | Its start has a unique `history_entry_id`; input prompt parts and outcome remain on inference. Completion updates that row, not the original position. |
| `summary` | Its activation has a unique `history_entry_id`; `inference_id, covered_ranges, reason, retained_messages` stores ordered chat/position ranges of original messages replaced and the compaction metadata. No summary text column. |
| `pending_compaction` | Keyed by chat ID; immutable input head/cut, source agent turn, sampling/model and static prompt parts. Completion inserts a summary activation and deletes the obligation atomically. |

Normal chat completion writes the inference outcome, its assistant message
reference and any due compaction obligation in one transaction. Summary completion
writes the outcome, summary activation and obligation removal together.
Detached replay writes only the outcome. The three producer operations share the
private content insertion code; they do not perform a later copy-and-link step.
History selection resolves one `AgentChat` containing its world, agent and
chat. Turns, agent turn creation, deferred-work admission and capacity recovery
carry that value instead of independently supplied identifiers or an optional
chat selector. Persisted compaction jobs derive the same ownership from their
history chat; replay selects the recorded chat. Interaction group activity is still
validated when membership changes commit. Shared history queries accept the
caller's SQLite connection, including a transaction's existing connection.
Unexpected summary output remains a recorded response with a failed agent turn,
not a fabricated successful summary.

Every content reference is a plain `recorded_content` ID: no view needs a typed
sub-selection of a content row, since reasoning is always read alongside its own
content's output (never referenced independently by a different history entry)
and no tool call's argument stands in for narration text. Assistant history uses
the inference's complete output content ID. A GM narration call can carry
two texts: record each delivered text once for its recipients and retain its
producing inference and which text of the call it is. Recipients reference that
shared text rather than the whole call or a separate copy per character. Historical plain-text narration retains its original references
and request reconstruction. Tool results have one content
ID shared by their history entry, execution and action. Original JSON arguments
remain intact inside the model output; names, IDs and argument fragments do not
get separate interned rows.

Raw history queries traverse bounded source chats, then their own entries in
position order. They return typed entries and an opaque cursor containing the
selected head/cut and the next chat/position in that traversal. The cursor is
world-validated. Message-free histories can therefore contain failed inferences;
summary coverage never determines the activation marker's position. The view
updates a running inference in place when its outcome arrives.

Alternatives: unrelated table IDs cannot establish order; a second universal
world event log would duplicate existing payloads/causal records; one typed
history index gives all chat views the same actual order. Chats are plain
source/range references over that index, not a second history implementation.

## Inference records and reconstruction

Requirement: reconstruct the *verbatim* input and output for every inference,
including compaction, from the shared record defined above.

Prompts, tool definitions, dynamic context and formatting inputs are immutable
recorded content. Reuse their references when unchanged. Preserve a new version
when the actual input changes and cannot be derived exactly from already
retained data. Never regenerate historical context from today's world state.
Necessary source content and causal metadata are not duplicate conversations.
No full assembled prompt, per-view transcript, second copy of model output,
or second copy of summary text is stored for convenience.

An inference owns ordered prompt parts (references), effective settings,
model/formatter identity, output content reference or error, measured usage,
lifecycle and causal relationships. The same output reference supplies any
assistant message, summary or narration delivery derived from that inference.
Tool execution links to its original call within that output and its one
recorded result, rather than repeating arguments/results in each view.

`prompt_parts` is a JSON array describing the input in order, e.g.
`[{text: <id>}, {summary: <id>},
{messages: {chat: <id>, first_position: <n>, last_position: <m>}},
{text: <id>}]`. Reconstruction resolves the references; `input_hash` is the
hash of the fully assembled application request crossing the backend boundary.
Reconstruction must match that evidence. Dev mode also retains evidence from
the final model-prompt formatting step, described below; the application hash
alone does not prove equality with template-expanded model input.

`input_hash` is an implementation choice for verification, not a user-declared
feature, game identifier, or an ingredient used to reconstruct the prompt.
The prompt parts reconstruct the request; the checksum detects whether that result
changed. It is retained in production as an integrity check when historical
inputs are inspected or replayed. Tests must also compare directly against the
request observed during inference: a matching checksum cannot prove that the
correct input was recorded in the first place.

An inference is recorded before execution and then completed. For a completed
inference exactly one of its output reference or error is set; running or interrupted work
has an explicit lifecycle state, and a failure keeps its full prompt parts and `input_hash` so the prompt
that produced it reconstructs and replays like any other. Failures are as
interesting as successes when debugging prompts and model behaviour, and an
unrecorded failure is invisible after the fact. The full failed-inference
record is not a model message. The separate brief interruption-entry proposal
is listed under Product decisions below; it does not permit continuing a failed
agent turn. Dev mode's chat history renders messages, non-model-facing
chat notices, and failed inferences in causal order, so a failure appears
inline in the transcript and
opens into its inference view like any other entry.

Because compaction is itself an inference, summaries automatically get the
same record and the same reconstruction guarantee.

Archiving: `inference`, `message`, `summary` and `text` rows are exportable by
date range to compressed JSON for offline retention; out of scope until disk
pressure is real.

## Game state schema

Direct mapping of the game objects in user_declarations.md: `world`,
`character` (PC and NPC in one table, discriminated), `interaction_group`, `location`, `connection`,
`item`, plus `gm_notes`/`storyteller_notes` columns (key/value JSON - see
notes editing below) on each. `world` holds time and `next_action_id`. Exact
columns are an implementation detail; the JSON export format is the stable,
checked-in representation (Bread Thief lives in `scenarios/` as importable
JSON).

Each object has separate GM and Storyteller notes. Each notes field has a
top-level header/description and named subnotes as detail grows. Shared subnotes
are references in that same hierarchy, not shared copies of the entire notes
field. Both whole-value replacement and exact-text editing are supported; whole
replacement alone is insufficient for long fields.

## GM field editing and lookup

Authority: Note Editing and Search Tools, Game state and the
[editing clarification](user_exerpts.md#2026-10-24-gm-editing-and-incidental-detail).
The GM records local state in existing descriptions, relative placement fields
and GM notes, separate from conversation history. Incidental scenery such as an
ordinary chair can remain text. Significant items use the existing game-object
model and Storyteller creation/approval responsibilities; descriptive editing
does not create a second item system or bypass mechanical actions.

Read and edit identified object fields directly rather than virtual files.
Support whole-field writes and exact literal passage replacement from the outset.
Require exactly one old-text match for a passage edit, with visible failures for
missing/ambiguous matches. Use one scoped access path for reads, edits and search.
Named subnotes can be created and removed on existing objects through that same
authorized access; removing a subnote does not remove the object or its header.
Removal retains the subnote and its recorded edits for Developer Mode inspection.
GM edits local descriptions/GM notes and can read authorized local Storyteller
notes; it cannot edit Storyteller notes. Storyteller access later uses its own
permissions without exposing GM notes. Field authority is not blanket SQL access.

### Shared subnotes

Authority: the shared-subnote paragraph in
[Note Editing and Search Tools](user_declarations.md#note-editing-and-search-tools).
An authoritative subnote can concern several characters, locations or other game
objects. Store its text once and link it to those objects; edits through any
link change that same subnote. Each object's header and other subnotes remain
independent. Listings show the shared subnote's ID, bounded name/description and
an explicit shared marker before its body is loaded.

| Representation | Benefit | Cost / decision |
| --- | --- | --- |
| Copy the text into each object's notes | Uses existing fields | Copies drift and repeat context; rejected. |
| Explicit shared subnote with object links | One authoritative body in the existing hierarchy | Adds subnote identity and links; selected. |
| Move every existing note into a new linked-note model | Uniform storage | Requires a broad migration without an established need; not required. |

A shared subnote has a world-local identity, bounded title/body and the existing
GM or Storyteller visibility category. Object links express relevance, not
character knowledge. The same role permissions apply as for object notes:
Storyteller cannot access GM notes, and GM reads authorized Storyteller notes
without editing them. Linking an NPC or player character never inserts private
notes into its agent context or perception history. Granting character knowledge
is a separate design question, not implied by shared subnotes.

Object notes expose references to associated authorized shared subnotes; full
subnote reads also expose the linked object references and names. Links provide
navigation, not unrestricted access to the other objects' contents. Existing
world/local authority governs note access and link changes. A GM editing a shared
GM note changes it for all linked objects, including linked remote objects;
the tool makes that shared identity and effect explicit. Neither a link nor its
removal copies or deletes the body. Retain unlinked notes and link-change evidence;
normal object context omits removed links. Automatic archival is not required.

Context assembly deduplicates shared subnotes by identity. Being linked does not
justify loading every body in the world: use the bounded discovery/read approach
selected for notes below, and measure which situation facts must be present
without lookup. Do not remove necessary facts merely because lookup is possible.
Tools remain visible regardless of which note bodies are loaded.

Scenario import/export represents shared subnotes and their links explicitly, using
scenario-local references mapped to database identities. Import and future agent
editing use the same validation/storage operations. A disputed debt can be one
Storyteller subnote linked to both participants, available to the local GM, without
duplicating the GM-facing account or inventing a plot lifecycle. Each character's
private background still supplies its own knowledge and perspective.

### Discovery and context bounds

Object relationships support hierarchical list/read/search with bounded results.
Persisted values are authoritative and refreshed in GM context after edits,
separately from history. Record changes before final narration; ordinary edit
results allow the next inference to inspect the actual outcome without a new
review stage or post-narration save agent. Public narration, not private field
bookkeeping, determines what characters perceive and can respond to.

Hard configured note/field and tool-result bounds protect fixed context/memory
requirements. Oversized writes fail unchanged; bounded reads/search explicitly
identify partial results and allow continuation. Calibrate bounds against real
assembled model inputs before enabling writes, not after an unbounded initial
release. The header and bounded subnote names/descriptions provide orientation;
tools read/search the larger bodies. Measure this hierarchy against short and
large-note discovery, context-size and editing requirements. Choose its storage
mapping using existing JSON fields or normalized records where appropriate;
the implementation must preserve the same hierarchy and shared identity.
Individual field/result bounds do not guarantee that accumulated conversation
fits; request budgeting and compaction retain that responsibility. See
[the implementation plan](plans/gm-editing.md).

## World identity and agent topology

Invitation links grant initial entry; membership owns continuing access.
Deleting or exhausting a link never changes an existing membership. The owner
can ban (disable) a member, retaining their association, characters and histories.
Banned members cannot play, inspect the world, or reactivate themselves with
any invitation, including a newly created link. They are hidden from the active
player tree and appear in an owner-only Ban list with a Reactivate control.
Reactivation restores the same membership and characters without an invitation,
a consumed invitation slot, or a newly generated character. The owner cannot
ban themself. No membership depends on an invitation row after acceptance.

The World detail declaration specifies owner reactivation after a ban. The
owner-only Ban list and hiding banned players from the active tree follow the
user's explicit clarification recorded in user_exerpts.md.

This is the durable ownership graph behind the landing page, world detail page,
and agent calls. It follows user_declarations.md's User Interface: accounts are
keyed only by email; players may change a non-unique display name; a world has
one owner; invitation acceptance grants initial access and owner banning disables it while
retaining the player association and characters; every joined player has a
player agent; characters can be PCs or NPCs; and the developer view exposes
the Storyteller, GM, and NPC chats.

- `user(id, email, display_name)` holds unique email and a non-unique display
  name. Neither display name nor any game relationship affects login identity.
- `world_owner(world_id, user_id)` names the single creator/owner without
  making a sandbox chat world a partial user world. `world_member(world_id,
  user_id, access)` records one user's current access to one world; banning
  changes `access` but retains the association and every character. Only the
  owner can reactivate that membership. A membership owns zero or more PCs. Each `player_character`
  relationship owns one PC and that PC's one player-agent history, so a
  replacement or additional character never shares the dead or retired
  character's history.
- Every `agent(id, world_id)` is only a chat history. Its gameplay
  purpose is determined by a relationship that owns it: `world_storyteller`,
  `player_character`, the interaction group owning its GM agent, or `npc_agent`. A PC belongs to a
  membership through `player_character`; an NPC is played through `npc_agent`.
  Locations contain game state. GM context follows the interaction group,
  including when it moves; location alone does not determine shared history.

The owning relationship determines the role, rather than a separately maintained
`agent.kind`. Construct the world, histories and their owning relationships in
one transaction before exposing them to play.

### Interaction groups and shared GM history

Authority: GM interaction, Game state / Interaction group, Character actions / Travel,
and Developer Mode's interaction group/GM graph and history navigation. An interaction group's GM is an
agent with one chat, resolved through the same `agent_history` relationship as
other agents; the interaction group points at its current chat (`interaction_group.chat_id`), whose agent
is its GM. A chat records the interaction group it belongs to (`chat.interaction_group_id`), so a chat the interaction group
has replaced still names its interaction group, and an agent whose chat has an interaction group is a GM. The interaction group is the gameplay owner;
graph nodes visualize interaction groups and their GM chats, not another ownership layer.
There is no single world GM selecting among several interaction group chats.

An interaction group exists only while its characters interact together, and keeps its identity
while it has characters. Characters who join it become part of it. Characters who
leave form a new interaction group or join another existing interaction group at the same location. An interaction group
is retired (its record is kept for Developer Mode) when its last character leaves, after settling its work. Its GM
agent/chat survives independently, retaining its label, participant IDs and
source-chat relationships for context and inspection.
Only a GM attached to an existing interaction group takes gameplay turns. Gameplay resolves
current interaction group membership; historical navigation reads chat participants. A blank
Adventurer awaiting creation/placement has no interaction group yet. Entry placement follows
the lifecycle described under Storyteller world creation below.

Each chat stores its own entries. Bounded references to source chats provide
inherited context after split/merge without copying transcripts. A reference may
cross GM agent identities only for validated interaction group ancestry in the same world;
arbitrary unrelated-agent or foreign-world history is not accessible. The
call-stack prohibition on re-entering an active agent still applies. Grouping
does not grant another action allowance or reset the triggering inference budget.

**Moving.** A character changes interaction group only by a `move` action (one of the character actions all
characters have, players and NPCs alike): where the character goes and how. The GM approves it with
`approve_move`, which gives the mover's new position text (where in the location the character now
is once it is over) and how long it takes; a move that takes longer than a short turn leaves
the character where it was until its activity ends, and then at the position the GM gave; a move can also leave the character in the same interaction group. A character always has a position: it
is part of creating the character, from the scenario, the Storyteller or the owner's position, and
is never blank. `split_group` and `move_to_group` are
accepted only in a turn in which a move was approved or has just ended (the result of a longer
move, which may meet another party on the way), so no other action (a look, speech, a take)
changes an interaction group. Every GM turn has the same tools, whatever starts it. The GM narrates only to its own interaction group, never to another. The departure is
narrated by the GM whose turn it is, to the characters who remain in its interaction group; the arrival is
narrated by the GM of the interaction group arrived in (a new interaction group's own GM for a split), in a turn of its own
to that interaction group: how a character enters or leaves follows from how they moved. Neither narrates the
regrouping itself, only what the characters perceive. A move that changes no interaction group needs no second
turn.

**Split and move.** `split_interaction_group(character_ids, current_interaction_group_name, new_interaction_group_name)` forms a new
interaction group from the named characters of the GM's own interaction group, and `move_to_group(character_ids, group_id,
current_group_name, joined_group_name)` moves them into another interaction group at the same location. Rust
validates that they are distinct members of the GM's interaction group. They are two tools because the meaning
differs: with an optional destination on one tool the GM left it out or avoided the tool when it
meant to join an interaction group (experiments/0009-group-tools.md). The interaction group they leave keeps its identity
with the characters who remain, and is retired if none remain once all of the GM's calls in that reply are applied. The new interaction group of a split starts
from a chat that continues the history of the interaction group they left, through its settled position. The
destination of a move keeps its identity and its chat gains the history of the interaction group the
characters come from (below). The tools return the ids of the interaction groups involved.

**Joining brings history.** A GM must be able to resolve interaction between the characters who
arrive and those already in the interaction group, so when characters join an interaction group its GM chat gains the chat
of the interaction group they come from, through its settled position, as a merge has always meant
(user_declarations.md, Interaction groups). That history typically holds a compaction summary and the
messages since, which is simply what the chat contains. Each such source is compacted first
when it is large, as a merge prepares (`MembershipChanges::joined_chats`). The inherited history
is labelled with the interaction group it came from. A chat's participants never change: whenever the
characters of an interaction group change, its GM agent and chat are closed (recording the interaction group's name and
participants) and a new GM agent with a new chat continues it, together with the source's chat when
characters join. The interaction group keeps its identity and points at its newest chat. Every agent still has
one chat, so an interaction group that changes often has a chain of GM agents, each taking no further turns once
replaced.

An interaction group with no characters is invalid, and no object stands for one (user_exerpts.md, 2026-11-23). The
new chat of a changed interaction group is made once all of the GM's calls in a reply are applied, and only for an
interaction group that still has characters; one left with none is retired and its closed chat, which recorded who
was in it, is its last, so the inspector still shows who was there and no chat exists that no request will reach.
A group emptied by one call of a reply and refilled by a later one continues with other characters, so an arrow
in a junction can have no character travelling along it; it says the chat continues the group with whoever is in it.

**Merge.** There is no separate merge tool. When `move_to_group` names every character of the GM's
interaction group, that interaction group is emptied and retired and the destination interaction group gains its history. With a
merge tool beside `move_to_group` the GM chose to merge the whole interaction group when one character joined
another, 2 of 2 times, and with it withheld it moved only that character, 2 of 2.

**Names.** An interaction group name is a short summary of the interaction group ("a quiet card game by the fire"), without
character names, since the location and members change. The GM may update it, and it is never used to
identify an interaction group: interaction groups are identified by id. A name must not be empty; the name an interaction group had
remains on its closed chat. TODO (needs the user): the database still keeps names unique per world
(a number is appended) because scenario import refers to groups by name.

The grouping calls in one GM reply are worked out together, as a whole, against the interaction groups as
the GM saw them when it wrote them: an interaction group id the GM names keeps meaning that interaction group. Two
characters moved into the same group by two calls both join it. If one call moves an interaction group's last
character out and a later call moves someone in, the interaction group continues rather than ending and a new
one starting, because the id still means what the GM intended. A call that cannot be satisfied at
all, such as naming a character who is not in the GM's interaction group, is refused with a result telling the
GM why, and the other calls still apply.

**Awareness of other interaction groups.** A GM sees the other active interaction groups at its location: each
interaction group's id and name and its characters (id, name and each character's own position text), and
nothing else of them. An interaction group has a name and a location and no description or position of its
own; where a character is within the location is that character's position text. A merge is due when characters of different interaction groups could perceive
each other, which includes one seeing another in passing on a move (user, 2026-11-23): the GM decides who sees whom first and narrates
accordingly, and the characters who see others choose whether to respond, as to any event; a split is due when characters move away from an interaction group. Other interaction groups' NPCs and
players are shown alike.

TODO (needs unified game time, plans/unified-game-time.md): batch splits so that a party
following one player is one split. The first split of an interaction group schedules a pending split that the
split call returns before it resolves; it resolves once all characters of the source interaction group
catch up to the first mover's time, and the GM sees the pending split meanwhile.
MoveToGroup may name the pending interaction group so followers join it in one call.

**Tool boundary.** Grouping tools produce a typed pending membership change in
`ToolOutcome`; it is applied at the end of the current model-returned tool batch.
The recorded invoking Game Master establishes the world. Interaction group IDs resolve only
within that world into private, validated interaction group values before merge compaction
or mutation. A proposal containing an unavailable or foreign interaction group is rejected
without preparing any of its sources. Compaction and private mutation functions
accept only these resolved values; activity and location constraints are checked
in the commit transaction.
Other calls in that batch execute in returned order against the pre-transition
interaction group, which is the context in which the model generated them. The grouping tool
schema explicitly describes this batch boundary. Each tool execution retains
its outcome independently as it finishes. At batch completion one transaction
validates grouping proposals in call order, creates their result content and
appends all tool-result message references in returned order, then freezes the
source cuts and applies interaction group/head changes. A grouping call that cannot be
satisfied gets a rejected result; already completed ordinary effects are not rerun.
If execution fails before the boundary, unapplied grouping calls fail and no
head changes; completed ordinary results still get history references during
failure finalization. No half-finished assistant/tool exchange is inherited.

Subsequent GM work resolves the GM agent of the triggering character's resulting
interaction group. A recorded agent turn belongs to its actual agent: finish source-agent
work and use ordinary agent turn recording for successor-agent work under the
same trigger and budget, rather than moving an agent turn between agents or
replaying completed tools. For a GM event without a triggering
character, split_group requires an explicit `continue_with_character_id` from
the source interaction group. This binding is recorded on the agent turn and visible in its
context, rather than an implicit choice of the first resulting interaction group. A merge
has one resulting interaction group. Source-chat compaction settles before taking cuts;
no database transaction spans inference execution.

**Developer navigation.** The interaction group/GM view is an infinitely scrolling network
of chat nodes and their split/merge edges. Represent a stored interaction group's containment
of several chats separately; show a name on the object storing it, following the
user's 2026-11-16 clarification. Selecting a chat opens its own entries, expandable
compaction markers and inference links. Additional prompt/context belongs in the
inference view. Use the same recorded source edges and cuts as context assembly,
not another canonical graph or copied transcript.

Keep an indexed, derived layout of the world's GM chats in SQLite. The operation
that creates a chat and its complete source links also appends its position and
routed connections in the same transaction. World-local row ordinals increase
from oldest to newest. Existing positions and routes never move: greedy column
allocation checks each column's latest occupied row to route new edges without
crossing unrelated dots. Canonical chats and source edges remain authoritative;
the layout stores no transcript or copied name and reuses `chat.id`. Index nodes
by world/row and chat ID, and use SQLite's R*Tree to find edges overlapping a
world's visible row interval, including edges with both endpoints outside it.
No new world column on canonical `chat` is required.

The browser reads and renders only its visible window plus bounded overscan,
recycling pages as the developer scrolls. A chat lookup opens the corresponding
indexed page directly, without loading or laying out intervening history.
Each response reads rows and intersecting routes in one consistent snapshot.
The existing store notification updates the bounded window around its visible
anchor. Read only after the chat-writing transaction completes; the current
single-connection pool enforces that ordering for commit-hook wake-ups. No
explicit refresh operation is needed.
Preserve selection and pixel offset, and follow new chats only if already at the
bottom. An edge newly drawn from an old chat may cross a historical window;
read intersecting edges on updates even if that new chat is off-screen. Ordinary
chat additions never rebuild the world's layout or renumber old rows. Only
initial migration/backfill processes existing history in bulk. Message-only
changes do no layout work. Measure loading, scrolling, jumps and sustained
additions at hundreds of thousands of chats; width and visible output still
affect cost, so this is not a claim of literal constant time for every operation.
The design takes from gitk its separation of incremental topology changes from
visible drawing; the reference alone does not establish our performance.

The graph is presented like a chat, because that is the convention the user has set (user_exerpts.md,
2026-11-22): the oldest chat at the top and the newest at the bottom, opening scrolled to the bottom, older
chats loading as the top is reached, new chats added at the bottom (followed only by a pane already at its
bottom). It is named "GM chats", since only game master chats and their groups are in it. There is no
separate list of groups and no strip of group bars: each chat's label names its group, every chat's dot is the
same grey, and the lines are in the colour of their group, so a group can be followed down the drawing
(user_exerpts.md, 2026-11-23). A line between two chats is in the colour of the group the characters travelling along it
end up in after a split (the newer chat's group) and of the group they come from into a merge (the older chat's
group); between two chats of one group it is that group's colour (user_exerpts.md, 2026-11-23). A label cut short by the width has its whole text as hover text. Game Masters are not in the agent
list: they are reached only through this graph, because a group's chat is not one agent's history.

Anything that can be clicked reacts to the pointer in one way everywhere, and a history with nothing in it says
so. Every view that follows new data follows it only while its pane is near the bottom; a pane scrolled up
stays where it is.

A GM's history shows where its path passes from one chat into the next as a barrier (user_exerpts.md,
2026-11-23): above it a section naming the chat before and who was in it, below it a section naming the chat
after and who is in it, and across the middle an arrow for each other chat, to the right where a group left
(a split) and from the right where a group arrived (a merge), listing the characters who go or come. Clicking
an arrow opens that other chat at its own side of the barrier. Above the very first message of a history, the
chat's starting members are listed.
A player, NPC or role agent's history and a GM's history are two separate objects,
each complete for its own case: a linear chat has no crossings and a GM's has them. Neither
is bent to serve the other and neither is built on the other (no inheritance). Both are
composed from the same small shared components: reading one chat's entries, scrolling and
paging a list of rows, rendering an entry, watching for the end of a list, and the identity of
the agent a chat belongs to.

Everything in the web UI updates when there is new data, with no reload and no button to press.
Each view adds what changed to what it already shows and leaves everything else, including the
scroll position and anything the developer has expanded or typed, alone. It does not replace a
view the developer has scrolled through. This holds for every view: the Developer Mode history,
chat graph, agent list, object browser, turn and inference views, and the pages outside Developer
Mode.

A page is never swapped for a separate "loading" page. The real page loads at once and becomes ready in place
when what it waits for arrives: the chat page opens while the model is still loading, says so, and takes input
when the game is ready (the user, 2026-11-22).

How views learn of new data: the database itself reports every committed change, once the change is
visible to readers, as one "something changed" signal with no content; no code that writes announces
anything, so no write can be forgotten. An open view then asks for only what is new since what it holds.
The signal names no world, chat or table, so it reveals nothing but that something changed somewhere; a
view in another world asks, finds nothing new and shows nothing.

Message history scrolls continuously across chats along a path, independently
of graph paging. At a fork choose by recorded PC participants, then total
participants; either path is valid after a final tie. Preserve that chosen edge
for reverse paging. Split/merge markers name and link alternatives but require
no click to continue. Respect source cuts and message identity; do not flatten
the ancestry union into the selected chat. A chat's history opened from a URL or link
opens directly at that chat or message. The graph shows where that chat is by
looking up its indexed layout row and opening the surrounding window. It does
not traverse earlier pages or fetch their transcripts. If a new chat's layout is
still being prepared, show that state in the existing pane. New chats appear
when their complete layout is published, without replacing the view or losing
the reader's position. Refactor the foundations rather than accepting a linear
walk to a distant chat (the user, 2026-11-21 and 2026-11-24).

**Context order.** Like a git history with merges: every chat reachable from
the head appears once, with the longest prefix any path reaches, in chat
creation order (ancestors always first, since a source predates its child), and
each chat in position order. Shared ancestors therefore appear once, while
distinct entries with equal text are preserved. Compute this reach from chat
metadata before loading entries; ordinary inference fetches only selected
summaries and the retained raw ranges, not every historical message. A bounded
cut applies only to that chat's own entries. Thus root `[a,b]`, left suffix
`[c,d]`, right suffix `[e]`, merge suffix `[f]` assembles `[a,b,c,d,e,f]`;
wall-clock interleaving never changes it. Labels identify chat/interaction group provenance
without adding another model role: each lists the characters who were in that chat, as IDs
recorded on the chat at each join, split and deletion. The interaction group's name is for Developer Mode and is not shown to models. A GM answering one character's ask is shown only the interaction groups that
character was in, since a character may only learn what they perceived (Observed Events). Input prompt parts record the resulting ordered
ranges, not a pointer to a mutable current head.

**Summaries.** Resolve each summary's covered ranges to original message IDs.
For the selected head, compute the ordered range list above; adjacent ranges
from the same chat coalesce. Match coverage using these range coordinates,
without reading discarded message bodies. A
summary is eligible only if its complete coverage matches a contiguous span of
that stream and it was activated by the selected historical cut. Scan the range list left to
right, replacing the longest eligible span beginning at that position; break
identical-coverage ties by latest activation. Advance beyond the entire span,
so overlapping summaries never repeat their common ancestors. Otherwise emit
the raw message. This same selector handles linear histories.

Before committing a merge, each incoming chat's
unique suffix is eligible for compaction if its raw-message count exceeds
`merge_chat_messages` (default 64). Compact its oldest messages while preserving
`keep_raw_messages` raw messages at the end; if no eligible prefix remains, use
the raw suffix. The count is explicit message units; no
estimated tokens or happy-path tokenization. Shared ancestor material is kept
once. These summaries cover only that suffix through its last settled exchange;
the current grouping tool batch is excluded. Existing summaries may be used
only when wholly inside that suffix. Run these jobs before capturing the final
source cuts, so their activation entries belong to the inherited history. A summary request never includes messages outside
its coverage. The committed merged context then uses the selector above and ordinary
post-inference compaction can summarize its whole prefix. Exact capacity
rejection follows the ordinary compaction path. All summary jobs and source
cuts are durable before execution, so restart cannot lose the merge's work.

Alternatives: a location-owned history conflates distinct interaction groups and loses
travelling context; copying transcripts loses shared ancestry and duplicates
storage; bounded immutable chats support the declared split/merge behavior
with the existing SQLite content/prompt parts machinery. The chosen representation
uses no graph database, generic workflow engine or location-handoff histories.

## Character tool identifiers

Every character has an immutable, globally unique numeric `tool_id`, rendered
to models and tools as `charN`. This `charN` handle is the only character
identifier sent in an LLM-facing tool argument; names are separate
player-facing text and may change. Allocation chooses uniformly from the unused
two-digit range 10 through 99. Once it is exhausted, it chooses from the unused
three-digit range, and widens again only when required. SQLite's single
application connection serializes allocation, so selecting from unused values
cannot collide or require retrying.

The numeric suffix avoids duplicate "Adventurer" and renamed-character
problems. It also keeps `charN` handles short for small models without exposing
allocation order.

# Agent loop

## Context assembly

Every inference input is assembled fresh, in this order:

1. Role prompt - static for the relationship the agent is serving, versioned in
   the repo as plain text files (`prompts/`), loaded at startup, recorded in
   `text`.
2. Context packet - current dynamic state this agent is entitled to see,
   rebuilt each time: e.g. for a GM, its interaction group's location description, interaction group
   characters with sheets, other local interaction groups, GM notes and visible Storyteller
   notes. Never appended to
   history - it is always current, so it never goes stale in the transcript.
3. Selected summaries, marked as summaries of earlier history.
4. Raw history after those summaries: the chat's recent messages for a player or NPC;
   ordered, shared-ancestor-aware chats for a merged GM history.

Each history message carries who sent it and implies who else received it: a
player's own words, this agent's own replies, another agent's message (named),
or a GM narration - which the characters in the interaction group are
understood to have seen. The turn is started by such an event message, not by
the role prompt alone. How these map onto a chat model's message roles is the
backend's concern and follows each model's preference; the assembly only
guarantees the distinctions above survive into the prompt.

## The loop

Per user_declarations.md: send context + tools; if the model returns tool
calls, validate (serde against the schema), execute, append results, repeat;
stop on a final text (possibly empty) response. Rust can also end a turn itself
when a tool completes: the GM's narrate tools must be the last call, and the
player agent's action tools (`speak`, `attempt`, `take`) end its turn once their
response is done, because the game shows the player what happened. Asked to continue
after acting, the 4B model wrote the story itself (the NPCs' reactions, even a
rewrite of the player's words) in every sample, and "reply with nothing" never
worked: ending a turn the code can end is not left to the model
(experiments/0008-attempt-misuse.md).

Structural rules, enforced in rust:

- Agent-to-agent calls form a tree. A `CallContext` carries the stack of agent
  ids and the `chat_turn_id`; calling an agent already on the stack is an
  error.
- Errors only ever gain context (`anyhow` with `.context()` at each agent and
  tool boundary) and propagate to the top - all the way to the player's chat
  and the recorded chat turn. No silent failures, no defaults, production
  included.

## Tools

A tool is one visible operation: its name, short description, JSON schema, and
the Rust code that validates and performs it. Each agent relationship builds
its own fixed tool list from the features it offers. When an agent loop needs to find
 an operation by the model-supplied name, it uses that list directly as a small
 lookup table; there is no central tool registry, manager, or service with a
 separate lifetime. Two mechanics from user_declarations.md shape the tools:

A malformed or unavailable model tool call is a rejected tool result, persisted
in the same history as a successful result so the agent can correct itself or
explain the limitation. A failure while executing a valid call remains an
application error with its full causal context; it does not masquerade as an
agent-visible result.

Tool schemas are the generation constraint as well as the Rust validation
contract. Every Cairnworld tool explicitly declares an object `properties`
map; a zero-argument operation declares an empty one. The tool boundary rejects
an incomplete schema before inference, rather than repairing it later or
letting a model template interpret a missing map as arbitrary parameters.

- **Action IDs and approve-action.** When a character agent's tool call needs
  GM arbitration, rust assigns the next action id, stores the validated
  arguments in a `pending_action` row, and forwards id + visible arguments to
  the GM. The GM approves by id (optionally with modifiers) or rejects with
  text. Rust executes the stored arguments - the LLM never re-copies them.
- **Rule packets.** The player agent sees a tool's short description; when the
  call reaches the GM, rust attaches the extended rulebook text for that tool
  (stored in `text`, so recorded like everything else).
- **GM narration delivery.** A GM's completed narration is persisted verbatim
  by source reference in each eligible interaction group recipient's history before its
  follow-up inference. It is a distinct narration entry, attributed to the GM
  and understood to have been seen by everyone present, so a follow-up can
  guide the next choice without inventing or repeating the scene. If it fails,
  the narration entry remains durable and the failure still reaches the
  browser.

Dice rolls are rust (`rand`), never the model. Every roll is recorded (see
chat turns) so a session is fully replayable as data.

## Concurrency

Authority: Scheduling, Agent syntax and tool calls, Character actions' human
replies. One Tokio task per world processes game events sequentially. An event
runs until its agent turn completes or fails. A turn that needs a player reply
ends, with the reply stored as rows and a deadline: nothing runs or counts down
while it waits. A later reply or deadline event starts a new turn of the asking
agent with the answers. Other legal events can run while a reply is outstanding.
Connection presence uses short-lived state locks; membership writes use short
Store transactions. Both run independently of model work, so a long inference
cannot postpone a disconnect or ban.

Deferred compaction/recap use the existing inference admission policy. A chat's
next inference waits for its own compaction; unrelated chats can use remaining
capacity. Interaction group membership transitions wait for the source histories to settle.
No SQLite transaction is held across an inference. Game mutation
and its result commit together before narration is broadcast. Web and MCP call
this same execution path rather than owning separate world tasks.

# Chat turns

A **chat turn** (the declarations' "chat-turn") is everything one external event triggers across all
agents: a player message, entering the world, a reply deadline or a presence change. It is recorded as one
`chat_turn` row. An **agent turn** is one agent's run of inferences and tool calls until it stops calling
tools, recorded as one `agent_turn` row. A chat turn contains many agent turns, nested through tool calls,
and they share the chat turn's inference budget. Both differ from the RPG game turns of game time.

The chat turn view reads the chat turn/agent turn/inference/tool_execution/action
relationships specified under Durable execution relationships. Every external
trigger gets one chat turn. Nested agent turns identify the exact parent tool,
and deferred work identifies its cause. This is the game execution record,
not an additional logging subsystem. Usage totals count each inference once.

# Web server and UI

Axum on tokio, with **Leptos** (SSR + hydration via `cargo-leptos`, axum
integration) for the frontend. Chosen now rather than ported to later: the
frontend scope is already known (chat page, world pages, the data-heavy dev
mode browser), and full-stack rust means the message/tool/inference types
flow through shared serialization types. Raw inspection uses the explicit
JSON endpoints below, also consumed by developer clients; ordinary page forms
use Axum handlers. No second set of equivalent Leptos server-function endpoints
is introduced. Accepted costs: the WASM toolchain and slower frontend
compile turnaround.

Pages and endpoints:

- `/` - landing page (log in, name, world list, create world)
- `/world/:id` - detail page (invites, players, dev mode toggle)
- `/world/:id/characters/:character_id/play` - game page: one chat column for
  the active account's requested owned character, with an input box
- `WS /world/:id/characters/:character_id/ws` - the chat: client sends player text; server pushes chat
  entries, broadcasts, a `can_act` flag (drives the greyed-out send button),
  and token deltas keyed by message id for in-flight inferences

Player-facing chat only ever renders a message once the agent loop has
resolved it to final narration - an in-progress turn may still turn out to
be a tool call, and streaming raw tool-call syntax to a player would leak
mechanics. So for players, streaming buys earlier-starting text rather than
early partial text: the server can start pushing the narration's tokens as
soon as the model itself commits to producing final text (i.e. is no longer
mid tool-call), rather than waiting for the whole message. In dev mode there
is no such restriction (see below) - the raw stream, including tool-call
syntax, is exactly what a developer wants to watch.

## Auth

Google OAuth2 from the start (play testing with friends begins early), via
off-the-shelf crates: `openidconnect` for the Google OIDC flow and
`tower-sessions` (sqlite store) for the session cookie. Accounts are keyed by
email per user_declarations.md; no password storage. Localhost testing is
straightforward - Google accepts `http://localhost:<port>` redirect URIs for
desktop/dev OAuth clients, so one client id in a gitignored config file
serves development. The client secret and db path are the only deployment
configuration.

Runtime environment variables prefixed `CAIRNWORLD__` override the TOML
configuration, with `__` separating nested fields. Development OAuth values
may be exported from a local `secrets/dev.env` file excluded from Git.

## Dev mode

Owner-controlled `world.developer_mode` flag: the owner may enable and later
disable it, each change immediately visible to every active member including
already-connected browsers. The game page splits into two columns; the right
column navigates:

- Agent list → raw chat history (infinite scroll, summaries shown as
  expandable inserts at their compaction points, failed inferences shown
  inline where they occurred)
- Chat entries → chat turn view: the call tree of inferences and actions for
  that entry's chat turn, with per-node and cumulative token/time costs
- Any inference → inference view: reconstructed verbatim input and verbatim
  output, or the recorded error for a failed one. Where a model emitted
  reasoning, it is shown collapsed beside the output - recorded like any other
  model output, but never re-fed into a later context
- Game objects → current state and notes

An in-progress chat turn view shows each open inference's raw token stream
live, verbatim, as it generates - tool-call syntax included. This is the
direct, at-a-glance read on generation speed user_declarations.md asks for
("we need to know" when context size or performance blows up), and it uses
the same `on_token` callback as everything else - no separate mechanism.

### Navigation and visibility

All panels resolve the **One record for chat history and Developer Mode**
relationships above. Opening an inspect link changes the view of existing
recorded content; it never copies the left chat or builds a separate log.


The owner enables Developer Mode on world detail through a warning modal that
explains full internal visibility and requires explicit confirmation. The
modal opens and cancels through native HTML controls, independently of hydration;
confirmation submits the ordinary authorized form.
The owner may later disable the persisted setting. Every active member sees an enabled
indicator on both world detail and play, including already connected browsers.
Every inspection request and live subscription resolves active membership,
the world's enabled setting, and the requested object's world on the server.
Banning ends inspection access as well as play access. Authentication data,
OAuth secrets, and other worlds are never game objects available to inspection.

The left chat remains mounted while the right panel changes. Each player entry,
reply, narration, roll, and compaction summary links to its originating chat turn
or inference. The right panel has stable URLs and browser back/forward support:
world overview → chat turn → inference; inference → agent history at the relevant
message; history message or summary → inference; object → related agent/history.
On narrow screens the same panes are selectable, preserving draft input and
selection. Direct inspection URLs render the same views and enforce the same
authorization. Lists use stable database cursors, including raw-history infinite
scroll; loading another page never changes or skips the selected record.

The **Turn** view is an ordered execution tree, not just a list of model calls.
It names the triggering event and every actor by game role (player/NPC/Game
Master plus character/interaction group context), then summarizes each inference, tool call
and result, nested agent turn, action/die, and final response or error in
execution order. Each summary links to its detailed **Inference** view. Sibling
tool calls retain their returned order; opaque call identifiers are not primary
labels. Compaction is linked to its triggering reply and shown as deferred work
when appropriate; it is not silently assigned to the next player turn.

The Inference view presents reconstructed input before output/reasoning, then
errors when present. Model, effective settings, timing, token use, formatter and
integrity evidence live behind the card's top-right technical popover rather
than preceding or duplicating the debugging content. Chat turn totals count each inference once; summed
inference duration and wall-clock chat turn duration have distinct labels because
deferred work can overlap. Missing usage on a failed attempt is unavailable, not
zero. Raw fields are expandable and copyable without truncation; HTML escaping
must preserve copied text. HTTP JSON is the transport representation for these
views and developer clients, not a pane rendered for humans.

### Browser selection and raw fields

On a wide screen the developer resizes the inspection pane by dragging its edge
(user_exerpts.md, 2026-11-30): a wide chat graph needs more room than other views.

Keep the character game URL and encode inspection in its query string:
`?inspect=turn&id=42&entry=97`, `?inspect=inference&id=9`,
`?inspect=history&agent=3&chat=8&entry=97`, or `?inspect=objects&type=item&id=5`.
A shared `InspectSelection` enum parses/serializes these fields using the browser
URL API; unknown/invalid selections show an error. Navigation uses pushState;
popstate only updates the selection signal and does not push another entry.
Initial hydration reads the URL and fetches the authorized JSON route. This
keeps PlayerChat mounted; the browser's existing history is the only back stack.
Full-page links would discard the draft/socket; adopting a whole client router
for this one island adds another route tree without another routed component.
The small URL-state adapter is the selected option.

Move wire structs for content, inference/turn/history/object responses and
DevEvent into `src/inspection.rs`, exported from the existing library. Gate
Store and backend dependencies to server modules. Both server and WASM use those
structs; the browser never rebuilds model context. Render complete serialized
request, prompt parts, effective settings and returned content as expandable JSON,
with dedicated message/prompt text fields and exact clipboard text. Object IDs
and typed relationships are links; search filters name/type/ID over paged server
queries. At widths below the existing `sm` breakpoint, Chat/Inspect buttons show
one pane using CSS visibility, leaving both mounted and preserving the draft.

### Durable execution relationships

Authority: Agent syntax and tool calls, Debugging and Telemetry, Developer Mode.
`chat_turn(id, world_id, trigger, started_at, finished_at, error)` is one external
trigger and its lifecycle. `agent_turn(id, chat_turn_id, agent_id, chat_id,
parent_tool_execution_id, cause_inference_id, started_at, finished_at, outcome)`
is one agent loop; chat_id is its starting chat and each inference records
its actual chat. Root agent turn has no parent tool; deferred compaction has
its triggering inference as cause. `inference.agent_turn_id` plus ordinal orders
successive inferences within that agent turn.

`tool_execution(id, inference_id, ordinal, result_content_id, status, error,
started_at, finished_at)` uniquely identifies each returned call by
`(inference_id, ordinal)`. Its model call ID/name/arguments resolve from the
original output. Status is running, completed, rejected, failed or unexecuted.
Create rows for every call before executing the batch. Each nested agent turn
records this exact parent execution. Each consequential `action` references
its requesting tool_execution, any approving tool_execution, and result content; remove its copied tool/args/result text.
Pending actions retain validated typed arguments only while needed to execute,
and point to the original call. They cannot be approved twice.

The Store transaction is the sole authority for action resolution. It returns
the persisted action ID, decision and result-content reference, whether newly
applied or already resolved. A repeat never re-executes the mutation. The tool
compares the requested decision with that returned decision: matching repeats
report the original result; conflicting requests are recorded tool rejections.
No per-agent-turn claim flag mirrors durable action state. A later rejection
reason cannot rewrite the original result.

One awaited batch boundary covers tool execution, result persistence and result
delivery. Deliveries put messages into histories, possibly the caller's own, so
they run only after every call of the batch has its result. On failure the
batch preserves already committed results, records the active call's failure
where no result committed, and marks subsequent unreached calls unexecuted. A
delivery failure after commit belongs to the enclosing agent turn and chat turn;
it does not undo or rerun the action. Failure to persist finalization
is reported with the original failure, with interruption recovery on restart.

An agent turn wrapper finishes its own outcome on every ordinary exit, including
schema rejection, execution error and safety-budget exhaustion. Exceptional
process interruption fails its active turn without rolling back committed
effects or replaying actions. Startup closes outstanding tool-call history
truthfully before new model work, preserving original captured inference inputs.
Total tokens/summed inference time aggregate distinct inference IDs;
chat turn wall time uses its own start/finish. Pending compaction is shown as
caused deferred work rather than extending the foreground reply's wall time.

### Server shutdown and crashes

Authority: persistent world/chat, visible errors and
[the shutdown decision](user_exerpts.md#2026-10-20-shutdown-and-crashes).
Normal shutdown closes external game-input admission, finishes all accepted
queued and active turns including nested calls and delivery, then finishes
admitted deferred work and joins workers before releasing the backend/database.
Stop starting independent automatic work. Close idle browser streams rather than
wait for their connections forever. Show what shutdown is waiting for; forced
termination is an explicit crash, not an automatic timeout.

Complete chat-turns and boundaries between saved NPC steps are safe stopping
points. Future durable consent waits or not-yet-admitted deferred jobs may remain
pending; no active Rust call stack is saved. A crash fails active turns visibly.
Keep committed actions and messages. For unresolved tool replies, reuse a proven
committed result or record an accurate interruption result without claiming an
unconfirmed action had no effect. Mark unreached calls not executed and close
related pending records. Cleanup is idempotent and must leave valid tool-call
history for the next human turn. No automatic model calls, narration replay or
continuation of interrupted agent stacks occur at startup.

Failures follow the same rule: an error is the result of the thing being
computed, recorded in its place in history (a tool call's result, a failed
inference entry), never an extra entry beside other items. Results an agent can
act on, including rejections, stay in that agent's history and the loop
continues. A system failure fails the turn and every agent's history records it.
The GM's approval result is a side-channel report of the approved action's
outcome; the caller still receives its own result, or the error if the action
errored. Players see only system failures, without Developer Mode: a failed
chat turn's `chat_turn.error` where it happened: after the last message that
existed when it failed (`chat_turn.error_position`, recorded with the failure), for
a failure that descends from one of their triggers (their own, or one on their
current interaction group's GM chat).

This shared lifecycle applies to player, GM and NPC execution. Admission,
drain order and crash cleanup replace full arbitrary crash continuation.

### Live inspection protocol

Authority: owner visibility toggle, membership access, live Developer Mode and
fail-loudly implementation directives. Keep the existing inspection websocket
and HTTP queries; share the serializable protocol types through `src/lib.rs`.
`Store` publishes `ChangedObject { chat_turn_id, inference_id }` after relevant commits
and `Token { inference_id, offset, text }` while generating. Offsets are per
inference UTF-8 byte positions and detect lost chunks; tokens are not persisted.

Use the existing per-world broadcast channel and authoritative SQLite access
checks. Subscribe before the initial access query. A single indexed query returns
whether this viewer is an active member and whether Developer Mode is enabled;
reuse that query for HTTP inspection and before each outbound private websocket
frame. Retain viewer/world identity in the connection. Membership/toggle writes
publish `AccessChanged` after committing; it is a wake-up notification, never a
cached authorization decision. On any received event, recheck current access
before deciding what to send. Removed membership closes the connection; disabled
mode sends mode=false, clears cached private client data and permits only mode
notifications. A query failure terminates inspection with its full error.

Authorization takes effect at the access check: a frame already authorized may
finish sending concurrently with a ban or disable, as an authorized HTTP response
may finish. The next frame must pass a new check. Do not hold a transaction or
lock across socket I/O. Generation only publishes events and never waits for a
viewer. A slow send cannot hold up the membership mutation. On broadcast lag,
re-read access and send the current mode before any authorized resynchronization;
a dropped AccessChanged event therefore cannot authorize later private frames.

Alternatives considered against the membership and live-inspection requirements:

| Approach | Benefit | Cost and decision |
| --- | --- | --- |
| SQLite check per private frame, existing broadcast wake-up | One source of truth; ordinary query and socket send; handles lost notifications | One indexed read per frame/viewer. Selected; measure contention with actual streaming viewers during verification. |
| Cached permissions plus a separate watch channel | Avoids per-frame database reads | Duplicates authority and requires every membership path to synchronize cache lifetime and updates. Consider only if measured read cost warrants it. |
| Lock access mutations against socket write admission | Orders write admission against revocation completion | Requires transport readiness/locking machinery, still cannot retract bytes already sent, and adds a stronger boundary than the declarations specify. Not selected. |

Subscribe before loading a selected view. Client increments a request generation
for selection changes; a response applies only to that generation. While fetching,
record matching Changed invalidations; fetch again once if the just-loaded
snapshot was invalidated. Repeat only in response to actual changes. Upsert rows
by durable ID. Inference completion refreshes either a selected turn or that
standalone inference. This reconciles snapshot races without saving a second
world log or assigning unrelated IDs a shared chronology.

On broadcast lag send `ResyncRequired { skipped }`; show a persistent loss notice,
clear partial tokens and reload the authorized selected view. A running
inference starts showing only subsequent chunks with a missing-prefix indicator;
its completed output replaces the partial stream. A disconnected socket shows
the full error and an explicit Reconnect control; reconnect performs the same
subscribe/snapshot handshake. Browser effect cleanup removes handlers and closes
its socket. Bad payloads/serialization fail visibly rather than being ignored.

### Exact model input and verification

An application `Request` and the input consumed by the model are distinct
artifacts. The backend maps narration roles, translates tool calls, applies
effective generation settings, and expands the model's chat template. The
inference panel exposes both the structured request and the final template
input, clearly labelled. Neither is rebuilt using current world notes, prompts,
settings, summaries, templates, or model defaults.

Retain the existing immutable text/summary/message-range prompt parts for structured
requests. Hash the actual request crossing the backend boundary and require
reconstruction to match. The existing `inference.model` column already
records which configured model served the call, so a later run against the
same game state under a different model is identifiable; no further model
identity is retained. Observe the rendered prompt and token IDs at the actual
template/tokenization boundary used for generation, including special tokens
and the generation prefix. Tests retain these observations temporarily for
direct equality checks; production retains verification checksums and the
source references needed to reconstruct, not duplicate expanded prompts or
token arrays. Observe the normal tokenization pass; do not run another one on
the inference hot path just for inspection.

"Actual model prompt recording" means observing the formatted prompt as the
model runtime consumes it. This is an implementation detail of the declared
verbatim-input inspection and its verification, not a new gameplay feature.
The runtime combines message roles, tool schemas and text using a chat template;
inspecting messages before that formatting step alone cannot reveal formatting
mistakes. The name refers to that actual prompt, not a second model or service.

Reconstruct final template input from immutable recorded inputs and retained
formatter artifacts, and verify it against evidence observed during generation.
First establish experimentally whether the runtime exposes the needed prompt
and tokens, and whether its formatting can be reproduced exactly. A second
handwritten template or test-only renderer is not evidence of equivalence.
There is no approved fallback to storing a full duplicate conversation on every
inference. If exact reconstruction needs additional stored data, measure and
explain that requirement before revising this storage design.
Unavailable legacy evidence is labelled explicitly. A hash mismatch fails the
inspection request with full context rather than showing plausible input.
For a failure before formatting, show the captured structured request and the
failure stage; no model prompt existed to display.

Alternatives considered against the recording declaration and coding standards:

- Store every expanded conversation: simple equality, but duplicates growing
  histories on every inference and violates the requested storage approach.
- Rebuild from current state/templates: small storage, but changes historical
  evidence and cannot support trustworthy debugging.
- Immutable prompt parts plus boundary evidence: reuses the existing recorder,
  retains small request metadata, and proves equality. This is the chosen
  approach; establish the exact formatter inputs needed before implementation.

Retained model evidence is the existing `inference.model` column — the
configured `[models.<name>]` name that served the call (see
[settings.rs](implementation_reference.md)) — a plain record, not a
content-addressed identity. `inference_prompt.format_id` already references
the prompt parts text used to render the prompt, and `max_output_tokens` the
resolved output limit; no further settings blob is needed. Reconstruction and
formatting always use the current runtime; tracking historical
formatter/tokenizer revisions across code changes is not a requirement, so
there is no adapter-version dispatch or artifact store to maintain.

### Verification contract

Compare what the browser exposes to an independent capture of the actual
backend request and generation input from the same inference through normal
play. Comparing two calls to the reconstruction function is insufficient.
Cover first entry, tool round trips, sibling and nested calls, narration,
compaction and the messages after it, rejected/failed calls, interrupted work,
Unicode/escaping, and changed world context/configuration after inference.
Old inference input must remain unchanged after all later changes and restart.
In the same test, compare player chat and developer raw history at cursors
before and after compaction to the original delivered messages, and compare
summary/inference views to the original model outputs. Verify that appending a
reply, activating a summary and delivering narration to several histories add
references to the original content, not further payload copies. Check both
content identity and exact rendered text: either check alone is insufficient.
Corrupting a referenced message, summary, tool schema, or formatter artifact
must be detected. Verify navigation with deliberately repeated identical text
so linkage cannot pass by matching contents. Authorization tests include a
disabled world, non-owner enablement, another world, and banned membership,
including an already open inspection connection.

All views read these recorded facts on the server. The browser formats and
navigates them; it never assembles an agent prompt.

# Chat compaction

Config: `max_context_tokens` (fixed total input-plus-output capacity),
`max_output_tokens` (the per-inference generated-token limit),
`compact_before_next_input_tokens` (the lazy next-input trigger), and
`keep_raw_messages` (the number of newest raw rows preserved after the summary;
a preference, not a guarantee, as below). A
completed turn's reported input plus output predicts its next input. When that
prediction reaches the trigger, compaction is queued; it must complete before
another inference for that agent, but does not delay the completed reply:

1. Choose the cut point `n` so exactly `keep_raw_messages` raw messages after
   `n` remain.
2. Build a compaction input: previous summary + messages up to `n`, then the
   compaction instruction as the closing request (what will be lost, what
   matters to keep, what is supplied separately). Newer messages are excluded -
   the agent's history is effectively truncated for this one inference.
3. Run it through the normal recorded inference path; store the `summary` row
   with exact covered chat ranges and a separate activation entry.

The trigger uses the completed inference's model-reported `input_tokens` plus
`output_tokens`; it adds no tokenization work. Those are measured units, not
a claim that newly supplied text will fit. The durable background job begins after the
completed reply is delivered. If only the retained raw messages remain, it retires the
job without a history event; a later turn can queue a new one. It never
interrupts the completed game response for context pressure alone.

If an ordinary inference or compaction request is rejected for capacity, the
same durable compaction job runs inline, with two separate fallbacks:

- The agent's own request does not fit and nothing older than the raw messages
  can be summarised, so the raw messages alone overflowed. The job keeps half as
  many raw messages as it tried (down to none of the answered history) and summarises the rest.
  A summary is of history, so the input of the inference being made (the instruction
  the agent was given, or the tool results it is about to read with the call that made
  them) is never summarised or shown to the summary; if only that is left, it is a hard error. Each
  rejection that follows halves again, so a configured count of 32 reaches none in
  at most six rejections. A message count is not a token size and measuring one
  would mean tokenizing, so the rejection itself is the measurement.
- The compaction request does not fit. It tries the ordinary prefix summary; if
  that request cannot run, it retains one more raw message and tries again.

Either fallback logs a warning with the configured and resulting counts, and the
summary records `reason = capacity_recovery` and the count kept, and its
compaction agent turn names the rejected inference as its cause, which Developer
Mode links from the compaction entry. They should be rare;
frequent entries mean messages are too long or the configured count too high.
No request is pre-tokenized or predicted. Only Mistral's explicit fixed-KV
capacity rejection starts immediate compaction: it reports the exact requested
token count. A retry must report fewer required tokens than the previous
rejection; otherwise it is a hard error. CUDA out-of-memory is a model/runtime
failure, not evidence that history can be reduced, so it fails directly. If
no raw messages remain to summarise, compaction is also a hard error rather than
a no-op retry.

# Dev CLI: chat, replay

The fast iteration loop for prompt and agent work. Everything here is a thin
frontend over the same `agent`/`store` functions the game uses - no parallel
implementation - and every inference made here goes through the normal
recorded path, in a dedicated sandbox world so world telemetry stays clean.

- **`cairnworld chat`** - interactive stdio REPL for verifying the backend and
  recording path. It is not a player-game transport. Player interaction uses
  the web game's authenticated membership and websocket path.
- **Replay:** `cairnworld replay <inference-id>` reassembles the recorded input
  via the reconstruction machinery and re-runs it, printing old and new output
  side by side. Exact reconstruction uses the original recorded inputs.
  An explicit edited replay substitutes selected prompt/history inputs in a new
  recorded inference and leaves the original intact - the loop
  user_declarations.md asks for
  under Debugging and Telemetry: "reference a specific LLM output message,
  replace the history to match the prompt changes and then re-generate".
  Replay depends only on the recording layer, and doubles as the living proof
  that reconstruction works.
- REPL niceties: `/undo` (select the previous history head and re-prompt,
  preserving the abandoned exchange for inspection), `/tools` (show the
  assembled tool definitions), `/context` (dump the exact input that will be
  sent next).

Access paths: humans use the stdio REPL; coding agents get the same verbs -
replay, chat-as-agent, plus the debug-spine queries - through the MCP
server through the local stdio/socket transport below. Same functions
underneath, with one live execution host.

# MCP for coding agents

Authority: Live Coding Agent Interaction with MCP, Debugging and Telemetry and
An initial proof of concept. The running `serve` process hosts RMCP sessions on
an opt-in Unix socket, `--mcp-socket data/mcp.sock --mcp-user <email>`. The email
must identify an existing account; mode 0600 restricts the socket to the process
owner. It is a local developer transport, not an unauthenticated network endpoint.
`cairnworld mcp --socket data/mcp.sock` copies stdin/stdout bytes to/from that
socket; RMCP's framed protocol terminates inside serve. The proxy never opens
the database or loads another model. The server removes its owned socket path
on shutdown and reports an occupied path instead of replacing it blindly.

Each session binds the configured user once. Every tool resolves membership and
world/Developer Mode at agent turn time, through the same Store/Game operations.
The user can operate only characters they own; NPC/GM tools are reached through
the ordinary character-agent loop, not invoked as arbitrary unscoped mutations.
No local proxy changes a user's authorization merely by supplying another ID.

| MCP tool | Existing operation/return |
| --- | --- |
| import_scenario(path) | Parse/validate Scenario and create a fresh owned development world; return world/character IDs. |
| export_scenario(world_id,path) | Authorized existing export of reusable state, excluding private histories. |
| enter(world_id,character_id) | Game::enter via the world task; return chat turn and stored entry cursor. |
| chat(world_id,character_id,text) | Game::player_message via the world task; return chat turn/result or suspension. |
| history(world_id,agent_id,head,cursor) | The same bounded raw-history query as inspection. |
| inspect_turn / inspect_inference / objects | The same typed Developer Mode queries and authorization. |
| replay(world_id,inference_id,replacements) | Reconstruct originals; explicit text/prompt part replacements create a fresh recorded sandbox inference, never mutate the source history or execute returned game tools. |

An MCP play session registers a presence connection on enter and releases it
on leave/session close through the same connection events as the web client.
The server can process multiple sessions without a second world executor.
Alternatives: a separate database-writing MCP process violates world serialization;
a second HTTP authentication surface adds machinery for local-only use; the
stdio-to-private-socket transport keeps one execution host and works with local
coding-agent clients. Network MCP access is not part of this implementation.

# Off-the-shelf dependencies

Fewer lines of ours, chosen once here so nothing gets reinvented mid-build:

- `mistralrs` - in-process GPU inference (GGUF)
- `axum` (+ built-in websockets), `tokio`, `tower` - server
- `leptos`, `leptos_axum`, `cargo-leptos` - frontend (SSR + hydration)
- `sqlx` - compile-time-checked SQL, migrations, sqlite pool
- `openidconnect` + `tower-sessions` (sqlite store) - Google login, sessions
- `serde`/`serde_json` - all message/tool/export payloads
- `schemars` - derives the JSON schema for each tool's argument struct from
  the same type serde validates against, so tool definitions and validation
  can never drift apart
- `rmcp` - official MCP SDK (stdio + HTTP transports)
- `anyhow` - error propagation with accumulated context
- `clap` (derive) - CLI subcommands
- `rand` - dice
- `blake3` - hashes an assembled request so reconstruction can be verified
- `tracing`/`tracing-subscriber` - server logs (game telemetry lives in
  sqlite, not logs)

The normal compaction trigger uses the completed model inference's exact usage,
not a second tokenizer pass. Capacity recovery also uses actual inference
outcomes, so there is no separate tokenizer dependency or estimate.

# Game layer

## Membership and presence

Authority: World detail page, World game page, and Game state / Interaction group.
Membership access is `active|banned`. Only the owner changes it; invitation
acceptance returns an existing active membership unchanged and rejects a banned
one before consuming a slot. Reactivation updates that same membership and
creates no characters. Routes are POST `/world/{id}/members/{user}/ban` and
`/reactivate`; WorldDetail renders active members and an owner-only collapsed
Ban list. Both update Store membership and publish AccessChanged after commit.

Each world's `World` owns its action queue, Developer Mode and chat wake-ups,
opening turns, connection IDs and a coalesced set of changed characters. Worlds
are constructed before model loading and when installed, rather than on first
access, so live inspection does not depend on model readiness. The web layer and
`Game` share these same world values. `Game` owns their model-backed worker tasks
and cancels them on drop; workers hold only a weak game reference while idle.
Backend loading finishes before `Game` is constructed. Construction and publishing
readiness share the world-installation lock, so each existing world starts once;
later installations pass their new world directly to worker startup.
Persistence owns no notification channels. The code performing an operation
publishes to its world's channel after committing the durable change. An active
inference retains its IDs and the channel through start, token delivery and
completion; deferred compactions retain that same channel when admitted.
Game::connect/disconnect serialize the durable zero/one transition and connection
set update under the same presence lock. A successful transition adds the
character to the changed set and notifies the world task. These methods never
wait for an ongoing model turn; changed state cannot overflow the action queue.
The world task reads the earliest durable presence deadline and processes it and
changed state between actions. Every event error is logged even if its requester
has disconnected;
narration delivery reads the current set when committing recipient references.
A connection is registered after authentication and deregistered on close,
logout, ban or transport error. Multiple tabs share one character-presence state. Logical
changes are durable as `character_presence(character_id PRIMARY KEY,
last_connected_at, absent_since, generation)`; timestamps are server UTC.
Live connection IDs are process-local and are never restored after restart.

`presence_narration(group_id PRIMARY KEY, last_announced_character_ids,
due_at, generation, waiting_for_return)` records the last narrated online set,
outstanding transition and empty-period phase separately.
Only characters whose creation is ready participate in this protocol: opening
play owns the first narration after `ready_to_begin`, while presence narration
only describes later arrivals and departures.
On first arrival into an already occupied interaction group, queue an immediate GM arrival
turn. On a departure, set due_at to the first departure plus 60 seconds;
subsequent changes within that window share the deadline. Returning before the
deadline changes the final set and removes a cancelled departure. At deadline,
if anyone remains online, narrate the difference and persist the new announced
set with the narration; if nobody remains, retain the difference without running
an inference. First arrival after an empty period sets a new 60-second deadline
and narrates the consolidated old-to-new state then. The world task retains
no duplicate timer map: it queries the earliest active interaction group deadline on each
wake and waits for it alongside its queue and presence notification. It consumes
the generation-tagged deadline before inference; stale events do nothing and
failed inference is recorded and surfaced without automatic retry. Empty periods
preserve the last narrated set and wait for a return to arm the next window.

At restart, clear all connection sets and timestamp formerly connected characters
as absent at recovery. Retain pending/announced transitions; when a real connection
returns, apply the same empty interaction group transition above. Split partitions the
announced set and copies pending deadlines; merge unions it and retains the earliest
deadline. Empty results await return; an occupied result with an unannounced
difference arms the configured window. Timer validation and interaction group changes are serialized in the world task; each timer
rechecks the current presence generation and interaction group, so stale events cannot narrate
membership from a deleted interaction group. `party_presence()` resolves the caller's interaction group and returns character IDs,
names and online state from this data. It does not mutate interaction group membership.
Narration recipients are NPCs and connected PCs in the interaction group;
offline PCs do not receive it (accepted 2026-09-18, see user_exerpts.md).

All recipient references and the narrated presence snapshot commit in one short
transaction. Generated inference and completed actions remain recorded if delivery
fails. One world chat channel carries only wake-ups or failed chat turn IDs;
sockets subscribe once and fetch their own authorized history with a durable
cursor, including after lag or interaction group changes. Failure details are resolved from
the recorded chat turn under current membership and interaction group authorization.

## Recap storage and execution

Authority: World detail page's recap after 60 seconds of absence, deferred
priority and durable jobs; Agents / Player agents' separate histories.
The proposed owner is the character (see Product decisions).
`pending_recap(character_id PRIMARY KEY, absence_generation, due_at,
head_chat_id, through_position, static_segments, model, sampling)` is written
with the last-disconnect transition. Return before due_at cancels it. At due_at
it becomes runnable only if the same absence generation is still current.
`character_recap(character_id PRIMARY KEY, inference_id, absence_generation)`
references the completed text output; no second recap payload is stored.

Reuse the existing inference admission with a concrete
`DeferredWork::Compaction(chat_id)|Recap(character_id)` enum and its existing
Notify mechanism. Each variant loads/finishes its own typed obligation; do not
merge different job fields into a sparse generic jobs table. Recap assembly uses
its frozen character history and recorded public character/world context, with
one closing recap request; its output is never appended to model history.
A completed result updates character_recap and deletes that exact generation's
job in one transaction. A newer absence job cannot be removed by an old result.
Return after due_at need not wait for generation; WorldDetail shows the prior
recap and current generation status until completion. Restart reloads both typed
job tables. This reuses real scheduling behavior without treating a recap as a
compaction summary or creating another worker framework.

## Rules and action execution

Authority: Character creation actions, Character actions, GM tools, NPC actions,
Turns and time, and the checked-in Cairn second-edition rules. Rust owns all
rolls and mutations. An action's ToolDefinition and typed argument struct live
with its Rust implementation; character descriptions remain short, and GM
arbitration gets only the relevant rule excerpt, actor/targets, item stats and
current interaction group/location notes. Existing look/say/take and HP/attribute rolls are
extended in place. NPCs use the same character action implementations.

`CharacterSheet` is a serde struct with current/max STR/DEX/WIL, current/max HP,
background, traits, bonds, age and explicit creation progress. Ordinary damage
reduces current values while retaining their maxima for recovery. Attribute
loss is normally recoverable with a week's rest and appropriate expertise;
deprivation prevents recovery. Explicit lasting changes are distinct from
ordinary damage. Keep creation
progress as a variant `Creating{completed_steps}|Ready`, not magic empty strings.
Use checked-in typed tables for the declared background, traits, bonds and age
rolls and starting equipment. Choosing or rolling a background populates its
items through the same item constructors. Roll functions record the dice and
selected table entry once; replaying an already-completed creation operation
returns its recorded result rather than granting another roll. ready_to_begin
validates every required field. The initial interaction group's ready barrier runs RollOmens
once for the youngest PC and queues the opening GM narration; later entrants get
a separate arrival narration.

Consolidate item_location/item_character into `item_holder(item_id PRIMARY KEY,
location_id, character_id, description)` with exactly one holder FK set.
A transfer validates current holder and visibility, then changes that row with its
recorded action in one transaction. Count inventory using bulky two, petty zero,
ordinary one and one per Fatigue. Ten slots are usable at normal HP; only a count
above ten makes the effective HP read zero. Ordinary item transfers may leave a
character over capacity, with that penalty; do not reject them just for exceeding
ten. Stored current/max HP remain unchanged by inventory changes. Returning to
ten slots or fewer exposes stored HP immediately. Combat uses effective HP, so
while over capacity, attack damage after armor goes straight to STR without
consuming stored HP. Attribute damage persists after dropping items.
RecoverDamage updates stored HP normally; reads remain zero while over capacity.
This derived rule requires no additional HP state, and encumbrance is not an
attack or a scar. A drop
or place gives the item a location description, which
the GM supplies with its approval. Typed item
stats hold damage dice, armor, `two_handed` and `bulky` flags, petty classification
and spell references; object notes hold fiction rather than substituting for
mechanical state. Derive inventory cost as petty zero, bulky two, otherwise one;
reject contradictory petty/bulky data rather than storing a second slot count.

Record each carried item's placement as carried, worn, either of two hand slots,
or both hands. Keep one authoritative placement per actual item and derive hand
occupancy from it: when held, a two-handed weapon or spellbook requires both
slots, blocking any other held item. This does not duplicate the item in inventory. ItemType's
`two_handed` flag is independent of `bulky`: spellbooks need both hands but occupy
one inventory slot, while bulky worn armor occupies two inventory slots without
using hands. Rust enforces holder identity, hand occupancy and required grip on
equipment changes and again when an attack uses the item. Equip replaces items
in the required slots and initially consumes no combat action or time, as the
updated declaration specifies. Replaced items remain carried. The GM still
judges situational feasibility. Transfer
or dropping clears the previous equipment placement atomically. Derive armor
from worn/used equipment and attack dice from the named held weapon(s).

AddFatigue/RemoveFatigue changes the character's Fatigue count. Initially use
random forced drops rather than asking the GM to select items: prefer unequipped
items with positive slot cost, then equipped items if needed. Drop enough to
make room under Cairn's Fatigue rule, updating holder and equipment placement
atomically and reporting the actual items dropped. Use the character's current
location/position as their initial dropped placement. If no eligible items remain,
retain the Fatigue and report the remaining over-capacity count/zero effective
HP; never discard Fatigue to make it fit. Random results and changes commit once.

SplitItem takes an item ID and the character's description of the intended split;
GM approval supplies two existing world-local ItemType IDs, which may be the same.
CombineItems takes input item IDs and a description; approval supplies one existing
result ItemType ID and the result's holder/placement through the existing holder
references. Reuse item construction, authorization, holders and action
history. Consume the inputs and create the outputs in one transaction, retaining
the input records and historical references rather than physically deleting them.
Repeated approval returns the original outcome and IDs. Split outputs retain the
original holder. CombineItems uses the explicitly approved result holder rather
than guessing from input order or requiring preliminary transfers. The GM judges
physical access and consent; Rust checks authority over the inputs and result.
Prepared ItemTypes can exist without live instances: Bread Thief starts with one
full sack and prepares a half-sack type for splitting and recombination, following
the user's [scenario clarification](user_exerpts.md#2026-10-29-bread-thief-item-types-and-attack-damage). This needs
no fractional inventory system or general crafting/recipe framework.

| Operation | Rust result and GM/NPC responsibility |
| --- | --- |
| Look/investigate/open/ask/gesture | GM can answer, request a save/time cost, or reject with a reason. Route timed work through the shared activity/resource rules below; the precise short/free/long cost policy remains a declaration question. No automatic repeated save. |
| Move/CombatMove/wait | Move and Wait are duration-bearing activities. CombatMove has an immediate approved position change and consumes its short movement resource. Resolve a longer movement's completion or partial progress through the GM rather than moving to its destination at approval, and give it checks along the way (UpdateActivityCheckTime). |
| Speak/lie | A public speech (the default) is heard by all characters in the interaction group and names no addressee, since who it is for belongs in the words; a private one (`private`) names its hearers. GM approval may override the audience. Commit the speaker's actual words to recipient histories by source reference, then schedule NPC response opportunities. Lie additionally makes each declared WIL roll and sends the suspicion fact only to those who pass. |
| DoNothing | Explicitly decline an opportunity to respond or intervene; consumes no implied waiting duration. |
| InterventionCheck/Approve/Reject | GM consults selected characters, NPCs and players, about an unresolved action. Their intentions do not automatically block it. GM can approve a reaction, observe its result, then approve/reject the original action. Tentative actors may wait for an objection; committed actors proceed unless actually prevented. Open-ended dialogue follows after the original action resolves. |
| BePersuaded | NPC initiates a WIL save for the named persuader with its modifier; Rust returns the textual success outcome. No GM round trip. |
| Take/give/drop/place | One holder change after the GM approves; no duplicate item on repeated approval. No separate acceptance step: the receiver or a holder may intervene (say or gesture a clear no), and the GM then rejects. A drop or place is approved with the item's new location description. A committed drop is not necessarily rejected, since a character cannot be forced to keep an item, but it may lead to combat. |
| SplitItem/CombineItems | GM judges the described operation and supplies the resulting ItemType IDs. Rust atomically consumes inputs and constructs outputs, retaining all records/history and returning the resulting item IDs. |
| Save | Rust rolls d20; 1 succeeds and 20 fails; otherwise compare with the relevant modified attribute. An approval (`approve_action`, `approve_move`) may carry an optional `required_save`: the save the character must pass to complete the action (`attribute`, `modifier` with the same range and sense as the `save` tool's, and a short `reason`). It is one object, so a modifier or reason cannot be given without a save; leaving it out means none. Rust rolls it as part of approving, in one transaction, so it is rolled once. The action is approved either way. On a pass it happens as approved. On a failure it is tried and not done: it takes the time given (a short action uses its turn; a long one keeps the character busy, its activity saying the save failed), but nothing changes hands and a move does not arrive; the GM is told and narrates what came of it. The separate `save` tool remains for rolling by hand before deciding. Store numbers for player/developer display, textual outcome for agents. Initiative uses the declared individual DEX-based ordering, whose exact roll/ranking needs clarification below. |
| Attack/retreat/damage | GM approval supplies Cairn weakness/advantage flags and applicable modifiers. Rust owns weapon/armor calculations, damage rolls, HP then STR changes, critical damage/scars and death, returning the actual result to the GM and damaged character. Each approved attack resolves separately and immediately, including when several characters attack the same target; damage is not combined across attackers. The GM narrates without exposing numbers to bystanders; it does not choose or apply attack damage through TakeDamage or field edits. Retreat needs DEX and a valid destination. Environmental harm remains the separate GM TakeDamage operation with its declared roll/save and a named attribute, usually STR. It reduces the current attribute directly, bypassing HP, whether or not a fight is happening. A required `armor_applies` flag records the GM's judgment under Cairn's rule: armor protects only when applicable to the hazard (a shield does not protect against noxious gas). Rust subtracts applicable armor once from the unreduced roll, flooring at zero, before reducing the attribute. |
| UpdateActivityCheckTime | An approval of anything that takes more than a short turn may give `check_after` (`approve_action` and `approve_move`, optional): the seconds after it begins at which the GM is asked about it, because the GM runs no inference while an activity runs; another group may lie on a move's path. A value that is not after the beginning and before the end is rejected with the reason. At that time the world worker runs a GM turn on the character's interaction group, as it does for an activity's end; the scene still shows the character as it was when the activity began, so the GM says how far a move got with `update_position`, may regroup characters (`split_group`, `move_to_group`: a group changes only when a move is over, so not when a long move is approved), replace the activity or narrate, and sets the next check with this tool (`check_after`, seconds from the activity's start, after the check just made and before its end), or lets the activity run to its end. A check is consumed before its turn, so a failure cannot replay it. |
| RecoverDamage | During resolution of a rest or treatment activity, the GM names the beneficiary, HP or STR/DEX/WIL, recovery amount and source action. Rust restores the current value up to its recorded maximum, enforces deprivation and the applicable recovery restrictions, and records the actual change once. Starting rest grants no recovery in advance; interrupted treatment uses the same GM decision on full, partial or absent activity effects. Recovery does not by itself increase maxima, remove lasting injuries or revive a dead character. |
| MoraleCheck | GM requests checks for characters under Cairn's morale rules. Rust rolls WIL for NPCs and records results in their histories and the GM's. Failed NPCs receive the declared flee instruction before their next turn, as an internal instruction rather than a perceived event. PCs receive no roll or effect. Keep NPC-only handling in code rather than adding a GM-facing instruction about the exception. |
| EndTurn | At the timestamp of the character's short turn, raise every short resource's ready time to at least that timestamp plus ten seconds. Unused resources cannot grant another turn at the same time. This is a character tool, distinct from ending an LLM chat-turn or GM narration. |
| Wait | The character gives a description and a number of seconds over ten; once the GM approves it the character is busy for that long from its own time, and the GM narrates what happened when it ends. Ten seconds is EndTurn. |
| ReplaceActivity | GM replaces the named character's long activity, including imposed activities such as unconsciousness. An idle character starts it at once. If the character has a current activity the replacement is queued in a single slot (a later replacement overwrites it) and the tool result says so. A busy character's own approved action does the same without the tool: a long one is the queued replacement and a short one (or one with none) only cuts the activity short; asking the GM costs nothing and cuts nothing. The cut is at the group's time, the earliest wake-up of the character's other group members within the span since the activity was last looked at (its end if none is earlier), so the GM is told when the activity began, was planned to end and was cut short, and judges how much was done; the replacement begins at the cut. Once the GM turn ends, two further GM turns run in the world worker: one asks for the result of the interrupted activity (fully, partially or not at all; replacement is not completion; a result may be tool calls such as healing, and the GM has every tool in every turn), then the replacement becomes current and another narrates it beginning. The GM never resolves the old activity and replaces it in one turn, so no agent runs twice inside one chat turn. |
| AddEffect/RemoveEffect | Store multiple generic character effects alongside the current activity. Each has an explicit identity, source, GM-facing description and game-time deadline. An indefinite version remains open to exploration for effects requiring explicit treatment or removal. A deadline requests GM resolution with the effect and current situation; it does not silently delete the effect. The GM interprets the effect and applies consequences through tools, resolving/removing/replacing it by reference. Preserve recorded evidence and apply each resolution once through ordinary recorded GM execution. Scars and critical injuries use these same effects; no separate scar or critical-injury state machine or executable text language is implied. |
| SpawnItem/SpawnNPC | GM submits a typed proposal to Storyteller; its approval creates the object through the same validated constructors and records the source. |
| Edit notes | Whole-value and exact-text edits on authorized object fields/note values; Storyteller reads its own notes, GM reads authorized notes from both roles but edits only GM notes. |

The `move`, `look`, `investigate`, `open` and `gesture` actions are offered through one
`attempt` tool. `attempt` is not an action: it is a placeholder that carries them. Its
`kind` names the action, `description` says what the character does, and the tool's own
description only points to its kinds. Where the game saves a submitted action, a call of
`attempt` becomes the action its `kind` names, with the remaining arguments, so the GM's
request, approval, timing and everything after see `move`, `look` and so on, and never
`attempt`. The model's recorded call stays as it made it. One tool keeps the model-facing
definitions small (four near-identical definitions were 44% of a player agent's tool
text), and `move` belongs in it because it takes the same arguments: offered as a
separate tool, models often chose `attempt` for a climb and wrote `kind: "move"`. The
alternatives were a separate `move` tool (that failure), one tool per action (more tool
text), and keeping `attempt` as the saved action with every later step reading its `kind`
(the same question asked in several places). Shared submission, authorization and
arbitration do not imply identical fictional effects or separate executors.
Asking the GM is its own `ask_gm(question)` tool
(user_declarations.md: AskGM): it consumes no time, so it is never given a duration
or an activity, and a busy character may still ask. Spoken questions to characters
still use Speak. An ask is judged in a request of its own that offers the GM only
`answer` (delivered to the asker alone, and it approves the ask) and `reject_action`
(its reason is delivered to the asker alone); the GM's other decisions and narration
are not offered, so an ask cannot be approved and narrated to the interaction group.
Existing action rules and world-state operations determine what can actually happen;
a new tool name does not itself implement missing mechanics.

Likewise expose take, give, drop and place as one `transfer` tool: a `kind`, the
`item`, `to` (the receiving character for give, where within the location for
place; unused for take and drop) and `committed`. Approval goes through the same
GM approval and intervention path as take; the new location description for a drop
or place travels with its own approval tool, as the audience for speech does with
`approve_speech`: options that apply to one kind of action are not optional
arguments of the general approval (experiments/0008-attempt-misuse.md).
The receiver's agreement is not a protocol: the request is intervenable like any
tentative or committed action, and a clear refusal from the receiver makes the GM
reject it.

## Character effects

A character's effects are independent of its one current activity and may coexist
with one another. Timed effects use the same character-derived game time and due
work as activities, then invoke the GM to resolve what happens. An indefinite
version may be useful for effects that last until treatment or another explicit
condition resolves them. Keep this exploratory as the user requested; determine
its representation from the actual scar/treatment cases instead of treating it
as another user decision blocking implementation. Supply active effects in current GM context;
their descriptions guide GM judgment rather than being parsed as executable rules.
Resolution uses ordinary authorized tools for consequences, including stat
recovery and the existing death/replacement flow. A failed inference must not
silently remove an effect or automatically replay uncertain consequences.

For example, a critical injury can say the character dies in one hour without
aid; treatment lets the GM remove or replace that effect before its deadline.
A scar can record the injury and Cairn's condition for recovery or a later stat
benefit, remaining until resolved. Rust owns the triggering combat calculations,
scar-table selection and required rolls; these facts feed the generic effect
and GM context. GM judgment of recovery or NPC survival does not reroll or
manually reapply the original attack damage.

TODO from the user's proposal: consider moving unconsciousness from the single
activity into effects. The user said this might move, rather than selecting that
change outright. Preserve interruption of any incompatible activity and the
GM's judgment of capability whichever representation is selected.

Authority: user_declarations.md's updated AddEffect/RemoveEffect and the user's
[generic-effects clarification](user_exerpts.md#2026-11-21-generic-character-effects-resolved-by-the-gm).
Timed effects now receive GM resolution before removal. Indefinite effects remain
an exploratory extension in the declaration; that wording needs no further user
clarification. Agents must not edit user_declarations.md.

## Unified game time and activities

Dialogue initiation as a short resource is shelved until the user decides how an
initiating speech differs from speech given in response to something observed;
everything below about it waits for that.

Authority: Game turns and time, Character game objects, Move/CombatMove, Wait,
EndTurn, Attack, ReplaceActivity and AddEffect/RemoveEffect. These rules govern
players and NPCs through the same action admission. There is no combat-mode
boundary, moved/acted flag reset or authoritative global world clock. The word
"short turn" below denotes the declared ten-second action opportunity, not an
LLM chat-turn.

Each character owns its current long activity, when present, and its end time,
plus next-ready times for short movement, action and dialogue-initiation
resources. Short actions take effect immediately in tool-call order; those
sharing a short turn do not each add another ten seconds. Rust checks readiness
before action submission and again before application. Using a resource consumes
its allowance; EndTurn also advances unused resources as specified above. Neither
a response opportunity, Interrupt/Never mind, nor starting/replacing a long
activity resets those timestamps. The scheduler derives due work from character
activity ends and resource availability, reusing existing world execution rather
than adding a separate combat scheduler. There is no "now": a
character's time when it starts an action is its own implicit time, and everything
time-dependent (EndTurn's ten seconds, effect deadlines, activity ends, daylight) is
compared with that character's time. Actions advance the character times;
the GM assigns durations and resolves effects, not clock advances. Generally
offer the oldest eligible ready time within each interaction group the next action
opportunity, keeping characters together. Next idle time is the earliest ready
time after current actions complete. An active long activity does not become idle
merely because a short resource is unused. The calculation must still admit responses and
voluntary stopping before completion: a response or stop request to a perceived event
is offered when the event is delivered, outside the ready-time ordering, and uses no
resource. What the character then chooses, speech or an action, is admitted like any other.

Long activities begin observably on approval, with GM-assigned duration greater
than the short interval. They are intentions, not pre-applied completed outcomes.
At completion or interruption, GM resolves actual full, partial or absent effects
from the activity and elapsed time. Store enough timing/source information to
present that situation accurately. When all interaction group members share an identical
activity and end time, the GM resolves their effects together. A long-activity
start returns a started result;
it does not hold an unresolved model tool call or an active GM agent turn for
the duration. Later resolution uses the explicit activity identity and ordinary
recorded GM execution, with no agent re-entry or automatic replay of earlier tools.

Perceived events offer the existing player/NPC response opportunity without
automatically ending the activity. DoNothing or a compatible response leaves it
running and the character may choose to stop instead. Performing an incompatible
action, voluntary abandonment or circumstances making continuation impossible
interrupts it. GM can impose a replacement such
as unconsciousness. Responses still obey resource readiness and character
capability: being invited to respond is not permission for another attack.
Dialogue initiation is an action with a short resource cost; responding in
conversation is not itself another action. Discussing or promising an action does not
perform it or replace the current activity. Combat moves, combat actions and
dialogue initiation interrupt the actor's long activity as declared; the
recipient's response does not itself interrupt theirs. Compatibility with an activity
is the GM's case-by-case judgment, not a fixed speech/activity classification that
must be designed first. This timing mechanism does not promise conversations
terminate.

On first entering short-action ordering, interaction group members receive individual
DEX-based initiative rather than side initiative. Rust controls eligibility;
GM resolves fictional capability and action effects. (The user declared only that a
player's send button "could" be greyed out until they can take a turn; nothing else is
published to the UI.)
Human decisions blocking progress use the configured response deadline and AFK
policy in Player replies and coordinated travel. Skipping a short turn applies
EndTurn's resource update; it does not advance game time by the wall-clock wait.
Game-time scheduling, inference budgets and human-response wall-clock deadlines
are separate concerns. Natural changes such as dusk use the same GM perception
delivery as other observable events, including NPC recipients.

### Remaining timing implementation design

- Implement the declared per interaction group next-idle calculation, specifying initial
  state and admission of a response before the activity ends. A player must also
  be able to request abandoning an activity without a new perceived event; select an explicit input
  route before disabling ordinary action input while busy. Making that request
  does not itself reset resources or cancel work already executing. No independent
  maximum-character-time world clock is authorized. Confirm time granularity/rounding and deterministic
  ordering when completion, effect resolution and an action share a timestamp.
- Time is whole seconds. Time zero is midnight; characters need not start at zero
  (the Storyteller sets a character's starting time only when the character is alone
  in its group; a character joining a group is synced to the earliest character time in
  that existing group, even if that moves it backwards. If the character is busy, it
  carries its remaining activity time over: its activity ends at the group's earliest
  time plus the time it had remaining before joining. A starting policy to revise after playtesting). Daylight is derived from
  the character's own time of day.
- Within a group the lowest ready time acts first. Equal ready times are ordered by
  initiative, highest roll first, then by character ID. Activity ends and effect
  expiries at that same time resolve before any action at it, so the GM sees the
  resolved state first. Initiative is nullable. It is reset to null when the character
  starts a long non-combat action. Whenever the order of characters is ambiguous
  (equal ready times) and a character's initiative is null, the code rolls it
  implicitly (DEX roll in Rust, never an LLM tool call) and keeps it until the next reset.
- Implement GM-assigned duration/action costs for generic attempts through the
  shared activity/resource path; a fixed classification of every request is not
  a prerequisite. Preserve response opportunities and the initiation/response distinction.
- Use explicit-duration Wait. Catch-up waiting is an optional future default.
- Travel approval starts an activity; GroupTravel performs the transition after
  its end time. Reuse this lifecycle when implementing travel.

Independent interaction group drift by hours and jumps on merge remain exploratory. Cross-interaction group
travel must define causal ordering and handle outstanding activities/effects;
do not silently complete them by changing a clock. NPC interaction groups use the same
derived-time action opportunities. Out-of-turn action
queues, a combat-length Delay tool and new background simulation loops are not
part of this design. See [the timing plan](plans/unified-game-time.md).

Bounded parallel player actions are a later extension of this same timing path,
scheduled near the end of todo.md at the user's request. One turn ahead is a
proposed bound, not a selected policy. Sequential eligibility supplies the first
implementation; it retains each character's independent short-action resources.
See [the parallel-player plan](plans/parallel-player-actions.md).

## Character perceptions and NPC responses

Authority: Observed Events, NPC Interaction, Say/Whisper, GM InterventionCheck, World game page,
Developer view and [the turn/pause clarifications](user_exerpts.md#2026-10-20-npc-speech-interruption-and-game-turn-allowance).

The complete interaction flow is: something happens, characters perceive it
through messages in their histories, they may respond, and selected responses
use ordinary character actions which can produce further perceptions. One
delivery and response mechanism serves this flow regardless of the originating
action or content kind. Speech, exploration and future combat plug into it;
they do not define separate observation or response systems.

The message delivered to a character's history is its observation. Delivery
records that message and the pending NPC response work together. The world
worker advances the pending work; it does not rescan old messages to discover
observations. Perceptions offer recipients an opportunity to respond, except
that a character's own action does not invite its own response. This applies
across action kinds, not just speech. No tool-name whitelist or narration
blacklist controls eligibility. A Look
description and narration following a character's speech are perceptions too.
Whether an NPC responds or chooses DoNothing is the NPC's decision, not a
delivery filter used to compensate for model chatter. Internal instructions,
tool receipts, summaries and inference bookkeeping are not perceptions.
Humans receive perceptions through the same history path and respond through
the browser; Interrupt provides time to type without cancelling running work.
InterventionCheck collects bounded intentions before an original action is
resolved; responses to its completed outcome follow this same delivery path.

Use interaction group-local defaults with GM
perception overrides. Preserve speech's offline-PC hearing and narration's
connected-PC audience rule; NPCs receive both when eligible. Each delivered
entry references shared content and retains its true provenance. Speech stays
verbatim with structured attribution. Outcomes may use GM narration or expose
appropriate action results directly, including future combat mechanics and dice
rolls, through this same delivery path. Do not add a generated action sentence
beside narration that already communicates the outcome. Narration need not describe exactly
one action.
Content-specific metadata stays with the content it describes. The GM's optional
prefix is a speech detail, retained with speech metadata and rendered consistently
in model context, live chat, reload and inspection. Shared delivery and response
scheduling do not require every action to support a prefix. Other action kinds
gain such metadata only for a demonstrated requirement, not by inheriting speech
fields. Historical prefixes and rendering remain reproducible.

The GM retains the ordinary tool/result agent loop and ends its turn with one
narration tool call, which is terminal: no explicit end tool and no closing
inference. Resolve required action decisions and read their results before
narrating. Narration delivery does not itself approve an action.

There are four narration tools, of which the GM picks exactly one:

- `narrate_group`: one text for the authorized interaction group's normal
  audience, optionally excluding character IDs; the standard case omits them.
- `narrate_actor_and_others`: one text exclusively for the acting character of
  the current request and one for the rest of the normal audience, optionally
  excluding character IDs.
- `narrate_characters`: one text plus a required, explicit list of character IDs.
- `narrate_nothing`: the GM judges the outcome already conveyed, such as
  speech delivered verbatim, so it has nothing to add.

An answer never carries more than two texts. Audience-specific arguments exist
only on the tool that needs them, not as optional overrides on a common default.
Interaction group narration follows the existing NPC/connected-PC recipient policy, not a
global broadcast. Exclusions can only subtract from that audience, and every
one is validated within the authorized interaction group. For a detailed actor description
and a brief account for the rest, use `narrate_actor_and_others` and exclude
anyone who cannot perceive the observable behaviour. Without an explicit
exclusion, `narrate_group` includes the actor. The actor is the character whose action or arrival the request describes: the
requester of a presented action, including NPC and reaction actors, or the
character entering a scene. The actor tool is offered only when there is one
and the context states that binding; a request that names none, such as
scene-setting, has only the interaction group and addressed tools.

The initial scene is narrated to the interaction group before any player is in it, so NPCs
hold it in their histories. A player character joining the interaction group is then
narrated with the actor tool: the entering character receives the scene and the
others a brief arrival. A new character's player agent asks the player what to
do after that narration. Whether scene narration with no player present should
offer NPCs a response opportunity is undecided and not specially handled.

Validate the call, action-resolution requirements and all audience references
before delivering any text. Record actual recipients and content in one delivery
transaction, with pending NPC work, then publish notifications. An invalid narration
(malformed, foreign recipients, narrating before its action is resolved,
followed by other calls, after a rejected call, or repeated) is a rejected tool call: the GM receives the error
as the result and runs again, and a plain-text answer receives an instruction
saying to narrate with one of the tools. Nothing is delivered for the invalid
attempt, and previously committed actions remain committed. A live game may
recover from this rarely, but it is an error and not normal: it is logged,
flagged in Developer Mode, and fails real-model tests. Retain the original response in
GM history and use the same shared delivery path for all four tools. Verbatim
speech delivery remains separate from GM narration.
Observer messages describe what observers perceive, not private results returned
to the actor. An outcome already conveyed elsewhere need not produce further narration.

The global shared-detail setting defaults on, as declared. The GM is not told
about it and its narrate tools work as described either way. Delivery applies
it: when a player character perceives a narration that is not addressed to
chosen characters, every player character who perceives it is shown that same
account. Narrate_characters is private and never shared; NPCs keep what they
were given, and exclusions still apply.
NPC knowledge remains limited to their own delivered perceptions. Schema/context
changes require the prompt-standards review and real-chat verification.

Response eligibility follows the messages actually received, not a speech-only
audience query or a general history dirty flag. Store the source message IDs with
pending decisions; a later interaction group change cannot rewrite who perceived the source.
Link response chat turns to those messages and their originating actions or
inferences, retaining direct proposal-tool links for selected action execution.
Each NPC decision's sources are its own received messages, not every source
received by any NPC in the interaction group. Coalescing work does not merge audiences.
Delivery and registration of responses commit together before notification;
generated narration is delivered in its own transaction after generation, without
holding an action transaction across inference. Forward migrations preserve
historical attribution and request reconstruction. Do not force speech fields
onto all action kinds or introduce a new observation table per kind.
Pending automatic responses become eligible only after the enclosing originating
chat-turn completes successfully and its agent call stack unwinds. This follows
[Observed Events](user_declarations.md#observed-events) and the scheduling example
in [NPC Interaction](user_declarations.md#npc-interaction). For narration inside a
player action, the GM's terminal narration ends the child GM call; the player
agent can still continue after that narration is delivered. It is completion of
the enclosing player turn, not merely that GM call, that admits automatic NPC responses.
Standalone presence work has its own originating turn. InterventionCheck's
explicit child decisions are different: they run inside the turn to help resolve
its action, not as automatic follow-up discussion.

Changing the source from speech to narration does not reset its causal budget.
A failed originating turn retains committed messages/actions but stops its pending
automatic follow-ups under the existing chat turn/discussion failure handling.
This applies the declared error propagation and the user's
[no-continuation/history clarification](user_exerpts.md#2026-10-20-failure-results-in-history);
it adds no rollback, new error subsystem or per-recipient failure notification.
The error remains visible through the ordinary player/developer paths, and a new
player input can start a subsequent turn. Resolve readiness through message/action
provenance, without a speech-only dependency or re-entering an active agent.

Speech is a completed game event, not a call awaiting an answer. GM arbitration
can determine whether the speaker can speak and override hearers; the character
agent owns the expressive text, including phrasing and descriptions of its own
delivery. Store and show that text unchanged: readers do not manufacture a
"Name says" sentence, strip style or infer identity from text. Speaker identity,
intent and hearers remain structured metadata; who is addressed is in the text. The GM's optional
prefix supplies circumstances of hearing rather than replacing the character's
style. Naming a character in the words does not make Say private. Whisper supplies
explicit targets; hearing overrides must stay within
the authorized scene; a character cannot be both included and excluded.
Snapshot hearers at commitment, retaining speaker identity and one original
content reference in their histories. All interaction group characters hear ordinary Say,
including PCs whose browser is disconnected. Presence narration retains its
separate connected-PC audience rule. Only actual hearers receive private speech.
Use the committed action result as the shared speech body, with explicit speech
metadata and frozen names for reproducible inspection. Delivery, reload,
context reconstruction and inspection use the same stored expressive text.
Speaker metadata remains available to model context and inspection without a
fixed prose wrapper. New speech uses typed message content containing the authored
text and its recorded attribution/hearing metadata. The backend serializes that
content as JSON in a user-role model message; chat renders the authored prose and
GM prefix, retaining identity as metadata. Legacy speech retains its original
text rendering and request reconstruction. Audience overrides select characters
in the current interaction group; cross interaction group direct interaction uses the existing merge
operation first.

Once the caller's chat-turn has unwound, hearing NPCs other than the speaker get
response opportunities. Their character facts and heard history supply context;
GM/Storyteller-only notes remain private. NPCs call do_nothing or an offered
character action with eagerness. During collection the call records intent, not an
action. Eagerness is an integer 1–3: low, moderate or strong desire to act now.
Select the highest eagerness; speech-only highest ties may all speak, and any
other tie is broken at random. Their words
were composed against the same history, without hearing one another's replies.
The GM approves/rejects each action separately in any order, through ordinary
approval tools. Finish the selected set before collecting follow-up responses; an earlier
selected utterance does not by itself invalidate its peers. The GM may describe
overlap through each utterance's prefix, only to its actual hearers. Otherwise
choose one tied proposal randomly and record the selection.
Unselected proposals are superseded, not failed or executed tools. After a
committed event, NPCs reconsider against the new history instead of executing
stale responses. All-DoNothing consumes the pending sources; unchanged history does not trigger
another check. Recheck actor eligibility, hearers and interaction group membership before
executing any selected action through the ordinary shared character action path.
Collect each NPC decision with one recorded inference and exactly one terminal
do_nothing or real character-action tool call, using the same action schema and
validation as players plus eagerness. Invalid output fails visibly without an
automatic correction loop. There is no separate propose_action interface.
Player authorization stays at the browser boundary; a
private resolved character actor lets PC and selected NPC requests share action
admission without pretending NPCs are players.

After the originating stack unwinds, each selected utterance uses a fresh GM
agent turn and ordinary approve_action/reject_action for its presented action ID.
Each approval commits its own utterance and hearing adjustments independently;
a later rejection or failure does not undo earlier speech. Yield to the world
worker between utterances; NPC response collection waits until the selected set
finishes, but human input can supersede stale remaining intentions. There is no
batch approval tool or all-or-nothing multi-utterance transaction. Repeated resolution
returns that action's recorded outcome without another delivery. GM approval is
mandatory: speaking ability and hearers remain GM decisions. Prefixes and any
additional narration have explicit per-utterance audiences. Narration tool calls
deliver each text only to its validated recipients; information from several whispers
must not be broadcast to their union of hearers.
The GM narrates consequences while NPC agents supply their own dialogue.

Keep pending NPC responses in the existing world event loop. Saved work
records its source messages, interaction group/history cut, phase, candidate
inference references and selected proposal references. Advance finite steps and
yield to player input between them; do not await the whole discussion inside
Say, an NPC action or the originating world event. A related follow-up is a new
chat-turn linked to the triggering Say/InterventionCheck and proposal execution.
Retain these causal links in Developer Mode, distinct from nested call stacks.
Use an explicit interaction group scene revision for stale-work detection; actual committed
fiction/state changes advance it, inference/proposal bookkeeping does not.
Record response progress in SQLite and wake the worker through its existing
notification mechanism. Do not enqueue work into the worker's own bounded
channel. Foreground events take priority between finite NPC steps.
The causal discussion shares the existing inference/tool budget across follow-ups;
exhaustion is a visible failure, not a fresh budget or a silent dropped response.
During graceful shutdown finish the active NPC step, save its progress and
shared budget, then stop before starting another. Clean restart resumes waiting
work from that boundary. A crash during a step fails its causal discussion
visibly, retaining committed speech/actions and closing outstanding tool history
through shared crash cleanup. Completed steps are not regenerated. There is no
saved agent call stack or per-inference durable budget system.

| Approach | Benefit | Cost / decision |
| --- | --- | --- |
| Nested NPC calls inside Say | Uses the immediate call stack | Re-enters active agents and holds actions open; reject. |
| Pending NPC responses in the world loop | Supports eagerness, stale-proposal cancellation, player input and restart between saved steps | Persist response progress and causal links; selected. |
| New generic workflow engine | Could schedule arbitrary future jobs | Adds an unneeded framework alongside the world loop; reject. |

Interrupt raises the player's hand, as in a meeting: they want the next opening
to speak and keep the hand up until they send a message or say Never mind. While
any hand is raised in an interaction group, no NPC step starts there; a step already running
finishes and nothing is cancelled, so humans, other interaction groups and every action keep
working. A hand is the player's own state, kept in memory by the world. It comes
down when its player sends, says Never mind or disconnects; another player's
message leaves it up, so the player can finish typing. Never mind does nothing,
and is not shown, without a raised hand. Interrupt and Never mind run no
inference and never reset or grant game-turn allowance. Queue the message first,
then lower the sender's hand, so NPC work cannot overtake the input.

InterventionCheck collects reaction intentions before an action resolves. NPC
decision calls do not invoke the already-active GM. The GM may approve a proposed
reaction directly, receive its actual result, then decide the original action.
Record these intentions through existing child agent turns and pending actions
inside the current turn, not scheduled follow-up responses. Only subsequent dialogue
uses the world worker's pending NPC responses after the original stack unwinds.
Nested decisions use the same originating-turn budget, including a decision that
fails to parse, as required by the user's
[recursive-inference safety bounds](user_exerpts.md#safety-bounds-on-the-agent-loop).
An NPC single-decision protocol failure propagates with its InterventionCheck
context and ends that turn. Previously committed effects are the actual approved
state changes and delivered messages, not mere approvals of unexecuted proposals.
They may come from an earlier action in the enclosing player turn or an earlier
approved reaction. A GM call still collecting interventions has not yet delivered
its final narration. Ordinary GM tool-argument rejection retains its separately
specified error-result handling; it is not this NPC protocol-failure case.
This uses the existing action/roll operations, not a ConditionalApprove tool,
general dependency engine or dynamically generated rule language. Actions that
can be tentative carry committed intent (Take, Give, Drop and Place, default false): false
means willing to wait for an objection; true means proceeding despite objections,
not guaranteed success or permission to bypass physical opposition or turn rules.
The GM gets this intent in the action request. A prisoner's warning can stop a
tentative Take, but cannot repeatedly veto a committed retry. A shopkeeper may
still physically prevent either attempt using implemented checks/combat rules.

Do not ask an agent already active in the call stack for another inference.
Use its already-recorded intent, or resolve the current call before further
dialogue. Once the bounded reaction/original-action decision finishes, ordinary
conversation runs through scheduled follow-up turns. An idle
human's default non-intervention is not consent to a travel request
that explicitly requires an answer; those requests use the separate protocol
below. GM routing, response costs and automatic denial require playtesting.
Actual perceived world events may also create NPC opportunities. Use their
recorded sources and authorized recipients, not a dirty flag on arbitrary chat
writes: tool receipts, inference records and private GM notes are not new
perceptions. Expanded action sets and physical/combat reactions follow the
implemented rules; they are not simulated by speech-only tools.

The [NPC interaction plan](plans/archive/npc-interaction.md#design-choices) compares the
alternatives and specifies schema, transaction boundaries, raised hands,
recovery and complete implementation slices. Full combat remains a separate
rules increment; scheduling controls confer no action allowance.

## Player replies and coordinated travel

Authority: InterventionCheck, Travel and Agent syntax's recursion tree. Item
transfers have no reply protocol of their own; a player who may object to one is
asked through InterventionCheck.

Wording: a call waiting for a human is not "paused". The game does not run in
the background, so nothing continues or counts down by itself. A waiting call is
only stored state plus a stored deadline. Either the server stays up and wakes at
the deadline, or the deadline is a persisted wake-up that chooses a default
response, so a crash while waiting loses nothing: on restart the overdue replies
are answered with their defaults first. Use the persisted form, with the same
earliest-deadline wake mechanism connection presence already uses; no timer map.

The general rule (user_declarations.md, "Players are expected to respond in a
timely manner"): whenever the game cannot progress because of a player, meaning
the player is on the critical path and not merely able to type in their chat box,
a deadline starts for that player. Inaction otherwise has no consequence. When it
passes, the applicable idle response is applied for them: do_nothing for an
intervention, and the idle response named where each other kind of reply is
defined. Several players blocked at once each have their own deadline.

The deadline comes from the required game setting `player_response_timeout`
(`[game]` in default.toml, seconds, initially 300). It has no code default: a
missing value is a startup error, so the value is always a deliberate choice.

A player who lets 3 deadlines in a row pass without responding between them is
treated as away: their connection ends with a message on the WorldDetail page
saying they were disconnected for being AFK, and the usual departure handling
follows. Any response from the player resets the count. Count per membership,
stored so a restart keeps it.

A character whose player has timed out or is away does nothing and skips its
short turns through EndTurn, without resetting its ready times. For travel it goes with
a strict majority of the party, and otherwise, including a tie, stays where it is.

A reply that needs a human persists
`pending_reply(action_id, character_id, deadline, status, response)`; its
deadline and intended character are explicit. Nothing is suspended and nothing
is resumed mid-response: the asking agent's turn simply ends with a result saying
who it is waiting for, and the answers later reach it as a new message that starts
a new turn of the same agent on the same pending action. State lives in rows and
agent histories, never in a stored continuation, a serialized future or an
unwound call stack. The world queue is free while players think. Only the
requested character's ordinary input is accepted as a response to that action;
their player agent interprets text and calls the offered tools (stay/join/object
for travel; do_nothing or an action for an intervention) with that explicit
action ID. Other characters may continue legal independent work. A response or a
deadline updates the pending reply; when the last reply of the question settles,
exactly one message carrying all the answers is appended to the asking agent's
history and its turn runs. Restart re-evaluates settled questions and wakes for
outstanding deadlines. Recheck mutable preconditions before acting on an answer.

InterventionCheck asks players as well as NPCs, all at once: the question (what is
about to happen, who is doing it) appears in every selected player's chat and their
deadlines start together, while the NPCs' decisions run in the meantime and are
recorded in any order (they do not depend on each other). Players are never asked
one after another. The GM's next turn starts when every selected character has
answered or timed out, and it receives all the answers together. A timeout is not
an error: the recorded answer is do_nothing, so the original action then goes
ahead unless the GM decides otherwise. A reaction that comes back is handled as
any other (approve it, see its result, then decide the original action). Calls
that follow the check in the same response are not run, and say so in their
result, because the model wrote them before seeing the answers.

Travel takes a Connection ID, validates that one endpoint is the source interaction group's
location, and asks the interaction group's other characters to Follow/stay/object through
the ordinary intervention path. NPCs answer
through their agents; PCs have the configured player response timeout. The proposed
resolution is in Product decisions. Approval starts the interaction group's timed travel
activity; it does not immediately complete the journey or move the interaction group to the
destination. Use the interaction group history operation for the approved travelling/staying
partition. Completion applies the destination and arrival description with the
activity result; interruption records actual progress and resolves the resulting
location/interaction group placement through GM arbitration. Waiting/objections leave the
original location unchanged unless actual movement has been resolved. Interaction group
history follows the travellers without a location GM handoff. Mid-journey placement
and interactions between interaction groups require the timing decisions above; do not
invent intermediate locations merely to fit a timer implementation.

## Storyteller world creation

Authority: Game setting and story narrative, Storyteller initialization output,
Storyteller and Questioner tools, Character creation and World detail page.
World creation stores the optional seed, owner and Storyteller history before
queuing initialization through ordinary world execution. Persist stage/object
progress and references to committed outputs, reusing ordinary recordings and
shutdown/crash handling. A generation failure leaves the world stuck with its
full error inspectable; no automatic replay or user-facing resume feature is
implied. Players can open an initializing world, but character creation, actions
and NPC simulation are blocked. The normal page exposes status/error and the
expandable seed, not the spoiler-bearing summary. Developer Mode exposes world
objects, progress and both roles' recorded interactions.

Questioner first answers supplied meta-questions in one inference, then calls
AskQuestions or WorldSummaryComplete. AskQuestions runs the Storyteller inside the
call and returns the effect as its result: while the summary develops the
Storyteller answers the questions one at a time as text to itself, then writes the
world summary, which is stored and replaces the previous one in the Questioner's
system context, kept up to date; the result is the Storyteller's own very short
note of what it changed. While reviewing objects it changes them and
the result lists what it added, changed and removed. The Questioner continues in
the same turn. WorldSummaryComplete ends the turn. The Storyteller's next round
starts from the seed and current summary without earlier answer transcripts. The
seed and summary are shown with each Storyteller request but are not chat
messages and are read again before every inference, so they are never stale while
tools change the world. The exact request of each inference, with that context
appended to the system message, is shown in the inference view, not in the chat
history. When the Storyteller changes objects for a question the
result also carries its own reply, so a refusal or confusion is visible.
Questioner reviews world artifacts, including that summary and the objects
created so far, not Storyteller's answer history. During conceptual development
the summary supplies the artifact under review; construction review includes
persisted objects. The four declared phases and focused location/NPC development
reuse these roles and bounded context assembly. Questioner is an agent turn role,
not a separate autonomous agent. World creation has no limit on inferences or
time: a step the server was stopped during is not a failure and runs again when
the server starts, and only a step that errors fails the world. The world page
shows, to every member, the current phase, the inferences so far and the objects
made, updated live over a websocket; test runs are given a time limit instead.

Storyteller has Create/Update/Delete tools for Location, Connection, NPC,
ItemType and Item, GroupNPCs and GiveItem (an NPC picks an item up), plus shared
text editing and hierarchical lookup.
Create supplies all initial fields; Update replaces selected fields by object ID.
A tool's inputs never overlap or contradict, so a call with valid fields is
valid: an Item is created lying at a location, and Delete takes only the object. A new NPC starts in an interaction group of its own, named after it, at the location
given when it is created; an NPC has no location of its own. GroupNPCs takes
NPC IDs, a new interaction group name, a location ID and a description of where in the
location they are, which is written to every one of them: it makes the new
interaction group, moves the NPCs into it and flags any interaction group it leaves empty. A refused
call says plainly that nothing was created, changed or deleted.
Return assigned IDs and the committed change; what exists, with counts, is shown to the Storyteller and the Questioner with each request. Reuse constructors,
field access, world-local validation and existing object relationships. Delete
only flags an object as deleted; it never removes records, owned links or history.
Normal discovery, counts, model context, NPC scheduling and action/tool targets
exclude deleted objects. Developer Mode can explicitly include them with their
retained relationships and history. Whether a delete blocks, cascades or leaves
a dependent alone is decided per object type: an Item or Connection is flagged
alone; an ItemType is blocked while active Items use it; an NPC carrying Items is
blocked until they are moved or deleted; a Interaction group is never deleted
directly (no DeleteGroup tool) and is flagged when its last character is removed;
a Location is blocked while Interaction groups are there unless a flag also deletes them, and
its Connections are flagged with it. World validation checks the remaining active
objects.
Create records in dependency order and develop locations/NPCs individually from
their seeds and the world summary. Code drives the stages so that each reply is
short and each object gets a focused request: the locations and their
connections, then NPCs one at a time for as long as the Storyteller says the
world needs more, then the grouping of the NPCs, then the items. Names the
summary marks are only a reminder in each request. NPC private backgrounds guide their own agents;
they are not public descriptions or scripted dialogue. Storyteller notes and the
large editable world summary remain separate from GM notes, which Storyteller
cannot read. Explicitly marked generation mentions supply non-blocking reminders
of uncreated names; they do not force object creation.

The Questioner leads four phases: world summary, core objects, extended summary
and detail objects. It reads created objects one at a time (ReadObject), flags each
reviewed (MarkObjectReviewed) and ends a phase with its completion tool
(WorldSummaryComplete, CoreObjectsCreated, ExtendedWorldSummaryComplete,
DetailObjectsCreated). Only top-level objects are listed with a Reviewed flag; an
NPC's items are read as part of the NPC. Modifying an object, or anything it
contains, resets its Reviewed flag, and CoreObjectsCreated and
DetailObjectsCreated verify every flag. CoreObjectsCreated starts the
extended-summary cycle (canned message to both agents, Questioner-led questions
and review) before ExtendedWorldSummaryComplete prompts detail objects.
DetailObjectsCreated validates connected locations, required
fields/backgrounds/motives, valid item types and holders, and world-local
references, then makes character creation available without starting an
empty-world simulation. There is no BeginWorld tool. Imported scenarios retain
their validated development path.
See [world initialization](plans/storyteller-worlds.md); gameplay support below is
tracked separately in [Storyteller gameplay](plans/storyteller-gameplay.md).

Character background negotiation uses three Storyteller proposals stored as
`background_offer(id, character_id, private_content_ref, public_content_ref)`.
Only the public descriptions go to the player agent. A player choice or
counterproposal calls Storyteller with that offer ID; approval commits the
background and relevant private notes. Creation rolls request Storyteller
approval/modifiers through the same action arbitration path. Encounter guidance
returns composition/equipment proposals before those objects are exposed to
players; observed facts are never silently rewritten. Death/replacement checks
real rules state and Storyteller approval; a replacement creates a fresh PC
and agent_history under the existing membership and enters an interaction group through the
normal join flow. The dead character and history remain inspectable.

After character creation is complete and the player confirms readiness, the
Storyteller chooses the exact entry location and interaction group. The character may join
an existing interaction group or enter alone in a new interaction group. Rust validates and applies that
placement before the destination interaction group's GM narrates the entrance. Reopening an
existing character's browser session does not choose a new entry placement.

## Campaign completion

Authority: End Conditions, Epilogue chat turn, GM UpdateStoryteller/EndWorld and
World detail page. `update_storyteller(summary, referenced_object_ids)` is an
ordinary nested agent turn after consequential events. Typed object trigger
metadata identifies events requiring this update. The Storyteller may call
`end_world(outcome, text)`; Rust also triggers loss when no living PC remains.
The state transition from playing to epilogue happens once with a reference to
the ending narration, delivered to all character histories. NPCs also receive
the declared epilogue notice without proactively taking turns.

In epilogue the tool surface contains conversation and `ready_to_end(text)`;
mutation/travel/combat tools are absent and their server operations reject play
regardless of UI state. Cross-location NPC conversation bypasses travel only in
this phase. `epilogue_choice(character_id PRIMARY KEY, content_ref)` stores each
participating PC's decision; participants are snapshotted when epilogue starts,
so later membership changes cannot silently alter the barrier. Once every
required choice exists, the Storyteller receives them and the ending context in
one final recorded inference. Completion stores its output reference and sets
phase=complete atomically. WorldDetail shows the final account; connected game
pages become read-only and new game entry is refused. Offline/dead participant
handling at this barrier is a Product decision below, not a fabricated timeout.

# Product decisions

The following are concrete proposals pending the user's answers. They are not
implementation instructions until accepted and do not authorize changing
user_declarations.md. All other schema/protocol choices above are implementation
choices derived from the named requirements.

- **Recap:** one recap per character beneath that character on WorldDetail,
  written from its own history after its last connection is absent for 60 seconds.
  The declaration currently says per player despite multiple character agents.
- **Failure context:** full errors remain in the original failed record and
  player/developer display; affected agent turns append one brief factual
  interruption message for the next agent turn, including unresolved tool IDs.
  No model runs in response to the failure. This reconciles Implementation
  Directives / Chat with immediate propagation and the safety bounds.
- **Unified time:** implement the declared activities, short resources and
  EndTurn; resolve the remaining timing/initiative questions under
  [Unified game time and activities](#unified-game-time-and-activities) before
  implementing their dependent behaviour. Combat-mode and lead-window proposals
  do not apply to this model.
- **Travel:** stay splits the party; objection goes to GM arbitration before
  movement. No second initiator confirmation. A PC who has not answered by the
  response deadline, or is away, goes with a strict majority of the party and
  otherwise, including a tie, stays and does nothing (accepted 2026-10-26, see user_exerpts.md); the 60 second
  silent-join proposal is withdrawn.
- **Epilogue barrier:** propose one choice per PC present in the campaign-end
  participant snapshot, including dead PCs. Disconnection does not auto-consent;
  a world stays in epilogue until those players return and answer. Owner override
  would be an additional feature requiring a declaration.

Capacity recovery follows the currently declared shrinking-prefix summary
algorithm. The older tokenizer proposal in user_exerpts.md does not supersede
that declaration; no capacity-algorithm decision is pending in these plans.
