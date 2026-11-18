# Typed object operations

Pending implementation and verification. Comes after [Character builder](character-builder.md)
and the [chat, interaction-group and turn renames](archive/chat-interaction-group-and-turn-names.md),
and uses their names: `InteractionGroup` for what is now an interaction group,
and `store/npc.rs` for NPC objects (its current contents become `store/npc_responses.rs`).

## Goal and authority

The declarations ([character actions](../user_declarations.md#character-actions), "Many have
duplicate names for similar actions, like Say/Whisper/Lie") want a separate tool per action. They
allow merging tools behind an enum only because each separate tool repeats its schema in every
request. The Storyteller's `create_object`, `update_object` and `delete_object` and the
Questioner's `read_object` and `mark_object_reviewed` are that merge: one tool per operation, an
`object` argument naming the kind, and for create and update one flat set of optional fields
covering every kind.

That merge is a workaround for how tools are shown to the model, but today it reaches into the
store. The store takes `(ObjectKind, Fields)` and works out which table and fields apply in seven
`match kind` blocks: the create, update, delete and describe dispatches, `find_by_name`,
`ensure_exists` and `flag_deleted`. Reviews are stored by kind as well. `Fields` is all optional,
so the store reads it through `need()` and `Fields::check`. Each object's code is spread across
`store/authoring.rs`, `store/editing.rs`, `store/review.rs`, `store.rs` (export) and `scenario.rs`
(its struct), so a new NPC field is edited in many places across several files.

The user's decisions ([user_exerpts.md, 2026-11-16](../user_exerpts.md)):

- "Kind" exists only in the tool layer. The store, and everything else, uses compile-time types.
- The tool layer's translation from the merged tools to the typed operations is **hand written**,
  so the model-facing schema stays free to be hand-tuned for context size.
- Reviewed is a flag on each object's own table, like `deleted`, instead of the polymorphic
  `object_reviewed(kind, object_id)` table.
- Compile-time SQL checking is kept.

The tools the model sees (names, schemas, descriptions, result and refusal texts) do not change.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Target model

**One module per object type**: `store/location.rs`, `store/connection.rs`,
`store/interaction_group.rs` (which already holds the membership changes), `store/npc.rs`,
`store/item_type.rs`, `store/item.rs`. Each holds everything about its type:

- the struct, moved from `scenario.rs`, holding only the object's own data (see *References* below);
- `insert` (shared by scenario installation and the Storyteller's tools), `create` (the stage, name
  and reference checks, then `insert`), `update`, `delete`, `describe` and `export`, as one `impl`.

Interaction interaction groups have describe, review, existence and name operations, and no create, update
or delete through these tools (design.md's Storyteller tools: no DeleteGroup tool; a set goes with
its last character).

**Shared behaviour across the six tables.** Checking that an ID is an object of the world, finding
an object by name, setting `reviewed` and setting `deleted` are the same query on each table, with
only the table differing (and NPCs adding `role = 'npc'`). One definition writes them for every
type, kept compile-time checked:

- **Preferred:** a `macro_rules!` macro, called once per type with its table, that writes those
  four functions with literal SQL, so sqlx checks each one. It depends on sqlx's query macros
  accepting SQL assembled with `concat!`. Step 1 tests that.
- **If sqlx refuses:** each type writes its four queries out, as short literal queries that sqlx
  checks. That's repetitive, but it keeps checking, which the user decided must stay. Queries built
  at run time are not an option.

The refusal texts ("There is no npc with id 9 in the world. Existing npc ids: …", "The world already
has …") come from one shared function each, so their wording stays identical.

**References.** Today `scenario::Npc` names its interaction group, and `scenario::Connection` names its two
locations. Creation knows these by ID, so `create_npc` and `create_connection` fill the names with
empty strings. In the target model, the object structs hold only their own data. Each reference is
an argument to `insert` and `create` (`location_id`, `from_id`/`to_id`, `item_type_id`), and the
scenario file's wrapper entries carry the names for installation and export. The scenario JSON
format must not change. Today's structs use `#[serde(deny_unknown_fields)]`, and serde documents
that as unsupported together with `#[serde(flatten)]`, so step 1 tests how the wrapper keeps both
the format and the unknown-field refusal. If no way works, stop and ask the user before choosing.

**Each operation opens its own transaction** through one helper that begins it and checks the
world's stage, and commits at the end.

**Review flag.** A migration adds `reviewed INTEGER NOT NULL DEFAULT 0` to `location`,
`connection`, `interaction_group`, `character`, `item_type` and `item`, copies the rows of
`object_reviewed`, and drops it. Each type's update sets `reviewed = 0` in its own UPDATE statement,
in place of a separate `clear_review` call. What resets a review, and which objects the
Questioner's list shows (top-level objects only; held items are read with their NPC; design.md's
Storyteller world creation), stays exactly as it is now. On `character`, only NPCs are reviewed.

**Tool layer** (`game/object_tools.rs`, renamed by the naming plan): owns `ObjectKind`, the flat
`Fields`, `ObjectKind::fields` (which fields each kind takes, and which creating needs), the
missing and extra field check, and `need`. Each merged tool checks its call's fields against the
kind, builds the typed value by hand, and calls the type's operation through one `match` per tool:
create, update, delete, read and mark reviewed. It writes the result text ("Created npc 4 in new
interacting characters 7." keeps today's wording, subject to the naming plan's prompt step).

**Developer Mode's object browser** gets the same treatment. `ObjectType` (inspection.rs) is the
browser's vocabulary for the URL, and its list is different from the tools' list: `character`
includes Adventurers. It stays in the web layer. The store's `world_object_details`
([store.rs](../src/store.rs), a match on `ObjectType`) becomes one function per type in the type's
module, and [web.rs](../src/web.rs) does the one match from the URL.

What `Change`, `change_object` and `Changed` do today, read from
[store/editing.rs](../src/store/editing.rs) and [game/authoring.rs](../src/game/authoring.rs):
`Change` holds one tool call's arguments (create, update or delete, with the kind and fields or ID).
`change_object` only dispatches it to `create_object`, `update_object` or `delete_object`, each of
which opens, checks and commits its own transaction. Nothing is staged across calls, and nothing is
rolled back beyond that one transaction. `Changed` returns the kind's label, the ID and, for a new
NPC, the set made with it. The tool layer formats the result text from it and publishes
`DevEvent::Changed`. The typed operations return the ID (and, for `Npc::create`, the new set's ID),
and the tool layer already knows the kind, so nothing is lost. Step 4 confirms this against the
code as it is then.

**Removed:** `Change`, `Store::change_object`, `Changed`, `Created`, `create_object`,
`update_object`, `apply_update`, `delete_object`, `describe_object`, `find_by_name`,
`ensure_exists`, `flag_deleted`, `clear_review`, `need_text`, the `object_reviewed` table,
`store/authoring.rs`, and `store/editing.rs`. `store/review.rs` keeps only the Questioner's
whole-world checks (`review_entries`, `core_problems`, `unreachable_locations` and the lists shown
in each request). `need_text`'s check that an NPC's position is not blank moves into `Npc::create`,
because it is a rule about NPCs, not about the tool.

## Steps

1. **Experiments, not committed** ("TEMPORARY. DO NOT SUBMIT"), each a few lines:
   - does `sqlx::query!(concat!("UPDATE ", "location", " SET deleted = 1 WHERE id = ?"), id)`
     compile and get checked, both online and offline (`.sqlx` metadata)?
   - does a scenario wrapper keep today's JSON and still refuse an unknown field?
   Record both results in this plan before step 2.
2. **Baseline of what the model sees.** A temporary test writes the JSON definitions of every
   Storyteller and Questioner object tool to the gitignored test output directory.
3. **Migration**: the review flag, plus `cargo sqlx prepare`.
4. **Per-type modules**: move each type's struct and operations into its module, add the shared
   functions, and remove what the target model removes. `group_npcs` (renamed by the naming plan)
   and `give_item` use the typed checks and the review flag.
5. **Tool layer and web layer** translations as above.
6. **Tests.** Store tests and the fixtures in [game.rs](../src/game.rs) call the typed operations.
   The field-check test (`a_kind_refuses_fields_it_does_not_have_and_creation_needs_the_ones_it_does`)
   moves to the tool layer and calls the tool with JSON arguments. No expected string in an
   existing test is edited, and no test is weakened or dropped. Tests that only checked the kind
   dispatch go with it.
7. **Compare** the tool definitions with step 2's baseline: they must be byte-identical. Delete
   the temporary test.
8. **Documents**: design.md's Storyteller tools paragraph states the layering and cites the
   declaration. Its Questioner paragraph says where the flag is stored. implementation_reference.md's
   world-creation entry reflects the modules.
9. **Intent in code**: doc comments say why, from this plan, so it's not needed afterwards. The
   tool layer's module comment covers why the merged tools exist (the declaration's schema
   duplication) and why its translation is hand-written (tuning the schema for context size). Each
   object module says it owns everything about its type. The shared-query macro says why it exists
   (one definition, still checked by sqlx).

## Verification

- The default suite passes, plus `cargo xtask quality` and clippy for the server, the WASM library
  and xtask, with no added allows and no raised limits. `cargo sqlx prepare` is clean.
- `ObjectKind` and `Fields` appear only in `game/object_tools.rs` and its tests. Nothing in the
  store matches on `ObjectType`. The store's object listing still labels each row of its
  cross-table list for the browser, as the Questioner's list does.
- The tool definitions match the baseline (step 7).
- Adding an NPC field touches: the migration, `store/npc.rs`, the tool layer, the prompt text for
  the argument, and wherever the field is used. Confirm by reading the result, and report it.
- One real-model run of `the_real_model_creates_and_reviews_core_objects_from_a_summary`, alone on
  the GPU, completes with every object reviewed.
- Self-review against the AGENTS.md checklist before committing.

## Not in this plan

- Separate tools per kind as the model sees them. The declaration wants that once schema
  duplication is solved; this layering makes it a tool-layer change only.
