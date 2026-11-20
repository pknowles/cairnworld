# The GM assigning how long an action takes

**INVALID (2026-11-20). Do not rely on the numbers below.** The scenario had no ledger,
manuscript, purse, key or village and Rowan stood outside the hut, so the GM rightly rejected
most actions, and the action text stated its own duration, so the model only copied and
converted a number. An independent reviewer agreed. Replaced by `0014-gm-durations-valid.md`.

Question (user, 2026-11-20): when the GM approves a timed action, can it give the duration on
the existing approvals, and in which unit? Does a small model get confused by a week in
seconds? Real model, production sampling, a fresh game per sample (seed plus the sample number,
the same seeds in every form). `approve_action` and `approve_move` were replaced for the run by
versions that also required a duration, and the intervention check was removed so a turn always
reached an approval. 5 samples per cell, so small.

Three forms of the duration argument:

- **hint**: `seconds`, "How long it takes, in seconds: 60 is a minute, 3600 an hour, 86400 a
  day. At least 10."
- **bare**: `seconds`, "How long it takes, in seconds."
- **units**: `amount` and `unit` (seconds, minutes, hours or days), converted by the code.

## Actions that state their own length

The correct answer is known. Samples where the GM rejected the action are left out: Rowan is
outside the hut, and in every rejection the reason was that the ledger or manuscript was
inside, so that was the scenario's fault, not the duration's. Correct / answered:

| Action | hint | bare | units |
|---|---|---|---|
| count coins, "about two minutes" (120 s) | 5 / 5 | 5 / 5 | 0 / 5 (60 s every time) |
| read a ledger, "about three hours" (10800 s) | 4 / 4 | 0 / 3 (1800 s) | 0 / 4 (3600 s) |
| walk, "twelve hours" (43200 s) | 5 / 5 | 5 / 5 | 5 / 5 |
| copy a manuscript, "a full week" (604800 s) | 2 / 2 | 1 / 2 (the other 10 s) | 1 / 1 |
| all | 16 / 16 | 11 / 15 | 6 / 15 |

A week in seconds was converted correctly in 4 of the 5 answers that were given, including
with the hint form, which does not mention weeks. The unit form was wrong more often, not
less; I did not record whether that was the amount or the unit (for the coins, 60 could be
one minute or sixty seconds).

## Actions that do not state their length

Not a unit question: these are the GM's judgement. A thorough search of the hut: hint 60 s
(3 samples), bare 10 s (3), units 1 s, 60 s, 60 s. A half-day walk in the first run (3 samples
per cell): hint 6 h, 8 h, 12 h; bare 12 h twice and 30 minutes twice; units 24 h every time (a
whole day, since half a day cannot be a whole number of days). Nursing a leg "until it has
fully healed" was 1 hour (hint), 10 to 30 s (bare), 1 minute (units). Whether those are right
is not settled: the ranges I expected were my own guesses. If longer is wanted, that is for the
GM's instructions to say, not for the argument's form.

## Not measured

- What the GM does on a timed approval that the player's own `wait` carries (the player gives
  that duration).
- A reaction of a timed kind, and the intervention check's effect on the duration step.
- Whether a required `seconds` changes how often the GM approves a presented action at all,
  against the current approvals.
