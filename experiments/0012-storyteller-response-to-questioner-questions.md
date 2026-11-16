# The Storyteller's response to the Questioner's questions: every run so far (2026-11-14)

Observations only. Each row is one run, seed 0, Qwen3.5-4B Q4_K_M, context 4096, so it shows what
happened once, not a rate. Logs were kept in `target/tmp/keep/` (untracked, can be lost; the numbers
below are the record).

Test: `the_storyteller_responds_to_the_questioners_questions_in_one_turn` (ignored, GPU) on the Saltgate world,
no compaction, no Questioner. Cases, in order: "where" = "Where exactly do the six groups
congregate?"; "stats" = "What are the stats of each group?"; "five" = the five questions captured
from a real Questioner. Each cell is calls that completed / reply words; "refused" counts calls the
game refused.

Wording names are defined in plans/agent-tuning.md: current = the committed `fix_request`;
candidate = "First work out, for each question, an answer that fits this world. Then change the
objects that do not yet tell those answers..."; variant = "For each question, say whether the objects
already answer it for this world, or whether it makes sense for this world at all. Change objects only
for the questions that remain..."; restored = "Use the tools for whatever the questions show is missing.
Then reply ... Changing nothing is perfectly acceptable ... provided you give the reason."

| Log | What was different | where | stats | five |
|---|---|---|---|---|
| candidate-1 | candidate wording; group locations not shown | 3 / 59 words; 1 refused (update that changes nothing) | 6 / 73; none refused | not run |
| variant-1 | variant wording; no group locations | 1 / 805; 1 refused (update that changes nothing) | not run | not run |
| locations-1 | group locations shown (an earlier form of the change; exact form not recorded) | 1 / 147; 3 refused (creates of locations that exist) | not run | not run |
| real-locations | group locations shown | 1 / 147; 3 refused (creates of locations that exist) | 0 / 759; none refused | not run |
| real-locations-fixed | group locations shown; test world's first location renamed to match the summary | 9 / 90; 1 refused (cut off) | 6 / 25; 7 refused (creates of NPCs that exist, an update with missing fields, cut off) | not run |
| facts-plus-variant | variant wording + group locations shown | 0 / 52, "No changes are needed; the objects already answer the question"; 6 refused (`update_object` on groups) | not run | not run |
| npc-view-current-wording | groups not listed; each NPC line shows its location and who it is with; current wording | 5 / 105; 2 refused (`group_npcs` for NPC 1, which does not exist; cut off) | 6 / 32; 1 refused (cut off) | 11 / 128; 5 refused (duplicates, connection id 5 does not exist, cut off) |
| npc-view-variant-wording | same view; variant wording | 0 / 622; none refused | 1 / 49; none refused | 12 / 93; 16 refused (`update_object`: item_type fields, an NPC's position cannot change after creation, cut off) |
| interacting-lines | group lines "interacting at X: members" (no kind, no ID); heading note: interacting = see or hear each other act, not a faction; `group_npcs` description says the same | 0 / 763; none refused | 6 / 72; 4 refused (creates of NPCs that exist, cut off) | 36 / 142; 12 refused (duplicates, connection ids that do not exist, a connection without a name, no-op updates) |
| interacting-stats | as above + stats line "interacting groups: N" | 0 / 705; none refused | 4 / 42; 4 refused (an NPC's `location_id` cannot change, cut off) | 21 / 78; 5 refused (duplicates, `group_npcs` for NPC 9 that does not exist, cut off) |
| restored-reply-wording | as above + restored wording (reply with changes and any question not acted on, with the reason; changing nothing acceptable) | 1 / 119; none refused; made a group "Guild and Corrupt Officials" | 6 / 148; none refused | 7 / 61; 3 refused (duplicates, cut off) |
| role-output-wording | as above + `fix_request` says the Questioner does not want the answers and only tool calls change the world; `group_npcs_request` says "NPCs that start out interacting... A faction or other category is not a group."; `group_name` says "Unique short summary of what the NPCs are doing together" | 0 / 204; 23 refused: the same `group_npcs` call for NPC 1 (does not exist) repeated | 0 / 184; none refused; ended "No changes made", with its reason: "the available tools only allow defining stats for individual NPCs (`sheet`) and item types (`stats`), not for groups of NPCs" (that reason is incomplete: `update_object` can also change an NPC's background, motive, ambition, description and position, and a location's description) and "the current groupings are based on location and interaction" | 16 / 53; 15 refused (a location without location_kind, connections without name, duplicates, an item with a nonexistent item_type) |
| bundle-1 | NPC lines "at X, position; interacting with nobody / with npc N" (no group lines, no group count in the stats); `fix_request` says the Questioner reads the reply, in 20 to 60 words; `name` required in the create schema; the rest as role-output-wording | 2 / 44; none refused; two `group_npcs` calls (Guild + Corrupt Official, smugglers + Mother Wick); reply says the "six groups" question "was unclear" | 2 / 33; none refused; reply: "I've grouped The Guild and The Smugglers as distinct factions", question "wasn't clear" | 9 / 60; 4 refused (duplicates, cut off); none for a missing name |
| bundle-1, seeds 0 to 2 (bundle-1-seeds.log) | as bundle-1 | seed 0: 2 / 44, none refused. seed 1: 0 / 690, none. seed 2: 4 / 121, 2 refused (`group_npcs` for NPC 1, "Player Party") | seed 0: 2 / 33. seed 1: 0 / 70, "the question is based on a misunderstanding", no changes. seed 2: 0 / 76, "groups are not yet defined", no changes. None refused | seed 0: 9 / 60, 4 refused. seed 1: 1 / 120, 3 refused. seed 2: 9 / 84, 5 refused (duplicates, an NPC's `location_id` cannot change, `group_npcs` for NPC 8) |
| bundle-2, seeds 0 to 2 (bundle-2-seeds.log) | bundle-1 + `create_object` says "Only for objects not in the list; change one that is with update_object" + `group_npcs` NPC IDs "of NPCs in the list. Player characters are not NPCs." | seed 0: 3 / 72, none. seed 1: 3 / 62, 7 refused (a location that exists, an NPC's `location_id` cannot change, cut off). seed 2: 3 / 59, none. Re-grouped NPCs in all three, naming groups like "Guild Enforcers" | seed 0: 0 / 80, declined with reason. seed 1: 2 / 36, grouped NPCs. seed 2: 2 / 56, grouped NPCs. None refused | seed 0: 3 / 53, 2 refused. seed 1: 6 / 77, 3 refused. seed 2: 9 / 54, 4 refused (duplicates "connection 2 already leads", "item_type 2 exists", a location without location_kind, cut off). No `group_npcs` for NPC 1 or 8 in any run |
| bundle-3, seeds 0 to 2 (bundle-3-seeds.log) | bundle-2 + answer-first in `fix_request`: "For each question, first decide what answer would make sense for this world. Then use the tools only for the changes that make the objects tell that answer or make the setting more believable." | seed 0: 0 / 696, no calls, reasons aloud ("only one location where the six NPCs are present"). seed 1: 0 / 717, same. seed 2: 2 / 46, grouped NPCs | seed 0: 3 / 34, "grouped the NPCs into three factions". seed 1: 3 / 35, same wording. seed 2: 3 / 53, added combat stats to two NPCs and asked "Do you want the smugglers' boats to have specific stats too?". None refused | seed 0: 6 calls, error: 32 inferences without a reply, 35 refused. seed 1: 7 / 142, 4 refused. seed 2: 8 / 48, 16 refused (duplicates, missing name or location_kind, an NPC's position or location_id cannot change) |
| bundle-3 + test world positions (bundle-3-positions-seeds.log) | as bundle-3, and each test-world NPC has a position that matches its location (before: all six had "near the quay", including the three at the Bell Cellar) | seed 0: 2 / 42, none refused. seed 1: 4 / 83, none (grouped them "at The Stagnant Pool", an unrelated place). seed 2: 3 / 71, none | seed 0: 2 / 78, 2 refused, the reply repeated the Questioner's message back. seed 1: 3 / 48, "three distinct factions". seed 2: 13 / 202, 11 refused ("I cannot retrieve group stats directly") | seed 0: 6 / 74, 4 refused. seed 1: 10 / 47, 4 refused. seed 2: 6 / 66, 11 refused (duplicates, missing location_kind, nonexistent location 4) |

"Cut off" = the 1024-token output limit was reached in the middle of a call.

Test passes (no refused call, reply of 10 to 60 words): bundle-1 seeds 2/9; bundle-2 3/9; bundle-3 4/9 (where 1, stats 3, five 0); bundle-3 with fixed positions 2/9 (where 1, stats 1, five 0).
No-call replies of about 700 words in "where": bundle-1 seed 1 (690), bundle-3 seeds 0 and 1 (696, 717); none in bundle-3 with fixed positions. Every NPC had the position "near the quay" in the runs before the fixed positions, including NPCs at the Bell Cellar; one reply said all six NPCs were at Saltgate Quay.

Group edits (`update_object` with `object: "group"`): 6 in facts-plus-variant, with the group listed
as `- group 1 Name, at X`; none in any run that listed groups as NPC lines or as "interacting at X"
lines. Several things changed between those runs.

## End-to-end runs (`the_real_model_creates_and_reviews_core_objects_from_a_summary`)

- new-wording: reached `ready=true` for the first time (33 inferences, 390 s); failed on refused calls
  (duplicate creates, a connection without its ends, a cut-off create, `group_npcs` for an NPC that
  does not exist, `update_object` on groups, `core_objects_created` called before everything was reviewed).
  Also found a real bug: a waiting Adventurer was placed in a group that no longer existed (fixed, with
  a test).
- old-wording (original `fix_request`): killed before it finished; no result. In the part that ran, the
  Questioner's `core_objects_created` was refused five times in a row and a request overflowed the
  context after compaction ("requested 4097, kept 0 raw messages").

## Other results of the day

- Giving the Storyteller `read_object`: never called in 29 inferences (removed).
- Seed 0 after compaction repeats one update 11 to 13 times.
- The tool schema for `update_object` was printed and leaves `group` out of the `object` enum.

## A Claude subagent's reading of the input (leads, not findings)

A Claude subagent was given only the exact system and user messages of the first request of the
"where" case from role-output-wording (no output, no theories) and asked what it found confusing. It is
an LLM: it does not know the game or what the Storyteller model would do, and its points are guesses and
leads. What it said, checked against the input only where noted:

- Group meaning: the list shows six lines "interacting at X: one NPC", three NPCs at the Quay and three
  at the Cellar on separate lines, which it read as contradicting "interacting = can see or hear each
  other act". It could not tell whether NPCs at the same place share a group. (The list does show this;
  the test world's NPCs each start in a group of their own.)
- It cannot see what exists: the list has names only, with no NPC positions, group descriptions or
  notes, so it said it could not honestly decide that "the objects already answer it" (the condition
  under which changing nothing is allowed). (Checked: true of the list.) It also has no read tool.
- "The Questioner does not want the answers" next to a question asking for an answer.
- Who reads the reply and whether it gets another turn after tool results was not stated to it. It also
  quoted the generic tool wrapper "If there is no function call available, answer the question like
  normal ... do not tell the user about function calls" as sitting against "reply with a summary of the
  changes".
- The Corrupt Official and the Stagnant Pool are in the list but not in the summary; items: 0 while the
  summary says players arrive with the writ. (Checked: true.)
- What it said it would do first: merge same-place NPCs into groups with a position text.

The recorded output of that same request (inference 1) called `group_npcs` for NPC 1 and the NPC "Corrupt
Official", and its reasoning noted "there are only 6 *NPCs* listed as interacting, not 6 groups".

## Ideas to try, per problem (2026-11-14)

Each is a guess to test, not a known fix. Metrics: "where" and "stats" cases end with a short reply and
no refused call, ideally changing nothing or only an NPC background/position; "five" has no refused calls.

1. Six single-person "groups" read as contradicting "interacting".
   a. Show each NPC as one line with where it is and who it is interacting with ("alone" if nobody);
      no separate group lines at all.
   b. Make the test world's NPCs grouped as its summary describes (what staged creation produces).
   c. Drop the "interacting groups: N" count from the Storyteller's stats.
2. It cannot see what already exists.
   a. Show each NPC's position text on its line.
   b. Show short descriptions (costs tokens in a 4096 context).
   c. A read tool (tried before for another problem; never called).
3. It does not know who reads its reply.
   a. Say the Questioner reads the reply.
   b. Put the 20 to 60 word range in the fix request, next to the reply instruction.
4. Refused creates ("needs name", "needs location_kind").
   a. Mark `name` required in the create schema (every kind needs it).
   b. Leave as is; check whether the refusals come from batches cut off at the output limit.
5. Repeating one refused call (23 times) and asking the Questioner questions.
   a. Say the reply is not read as a conversation (3a covers part).
   b. Answer-first step the user asked for (not yet in the wording).
6. Storyteller notes are not available to it (declared, not built): an NPC's background text is the
   current place for such information.

## Wording tried and not kept in prompts.toml (2026-11-15)

Left out of the commit because none of it has a result that shows it helps (see the runs above).

`fix_request`, the answer-first version used in bundle 3 (the committed one asks for what changed or why nothing did):

> The Questioner reviewed the world and asks:
> {questions}
> The Questioner does not want the answers; its questions only point at where the setting could be better. Only tool calls change the world; text you write changes nothing. For each question, first decide what answer would make sense for this world. Then use the tools only for the changes that make the objects tell that answer or make the setting more believable. Then reply to the Questioner, who reads it, in 20 to 60 words: a summary of the changes you made and any question you did not understand or did not act on, with the reason. Changing nothing is perfectly acceptable when a question does not make sense or the objects already answer it, provided you give the reason.

`create_object` description, one added sentence after the field list: "Only for objects not in the list; change one that is with update_object." Duplicate creates of existing objects still happened in every run with it.

`create_object` schema: `name` added to the required list beside `description` (committed code requires `description` only). Not measured. `ObjectKind::fields` (`src/store/authoring.rs`) already lists which fields each kind needs to be created; group has none.

## What was verified when the tree was cleaned up (2026-11-15)

Run on the tree that was committed: the stats line without a group count, the Storyteller's object list
with no group lines (each NPC line shows location, position and who it interacts with), `group_locations`
as a compile-time checked query, the "interacting, not a faction" wording of the `group_npcs` request, tool
description and arguments, and the test-world NPC positions.

- Full default test suite (`cargo test --bin cairnworld`): 280 passed, 0 failed, 25 ignored (the
  real-model tests), 42.55 s of test time.
- `a_world_is_generated_from_a_seed_into_reviewed_objects_and_then_opens_play` was changed to the new
  stats text and the new NPC line, and passes.
- Not run on this tree: any real-model test. The real-model runs above used earlier states of the same
  list format and `group_npcs` wording together with the `fix_request` and `create_object` wording listed
  above, which are not in this tree. No real-model result exists for the committed combination.
- `cargo xtask quality` was not run for this change.

## Questioner review, `the_real_model_creates_and_reviews_core_objects_from_a_summary` (2026-11-15)

Facts from the inferences recorded in the test database, one run per row. "Marks" are
`mark_object_reviewed` calls. The Storyteller's "response to questions" is its turn after the Questioner
calls `ask_questions`.

| Run | What was different | Observed |
|---|---|---|
| A | commit 53e8482, `review_request` unchanged | Stopped by hand at inference 97. 140 `read_object`, 0 marks, 10 `core_objects_created` (all refused: "Not yet reviewed: …" listing all 14 objects). The engine refused the next request at inferences 28, 33, 41 and 49 with "model request needs 4097 tokens but the fixed context capacity is 4096"; the next chat began with a summary saying "All reviewed objects … are complete … Action: Call `core_objects_created` … Refused: None" above an object list with all 14 objects unreviewed. |
| B | `review_request` says to review one object at a time, reading then marking before the next | Stopped by hand at inference 349: 17 reads, 40 marks, 27 `core_objects_created` (refused), 77 `ask_questions`. The Questioner asked "Is connection 4 between The Bell Cellar and The Tide Chamber?" in identical form at inferences 336, 339 and 342, and the Storyteller answered "Yes, connection 4 is between …" in text with no tool call each time. `core_objects_created` was refused with "These locations cannot be reached from Bell Cellar: The Tide Chamber". Connection 4, named "Cellar to Tide Chamber", ended at location 5 (The Drowned Bell); The Tide Chamber is location 6. The Storyteller's object list showed connections by name only. |
| C | B plus each connection's two locations and travel time in the Storyteller's object list | Stopped by hand at inference 93: 13 reads, 11 marks. Responses to questions at inferences 43 to 73 each made `update_object` or `create_object` calls and then replied. At inferences 80, 87, 90 and 93 the Storyteller replied "I've updated Mother Wick's description …", "I've updated the Bell Cellar's description …" and so on with no tool call. |
| D | C plus `fix_request` saying the Questioner does not want the answers and that only tool calls change the world | cargo FAILED (the test's check for refused model output). 90 inferences, 20 reads, 15 marks, 7 `ask_questions`. Responses to questions at inferences 25 to 49 made calls; at 55 and 62 the Storyteller replied "I cannot create a new group or update existing NPC groupings using the available tools" to questions about groups. At 65 to 71 the Questioner read 5 NPCs, an item type and an item without marking any (input 4007 tokens), the next request was refused for size, then after a summary it marked the item type and the item and called `core_objects_created` (inference 76, refused, listing the unreviewed locations and NPCs); it then read and marked those and called `core_objects_created` again at inference 89. cargo reports 12558 s for the test. The 8 refused outputs: connection created without `name` (twice, inference 1), an NPC create cut off at the length limit (5), creates of NPC 3, NPC 4 and item type 1 that already exist (12, 13, 20), `group_npcs` with NPC id 1 which does not exist (16), and the early `core_objects_created` (76). |

Run D is the committed combination.

## Wrong world facts in the Storyteller's and Questioner's summaries (2026-11-15)

Run D's failed creation steps were examined from the exact recorded inputs. Four subagents each read one
input and one output (leads only; I then checked the quotes below against the inputs myself).

Observed in the inputs:
- Input 1 (connection created without `name`): `create_object`'s `required` list is `object` and `description`; `name` is described only as "Unique name."; the request says "Give every field a value."
- Inputs 12 and 16 (NPC create for an NPC that exists; `group_npcs` with NPC id 1): the first message is a model-written summary saying "Missing Objects: Tamsin Reed, Captain Brannoch" and "NPCs Created: Ysolde Varn (1), Old Pell (2)", while the object list in the same request shows npc 2 to 6 including both. The refused calls used the summary's ids and names.
- Input 70 (Questioner reading seven objects without marking): its summary says "Bell Cellar: Reviewed" while the list marks it `[ ]`.
- The message the game sends to make an agent write the summary that replaces its old chat contains only that old chat and the instruction to summarise it: no system text, no tools. That is an earlier agent's decision recorded in a comment in `src/compaction.rs` (measured on the real model for role and tools only), not something `user_declarations.md` says; its "Chat compaction" section says the message is built from "the range being compacted plus a summarise prompt" and that the prompt "needs to implicitly know what information will always be static and up to date". The instruction says "keep the facts" and "drop … the current state of the world, which is shown again".
- Summaries 8, 11, 15 and 19 of the Storyteller's creation chat came 12 inferences apart or less; the requests before them were 3809, 3882, 3490 and 3293 input tokens.

Experiment (a temporary test, since removed, that re-sent five recorded summary requests to the real model:
inferences 8, 11, 15, 19 of the Storyteller and 73 of the Questioner, three seeds each; at the recorded seed
the unchanged request reproduced the recorded summary word for word):

| Summary instruction / extra input | Storyteller summaries (12) that list objects with ids | Storyteller summaries (12) saying Tamsin Reed and Captain Brannoch lack objects (text match) | Questioner summaries (3) |
|---|---|---|---|
| unchanged | 12 (11 with ids) | 5 | all say objects "Reviewed" |
| names state, instructions and tools as shown again | 12 (11 with ids); added "Standing Instructions" and "Tools" sections, some tools invented | not counted | not run |
| no mention of facts, state, instructions or tools | 1 (0 with ids); one summary leaked its own reasoning | 3 | all say objects "Reviewed" |
| unchanged, plus the request's state (summary and object list) as a system message | 12 | 7 | 1 correct ("NPCs (2-6) and Item (1) are pending review"), others say "All reviewed" |
| no mention of facts etc., plus state | 0 | 7 | the summary read said NPCs reviewed |
| "which objects exist and which are reviewed is listed above … so the summary leaves it out", plus state | 0, an "Existing Objects" line instead | 8 | lists remaining tasks instead of saying all reviewed |

No variant stopped the earlier summary's wrong status line being carried into the next summary.

## `name` in `create_object`'s required list (2026-11-15)

Bug: the Storyteller creates connections without `name`, which the game refuses ("Not created. A connection needs name."). In the recorded input of inference 1 the schema's `required` list was `object` and `description`.

Test: a temporary test (since removed) sent that exact recorded request to the real model with the recorded seed plus 0 to 7, and counted `create_object` calls without `name`.

| `create_object` schema | Calls without `name` | Connection calls without `name` |
|---|---|---|
| `name` not required (as committed) | 16 of 46 | 16 of 16 |
| `name` required | 6 of 46 | 6 of 18 |

Three of the eight seeds still left `name` out of every connection call. `ObjectKind::fields` lists `name` as needed for every kind that can be created. The default suite passes (280) with the change.

## Summary instruction without "keep the facts" (2026-11-15)

Bug: the summaries an agent writes to replace its old chat listed the world's objects with ids that did not
match the live list (12 of 12 Storyteller summaries listed objects, 11 with ids). Change: in
`[compaction] summary_request`, "keep the facts, decisions and open questions that still matter" became
"keep the decisions and open questions that still matter", and the sentence dropping standing instructions,
tools and "the current state of the world" was removed (it named things the model writing the summary
cannot see).

Result on the same 12 recorded requests, three seeds per request: 1 of 12 summaries listed objects, none
with ids. Direct checks: `a_summary_of_a_stuck_tool_loop_keeps_the_task_in_progress` passes before and after;
`a_summary_of_the_storytellers_response_to_questions_mentions_a_note` is 0 of 1 before and after. The
default suite passes (280).

Not measured: summaries of the Game Master and NPC agents, which use the same instruction, and the wrong
status lines copied from an earlier summary (5 to 8 of 12, unchanged by this).

## Summarising with the agent's own normal system message and tools (2026-11-15)

`user_declarations.md` (Chat compaction) says the inference that writes a summary is made by the same agent,
with its same normal system prompt. The code sends only the old chat and the summarise instruction.

A temporary test (since removed) added a recorded normal request's system message and tools in front of the
five recorded summarise requests, with the current wording (no "keep the facts"), three seeds each:
- Storyteller (inferences 8, 11, 15, 19; system message and tools from the recorded request 12): 12 of 12
  came back as text, none as tool calls. 4 of 12 listed objects with ids (the same wrong ids as before),
  8 of 12 still said Tamsin Reed and Captain Brannoch lack objects.
- Questioner (inference 73; system message and tools from the recorded request 74): the engine refused the
  request: "model request needs 4097 tokens but the fixed context capacity is 4096".

## Compaction as the declared design: the agent's system text and state in the summarising request (2026-11-15)

Change: the message that makes an agent write its summary now starts with the system text and per-request
context of the inference that made the compaction due (`Store::standing_segments`). A CPU test checks that
the request starts with those and carries no tools.

Observed in `the_real_model_creates_and_reviews_core_objects_from_a_summary`:
- With the tools included as well, the run failed after 324 s: the Questioner called a tool instead of
  writing the summary ("compaction inference returned tool calls instead of summary text"). The Storyteller
  had not done this on the recorded requests. The tools were left out.
- One run with the tools left out, rebuilt and run to the end: 61 inferences, 6 summaries, 17 reads, 18
  marks, `core_objects_created` accepted on its second call, 296 s, and cargo FAILED on 6 refused outputs: a
  connection without `name` three times, a create of an item type and an item that exist ("Guild Writ"), and
  the early `core_objects_created`. The Storyteller's summary #9 listed all five NPCs as created, matching the
  objects. The run before this change had 90 inferences and 8 refused outputs, including creates of NPCs that
  exist, `group_npcs` with NPC id 1 and a creation cut off at the length limit; none of those three appeared.
  One run each.
- The Questioner's request sometimes needed 4097 tokens with the system text added; the compaction retried with
  one more raw message each time, as declared.

Review wording tried and not kept: on the recorded request at the Questioner's second step (it had read
Location 1 and then read Location 2 instead of marking Location 1), 4 of 8 seeds read on with the committed
wording and 6 of 8 with "read an object, then before reading the next either mark it … or ask_questions …".
The model's recorded reasoning at that step says Location 1's description lacks the tide and the bell, and "Let's review the next object".
