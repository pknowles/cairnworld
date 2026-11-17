# Design reviews: inference admission and the world worker

Pending. A review first, then an implementation plan the user approves. Comes after
[Typed object operations](typed-object-operations.md).

## Goal and authority

Coding standards: "Do not create 'manager' or '<verb>-er' objects - this is an anti-pattern",
and "Introduce an abstraction only when it owns real data or expresses a proven shared behaviour".
The user (2026-11-16): such names "often indicate a failed design and you can't just rename it".
Each review below finds where the data and responsibilities belong, and only then names things.

Follow [AGENTS.md's checklist](../AGENTS.md#post-feature-and-pre-commit-checklist) and
[coding standards](../coding_standards.md). design.md's rule: list about 3 alternatives and
evaluate each against the standards.

## InferenceScheduler and ScheduledBackend ([inference.rs](../src/inference.rs))

What it owns today (read from the code):
- the limit on concurrent inferences for one model, with foreground (player-visible) work admitted
  before deferred work (`running`, `foreground_waiting`, `Admission`, `ForegroundWaiter`);
- the lifecycle of chat-compaction jobs: the pending set per chat (`deferred_branches`), failures,
  resuming stored jobs at startup (`resume`), waiting for one chat's job (`wait_for_branch`),
  stopping at shutdown (`stopping`, `stop_independent_work`, `finish_deferred_jobs`).

`ScheduledBackend` wraps the backend with a priority, so callers use it as a `Backend`.

Questions the review answers, with evidence from the code and design.md:
1. Do the concurrency limit and the compaction jobs change for the same reasons? If not, where does
   each belong: the limit with the model it limits, and the jobs with compaction (`compaction.rs`)?
2. Is foreground-first admission real, owned state (counts and waiters), or could tokio's own
   primitives express it with less of our code?
3. What is the wrapper for: is "priority" a property of the call, and does it belong in a
   wrapper type at all?

## World worker ([game/worker.rs](../src/game/worker.rs))

"The one task per world that runs, one finite step at a time, everything that happens in it."

Questions:
1. Its data (input queue, presence and reply deadlines, the next automatic step): does it belong to
   `World` (world.rs), with the loop being how a world runs, rather than a separate worker object?
2. Does the loop poll, or wait on events (standards: prefer waiting and callbacks)? Check
   `NextWork` and the `Wake` reasons.

## Output

For each: a short write-up in this file with the alternatives, the evidence, and a recommendation.
Then ask the user, and on approval write the implementation plan here, replacing the review. That
plan lists its intent and reasoning, and its implementation moves them into doc comments on the
types it changes.
