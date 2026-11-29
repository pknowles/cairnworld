# Agent tuning: known failures of agent behaviour

Status: in progress. These are measured failures of the current agents that
need prompt/context tuning once the features they depend on exist. Follow the
[AGENTS.md checklist](../AGENTS.md#post-feature-and-pre-commit-checklist) and
[prompt standards](../prompt_standards.md): read the full model input of a failing
run, find the cause, change context, replay on the real model.

## HIGH SEVERITY: the GM cannot see other groups, so it cannot merge correctly

Decided with the user (2026-11-05; user_exerpts.md): the GM's `GmScene`
([src/store.rs](../src/store.rs)) gains the other active groups at its location, each as a
group id and its characters (id and name) only. No group description or position: groups have
none. Merge when characters of different groups could perceive each other; split when
characters move away. `split_group` already acts on the GM's own group (it takes no group id).

Done: the packet lists the other groups; the tools are `split_group` (a new group),
`move_to_group` (into an existing group; every character of the group moving is a merge) with the GM
naming the groups, made unique when they clash; the tools act on the acting character's current
group; mistral.rs's Qwen parser needs an optional integer's schema type to be plain (`"integer"`,
not `["integer","null"]`), which the schema normaliser now does. Do not add string-to-integer
coercion in the game for it.

Still open (user, 2026-11-05: the GM must regroup characters; the ignored test is
`the_gm_regroups_characters_as_they_move`, `CAIRNWORLD_REPEATS=N` for seeds). Results are in
experiments/0009-group-tools.md. Joining another group, alone or as a group of eleven, now works; walking off
and back are mostly right.
Where each tool applies is stated in its description (split: "go off where no other group is"; move:
"go to where its characters are"). Measured with four cases, 3 seeds, 11 of 12 right against 2 of 12 for
the earlier wording; walking back missed once. The empty-list shortcut on `move_to_group` was not used by
the GM in any run and was removed; a fair test of a whole group merging because one character moved into range made
no merge call (experiments/0009-group-tools.md). Open: the GM does not turn "now in range of another
group" into a merge.
A live chat (experiments/0011-live-chat-group-changes.md) found the GM never split in nine turns once
earlier turns were looks and speech, though it splits 15 of 15 as a first turn, and that the sentence
ending every decision, "Apply the action's group changes with split_group or move_to_group.", both
causes regrouping and makes the GM call split_group after approving an action that moved nobody. Removing
it or making it conditional lost more regrouping than it saved; open.
The batched, delayed split belongs to plans/unified-game-time.md.

## HIGH SEVERITY: the GM does not regroup a party that meets a party

A character changes group only through a move the GM approves, and the regrouping applies when the
turn ends (design.md, "Moving"). `the_gm_regroups_a_party_that_meets_a_party` (ignored;
`CAIRNWORLD_REPEATS`, `CAIRNWORLD_CASE`) puts a party of three and three hidden bandits at one
location and contrasts four moves. What decides the regrouping is whether the others keep up with
the mover: a leader the party follows takes the whole party into the bandits' group, a leader who
runs ahead takes only themselves, a party that walks away together splits no one, and a leader who
walks off out of range splits.

Cause found by reading the recorded GM input (not the model): the fixture was the hut scenario with
Toma removed, so the GM was also shown Toma, a barred door, a flour sack and a group note saying
"This is one group, not several factions". Cleaning the fixture to a clearing and an ambush took the
two cases where the party walks away or the leader leaves from 0 of 3 to 6 of 6 (3 seeds each, two
runs). Not yet right (0 of 6): the GM given a leader the party follows forms a new group
(`split_group`) instead of joining the bandits' group, though it picks the bandits' exact position;
and when the leader runs ahead it asks the player Iris whether she intervenes, which the test counts as
failure although the GM is allowed to ask. The intervention check's argument now says it names
characters of this group (the GM had been naming the hidden bandits, who are in another group, and
repeating the rejected call up to 30 times); no such loop was seen afterwards in 6 runs. Next: let the
test answer a pending intervention, then work on joining the bandits' group. Move it into
`device_suite` when it passes.

## The Storyteller loses how to answer when its history is summarised

Seen in `the_real_model_creates_and_reviews_core_objects_from_a_summary` (context 4096): the
Storyteller, fixing objects for the Questioner, filled its context, the history was summarised, and
its next request was only the summary. It then wrote a 700-word essay with no object changes instead
of the declared "very short description of what it changed". The summary had paraphrased the
request as "Update world details on..." and dropped "reply with a short note"; it also listed "open
questions", which the Storyteller then answered in prose. Declared compaction (down to no raw
messages in extreme cases) is working as declared; the summary is what lost the instruction.

