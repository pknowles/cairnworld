# Delete an emptied group's row

Pending; not started. Deferred by the user on 2026-11-24 until they decide whether groups keep names.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Goal

The user declared on 2026-11-09 (user_exerpts.md) that a group is deleted when its last character leaves. The
code retires the row instead (`retired_at`, name suffixed). On 2026-11-24 the user also said that groups should
not hold GM or storyteller notes, so those two columns are to go.

## Known readers (checked 2026-11-24)

The graph, history and agent list need only the group id and the name, and closed chats already record the name.
The object browser lists retired groups with their notes.

## To settle when this is picked up

- SQLite reuses the group id when the newest group is deleted (no `AUTOINCREMENT`), which would make two groups
  look like one in the graph.
- `chat`, `npc_response_collection` and `presence_narration` reference the id.
- The world dump (`store.rs` "SELECT interaction_group.name, location.name, gm_notes, storyteller_notes …
  deleted = 0") includes retired groups.
- A database whose group chats have no characters (made by earlier code) is dealt with by that migration, not by
  a constraint.

## Verification

Each populated group keeps its identity and points at its current GM chat. Closed chats, participant IDs,
recorded responses and inference evidence of a deleted group remain inspectable, and no later group takes its id.
