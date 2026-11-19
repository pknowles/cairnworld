# Unified game time, activities and short actions

In progress. Built so far: character ready-time columns and the `end_turn` tool for players and NPCs
(see implementation_reference.md, Character time). Not complete.

## Goal and authority

One timing/admission path for PCs and NPCs: interruptible long activities,
short-action resources with next-ready times, explicit EndTurn and individual
initiative. There is no combat-mode switch or maximum-character-time world clock.

Authority: [Game turns and time](../user_declarations.md#game-turns-and-time),
[Game state](../user_declarations.md#game-state),
[Character actions](../user_declarations.md#character-actions),
[GM tools](../user_declarations.md#gm-tools),
[Observed Events](../user_declarations.md#observed-events) and
[World game page](../user_declarations.md#world-game-page).
Implement [Unified game time and activities](../design.md#unified-game-time-and-activities).
Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and [prompt standards](../prompt_standards.md).

The preceding NPC interaction supplies real action approval, delivered messages,
responses and world execution. Extend those owners rather than building another
scheduler, event-message model or combat subsystem. This plan supplies timing
before GM editing's movement example; full damage/item rules and cross-location
travel remain in Rules and travel. Do not expose dummy attacks/travel to exercise
cooldowns. Use real supported speech, timed activities, Wait and EndTurn.

## Established rules and remaining implementation design

The declarations already establish the following rules. Carry them into the
linked design before implementation where its clarification list is stale;
do not reopen them as undecided requirements:

- Time is derived from character activity ends and short-resource ready-times,
  with no explicit global game clock. Short turns last ten seconds; long
  activities last longer and receive their duration from the GM. Actions advance
  those times; the GM assigns durations and resolves effects, not clock advances.
  Within each interaction group, generally offer the oldest eligible ready time the next
  action opportunity to keep characters together. Next idle time is the earliest
  ready time after current actions complete. A busy character's unused short
  resource does not make it idle before its activity ends; perceived events can still offer a
  response or a choice to stop. See the latest timing clarification in
  [user_exerpts.md](../user_exerpts.md#2026-11-15-action-driven-time-and-activity-responses).
- Initiative is an individual DEX roll, nullable per character. It is reset when the
  character starts a long non-combat action and rolled implicitly in code whenever
  ordering is ambiguous and it is null (never by an LLM tool call). The declaration explicitly replaces the DEX-save approach with this
  roll; success/failure-first ordering is not an alternative still to select.
- For generic Look/Investigate/Open/Ask/Gesture requests, the GM decides the
  applicable time/action cost, may require a save, or rejects with a reason and
  suggestion. Implement the GM's duration and action-cost decisions through the
  shared activity/resource path, rather than requiring a fixed classification
  of every possible request before implementation.
- Wait takes an explicit duration. Catching up to "world time" is only a possible
  default in the declaration; that optional default does not block this feature.
- A character may stop an activity and choose something else. Design the input
  route and admission handling as part of this feature; permission to stop is
  already declared, including when no external event has occurred.
- Perception offers a choice to respond, stop or do nothing. DoNothing preserves
  the activity. Replying in conversation is not itself another action; initiating
  conversation is. A promise or discussion of another action does not perform it.
  Actually performing an incompatible action interrupts the current activity;
  the character cannot do both. Combat moves, combat actions and initiating
  conversation interrupt the actor's long activity as declared; a recipient's
  reply does not itself interrupt theirs. The GM can also impose an interruption.
- Travel approval starts an activity. The GM calls GroupTravel after its end
  time to move the interaction group to the destination. Travel remains a dependent feature,
  but there is no remaining approval-versus-arrival contradiction to resolve.

Implement the declared per-group next-idle calculation, specifying initial state
and how it admits responses before an activity completes.
Initiative ranking, ties and same-timestamp ordering are settled in the design's
remaining timing list. A character's starting time is set by the Storyteller only when the character is
alone in its group (time zero is midnight); a character joining a group is set to the
earliest character time in the group it joins, even if that moves it backwards. A
busy character keeps its remaining activity time: the activity ends at that earliest
time plus the time remaining before joining. This is a starting policy to revise
after playtesting. How the Storyteller's creation tools expose it belongs to
[Storyteller initialization](storyteller-worlds.md) and
[Storyteller gameplay](storyteller-gameplay.md) creation approvals, with this plan
supplying the field. Membership changes while a character has initiative still need concrete design; they are not evidence that the
established rules above are missing. Check the
algorithm with concrete timelines and update design before coding. Ask the user
only for remaining gameplay choices that the declarations do not determine,
presenting the observable alternatives rather than treating every implementation
detail as a new product decision.

The minimum examples are an attack-like resource use plus an unused Move ending
at time 0 and next becoming eligible at 10; a long activity interrupted before its
end; a compatible response leaving it unchanged; and an idle player blocking the
next decision. Use paper/scripted timelines to settle policy, not speculative
GPU prompt changes. Keep the ten-second short interval, EndTurn's `max(existing,
character_time + 10)` update (character_time is the acting character's own time when it
starts the action; there is no world "now") and immediate tool-call order as declared constraints.

| Implementation approach | Benefit | Cost and decision |
| --- | --- | --- |
| Separate combat rounds and exploration clock | Familiar to many RPGs | Requires mode transitions and duplicates admission; conflicts with the new declaration. Reject. |
| Character-owned activities/resources through existing world execution | Matches the declared state and reuses action/perception/lifecycle code | Requires an agreed next-opportunity calculation and completion handling. Selected. |
| General scheduled-event engine or replayable action workflow | Could represent arbitrary future operations | Adds a framework and replay state beyond the activity data needed here. Avoid. |

## Implementation order

Each slice is committed only after AGENTS.md's checklist, with real-model checks for
model-facing changes. A slice must be observable end to end, so nothing is added before
something reads it.

1. Done: Move/Action ready times and `end_turn` for players and NPCs.
2. Activities, durations and completion, one commit because the pieces cannot work apart: a
   `wait` that never ends strands its character, and the build rejects unused code.
   - An activity table (a row exists only while busy); a character's time is its activity
     end while busy, the earlier of its ready times otherwise.
   - `wait` with an explicit duration longer than ten seconds, through GM approval.
   - GM-assigned durations: `attempt` (look, investigate, open, ask) and `move` are approved
     with a duration, as declared ("require the GM to return how much time"; "for Move, the
     GM adds the duration"). Without this nothing advances time, because speech and `take`
     cost no time yet. The tool shape (a separate approval tool or a duration argument) is
     chosen by measuring the real GM, since the approve tool is where optional arguments
     were measured risky.
   - A busy character's actions other than speech are refused with the time it is busy until.
   - Completion in the world worker: an activity is due when its end is no later than every
     idle player's time and every other activity end in its interaction group. It is consumed
     before inference so a failure cannot replay it; a GM turn then narrates what happened.
     Idle NPCs do not hold time back until step 3.
   - Known interim limit: speech and `take` still cost no time (dialogue initiation is
     shelved; the time of `take` is not declared), so a player who only talks does not
     advance time.
3. NPC turns in the same ordering. Decided by the user (2026-11-18): NPC responses to what
   they observe stay as they are, and an NPC gets a turn of its own when it is next in time
   order and no response is pending. An idle NPC then holds time back like an idle player;
   ties go to activity ends, then players, then NPCs.
4. AddEffect/RemoveEffect, expiry through the same due-time step.
5. Eligibility published to the browser, and the voluntary stop of an activity.
6. Batched splits, then daylight narration.

## Checkpoint: time state and short-action admission

Shelved by the user (2026-11-17) until they have decided it: dialogue initiation as a
short resource, i.e. how to tell an initiating speech from a reply. Until then there
is no dialogue-initiation ready time, speech is not admitted by readiness and does not
interrupt activities. Move and Action ready times, EndTurn and character time
derived from them (the earliest ready time, or the activity end when busy) come first.

- Inspect current world/character time columns and constructor defaults. Migrate
  necessary values into the agreed activity/resource representation and update
  all constructors, inspection and current-state context together. Preserve
  immutable captured inputs and historical records. An old schema field is not
  authority to keep a global game clock or implement combat flags alongside this.
- Store character resource ready-times and initiative using the agreed policy.
  Derive the next eligible opportunity from real character state through the
  existing world loop. Do not infer an intention before offering a decision or
  repeatedly wake a character solely because it left Move unused. Waiting and
  long-activity state must participate in the agreed calculation.
- Apply readiness checks at submission and application for player actions, NPC
  follow-ups and intervention actions that consume a short resource. A
  conversational reply is not a new dialogue-initiation action. A perceived event
  or browser Interrupt offers consideration, not renewed resource allowance. Consume the resource
  with its approved action effect in the same transaction. Rejected actions
  retain existing error semantics; no automatic retry or guessed action.
- Add EndTurn to character tools. It advances every short resource to at least
  the acting character's own time plus ten seconds, preserving any later ready time. It
  ends the short opportunity without an extra forced move/action; it does not
  replace a long activity merely to close an LLM inference. Apply immediate
  actions in call order, not as a simultaneous outcome batch.
- Reuse the generic player-response deadline and consecutive-timeout handling
  implemented in [Player replies](archive/player-replies.md), as specified in
  [Player replies and coordinated travel](../design.md#player-replies-and-coordinated-travel)
  when an eligible human blocks progress. Extend it to ordinary timed-turn
  waiting here; Rules and travel adds its Travel
  replies later. Ordinary turn waiting must not require a fake
  character action or serialized Rust future. A skip uses EndTurn, does not reset
  cooldowns and does not turn five minutes of wall time into five game minutes.
- Publish actual eligibility/current activity through existing UI/game paths.
  Keep the ability to respond to perceived events distinct from permission to
  execute a resource-consuming action. No action queue allowing a player to
  pre-submit out-of-turn operations is introduced.

## Checkpoint: long activities, completion and timed effects

- Represent a current activity with its description, source action/character,
  start/elapsed-time information and end time. Approval starts it and records
  observable beginnings through ordinary GM delivery. Return a started result;
  do not keep a tool/GM invocation open for the activity's duration or pre-apply
  its eventual benefit. Reuse existing recording/content references.
- On reaching the activity end, invoke the GM with its explicit identity, elapsed
  time, current state and reason for resolution. On replacement, abandonment or
  forced interruption, resolve the prior activity with that reason instead.
  Full, partial or absent effects are GM decisions; code ensures an activity is
  resolved once and that an interrupted one cannot later award completion too.
  Keep both causal history and already-applied effects on failure, under existing
  crash rules. Do not build automatic step replay or a rollback system.
  When all characters in an interaction group share an identical activity and end time, have
  the GM resolve their effects together, as declared, rather than once per character.
- Add explicit-duration Wait and GM ReplaceActivity using this same lifecycle.
  An activity can coexist with compatible responses; merely receiving an event
  or choosing DoNothing does not cancel it. The GM evaluates compatibility and
  can impose an activity such as unconsciousness when continuing is impossible.
  Starting/replacing an activity never resets short-resource ready-times.
  Include a voluntary-stop input so a player can request stopping
  without waiting for an external event or activity completion. Do not turn
  this into general out-of-turn action queuing or automatic cancellation on typing.
- Add AddEffect/RemoveEffect with character/effect IDs, GM text and a duration/
  derived expiry. Use the same due-time processing, current-state refresh and
  recording. At expiry or early removal, exclude the effect from active context
  while retaining its history. Descriptions are GM guidance, not scripts or a
  new programmable rules language. Expiry does not by itself require a new NPC
  response message when nothing observable happened.
- Resume work already waiting between complete steps using existing shutdown
  handling. A crash during inference fails visibly through current cleanup;
  completion must not automatically replay uncertain GM effects. Game-time due
  work uses the world loop; wall-clock human/presence deadlines retain their
  existing earliest-deadline wake-up. Do not add per-character polling loops.
- Include NPC interaction groups in the same character eligibility/activity processing. As
  action-driven time progresses, NPCs can act and interact under their own GM.
  Daylight is based on each character's own time. When that time crosses a daylight boundary, give the interaction group's GM the changed
  conditions for current context and ordinary narration to its characters.

## Batched interaction group splits

Follow the current MoveToGroup/SplitGroup declaration: characters following the
first mover should produce one split, rather than repeated splits and merges.
The first split records a pending interaction group and returns without waiting for catch-up;
the GM sees that pending state. Resolve it when all characters of the source
interaction group catch up to the first mover's time. There is no extra ten-second margin in
the current declaration. SplitGroup forms a new interaction group; MoveToGroup names the
existing or pending target interaction group so later followers can join it. Implement this
after the time checkpoint. Specify the pending interaction group's identity and visible
state, handling of stale requests, and the catch-up check together with the
time-ordering algorithm. Preserve departure perception before the split resolves.

## Dependent features and explicit exclusions

- [GM editing](gm-editing.md) adds actual within-location Move/CombatMove using
  this timing and canonical placement state; it does not add another clock.
- [Rules and travel](playable-rules.md) adds actual attacks/damage and timed
  Travel/Follow through the same resources/activity resolution and interaction group history.
  Approval starts the travel activity; GroupTravel moves the interaction group only after
  its end time, as the current declaration specifies.
  Cross-group synchronization and mid-travel placement need explicit policy;
  they are not solved by automatically completing activities when interaction groups merge.
- [Storyteller initialization](storyteller-worlds.md) uses the resulting character
  constructors and fields, with all gameplay inactive until world generation completes.
- Retain natural conversation stopping as user-owned tuning; a dialogue-initiation
  cost does not prove replies terminate. Interaction group drift by hours, time jumps on
  merge, combat-length Delay and out-of-turn action queues remain exploratory.
- Bounded parallel player actions are scheduled separately near the end of
  [todo.md](todo.md), in [their own plan](parallel-player-actions.md), at the
  user's request. Implement sequential per-group eligibility here. This does
  not remove the independent movement/action allowances of one character's
  short turn. The parallel-player feature is not required to complete this plan.

## Verification and completion

Review model-facing cases and validation with the user before adding LLM tests.
For each case, use production-path state/action assertions for exact times/effects
and captured inputs/history/UI for what characters actually knew and could do.
These detect different failures; do not reproduce scheduling logic in a test
world or count an inference as proof that the intended outcome happened.

| Case | Required outcome; plausible failure to catch |
| --- | --- |
| Short resources and EndTurn | Use one real short resource, skip another, close the turn and attempt to act again. Unused resources cannot produce another opportunity at the same time; later ready-times never decrease. Replies/Interrupt cannot bypass admission. |
| Activity start and completion | A timed activity starts observably, with no completion benefit yet. GM resolves it when due. No tool/GM remains active for its duration, and neither duplicate work nor restart grants a second completion. |
| Shared activity completion | All members sharing an identical activity and end time receive one GM resolution together, without duplicate individual completion effects. |
| Optional and forced interruption | Hearing a line and choosing DoNothing/compatible response preserves the activity. The player can request abandonment without an external event. An incompatible action, abandonment or imposed unconsciousness resolves interruption without a later full completion. Actual partial progress remains. |
| Explicit waiting and idle players | Wait has the agreed duration; EndTurn advances a short opportunity. An inactive human receives the configured deadline and skips without blocking indefinitely; replies reset the AFK count. Wall-clock delay does not alter game duration. |
| Timed effects and current context | A real effect reaches GM state immediately, remains before expiry and leaves active context at expiry/explicit removal, with its recorded evidence intact. Same-time effects/completion follow the agreed order. |
| Ordering and scope | Within each interaction group, next idle time accounts for current action completion and resource readiness; the oldest eligible time generally acts first. Verify initiative against the specified ranking/tie policy. An unused resource on a busy character does not stall progression. Activity ends and effects are processed as action-driven time reaches them, including an NPC choosing a response before its previous activity ends. Unrelated interaction groups do not receive private content or invented actions. |
| Response during an activity | Hearing something offers a response or voluntary-stop choice. DoNothing or a conversational reply preserves the activity; agreeing to another action does not perform it. Combat movement, a combat action or conversation initiation interrupts the actor's long activity, while the recipient may ignore or reply. An imposed interruption can happen regardless of the character's choice. |
| Batched splits | PC and NPC followers catch up to the first mover's timestamp and join one pending interaction group. It resolves without an extra short turn, preserves departure perception and rejects stale requests appropriately. |
| NPC progression and daylight | NPC interaction groups use the shared timing path. Crossing a daylight boundary updates GM conditions and produces the declared narration, rather than merely updating an inspection field. |

Use scripted model outputs for scheduling/state boundaries and one representative
real chat for activity/response interpretation; do not run speculative repeated
GPU scenarios while policy is unresolved. Follow the five-minute testing budget.
Update implementation_reference.md only after implementation, run the relevant
Rust/SQL/browser checks, re-read both standards and complete AGENTS.md self-review.
Do not mark complete until both checkpoints, batched interaction group splits and every
applicable verification case pass.