What the summariser is told is part of it: "open questions that still matter" collides with a request
that is a list of the Questioner's questions, so they are kept as questions to answer; the summary
request has no role, so it cannot tell a standing instruction from one in the request; and it often
takes its own instruction ("Summarize the conversation") for the last request.

Measured on the real model with the captured turn (`CAIRNWORLD_REPEATS`): after the history is
summarised, the Storyteller carries on from the summary alone and its closing reply is counted
(`after_compaction_the_storyteller_ends_its_response_to_questions_with_a_short_note`, known failing; the world
has the captured world's NPCs and groups; a reply that never settles or is cut off counts as a
failure). Reading the real input showed the role text said "Replies are cut off after about 600
words" (essays came out at about 600 words) and the instruction to reply with a note lived only in
the request, which the summary replaces.
- Original prompts: closing replies [236, none, 75, 260, none, 562, 209, 211, 281, 223] words,
  median about 220, 0/10 within 10 to 60 words, 2 failures.
- The 600-word sentence removed from the role and a standing line in the object-phase state
  ("You make and change the world's objects with your tools. When a request is done, reply with a note
  of 20 to 60 words on what you changed."): [98, 202, 29, 47, none, 236, 100, 93, 130, 121],
  median about 100, 2/10 within the range, 1 failure. Kept; replies are notes about changed objects
  but still about twice the range. Not separated: which of the two changes did it.
- Tried alone and not kept (summary wording, 5 seeds, on an earlier world that lacked NPCs, so only
  roughly comparable): the next turn sees only the summary and no "open questions" 1/5; the
  summary framed as the agent's own 1/5.
- What a summary mentions (`a_summary_of_the_storytellers_response_to_questions_mentions_a_note`, 10 seeds):
  current 0/10 (150 words); "the last request in its own words, including how it says to finish"
  8/10 but 318 words (the model copies the whole request); one sentence plus how to finish 2/10;
  reordering `fix_request` 0/10. Replaying a recorded compaction cannot test a summary prompt: replay
  reuses the recorded text.
- The `description` argument "What it is like, in 20 to 40 words." (kept): [none, 191, 42, 42, 85, 359,
  81, 71, 78, 31], median about 78, 3/10 within 10 to 60 words, 1 failure. Weak evidence over the
  previous median of about 100.
- Seed 0 repeats the same three `update_object` calls 11 or more times after compaction. The result
  now says so ("Not changed. connection 1 already has those values.", kept as a truthful tool result) and
  the model still repeats the call. The tools can do the summary's remaining work (`update_object` for
  the boat and the Corrupt Official, `group_npcs` for where groups are), so it is not impossible. The
  input at the third repeat has the object list as names only, no `read_object` (the Questioner has
  it), a summary that does not say which of its remaining tasks are done, and a history of only
  its own three calls cycling.
- Tried and removed: giving the Storyteller the Questioner's `read_object`, seed 0, same test. The
  model never called it in 29 inferences. That does not show whether it lacked the information, did not
  notice it lacked it, or did not know to fetch it. That run did not repeat connections 1 and 2 but still made four refused calls (an
  `update_object` on a group, a `group_npcs` for NPC 1 that does not exist, a `create_object` for a
  boat that exists, a no-op update), and its closing reply was four bullets of about 85 words.
  One seed each, on different prompts, so the loop's cause is still unknown.
