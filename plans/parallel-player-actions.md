# Bounded parallel player actions

Pending implementation design and verification. Scheduled near the end of
todo.md at the user's request; it does not block unified game time.

## Goal and authority

Allow players to act in parallel while limiting how far one can progress before
others catch up. Authority: [Game turns and time](../user_declarations.md#game-turns-and-time)
and the user's instruction to leave this until one of the last items. A single
turn ahead is a suggested bound, not a fixed rule already selected.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

## Implementation

- Extend the established character eligibility and world execution paths after
  their sequential behaviour works. Preserve action-driven time, resource costs,
  activities, initiative, response opportunities and player deadlines.
- Before implementation, work through concrete two-player timelines and select
  the lead bound and admission rule. Include a short action alongside another
  player's long activity, a player who does not respond, and a split or merge.
  A long activity must not unnecessarily prevent other characters acting.
- Allow parallel player actions within that bound, with coherent perception and
  causal application of effects. Reuse existing action recording and execution;
  introduce neither another clock nor speculative effect application/replay.
  This feature does not require a queue of future character actions.
- Show when a player must wait for others to catch up through the existing UI.

## Verification

Verify through the production action path that multiple players can act within
the selected bound, one cannot continue beyond it, and catch-up admits them
again. Check resource limits, incompatible activity interruption, deadlines and
group changes still work, and that shared outcomes are applied once in causal
order. Exercise a representative real multiplayer chat and inspect captured
contexts for what each character actually perceived. Review model-facing cases
with the user before adding LLM tests. Follow the five-minute testing budget,
update implementation_reference.md and pass self-review before marking complete.
