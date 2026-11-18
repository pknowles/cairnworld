# Consistent chat, interaction-group and turn names

Pending implementation and verification. Comes before [Character builder](character-builder.md)
(which removes `character_group`), before Unified game time and before any
parallel inspector implementation. The `character_group` table is renamed here
like everything else (to `character_interaction_group`, column
`interaction_group_id`) until the builder removes it; the builder is written with the
new names. Done so far: the "branch" to "chat" renames (migration 0028) and the code,
database and document renames of "group" to `InteractionGroup` (migration 0029); the
model-facing names (tool names, argument names, scenario keys, the `group` object kind,
strings) are pinned to their old spelling until step 3. The turn names are done too
(migration 0030: `sequence` to `chat_turn`, `invocation` to `agent_turn`, the `RootTurn` guard
to `ChatTurn`, the store's `Sequence` row to `ChatTurnRecord`, `agent::Turn` to `AgentTurn`);
routes, HTML attribute names, UI text and developer error messages still say "sequence" and
"invocation" and are renamed with the other strings. The remaining type and file renames are
done as well (migration 0031: `Settled`, `RecipeCompletion`, `Segment` and "recipe", `NpcStep`,
`Change`/`Changed`, `Advance`, `TopologyChange`, `prompts::Shared`, `game/object_tools.rs`,
`store/interaction_group.rs`, a chat's `sources`); `store/npc.rs` is not renamed until the
user approves the name. Also precedes
[Typed object operations](typed-object-operations.md) (which builds on these names).

## Goal and authority

The coding standards: "Name the object after the data it holds", and name functions after what
they do. The user (2026-11-16): "better to rename earlier than later. every time someone looks at
the code they pay the cost of decyphering idiocy." Names here either come from the user's
declarations or describe the data. Rows marked **new** have not been approved by the user yet;
the others were discussed ([user_exerpts.md, 2026-11-16](../user_exerpts.md)).

The rename that matters most is "group". The user's declaration note: "the term 'group' confuses
agents as they expect it implies a faction when it is actually interacting characters"
([user_declarations.md:465](../user_declarations.md#L465)).
In the declarations, a group is the characters who can interact. Its location only forces them into
one coarse Location; each character's position text is where it is. Its travel connection is the
connection a Travel action will cross when it completes. Nobody is ever in a connection.

The user's 2026-11-17 choice is `InteractionGroup`, replacing the earlier
`InteractingCharacters` proposal. Use `interaction_group` for the table/module
and `interaction_group_id` for references. This names characters who can
currently interact; it does not require them to be actively interacting.
Model-facing wording is chosen separately from code names, as the user requested;
the tool layer keeps the two consistent in meaning.

The user's 2026-11-17 instruction also requires consolidating chat names so the
old "branch" terminology cannot leak into new work. A chat is one agent's stored
conversation. A source chat is an earlier chat whose history it continues through
a recorded position. The graph displays these chats and source connections;
there is no separate gameplay branch object. The mappings below are the single
rename specification for this plan and the independent inspector plan.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Renames

| Now | New | What it is |
|---|---|---|
| `Group`, table `"group"`, `group_id` columns | `InteractionGroup`, `interaction_group`, `interaction_group_id` | The characters who can interact, their shared chat, and the coarse location that bounds them |
| `character.group_id` (from the character builder plan), `character_group.description` | `character.interaction_group_id`, `character.position` | Which set a character is in, and where it is |
| table `history_branch` | `chat` | An existing agent's conversation; preserve its IDs, ownership and entries |
| table `history_parent`, `parent_branch_id` | `chat_source`, `source_chat_id` | A chat's ordered immutable reference to a source chat through `through_position`; primary key `(chat_id, ordinal)` |
| `branch_id`, `head_branch_id`, `next_branch_id` and other chat-ID fields | `chat_id`, `head_chat_id`, `next_chat_id` and corresponding `*_chat_id` names | The same existing chat IDs in every table, Rust field/method, JSON response, stored range, cursor and query |
| `AgentBranch`, `agent_branch`, chat-valued `branch`/`branches` variables | `AgentChat`, `agent_chat`, `chat`/`chats` | The resolved world, agent and chat ownership; preserve its validation |
| `BranchNode`, `BranchParent`, `BranchGroup`, `BranchSection` | `ChatNode`, `ChatSource`, `InteractionGroupLabel`, `ChatSection` where retained | Existing inspection records; a `ChatSource` identifies `source_chat_id`. Remove records made obsolete by the graph replacement rather than creating another set of wrappers |
| `InteractingCharactersLabel` (introduced by the completed chat rename) | `InteractionGroupLabel` | The same inspection label; consolidate the existing type rather than adding a second one |
| `gm_branch_graph`, inspection `/branches` route, `branch` URL parameter | `gm_chat_graph`, `/chats`, `chat` | Existing chat inspection API and deep links; the inspector implementation extends these names |
| `joined_branches`, `deferred_branches`, `wait_for_branch` | `joined_chats`, `deferred_chats`, `wait_for_chat` | Existing source-chat iteration, pending compaction and per-chat waiting |
| `merge_branch_messages` | `merge_chat_messages` | The same merge-source compaction threshold, including settings, configuration, errors and docs |
| `store/topology.rs`, `TopologyChange(s)` | `store/interaction_group.rs`, `MembershipChange(s)` | Characters leaving and joining interaction groups |
| Rust `split_group`, `move_to_group` and related group operations | `split_interaction_group`, `move_to_interaction_group` and matching `interaction_group` names | Existing operations; choose the model-facing names and descriptions separately in step 3 |
| `group_npcs` (Rust and tool) | `within_interaction_range` (the user's choice, 2026-11-16) | Model-facing. Rejected by the user: `make_npcs_interact` (implies they are interacting), `place_npcs_together` (sounds like it moves them), `let_npcs_interact` (could be used to try to prevent interaction), `put_npcs_in_earshot` |
| `game/root_turn.rs`, `RootTurn`, `begin_root_turn`, `finish_root_turn` | `game/chat_turn.rs`, `ChatTurn`, `begin_chat_turn`, `finish_chat_turn` | The declared "chat-turn": everything one event triggers, across all agents |
| table `sequence`, `sequence_id`, `Sequence*` types | `chat_turn`, `chat_turn_id`, `ChatTurn*` | The record of a chat-turn |
| `agent::Turn` | `AgentTurn` | One agent's turn: inferences and tool calls until it stops calling tools |
| table `invocation`, `invocation_id` | `agent_turn`, `agent_turn_id` | The record of an agent turn |
| `Settled` | `FinalResponse` | The response that ended an agent turn |
| `RecipeCompletion` | `StoredRequest` | Everything needed to send and record one inference |
| `Segment`, "recipe" in design.md and comments | `PromptPart`, "prompt parts" | A stored piece of a model's input |
| `NpcStep` | `NpcResponseStep` | One step of collecting NPC responses |
| `store/npc.rs` | **new**: `store/npc_responses.rs` | It holds NPC response collection; `store/npc.rs` becomes the NPC object module in the typed-operations plan |
| `Change`, `Changed` (store/editing.rs) | `ObjectChange`, `ChangedObject` | A tool call's create, update or delete of a world object, and its result. Typed object operations removes both later; until then they get a specific name |
| `Advance` | `FinishedStep` | What a finished world-creation step produced |
| `prompts::Shared` with one `tools` field | `Prompts::shared_tools`, prompts.toml `[shared_tools.*]` | Removes a one-field wrapper |
| `game/authoring.rs` | `game/object_tools.rs` | The Storyteller's and Questioner's object tools |
| "authoring" in design.md, implementation_reference.md and todo.md | "world creation" | The declared term |

Names on `"group"`-related functions, variables and comments follow the table, for example
`group_locations` becomes `interaction_group_locations`. Developer Mode's "Turn" view and
`?inspect=turn` (design.md) are checked in step 1: if they show a chat-turn they become "chat
turn", and if they show an agent turn, "agent turn".

Apply the chat/source names throughout SQL (including constraints, indexes and
triggers), Rust, serde fields, URLs, CLI arguments, errors, tracing fields,
comments, tests, scripts and maintained documentation. For example, the reverse
lookup index is on `chat_source(source_chat_id, chat_id)`. The structured message
range key `branch` becomes `chat`; its referenced chat ID and positions do not
change. Use `sources` for a chat's source-reference collection. Preserve recorded
message text and inference evidence; this is a rename, not a history rewrite.
Git branches, code conditional branches and quoted upstream library APIs retain
their ordinary names. Historical migrations and archived plans remain records.

## Ownership and parallel inspector work

This task owns the shared schema, Rust and inspection API renames in one
consistent change. The inspector task owns the reverse lookup index and graph
implementation, using the target names above. Complete, verify and commit this
entire rename plan before starting parallel inspector work. The
inspector worktree must include those commits before its first implementation
change, so new migrations, cursor fields, URLs and tests use the final names
from the start. Do not start on an earlier checkout and reconcile names later.
No compatibility aliases, duplicate tables/IDs or second branch vocabulary.
After the renames, game-time work and inspector work can proceed independently;
graph completion still does not block game time.

## Steps

1. **Sweep.** List any other type, file, table or function name that is agent jargon, an "-er"
   name, or describes something other than its data. The chat/source consolidation
   above is already requested; seek approval only for additional unsettled names.
   "-er" names that hide a design problem
   (`InferenceScheduler`, `ScheduledBackend`, `game/worker.rs`) are handled by
   [design reviews](design-reviews.md), not renamed here. Update design.md's
   desired schema and API terminology from this table before changing code.
2. **Code and database**: one migration renames the tables and columns (SQLite `ALTER TABLE …
   RENAME`), updating dependent views and recreating affected triggers/indexes
   under the target names, including `chat_source_same_world`. Update shared
   serialization, inspection endpoints, URL parsing/formatting and browser
   consumers together, then `cargo sqlx prepare`. Follow the declared fresh-database
   policy; do not add old-name compatibility layers. Measured scope before adding
   the chat renames:
   about 500 `sequence_id`/`invocation_id` references across 24 source files, and 480 `group_id`
   references across 21. The text the model sees doesn't change in this step, so string literals
   that reach a model keep the old words until step 3.
3. **Everything the model sees**: not only prompts.toml (42 uses of "group"), but every text built
   in code that reaches a model: tool names (`group_npcs`, `split_group`, …), argument and schema
   field names (`group_name`, …), tool result and refusal strings ("in new group 7"), and the keys
   and labels of context packets. Find them with `rg -n -i 'group|branch' src prompts.toml` and the tool
   definitions. Keep model-facing wording independent of Rust/table names:
   describe the concept as characters who can currently interact, starting from
   the existing "interacting characters" wording and the declared action semantics.
   Retain the chosen `within_interaction_range` tool name. Do not mechanically
   substitute `InteractionGroup` into every prompt, tool name or schema key.
   Evaluate wording changes per [prompt standards](../prompt_standards.md),
   including its review checklist, and record the selected tool-layer names.
   Then one real-model run each of world creation
   (`the_real_model_creates_and_reviews_core_objects_from_a_summary`) and GM regrouping
   (`the_gm_regroups_characters_as_they_move`), one at a time on the GPU. Read each run's
   transcript for whether the Storyteller and GM treat these as characters able
   to interact, rather than factions or characters already performing an action.
   Check that they can initiate interaction and use the exposed tools correctly.
   This is a separate commit, so a prompt regression bisects to it.
4. **Documents**: design.md, implementation_reference.md and the plans use the new names. design.md
   defines the two turns in one place, and the doc comments on `ChatTurn` and `AgentTurn` say the
   same: a **chat-turn** is everything one event (a player message, entering the world, a
   deadline) triggers, across all agents, recorded as one `chat_turn` row. An **agent turn** is one
   agent's run of inferences and tool calls until it stops calling tools, recorded as one
   `agent_turn` row. A chat-turn contains many agent turns, nested through tool calls, and they
   share its inference budget. Both differ from the RPG game turns of game time (declarations,
   Game turns and time). Respect the user's `InteractionGroup` declaration edits;
   suggest any remaining declaration changes, including "full agent turns"
   meaning chat-turns, to the user. Agents may not edit that file.
5. **Intent in code**: each renamed type and module gets a doc comment saying what its data is
   and why it is named that way, taken from this plan (for example, what an
   `InteractionGroup` represents), so the plan is not needed afterwards.

## Verification

- The default suite, `cargo xtask quality`, and clippy for the server, the WASM library and xtask.
- After step 2: `rg -w` finds none of the old identifiers in src or in queries; old words remain
  only in model-facing strings. After step 3: none in src, prompts.toml or design.md either, apart
  from migrations before the rename migration.
- Audit remaining case-insensitive `branch` matches across source, SQL, config,
  scripts and maintained docs. Every match must be an explicit old-to-new mapping,
  historical record, Git/control-flow term or quoted external API; no active chat
  identifier or explanatory prose may retain it. Run the same audit on the
  integrated inspector changes before their commit.
- Audit `InteractingCharacters`/`interacting_characters` remnants: none remain as
  active code/schema/API names after this plan. Historical quotes and migration
  records retain their original spelling. The descriptive phrase "interacting
  characters" in model-facing text is valid and need not match Rust identifiers.
- Through real store/inspection paths, verify unchanged chat IDs, source cuts,
  shared-ancestor handling and recorded inference reconstruction after the rename.
  Browser checks select current and previous GM chats, page history and open
  message deep links using the new response fields and URL parameters. Exercise
  the reverse lookup under its final names when the inspector index is added.
- Step 3's two real-model runs, read in full.
- Self-review against the AGENTS.md checklist before each commit.
