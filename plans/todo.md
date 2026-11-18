# Todo

Implement these features in order. Each linked plan specifies concrete changes,
declaration links and verification. Follow AGENTS.md's implementation/commit
checklist for each complete slice. In particular, checks like "Check the order
of implementation works and that the plan doesn't require features that aren't
there yet". Remove and archive only verified completions.

- [Chat, interaction-group and turn names](chat-interaction-group-and-turn-names.md): names from the declarations or the data they hold,
  including `InteractionGroup` / `interaction_group` and consistent chat/source
  names across the schema, Rust, inspection API, cursors, URLs and UI. Owns
  the shared renames. Must be completed, verified and committed before parallel
  inspector work starts. Before game time, which writes much new
  character, group and turn code that would otherwise need renaming straight away.
  Model-facing wording is deferred to Agent tuning (user, 2026-11-17); what remains here is
  the strings no model reads (routes, UI text, developer messages).
  The `character_group` table is renamed like everything else (to
  `character_interaction_group`) until the Character builder below removes it.
- [Character builder](character-builder.md): character creation works on a
  builder, and the character is created complete with its interacting set and
  position; the `character_group` table goes.
- [Unified game time](unified-game-time.md): resolve the explicit timing design
  questions, then implement character activities, short-resource ready-times,
  EndTurn, individual initiative, player deadlines and timed effects. Supplies
  timing/admission for the movement and world-creation features below.
- [Typed object operations](typed-object-operations.md): one module per object
  type with typed operations; "kind" exists only in the tool layer, which
  translates the merged `*_object` tools by hand; reviewed becomes a flag on
  each object's table. Before Storyteller world initialization, which extends
  the same code.
- [Design reviews](design-reviews.md): the inference scheduler and the world
  worker, reviewed for where their data and responsibilities belong before any
  rename. Blocks nothing, so after game time.
- [GM editing and lookup](gm-editing.md): whole-field and exact-text editing,
  persistent within-location placement/local notes, shared subnotes and object links
  (also in scenario import/export), hierarchical reads/search
  and bounded tool/context sizes. Incidental detail stays in text; significant
  item creation retains its Storyteller responsibility.
- [Storyteller world initialization](storyteller-worlds.md): core objects
  (create/edit/delete tools, Questioner review that ends with CoreObjectsCreated),
  then the extended summary and detail objects ending with DetailObjectsCreated.
- [Coding-agent playtesting](mcp-development-interface.md): RMCP transport to
  the running game, shared play/query operations and explicit edited replay.
- [Member bans](member-bans.md): invitation rejection, owner Ban list and
  reactivation preserving existing characters/history.
- [Returning-player recap](world-recap.md): durable absence job, character-agent
  inference reference and private WorldDetail display.
- [Model evaluation](model-selection.md): recorded repeated Bread Thief cases,
  measured comparison and default selection for the implemented capabilities.
- [Rules and travel](playable-rules.md): complete creation, player-call replies
  and interventions, transfers and SplitItem/CombineItems, saves/persuasion,
  Rust-owned attack damage, MoraleCheck and timed Travel/Follow using unified
  timing, shared NPC interaction and the existing movement/action paths. Bread
  Thief is the local acceptance scenario, including its prepared half-sack type.
- [Storyteller gameplay](storyteller-gameplay.md): public/private backgrounds,
  creation approvals, entry placement, encounter guidance, event updates and
  replacements, reusing initialized world objects and the completed rules.
- [Agent tuning](agent-tuning.md): measured failures of agent behaviour (GM privacy after a
  merge, the GM's blindness to other groups when splitting and merging, NPC chatter with
  three or more NPCs and after the entrance narration) to tune once the features they
  depend on exist, and the model-facing "group" wording (tool names, arguments, prompts) with one
  round of real-model testing.
- [Campaign completion](campaign-completion.md): event-driven ending,
  talk-only epilogue choices, final account and closed play.
- [Bounded parallel player actions](parallel-player-actions.md): allow players
  to act in parallel without letting one run indefinitely ahead. Deliberately
  late, at the user's request; a one-turn lead is a proposed bound to evaluate.
- [Model context size](llm-context-size.md): parked by the user until the rest is built. Tool
  definitions are about 59% of a GM request; two optional chat templates are measured, and the
  text form needs its regression understood before use.

## Independent inspector work

- [GM chat graph and continuous history](gm-per-group.md#inspector-implementation-decision-api-review-2026-11-17):
  implement the full infinitely scrolling graph and cross-chat history view
  independently of the ordered gameplay work above. The user explicitly
  prioritized game time over waiting for this view (2026-11-17). It can run in
  a separately assigned worktree only after the rename plan above is completed,
  verified and committed, with those commits included before implementation
  starts. Coordinate shared inspection APIs; all new inspector schema/API/UI
  uses the canonical chat/source names. It does not require GPU inference. Preserve
  existing chat browsing until its replacement is verified; do not build an
  intermediate interface just to discard it. Graph completion does not gate
  game time, and its pending status must remain visible until verified.

Pending user choices are concrete proposals in
[design.md / Product decisions](../design.md#product-decisions). They block only
the specified dependent changes; they are not instructions to invent a design.
