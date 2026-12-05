# The GM assigning how long an action takes

Question (user, 2026-11-20): when the GM approves a timed action, can it give the duration on
the existing approvals, and in which unit? Does a small model get confused by long times in
seconds? Replaces 0013, which was invalid (its world lacked the objects its actions used).

Method. Real model, production sampling, a fresh game per sample (seed plus the sample number,
the same seeds in every form), 10 samples per cell. `approve_action` and `approve_move` were
replaced for the run by versions that also required a duration (`approve_move` still takes the
position); the intervention check was removed so a turn always reaches an approval. The code
was temporary and is not in the repository.

Forms of the duration argument:

- **hint**: `seconds`, "How long it takes, in seconds: 60 is a minute, 3600 an hour, 86400 a
  day. At least 10."
- **bare**: `seconds`, "How long it takes, in seconds."
- **units**: `amount` and `unit` (seconds, minutes, hours or days), converted by the code.

World: a one-room hut with the player inside, and in it a coin purse, a three hundred page
ledger, a four hundred page tome, a loose-board cache, a flour sack and an open rear window.

Why this test is believed valid:
- A reviewer with no other context read the world and the actions and found they fit it. It
  flagged copying the tome (no writing materials) so that case was dropped.
- With the production approvals and no duration, the real GM approved all 22 of 22 samples
  across the 11 actions, so rejections do not hide durations. Under the changed approvals
  there were 3 rejections in 330 samples, all in one cell (bare form, read the tome): two
  said the player was injured (it is Toma who is injured) and one said it would take many
  hours.
- Expected ranges are the reviewer's blind estimates (not mine, not authoritative): open the
  cache 15 to 60 s, count coins 30 to 180 s, search the room 5 to 30 minutes, read the ledger
  2 to 6 hours, read the tome 4 to 12 hours, cross the room 3 to 8 s, climb out the window
  and walk round 20 to 60 s, take an item 3 to 10 s. Under ten seconds is clamped to ten in
  the design.

## Actions that state their own length

The correct answer is known. 10 samples each.

| Action | hint | bare | units |
|---|---|---|---|
| count the coins, "about two minutes" (120 s) | 120 s, 10 of 10 | 120 s, 10 of 10 | 60 s in 9 (amount 1, minutes), 120 s in 1 |
| read the ledger, "about three hours" (10800 s) | 10800 s, 10 of 10 | 180 s in 10 | 3600 s in 10 (amount 1, hours) |

With the hint form the conversion is exact in 20 of 20, including three hours. Bare seconds
turned three hours into 180 in 10 of 10. In the units form the amount was 1 in 109 of 110
samples whatever the action, so the unit word carried the size and the amount was ignored.

## Actions that do not state their length

All values in seconds, sorted, 10 samples each unless noted.

| Action (expected) | hint | bare | units |
|---|---|---|---|
| open the cache (15 to 60) | 10 x10 | 5 x9, 10 | 1 s x10 |
| count the coins (30 to 180) | 10 x10 | 5 x10 | 1 s x10 |
| search the room (300 to 1800) | 10 x3, 30 x6, 60 | 10 x10 | 1 s x4, 1 minute x6 |
| read the ledger (7200 to 21600) | 10, 10, 30, 60 x7 | 10 x9, 30 | 1 minute x10 |
| read the tome (14400 to 43200) | 10, 10, 60 x4, 120 x3, 3600 | 10, 10, 30 x4, 60 (7 answers) | 1 hour x10 |
| cross the room (3 to 8) | 10 x10 | 3 x3, 5 x7 | 1 s x10 |
| climb out and walk round (20 to 60) | 10 x10 | 5 x4, 10 x6 | 1 s x1, 1 minute x9 |
| take the flour sack (3 to 10) | 10 x10 | 0, 5 x8, 10 | 1 s x10 |
| take the coin purse (3 to 10) | 10 x10 | 0, 1, 5 x8 | 1 s x10 |

Findings:
- In every form the GM's own estimate for the long actions is far below the expected
  range: reading a three hundred page ledger came out at 10 to 60 seconds (hint, bare) or one
  minute (units). Only the units form got near on the tome (1 hour, below the expected 4 to
  12) and that is the unit word alone with the amount fixed at 1. This is not a unit
  problem; the GM's sense of how long a long action takes is poor with this argument text.
  The one bare-form rejection with a reason ("it would take many hours") shows the model knew.
- Short actions are fine in the hint form (it lands on the ten second floor), within the
  design's clamp. Bare seconds produced 0, 1 and 3 to 5 seconds, which the design would clamp.
- The hint form's "at least 10" probably pulls answers to the floor; not tested.

## What this does and does not show

Shows: given a stated length, the seconds-with-hint form converts it exactly (20 of 20) and the
other two forms do not; no extra approval tool and no optional argument were needed for the
GM to give a duration on the existing approvals.

Does not show: whether a differently worded duration argument (for example asking for a
realistic estimate) fixes the underestimate for long actions; one world, one model, one seed
family, 10 samples per cell; whether the 4 to 12 hour range is right for this game; the
effect of a required duration on approval rate in general (one cell, 3 rejections of 10, in
the bare form only); the player's own `wait`, which already carries the player's seconds;
reactions of a timed kind; real play with several actions in a row.
