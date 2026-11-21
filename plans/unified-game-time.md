# Unified game time, activities and combat

In progress. Built so far: character ready-time columns and the `end_turn` tool for players and NPCs
(see implementation_reference.md, Character time). Activities are being implemented.
Combat scope was moved here by the user on 2026-11-18; it is not implemented or
verified by this plan update. Preserve completed work and finish the activity
slice already underway; do not restart it. Not complete.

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
scheduler, event-message model or combat subsystem. This plan now also owns core
combat, the equipment data it consumes, shared saves, damage and recovery. It
supplies real Attack/CombatMove/Retreat paths alongside turns. Broader creation,
item transfers/crafting, persuasion and cross-location travel remain in
[Rules and travel](playable-rules.md). Do not expose dummy attacks or travel to
exercise cooldowns. Combat extends the same PC/NPC admission and activity path.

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
2. Activities and completion. Three commits, in this order so nothing that can strand a
   character is ever offered to a model before its completion exists:
   a. The activity table (a row exists only while busy); a character's time is its activity
      end while busy, the earlier of its ready times otherwise; a busy character's actions
      other than speech and `ask_gm` (which take no time) are refused with the time it is busy
      until; completion in the world
      worker. An activity is due when its end is no later than every idle player's time and
      every other activity end in its interaction group. It is consumed before inference so
      a failure cannot replay it; a GM turn then resolves the result, with the GM's tools as well
      as the narrate tools (RecoverDamage and AddEffect join it when they exist). Idle NPCs do not
      hold time back until step 3. Tested with activities inserted directly, because no tool
      starts one yet.
   b. Two ways to start an activity, both writing the same activity row (user, 2026-11-19:
      both are wanted): the player's `wait` with an explicit duration longer than ten
      seconds, through GM approval, with the GM narrating what was seen once it ends; and
      the GM's `replace_activity` (ReplaceActivity: knocked out, paralysed, forced travel).
      On a character with a current activity it queues the replacement in one slot, and after
      the GM turn two more GM turns run: the result of the interrupted activity, then the
      replacement beginning (user, 2026-11-19; done). A busy NPC must not fail its discussion by
      proposing an action (the busy refusal is a tool rejection, which an NPC proposal
      never goes through): while busy an NPC is offered only speech, `ask_gm` and `end_turn`
      (done).
   c. GM-assigned durations: `attempt` (look, investigate, open), `move` and `take` are
      approved with a duration chosen by the GM, as declared ("require the GM to return how
      much time"; "for Move, the GM adds the duration"; the user added `take`, 2026-11-18).
      The tool shape (a separate approval tool or a duration argument) is chosen by
      measuring the real GM, since the approve tool is where optional arguments were
      measured risky. No new approval tool unless measurement shows a need (context is
      tight, user 2026-11-20); the idea of offering only the approval that fits the presented
      action is kept, not built, in user_exerpts.md 2026-11-20. Measured in
      experiments/0014-gm-durations-valid.md: seconds with a conversion hint reproduced
      stated lengths exactly; the GM underestimates long unstated actions in every form. A GM duration under ten seconds is invalid and is clamped to ten
      (user, 2026-11-19): the result shown to the GM says it was clamped, and the GM's
      system prompt says every time in the game is at least ten seconds. `ask_gm` never
      takes a duration.
   Speech still costs no time (dialogue initiation is shelved), so a player who only talks
   does not advance time.
3. NPC turns in the same ordering. Decided by the user (2026-11-18): NPC responses to what
   they observe stay as they are, and an NPC gets a turn of its own when it is next in time
   order and no response is pending. An idle NPC then holds time back like an idle player;
   ties go to activity ends, then players, then NPCs.
4. AddEffect/RemoveEffect, expiry through the same due-time step.
5. Eligibility published to the browser, and interruption: the voluntary stop of an activity,
   and a combat-length action interrupting a long one, both through the queued-replacement
   path of `replace_activity`. A replacement begins where the interrupted activity did, because
   the GM has no clock to say when it was interrupted; revisit this here.
6. Shared combat data and saves, then the straightforward single-attack rules
   below. Reuse the current character/item constructors and holder checks.
   Inspection, scenario installation and the shared Save operation consume the
   data in this slice; do not build unused tables or a second inventory.
7. Real combat actions and consequences through those same timing/activity
   owners: CombatMove, Attack, Retreat, TakeDamage, RecoverDamage, morale and death.
   Settle each affected compatibility case below before exposing that behavior;
   implement the already-defined cases first without temporary guessed rules.
8. Batched splits, then daylight narration.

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

## Combat, equipment and recovery

Authority: Character actions (Attack/Retreat/Move), GM tools (Save, TakeDamage,
MoraleCheck), Game state, and the bundled [Cairn second-edition core rules](../cairn/second-edition/players-guide/core-rules.md),
[Inventory](../cairn/second-edition/players-guide/character-creation.md#inventory),
[Marketplace](../cairn/second-edition/players-guide/marketplace.md), and
[trap procedures](../cairn/second-edition/players-guide/procedures.md#traps).
The user moved combat here on 2026-11-18 so real combat and turn-taking are
implemented together. This is the sole combat implementation schedule;
Rules and travel and GM editing reuse it.

### Straightforward rules first

- Introduce checked mechanical character state (current/max HP and STR/DEX/WIL)
  and typed weapon, armor and slot data before their action consumers. Creation
  later extends these same types. Derive an equipped weapon's damage from its
  ItemType and check the actual item's holder/use state. Carrying armor is not
  wearing it; shields contribute only while used. Natural armor/innate attacks
  belong to the creature. Preserve ordinary items and descriptive notes.
  Consolidate Bread Thief's axe, currently duplicated in Toma's sheet and item
  notes, into one authoritative mechanical definition. Do not introduce a new
  item-rule scripting language or hard-code that scenario's weapon.
- Keep current and maximum values for each attribute as well as HP. Ordinary
  damage reduces current values, not maxima; for example 12 STR minus 4 becomes
  8/12 STR. Attribute loss can usually be restored with a week's rest and a
  healer or other appropriate expertise; deprivation blocks recovery. Use the
  shared activity/effect timing for treatment and recovery. Lasting changes from
  explicit rules are distinct from ordinary recoverable damage.
- Put the shared Rust Save operation here, before damage and Retreat: character,
  attribute, reason and applicable modifier; d20 at or below the relevant value
  succeeds, with 1 always succeeding and 20 always failing. Record the roll once.
  Initiative remains the already-declared ordering calculation, not this save.
- First port the single-attacker/single-target calculation: no separate hit roll;
  weapon damage less applicable armor, floored at zero; HP absorbs damage and
  only the excess reduces STR. Armor is capped at 3. Impaired/enhanced attacks
  use d4/d12 as specified by Cairn; unarmed damage is d4. A reduced-STR save and
  an attack reducing positive HP exactly to zero are distinct branches of the
  rules (critical damage versus the PC scar table). STR zero is death. Keep
  dice rolls and state changes in Rust, with the declared GM approval/modifiers.
- Track ordinary/bulky/petty slot costs (1/2/0) and actual equipment usage in the
  existing inventory path. Port capacity enforcement, Fatigue and recovery with
  the effective-HP rule below; these affect combat rather than
  being a later cosmetic inventory feature. Never infer that an item is equipped
  merely because it is owned, or turn every bulky object into a two-handed weapon.
- Preserve immediate tool-call order, individual initiative and the existing
  ready resources. There is no begin/end combat mode, second turn scheduler or
  action queue. Independent movement and action allowances still belong to the
  same character's short turn. Each approved attack applies its damage separately,
  including armor and consequences, before the next attack resolves. Two attacks
  rolling 4 and 6 against an unarmored target therefore apply 4 then 6, not a
  combined 6. The user confirmed this on 2026-11-18: keep the declarations;
  Cairn's multiple-attacker aggregation is outside the current implementation.

### Actions and consequences moved from Rules and travel

Extend the shared Rust saves with damage, critical damage/scars, death, armor and recovery
from the bundled core rules. Add actual attack, retreat and take_damage through
unified timing's admission/resources and GM approval. Attack consumes the short
action resource with its approved effect. GM approval supplies the Cairn
weakness/advantage flags and applicable modifiers; Rust calculates and rolls
damage and applies armor, HP/STR loss, critical-damage saves and resulting
conditions/death. Return the result to the GM and damaged character; the GM
narrates without giving bystanders the numbers. Attack damage must not be
applied again through GM TakeDamage or note/field edits. TakeDamage stays
environmental harm: name the affected attribute (usually STR), apply the GM's
declared damage roll/possible save once, and reduce the current attribute
directly without consuming HP or lowering the maximum. Require an explicit
`armor_applies` boolean in the tool arguments. The tool's Cairn instruction is:
armor reduces trap damage only when it protects against that hazard; a shield
does not protect against noxious gas. The GM supplies the unreduced damage roll
and judges applicability. With the flag true, Rust subtracts the character's
current applicable armor through the shared equipment/armor calculation, capped
at 3, flooring damage at zero; with false, it applies the roll without armor
subtraction. Subtract armor once, before reducing the named attribute. This rule
applies whether or not a fight is happening. Share rolling, attribute mutation and
zero-attribute consequences with combat where applicable, without routing this
through attack HP absorption or giving the GM control over attack results.
Attribute zero has Cairn's STR/death, DEX/paralysis and WIL/incapacity outcomes.
Repeated approval must not roll or damage twice. Use the agreed resource costs for
other operations; do not add begin_combat/end_combat or reimplement EndTurn,
Wait, ReplaceActivity or timed effects. Compute can_act at the shared boundary
and publish it; a disabled button is not enforcement. No intervention,
Interrupt/Never mind or unused resource grants extra permission.
Retreat uses the shared DEX save before the GM permits the described safe
Move/run; failure does not grant a consequence-free escape. Apply any allowed
movement through the existing movement/timing path.
Extend NPC interaction's tentative/committed intervention to physical contests:
committed intent does not bypass a shopkeeper's actual obstruction, initiative
or consumed allowance. Resolve checks and approved reaction effects before
deciding the original action, without re-entering an active GM. Exercise the
declared shopkeeper example; ConditionalApprove and dynamic executable rules
remain unimplemented ideas pending playtesting, not prerequisites here.
Reuse GM editing's placement and movement, and timing's activity interruption
when damage makes continuing impossible. Verify second-action rejection,
skipped resources after EndTurn, optional versus forced activity interruption,
repeated Interrupt/Never mind, armor/STR damage, death and environmental harm.
Add the GM's MoraleCheck using the shared WIL save and Cairn's morale triggers.
Record each NPC result for that NPC and the GM. A failed NPC gets the declared
flee instruction before its next ordinary turn; keep this internal instruction
out of perceived-event delivery. PCs have no roll or effect. NPC-only handling
belongs in Rust, not extra GM instructions about the exception. Test successful
and failed NPC checks and a mixed PC/NPC request, including the failed NPC's
next actual inference input. Do not build another response scheduler for morale.
NPC turns use the shared derived-time policy. Delay remains a future idea.

Implement CombatMove and the canonical position updates here, through shared
character submission and GM arbitration. Its approved displacement and movement
resource consumption are immediate and atomic. Long Move is already in the
activity work above: approval records departure, completion/interruption resolves
actual progress. GM editing later demonstrates its editing tools using these
same operations; combat must not wait for the general note/search interface.

### Full inventory changes the HP read, not stored HP

Derive effective HP from existing state: at ten occupied slots, including
Fatigue, read zero; otherwise read stored current HP. Taking or dropping items
leaves stored current/max HP unchanged. Dropping below ten slots immediately
exposes stored HP again, with no recovery call needed. Implement this in the
shared HP read used by combat, current model context, inspection and player
display; this rule needs no migration, saved pre-encumbrance HP or extra flag.

Damage uses effective HP. With stored HP 6 and a full inventory, 4 attack damage
after armor goes entirely to STR while stored HP remains 6. Dropping an item
then exposes 6 HP, retaining the STR injury. Filling inventory is not an attack
and causes no scar. RecoverDamage restores stored depleted values as usual;
while inventory remains full, effective HP still reads zero.

### RecoverDamage after rest or treatment

Add the GM's `RecoverDamage` operation here, using the existing activity-resolution path
and shared character stats already introduced above. Arguments identify the
beneficiary character, the value to restore (HP, STR, DEX or WIL), a positive
amount and the source activity's recorded action ID. A healer's activity may
benefit another character. The GM determines the appropriate recovery from the
rest/treatment performed and Cairn's rules; Rust applies the approved amount,
capped at the missing amount, and returns the actual change and current/maximum
values. Retain the maximum and enforce deprivation. For HP, restore the stored
current value and report the effective value under the inventory rule above;
full inventory changes the read, not the stored maximum or recovery amount.

Starting the activity grants no recovery. When it is due, its existing GM
resolution can call RecoverDamage; interruption instead permits whatever full,
partial or absent benefit the GM determines under the existing activity rules.
Keep the source action available in that resolution even though the busy-activity
row has been consumed. Record the recovery with its source and apply it once
through the existing tool/action recording; duplicate execution or restart must
not award the same operation twice. Use the existing failure behavior rather
than a separate recovery timer, queue or automatic replay. In a shared group
rest resolution the GM can recover each affected character through this same
operation.

RecoverDamage restores depleted values; recompute restrictions caused solely by
those depleted values from the updated stats. Stabilization, removing an effect,
lasting injuries, changes to maxima and resurrection retain their separate
rules; increasing a value does not silently perform those operations. Exercise
the operation through the real GM activity-resolution chat before marking this
slice complete, following prompt_standards.md and AGENTS.md.

### Compatibility cases to discuss with the user, one at a time

These are not settled by moving the schedule. Port the straightforward rules
above first. Record each answer in the desired design and this plan before its
affected integration; only the user edits user_declarations.md. Do not silently
choose a house rule, reopen already-declared immediate action order, or treat a
pending case as permission to omit it from the completed combat feature.

| Case | Example and point to settle |
| --- | --- |
| Equipment changes | Toma's axe is on the floor, then held, then dropped; carrying a shield in a pack differs from using it. Specify drawing/equipping costs through existing GM action-cost/duration decisions, including hands occupied by the flour sack. |
| Injury and recovery | A PC reaches exactly zero HP, another takes STR damage and fails the save, and an NPC suffers critical damage. Apply their different Cairn outcomes, treatment, lasting scars and recovery through shared activity/effect timing; settle any intended departures from the Warden's NPC discretion. |

Dual-wield dice selection and Blast use the same damage operation: two weapon
dice keep the highest (not their sum); Blast resolves each affected target.
Check their interaction with impairment/enhancement before exposing those
combinations; attacks by different characters still resolve separately. MoraleCheck already has declared
NPC-only handling: the GM names the relevant NPCs, Rust rolls their saves and
adds the flee instruction before their next turn. An InteractionGroup is not a
combat side, so do not infer allied morale groups from its membership.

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

- [GM editing](gm-editing.md) adds general field/note editing and lookup, reusing
  this plan's Move/CombatMove and canonical placement rather than implementing them.
- [Rules and travel](playable-rules.md) adds broader creation, transfers/crafting,
  persuasion and timed Travel/Follow. It reuses the combat stats, saves, damage,
  morale and recovery implemented here.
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
| Combat calculations and item identity | Through real store/action paths, cover fully absorbed damage, HP loss, exact-zero PC scars, STR overflow and reduced-STR saves; verify equipped armor and cap, unarmed damage, and the actual weapon item becoming unavailable. Historical inputs remain reconstructable. |
| Combat admission and effects | A player and NPC fight and retreat through actual tools. Movement/action costs commit with approved effects; second actions are refused; duplicate approval cannot roll or damage twice. A response, Interrupt or unused resource cannot bypass readiness. |
| RecoverDamage | Complete a rest/treatment activity through the real GM tool path and restore the named HP/attribute up to its unchanged maximum. Verify no benefit at activity start, a healer treating someone else, blocked recovery while deprived, interruption with only the GM-awarded benefit, and no duplicate benefit after repeated execution/restart. Restoration alone does not remove a lasting injury or revive the dead; restrictions caused solely by a depleted attribute reflect its restored value. |
| Full inventory HP | Start with stored HP 6: filling slot ten (also via Fatigue) makes effective HP 0 without changing stored current/max HP or causing a scar. Freeing a slot immediately exposes 6 HP. Damage while full bypasses stored HP; its STR loss remains after the drop and can recover normally. Recovery updates stored HP while effective HP remains 0 until space is freed. Verify shared combat/context/display reads and the required item drop when Fatigue cannot fit. |
| Inventory, treatment and morale | Exercise capacity/Fatigue handling, stabilization, blocked and successful recovery, elapsed game-time death deadlines and scar recovery consequences. Failed NPC morale reaches its next inference; PCs get no morale roll/effect. |
| Environmental armor | With 2 armor, a trap rolling 4 and `armor_applies=true` causes 2 damage to the named attribute; the same roll with false (such as gas against ordinary armor) causes 4. Damage fully absorbed by applicable armor causes no attribute loss. Preserve HP and attribute maxima, and exercise both flag choices through the real GM tool path with Cairn's applicability instruction. |
| Combat compatibility | Verify the recorded answers for multiple attackers, environmental harm and equipment changes, including interruption of an incompatible activity. TakeDamage changes the named current attribute while preserving HP and the attribute maximum, both during a fight and while exploring; recovery restores the current attribute up to its maximum and is blocked by deprivation. No stock side-round or combat-mode rule is imported implicitly. |
| Batched splits | PC and NPC followers catch up to the first mover's timestamp and join one pending interaction group. It resolves without an extra short turn, preserves departure perception and rejects stale requests appropriately. |
| NPC progression and daylight | NPC interaction groups use the shared timing path. Crossing a daylight boundary updates GM conditions and produces the declared narration, rather than merely updating an inspection field. |

Use scripted model outputs for scheduling/state boundaries and one representative
real chat for activity/response interpretation; do not run speculative repeated
GPU scenarios while policy is unresolved. Follow the five-minute testing budget.
Update implementation_reference.md only after implementation, run the relevant
Rust/SQL/browser checks, re-read both standards and complete AGENTS.md self-review.
Do not mark complete until both timing checkpoints, combat/equipment/recovery,
resolved compatibility cases, batched interaction group splits and every applicable
verification case pass. No combat item is completed by this scheduling change.
