# A live chat across group changes, and the "apply the group changes" sentence

Real GM, NPCs and player agents (Qwen3.5-4B, the product's own player-message path, production
sampling, seed 1), two players (Rowan, Iris) with Mara and Toma in the charcoal hut, eight to nine
turns. `a_live_chat_across_group_changes` records the chat to `target/tmp/live_chat.log` and the
GM's first model input of each turn to `target/tmp/live_chat_gm_input.log` (both overwritten).

## What the chat showed

| Expected | Seen |
|---|---|
| Walking away splits the group | Not once in 9 turns when earlier turns were looks and speech (`look` approved, narrated, repeated). Split at once when the walk-off was the first turn. Same wording split 15 of 15 in the isolated scenario, which has no earlier turns. One run each way: it supports "the GM repeats its earlier decisions" (0010), it does not prove it |
| Walking back merges | Yes (turn 6); the emptied group is retired and the other gets a new GM chat continuing both |
| Speech reaches only the speaker's group | Yes: Iris's words reached Mara and Toma while Rowan was away, and everyone after he returned |
| The group left behind hears that someone left | No. After a split or merge the GM narrated only to the acting character's group, so Mara, Toma and Iris were never told Rowan left or arrived. Expectation to confirm with the user |
| Player agent expresses walking as movement | No: every move was `attempt` with kind `look` (the tool offers look, investigate, open, ask). Movement is a planned tool, not built |

## A defect found and fixed: the inherited history ended in a call without its result

The new chat of a group was cut at the end of the old chat before the grouping call's result was
appended, so the GM inheriting it read `move_to_group` with no result and then nothing. Fixed by
moving the cut past the reply's results before commit, as design.md requires ("append the
tool-result message references, then freeze the source cuts"). The split test now checks that the
cut ends on the call's result.

## Prompt finding, not changed: "Apply the action's group changes with split_group or move_to_group."

This sentence ends every approval and rejection. In a scene where Rowan takes the flour sack (no
movement), 3 of 3 approvals were followed by `split_group` (1 to 3 times), each rejected as invalid
output; half of 10 runs had invalid output. It is also what makes the GM regroup:

| Wording of the sentence | Regroup scenario, 20 runs (4 cases, 5 seeds) | Approvals followed by a split (take scene, 10 runs) |
|---|---|---|
| Current | 17 to 19 right (1 of 12 wrong with kind `open`, 3 of 20 with `look`) | 3 of 3 |
| Removed | 0 of 20 right: no group call at all | 0 of 3 |
| "If the action moved characters, apply that with split_group or move_to_group." | 13 of 20 right; walks off split 0 of 5 | 0 of 3 |

Both changes trade regrouping for the spurious call, so the wording stays as it is. The sentence
does the deciding work at the moment of decision, and is read as an order. Open: a way for the GM to
know whether the action moved anyone without being told to regroup after every decision.

## Not a defect: "I take the flour sack" rejected after returning

The sack is inside the barred hut with Toma, and the characters outside cannot reach it. The
rejection (turn 8, three of three live runs) is right; the script's expectation was wrong.

## Other things seen, not investigated

- After a split, a GM that wants to tell the group left behind narrates to their ids and is
  rejected ("character 1 is not in this group"), because the turn continues in the acting
  character's group. 3 of 20 runs, one of which looped to the 32-inference limit.
- A merged history of eight turns exceeded the 4096-token context once; compaction recovered it.
- Mara and Toma mostly did not answer a spoken question; Mara later stated things Rowan never
  found.
