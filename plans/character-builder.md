# Character builder

Pending implementation and verification. Comes before [Naming](naming.md) and
[Typed object operations](typed-object-operations.md).

## Goal and authority

The declarations' Character entry lists, as a field of every character, "Group - both a reference
to the group object (implying the location ID) and a string description the exact position within
the location", and says "Players must belong to exactly one group at any one time"
([user_declarations.md:962-967](../user_declarations.md#L962-L967)). They also say that once
character creation is complete, "the storyteller should give the exact location where the new
character enters the world, and their group" ([user_declarations.md:313-315](../user_declarations.md#L313-L315)).
The user (2026-11-16): "it must always be in exactly one group".

Today an Adventurer's `character` row is created when the player joins, and holds the sheet as it
is rolled during character creation. The world owner joins when the world is created, before there
are any groups: `join_world_unplaced` creates their Adventurer in no group, and
`place_waiting_adventurers` (marked TEMPORARY) puts it in the first group when generation completes. This is why a character's group and position live
in a separate `character_group` table: as columns on `character`, they would be empty until the
character is placed. Coding standards: complete at initialization, no optional values, no delayed
initialization.

The declarations now say "When a player joins a world they begin character creation. Maybe some
character-builder type object that can be added to over time"
([user_declarations.md:1644](../user_declarations.md#L1644)), and, for the first implementation,
"Don't force players to pick a name. Call them AdventurerN"
([user_declarations.md:1913](../user_declarations.md#L1913)): the character is named AdventurerN
when it is created, as now.

The user's decision (2026-11-16): "don't give them a character. character creation tools can be
separate and operate on a character_builder type object that feeds into the real character
creation call when we have all the data".

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Target model

- **`character_builder`** (table and Rust type) holds a player's character while it is being
  created: the member, the player's agent, and the sheet rolled so far (hit protection, STR, DEX,
  WIL, and later the background). It is created when the player joins, and deleted in the same
  transaction that creates the character.
- **`character`** is created complete, when `ready_to_begin` succeeds, from the builder plus where
  the character enters. Its interacting set and its position become required columns
  (`group_id` and `position`, renamed by the naming plan), and the `character_group` table goes.
  NPCs are already always created inside a set, so they keep working the same way, now through the
  columns.
- **Where the character enters** comes from the world, not from another character. Today
  `owner_start` reads the set and position of the owner's own character, which cannot place the
  owner's first character once characters are created only at `ready_to_begin`. The world records
  its start instead: a set and a position. For an installed scenario these are its
  `starting_group` and `starting_position`. For a generated world, it's the first set, as
  `place_waiting_adventurers` chooses today, when generation completes. This replaces
  `world_starting_location`, which is written at install and read nowhere. Scenario export reads
  the world's start in place of `owner_start`. This holds until the Storyteller's entry placement
  exists ([storyteller-gameplay.md](storyteller-gameplay.md)). `owner_start`,
  `place_waiting_adventurers` and `join_world_unplaced` go.
- **The player's agent** belongs to the member from joining, as now. Its link to a character exists
  only once the character does. Before that, the code that needs "this player's character" works
  with the builder instead, as two distinct states and not as an empty character ID. Step 1 lists
  every place that reads `PlayerAgent::character_id` or `player_character`, to decide that shape.

Character creation starts only once the world is complete (design.md: DetailObjectsCreated "makes
character creation available"), so `ready_to_begin` always has a set to place the character in.
The world owner joins when the world is created and gets a builder then. Its creation tools are
offered once the world is complete, as now.

## Steps

1. **Audit**: list every read and write of `character_group`, `player_character`,
   `PlayerAgent::character_id`, the Adventurer sheet (`player_sheet`, `store_sheet`), and the
   character-creation tools (`roll_hit_protection`, `roll_attributes`, `ready_to_begin`,
   `is_ready_to_begin`). Write the list into this plan with what each becomes, then settle the
   player agent's two states.
2. **Migration**: create `character_builder`, and the world's start (set and position) in place of
   `world_starting_location`, filled from each existing world's owner start. Add the set and
   position columns to `character`,
   copied from `character_group`, then drop `character_group`. Move each Adventurer whose sheet is
   not yet `ready` (including an owner's unplaced one in a world still being created) into a
   builder. Then `cargo sqlx prepare`.
3. **Code**: the creation tools work on the builder. `ready_to_begin` creates the character. Every
   `character_group` query uses the columns.
4. **Tests**: the existing character-creation and joining tests (`ready_to_begin` tests in
   game.rs, the owner joining a world being created) pass unchanged in what they assert. Add one
   test that a joining player has a builder and no character until `ready_to_begin`, and that the
   character is then in a set with a position.
5. **Documents**: design.md's character and creation sections, and implementation_reference.md.

## Verification

- The default suite, `cargo xtask quality`, and clippy for the server, the WASM library and xtask.
- `grep` finds no `character_group`, `place_waiting_adventurers`, `join_world_unplaced`,
  `owner_start` or `world_starting_location`.
- Scenario install then export keeps the start: `the_checked_in_bread_thief_scenario_installs_and_exports_unchanged`
  (game.rs) passes unchanged. `starting_group_lookup_sees_uncommitted_topology_and_preserves_rollback`
  (store.rs) tests `owner_start` itself, so it is rewritten to test the world's start.
- One real-model run of the character-creation path alone on the GPU, the ignored test covering
  `ready_to_begin` (step 1 names it), completes, with the opening narration delivered.
- Self-review against the AGENTS.md checklist before committing.