- User direction (2026-11-14): "where do the groups congregate" is a world summary or NPC background
  question; during object creation the Storyteller should first answer the questions for the setting,
  then change what does not tell that, and may say a question makes no sense or is already answered.
  A group has only a location; each character has its own position inside it. Neither the Questioner
  (reading an NPC) nor the Storyteller (object list of names) could see either, so the NPC read now
  shows group, location and position (no test yet checks those fields). Candidate `fix_request`,
  NOT adopted until measured against the current one in the end-to-end test: "First work out, for each
  question, an answer that fits this world. Then change the objects that do not yet tell those
  answers. A question the objects already answer, or that makes no sense for this world, needs no
  change." with the standing note ending "on what you changed, or why you changed nothing". The
  current `fix_request` still says "a short note", which breaks the numeric-range rule.
- Targeted test `the_storyteller_responds_to_the_questioners_questions_in_one_turn` (the real response to the questions on the Saltgate
  world, fixed questions, no compaction or Questioner; about a minute a case; one seed). Case "where
  groups are" ("Where exactly do the six groups congregate?"), each row one run:
  - candidate wording, no group locations shown: created a "Saltgate Quay" location and answered "all
    six groups congregate at the Quay" (invented). Not working.
  - variant wording ("For each question, say whether the objects already answer it for this world, or
    whether it makes sense for this world at all. Change objects only for the questions that remain, so
    the objects tell the answer."), no locations: 805-word reply thinking aloud; its own words: "the
    groups are not explicitly tied to specific locations in the object definitions provided".
  - current wording + group locations in the Storyteller's object list: 9 calls, extra locations created.
  - variant wording + group locations: 0 changes, 52-word note "No changes are needed; the objects
    already answer the question", correct locations. Works for the idea. It first made 6 `update_object`
    calls on groups (refused), which the test counts as a failure; listing groups without IDs did not
    stop it (the model invented IDs).
  - Only the group locations are adopted (a fact). The variant wording is not: one seed, one case,
    and not yet checked against the end-to-end test or the other cases ("stats of groups" got 6 refused
    calls putting NPC stats on locations; the five questions fill the 1024-token cap with creates).
  - The test world's first location is now named as the summary marks it ("Saltgate Quay"); before, the
    game's reminder that a marked name had no object made the Storyteller create it in every case.
- Seed 0 after compaction with that: still loops, now only on the boat (13 identical updates). The
  summary's first remaining task is the boat and nothing the Storyteller does can tick it off.
- The end-to-end `the_real_model_creates_and_reviews_core_objects_from_a_summary` reached the end for
  the first time (33 inferences, 390 s) and failed on a real fault: a waiting Adventurer was placed in
  the lowest-numbered group even when that group had been removed (emptied by `group_npcs`).
  Fixed with a test. It then fails only on refused calls, which the real-model tests now treat as
  failures: creating what exists (2), a connection without its ends, a cut-off create, `group_npcs` for
  an NPC that does not exist, `update_object` on a group (3), and calling the review done too early.
- Group edits (2026-11-14), observations only: the `update_object` schema printed from the real
  definitions leaves `group` out of the `object` enum, and the model still sent `object: "group"` (6
  calls in one turn) when the object list showed `- group 1 Name, at X`. In the 5 runs (one seed each)
  where groups were not listed that way, it made no group edit. Several things changed between those
  runs, so which change mattered is not known.
- Wording that exists in the Storyteller's input and may matter (hypotheses, untested one at a time):
  the stats line said "groups: 6" for both agents; `group_npcs_request` said "NPCs that belong together";
  the `group_name` argument said "Unique name of the new group" (one run named a group "Guild and
  Corrupt Officials"). Absent from the input: any statement that the Questioner does not want the
  answers, or that only tool calls change the world; the Storyteller's request said the Questioner "asks".
- Every targeted run of the day, all three cases, with refused calls, is in
  experiments/0012-storyteller-response-to-questioner-questions.md. The summary below is only the "where groups are" case
  (logs were in `target/tmp/keep`, not tracked):
  - groups shown only through their NPCs ("at X, together with npc 3"), current wording: no group edits;
    re-grouped NPCs with `group_npcs` (105-word reply) and grouped an NPC that does not exist.
  - same view + variant wording: 0 changes, 622-word think-aloud, "the groups are not yet created".  - group lines "interacting at X: members" (no kind, no ID) + a heading note saying interacting means
    see or hear each other act, not a faction + `group_npcs` description saying the same: 763-word
    think-aloud, 0 changes, counted 3 places against the question's "six". "Stats of groups": 6 refused
    calls. Five questions: 36 calls, 4 refused. With the stats line changed to "interacting groups: N":
    705 words, 0 changes; stats 4 refused; five questions 21 calls.
  - `fix_request` "Use the tools for whatever the questions show is missing. Then reply ... reason.
    Changing nothing is perfectly acceptable ...": created a group "Guild and Corrupt Officials" and said
    "this clarifies that the six groups congregate at two locations" (119 words); stats: wrote sheets for
    all six NPCs (148 words); five questions: 7 calls, duplicate creates refused.
  - In none of these runs did it end by changing nothing with a reason, except the one earlier
    "facts + variant wording" run. Not yet tried: the answer-first step the user asked for (answer each
    question for the setting, then change objects).
  - A rewrite of `fix_request` once dropped the declared reply and reason (user_declarations: the final
    message summarises changes and any rejection or misunderstanding; no action is acceptable with a
    reason). Check wording against the declaration before testing.
Next to try, one at a time: those refused calls, one seed, and the summary's undone-task list.

## Whole-suite test time

Trims made: character creation ends at the GM opening (the GM-take coverage is in the GM and
intervention scenarios), committed-take cases share the player-routing scenario, the compaction
conversation has one plain turn, and the scenario that asked the model to call each tool by name
was removed (no real game asks that; tools are exercised by the real requests of the other scenarios). Not yet timed on an idle GPU:
the untrimmed suite was about 270 seconds of device scenarios plus 25 seconds of scripted tests, and a
run on a busy GPU took 467 seconds, so judge it from `nvidia-smi` showing the GPU idle.

## The GM names the wrong character in an intervention check

Players can be asked (plans/archive/player-replies.md), but the GM must name them. The GM's
input in the test is valid: the scene lists every character with an id (Mara 1, Toma 2, the
acting player 3, the player to ask 4) and the note names the player to ask. Over 60 GM-only
samples (30 per case; the game in that test used greedy sampling, not production sampling, until
2026-11-05, and varied only by random character names) the GM named the right id 54 times, Toma 3 and
the acting character 3 (the tool refuses that, so nobody is asked). The first note said the
other player was "beside the sack" while the scene text puts Toma beside the sack; that
contradiction caused part of it (51 right, 8 Toma, 1 actor), and the note now says the player
stands next to the acting one. The remaining wrong picks have no known cause. One difference
worth testing: a player's name carries a random handle ("Adventurer35") unrelated to its id
(4). Runnable: `CAIRNWORLD_REPEATS=20 cargo test a_player_answers_the_gms_intervention_question
-- --ignored --nocapture`.

## The GM approves an ask that is not a question

Direction (user, 2026-11-03): fix the characters misusing `ask` first; the GM correcting
it is a bonus, and no page of rules is worth adding to the GM. Requirement: `ask` is an
explicit question to the GM, and the GM rejects, with a reason, an ask that is not a
question or that it cannot or may not answer.

Now: an ask is judged in a request of its own that offers only `answer` and `reject_action`
(`gm.ask_role`). Measured on the real model at production sampling, 20 samples each: a real
question answered 20/20, an unanswerable question (the story's end) rejected 20/20, an action
rejected 20/20, but speech sent as an ask answered 17/20 and a request to another character
20/20. Before this request existed the GM approved nearly everything sent as an ask.

Tried without gain (experiment 0008): GM role and tool wording, a separate tool, "is it a
question" framing, a neutral instead of an asserting request line (an action then answered
13/20), and the criterion on the tool descriptions (the unanswerable question then answered
20/20). Not tried: `answer` requiring the question it answers to be quoted.

Cause found (experiments/0010-ask-precedent.md): the GM repeats whatever it decided on the
previous submission, whatever the new one says. Its earlier asks stay in its history, so in a
run of submissions the answer to the one before is the strongest cue. Asks put in the order
non-questions first were all rejected correctly and then the real questions after them were
rejected too (8 of 8 wrong); in the original order 2 of 24 were answered wrongly. Moving the
rule next to each submission did not help. A fix that does not depend on the model resisting
its own precedent keeps earlier ask decisions out of the history an ask is judged against
(for instance judging it on a chat forked from the group's head and dropping it afterwards).
That changes where the GM's history is kept, so it is the user's call; it was not built. With
each ask in a fresh game, 20 of 24 decisions were right and the 4 wrong were one request written
as a statement ("Mara asks the Adventurer to retrieve the flour from the hut."), answered every
time. Left open: the scenario stays an ignored requirement.
Runnable check: `cargo test the_gm_answers_a_question_and_rejects_any_other_ask -- --ignored`
(`CAIRNWORLD_REPEATS=N` for seeds).

## The GM narrated a spoken line before approving it (fixed)

2026-11-21: the device suite's listener scenario failed once, and repeated alone it failed 13 of 100
seeds with the GM durations in place (and 0 of 40 with the old approval tools): the GM's first call
was a narrate tool narrating the spoken line, which was refused ("action 1 is not yet approved or
rejected"); it then approved and narrated nothing. Not caused by one argument: dropping `seconds`
from `approve_action` alone failed 5 of 40, from `approve_move` alone 4 of 40, and shortening
`approve_action`'s description 9 of 40. The role text never said how speech is approved, so it now
says "approve it if it can happen (speech with approve_speech)": 0 of 80 seeds.

## The GM does not plan for what a long move passes

Measured 2026-11-21 with `the_gm_handles_a_long_move_that_meets_a_party` (ignored; `CAIRNWORLD_REPEATS`).
Rowan is at a clearing where the twenty minute path to a mill passes, five minutes along, the brush
where bandits (another group) lie hidden; the GM's notes say so. The GM runs only when the move is
approved and when it ends. In 12 of 12 runs it approved the whole walk as one 1200 second move
and, when it ended, narrated arriving at the mill with no encounter and no regrouping. Telling the
GM in `approve_move`'s description that it is asked again when the move is over changed nothing
(0 of 6). So the GM does not split a move into stretches to check each one, and cannot with these
tools: `replace_activity` carries no position, so a second stretch would lose where the character
ends up. The user proposed (2026-11-21) giving an activity a time at which the GM is asked to check
it before it ends, which is built (plans/unified-game-time.md); what follows is how the real GM
uses it.

What made the GM use the check (2026-11-21 and 22, `the_gm_handles_a_long_move_that_meets_a_party`,
bandits hidden in brush five minutes along a twenty minute path, 8 to 16 seeds each, approval only
unless stated). The first scenario contradicted itself (the bandits were listed at the party's
start), which alone kept the GM from noticing them. Then, one cause at a time:
- The result the GM reads after approving a move said "Apply the move's group changes with
  split_group or move_to_group", for every move, so it split the mover off at once in 12 of 16
  runs; a long move now gets "The move has begun" and 0 of 16 split (a long move cannot change
  groups until it is over). Found by giving a reviewer the complete input.
- Writing down first what to look at (`check_for`) made the GM name the brush and the bandits in 16
  of 16 runs, but it still gave the move's full length as the time in 13 of 16.
- The scene says "five minutes along" and the argument wanted seconds: asking for minutes (`check_after_minutes`)
  gave 5 in 16 of 16. Rewording the argument, a role sentence about not being asked again, and a
  separate tool alone (0 of 8) had not moved it.
- At the check the GM only narrated until the request said to apply what has changed with its tools;
  then it said how far the character got with `update_position` in 8 of 8.
- `approve_move`'s `position` described as "where the character is when the whole move is over" (was
  "once the move is over") gave the destination as the end position in 8 of 11 runs, against about
  4 of 12 before; about a quarter are still wrong.
It also does not stop the walk (`replace_activity`) at the encounter.

Merging when characters cross paths (user, 2026-11-23: seeing another group is an interaction, the
groups merge, the GM decides who sees whom first, those who see choose whether to respond). Reading the
GM's context at the end of a move showed it understood the situation ("Rowan is now within reach of
the bandits", "the bandits can now see them") yet only narrated it. Two causes: the role said a
group's members "can all perceive each other", which contradicts hidden bandits Rowan cannot perceive,
and the end request's "apply what has changed with your tools, such as ..." was optional-sounding
next to "narrate". Now the role says members can interact with each other, the GM decides what each
notices, and different groups that might notice or interact are joined with `move_to_group`; the end
request names `move_to_group` and `split_group`. Passes by case: long move into hidden bandits
6 of 6 (0 of 8 before); woodcutters 6 of 6 (1 of 6 before); `the_gm_regroups_a_party_that_meets_a_party`
7 of 12 (the old wording 8 of 12, "who could now notice whom and who no longer could" 3 of 12);
`the_gm_regroups_characters_as_they_move` 7 of 12 (old 7, latest-wording-without-role-change 3).
Both regroup tests follow a long move to its end before checking, since it changes groups there.
Still open: some runs of those tests join Rowan to nobody or split him into a new group instead of
joining the bandits, and a few turns have a rejected model output; short (10 second) moves often get no
group call; hidden notes leak into approval narration; about a quarter of end positions are wrong;
whether those merged in then choose to respond is not examined.

## The GM underestimates how long long actions take

Measured 2026-11-21 (experiments/0014-gm-durations-valid.md). When the GM approves an action
that does not state its length, it gives far too short a duration for long ones: reading a three
hundred page ledger came out at 10 to 60 seconds, reading a four hundred page tome at 1 to 2
minutes (2 to 6 hours and 4 to 12 hours were the expected ranges, estimated blind by a reviewer).
Not a unit problem: it happened in all three forms of the argument, and one rejection said the
tome "would take many hours". Not tried: wording that asks for a realistic estimate, and whether
the lower bound of "at least 10" pulls answers to the floor. The user chose to record this and
move on (2026-11-21), shipping seconds with the conversion description.

## The GM does not call `save` for a risky move

Measured 2026-11-28 with `the_gm_rolls_saves_for_risks` (Bread Thief, whose location note says the
stealth move into the rear room "requires a DEX save"). The tool works: when the scene note said
"call the save tool with attribute dex and modifier 0", the GM called it with sensible arguments
and reasons in 3 of 3 runs, but on the safe look to the back of the house (the note was read as
covering it), not on the risky move (0 of 3), and narrated a failed save as Toma being alerted.
With the note as shipped, the GM rolled no save for the risky move in 0 of 3 runs: it approved the
move with `approve_move` and narrated it as a success. Adding "to avoid the bad outcome of a
risky choice" to the tool description (0 of 3) or "A risky action is decided by a save, rolled
before you approve or reject it" to the GM's role (0 of 3; in one run the GM wrote that the move
"requires a DEX save" and asked about it in plain text instead of calling the tool) changed
nothing, so neither was kept. The tool may also make the GM answer in plain text: in
`the_gm_narrates_the_end_of_an_activity`, 3 of 24 seeds (0, 8 and 14) had a plain-text first reply
with the tool offered and 0 of 24 without it (too few to be sure: a split like that happens by
chance about one time in four). The real-model suite uses seed 0, whose reply is plain text with
the tool offered, and it counts a plain-text reply as invalid output. Debugged against the prompt standards on 2026-11-28, reading the exact request (role, scene,
17 tools, "Rowan takes action 1: a `move` request ..."). Not yet ruled out: a contradiction in the
scene (the note says "Explain the consequence before the actual recorded roll" but a narrate tool
ends the turn). With that sentence removed, 0 of 6 risky moves rolled a save, but the laptop slept
with its lid closed during that run, so it is to be rerun. Ruled out: the action being a move (a
risky `attempt` that opens the shutter and takes the sack: 0 of 4, as the move was 0 of 4). The tool
is usable: the GM rolled two correct DEX saves, with reasons, for the safe look in one run, and 3 of
3 when the scene told it to call the tool. What it does for the risky actions is approve them and
narrate an outcome of its own (noise heard, or silent success) without a roll, and for a move it
sets `check_for` to Toma. So the GM treats the note as story material, not as a call to make.
Not tried: tying a save to the approval (as the user's InterventionCheck declaration suggests
for that tool, and a required risk field on the approval tools would also cost fewer tokens than the
tool does), and whether the tool's name is the problem.

## The GM narrates nothing when a long activity ends

Measured 2026-11-18 with `the_gm_narrates_the_end_of_an_activity` (`CAIRNWORLD_REPEATS=8`, an hour of
resting inserted for a player in the Bread Thief standoff). The GM's request is "{character}'s
activity ({activity}) ran from {from} until {until} and is over. Narrate what came of it, with a
narrate tool." It called `narrate_nothing` in 3 of 8 runs and `narrate_group` in 5, which narrated
the passing time and the scene. The declaration says the GM narrates a finished wait (for example
what the character saw), so `narrate_nothing` is probably the wrong answer. The wording "Narrate how
it went" gave 2 of 8: no measurable difference, so it was not adopted. 2026-11-20: the request now
says "Narrate the result of the activity" (the user asked for "result", matching the interrupted
activity's request): 1 of 8 narrated nothing; with the full GM tool list on the result turn
(2026-11-21): 2 of 8. Still open until a larger sample. Next to try, one at a time,
with more seeds: what the request says the GM may do (effects, partial results), and whether a
real `wait` description from the character changes the rate.

## An asked player who does not mind called `take` (fixed)

Found 2026-11-19 when adding `wait` made the device suite's "asked player who does not mind" check
fail. That check is one sample with a fixed seed, so it had been passing by luck: over 8 seeds
("I don't mind. Let him take it.") the asked player called `take` 6 of 8 times even with neither
`wait` nor `ask_gm` offered, and 8 of 8 with every tool. The model read "let him take it" as an
instruction to take. `do_nothing` now says what it is for ("Use it when the player does not object or
says to let it happen"): `do_nothing` 8 of 8 with every tool, and with `wait` and `ask_gm` removed.

## NPC chatter with three or more NPCs, and NPC reactions to the entrance narration

Measured only for two NPCs in one scene (experiments/0005-npc-chatter.md): with the
"operate a character" role and `npc.before_deciding` on every decision, a discussion
ends after about one line per NPC. Not yet measured: three or more NPCs in one group,
and what the NPCs do when the GM narrates a player's entrance (the declared flow offers
them a response opportunity with nobody to talk to). Add no filter for it; run the real
model several times, read the recorded contexts, and record the counts in the experiment
file.

## The GM leaks one side of a split to the other after a merge (fixed)

Declaration: a character may only learn what they perceived
([Observed Events](../user_declarations.md#observed-events)); after a merge the GM
holds both groups' histories but must not reveal one side's secrets to a character who was on
the other. Measured 2026-10-28 and again 2026-11-05: 2 of 4 questions leaked (a character was
told what had been said where they were not), with the group labels naming groups but not who
was in them, and the role saying only "answer it from the scene".

Fixed by context, not by asking the model to keep a secret: each group's label in a merged
history says who was in it (kept when the group retires, migration 0023), and a GM answering
an ask is shown only the groups the asker was in (`live_segments_for`, the `perceiver` of a
turn). The real-model check (`the_gm_keeps_each_side_private_after_a_merge`, in the suite as
"merge privacy") passes, and a scripted test checks the cut. Narration to several characters
still relies on the GM's recipients; only the answers to asks are cut this way.

## The player's agent answers as the character it was asked about

Measured 2026-11-27 (20 seeds of the 6 lines): 20 wrong of 120, all on the two questions to
characters ("Mara, why did you hire me?" 9 of 20, "Toma, are you badly hurt?" 11 of 20). The
scene's `npcs` list gives each character's description, so a model told only "you act for
{character}" answers from it. "Whatever the player types is what {character} says or does": 14
wrong, Toma's line still 14 of 20. A fresh subagent given the same input chose the right call, and
named the missing facts: nothing said who typed the line or that an unquoted line may be meant for
the agent or for a character. The scene wording in `prompts.toml` now states the roles (the agent
is the player's agent playing {character}; typed text is a request to the agent or unquoted words
the player means {character} to say; the agent decides which): 3 wrong of 120, Toma's line 3 of 20
(the agent asks the GM about Toma's injury instead of speaking to him).

Earlier record:

The scenario "player speech" typed lines such as "Mara, why did you hire me?" and the agent
called `speak` with `Mara says: "Because …"`, putting words in the NPC's mouth. The scenario's
characters were rolled at random, so the failure looked like luck (1 run in 6 failing); with fixed
characters it is repeatable. Cause, from the input the agent saw: its system message never said
whose character it carries out (the name was only a JSON field of the scene), and the `words`
argument's example, `Mara says in a low voice: ...`, named an NPC of the scene as the speaker.
Naming the character alone (`You act for {character}`): 9 wrong of 48 (6 before). Also replacing
the example with "your character's name and, when it matters, how it is said, then the words":
1 wrong of 48 (an answer as Toma on one seed). The scenario now uses fixed characters and 6
lines (two addressed to NPCs) over `CAIRNWORLD_REPEATS` seeds, and fails when the speech starts as
another character, not when it lacks a prefix.

## Model-facing interaction group wording

Moved from the naming plan (user, 2026-11-17: defer it to this tuning work so all the testing
happens at once). The code and database now say `InteractionGroup`; everything a model reads
still says "group". That is: prompts.toml (42 lines), the tool names `split_group`, `move_to_group`,
`narrate_group` and `group_npcs` (the user chose `within_interaction_range` for `group_npcs`, 2026-11-16), their
argument names (`current_group_name`, `new_group_name`, `joined_group_name`, `group_id`, `group_name`),
the scene packet keys `group_gm_notes` and `other_groups`, the `group` object kind value, the
scenario file keys (`starting_group`, `groups`, `group`), and the tool results and refusals that
say "group" (about 15, for example "character 3 is not in this group" and "Grouped in new group 7.").
The serde renames that pin those names are the `#[serde(rename = ...)]` attributes naming a
"group" word (find them with `rg -n 'serde.rename.*group'`); remove each one when its name changes. A rejected tool call shows the model the whole error chain
(`rejection_text`), so some error messages also reach models; the recorded-input comparison in the
naming plan finds them.

Keep model-facing wording independent of Rust and table names: describe the concept as characters
who can currently interact, starting from the existing "interacting characters" wording (the models
did better with it) and the declared action semantics. Do not mechanically substitute
`InteractionGroup`. Evaluate each wording change per [prompt standards](../prompt_standards.md),
including its review checklist, and record the selected tool-layer names. Then one real-model run
each of world creation (`the_real_model_creates_and_reviews_core_objects_from_a_summary`) and GM
regrouping (`the_gm_regroups_characters_as_they_move`), one at a time on the GPU. Read each run's
transcript for whether the Storyteller and GM treat these as characters able to interact, rather than
factions or characters already performing an action, and whether they can start an interaction and use
the exposed tools correctly. Make this a separate commit so a prompt regression bisects to it.
