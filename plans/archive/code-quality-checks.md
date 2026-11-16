# Modularity, complexity and duplication

Completed and verified 2026-11-16. Kept as the record of the checks and how they were met.

## Final results (2026-11-16)

`cargo xtask quality` over 51 files and 54,403 lines (tests included): architecture 0 forbidden
module dependencies; duplication 4.64% (limit 5%), 236 clones; complexity 0 production and 0 test
functions over 15, from 48 production and 5 test functions over 15 and 5.54% duplication at the first
measurement on 2026-11-09. `scripts/check-quality.sh` (formatting, SQL metadata, server and WASM
clippy, the three checks) passes in about two minutes with a warm build; the pre-commit hook runs it
and the default tests (281 pass). Every refactor was checked by the default suite and clippy; the UI by
the wasm clippy and `npm run test:hydration`; the command line by running `replay`, `chat` and
`generate-world` by hand; the real-model tests were each run once and report as before. The group-per-GM
plan's step 4 still replaces the group-specific inspector code. Detection of each check was proven on
2026-11-09 with planted violations (see Measurements).

## Measurements so far (2026-11-09, commit 791332e)

`cargo xtask quality` (the detached `xtask` crate, tools declared as its dependencies:
archaven 1.1.0, jscpd-rs 0.1.12, big-code-analysis 2.5.1) runs all three checks in about 10
seconds and writes full reports to `target/quality`. It is called from `scripts/check-quality.sh`.
Detection was proven by temporarily planting a forbidden dependency per architecture rule, a
copied 14-line block, and functions over each complexity limit (plus a 14-branch control that was
not flagged); the plants were removed.

- Architecture: passes, 0 forbidden dependencies. ArchTest was rejected: it supports only the
  `foo/mod.rs` layout (upstream issue tdymel/arch_test#30, unfixed since 2022), so it never read
  `store.rs` or `game.rs`. cargo-pup was rejected: it needs a pinned nightly toolchain.
  archaven reads the real layout; a bare identifier equal to a module name (a variable called
  `agent`) is counted as a use of that module, so targets are written `module::**` only.
- Duplication: 47 files, 50,826 lines, 2,817 duplicated lines = 5.54% (limit 5%), 250 clones.
- Complexity: all 47 files analysed (no unsupported files); 48 production and 5 test functions
  over 15. Worst: `complete_with_call_context` (cyclomatic 50, cognitive 56), `process_world`
  (45, 53), `arbitrate_request` (45, 13) and its closures, `main`, `Store::apply_split`.

## Remaining (2026-11-16, commit 485985c)

`cargo xtask quality`: architecture passes (0 forbidden dependencies); duplication passes (51 files,
53,557 lines, 2,543 duplicated = 4.75%, 234 clones); complexity fails: 24 production and 5 test
functions over 15. Slices, in order, each re-measured when done (the full list is in
`target/quality/complexity.txt` after a run):

- Object editing (`store/authoring.rs` create_object 47, `store/editing.rs` update_object 36,
  delete_object 32, group_npcs 25, `store/review.rs` describe_object 17): done 2026-11-16, each
  function now the shared envelope plus one method per kind (and grouping split into finding the
  NPCs' groups, choosing the destination, and moving them); production findings 24 to 19.
- Store history and scenarios (`store.rs`: request_for_segments 34, resolve_pending_action 30,
  install_scenario 22, export_scenario 21, finish_chat_inference 21, reconstruct_inference 19,
  resolve_raw_history_entry 17): done 2026-11-16; production findings 19 to 12.
- World generation (`game/generation.rs`: generate 26, context_texts 19, summary_round 17,
  storyteller_creates_first_objects 21): done 2026-11-16, one method per generation stage and per
  step; production findings 12 to 8.
- Program entry (`main.rs`: main 46, run_chat 22, run_replay 17): done 2026-11-16, one function per
  command; run `replay`, `chat` and `generate-world` (twice, to continue) by hand; production
  findings 8 to 5.
- Inspector UI (`ui.rs`: from_location 18, write_to_location 26, an anonymous closure 23/33,
  InferenceCard 17, RawHistoryEntryRow 21): done 2026-11-16, ahead of the group-per-GM plan at the
  user's request: the URL mapping apart from the browser plumbing, the card and the history row as
  components per part, the live-event handler as a `LiveInspector` with one method per event (and the
  three helper functions nested in `inspect_pane` moved to module level); production findings 5 to 0.
  Checked with wasm clippy and `npm run test:hydration`. Step 4 of the group-per-GM plan replaces
  the group-specific parts of this code.
- The 5 test functions in `game.rs`: done 2026-11-16, each split into its scripted replies, its
  waiting, its per-case run and its assertions or database reads. The CPU one passes; the four
  real-model ones were each run once and report as before (model-choice failures only).
- Pre-commit gate (the user's 2026-11-16 request): done, `.githooks/pre-commit` runs
  `scripts/pre-commit.ps1` (the quality script, then the default tests; skipped for a commit of
  documents alone), enabled with `git config core.hooksPath .githooks`. A deliberately mis-formatted
  change was refused by it.

## Corrections made, by root cause

Each finding is corrected where the structure was wrong, not where the number was. For each
rule: the intent, how the code departed from it, and the design it should have had.

Rules. Complexity at most 15: a function does one job; accumulating branches mean a
structure is missing (data read once, an object owning state, a loop that is a method).
Duplication at most 5%: one definition per idea, so nothing must be kept in sync.

- Agent turn (`agent.rs`): one 350-line function ran the turn's setup, inference loop,
  each response's tool calls, failure cleanup and group changes, and `complete_aside`
  repeated its start/finish. Now `TurnRun` (the validated turn) and `Batch` (one
  response's calls and what they produced), and one `InvocationGuard::settle`.
- Foreground turns (`game/root_turn.rs`): reply deadline, presence transition, player
  message and entering the world each hand-wrote the same ~30 lines (begin a sequence,
  capture the body's result, finish it, tell the tabs) and had drifted: entering finished
  with `finish_sequence` and left opened NPC collections unfinished, and only player turns
  reported success. Now one `RootTurn` with a single `finish`.
- GM narration turns (`Game::narration_turn`): the presence narration and the opening
  each loaded the scene, built the prompt and narrate tools, ran the turn and collected
  the narration. Now one function; `PlayerInterface` replaces two `if` chains that read the
  same facts, and `Game::complete_turn` hides the game's own store, backend and callbacks.
- Arbitration (`game/arbitration.rs`): `arbitrate_request` was 700 lines building six GM
  tools as inline closures that each cloned the game, store, budget and presented set.
  Arbitration had no module although narration did. Now an `Arbitration` that owns what
  the tools share, one method per tool, and `intervention_check` split into who is asked,
  asking players, asking NPCs and presenting reactions. `Tool::typed` owns "parse the
  arguments or reject the call" and `reject` the model's-mistake error, which most tools
  had hand-written. Model-facing change: a malformed-argument rejection for
  `approve_action`, `approve_speech` and `reject_action` now says `parsing <tool> arguments`
  instead of `parsing action approval/rejection`.
- Group splitting and merging (`store/topology.rs`, moved out of the 11,000-line store.rs):
  `apply_split` (35/20) and `apply_merge` interleaved checks, planning and writes and
  repeated the same two queries, with rejections as strings in nested results. Now a
  `SplitPlan`/`MergePlan` is validated before anything is written and then applied. The
  group model itself is a separate feature change: the user's 2026-11-09 clarification is that a
  group keeps its identity when characters join, which the old design and this code
  contradict; it is recorded in user_exerpts.md and planned in plans/gm-per-group.md,
  which will rework this code.
- Code nothing else will rewrite, fixed along its separate jobs: compaction (`RawToKeep`, the
  keep-count rules, apart from running the summary); four store functions (hearers of a speech,
  closing unanswered tool calls, who hears a narration, a stored message as a chat entry); the
  player action tool (a closure holding the whole submit flow became `submit_action` and its
  steps, on a general `Tool::checked`); the model request and stream reader; the Google login;
  the live play connection (`PlaySession`, one method per wake-up); and the world and chat pages
  (components, `ChatSignals::apply`, one shared `send_client_event`).
- Test setup: 18 tests repeated "database, owner, install the hut scenario". Now
  `TestWorld::hut` (real store operations) and `Scenario::hut`.

## Goal and authority

Measure and check application module boundaries, function complexity and code
duplication, then correct the reported structural problems. The outcome is working
checks and simpler code, not merely installing tools or producing a report.

Authority: the user's [2026-10-22 scope clarification](../user_exerpts.md#2026-10-22-code-quality-checks),
[coding standards](../coding_standards.md), and
[design quality boundaries](../design.md#code-quality-boundaries).
Follow the [AGENTS.md checklist](../AGENTS.md#post-feature-and-pre-commit-checklist)
and [prompt standards](../prompt_standards.md) for each complete increment.
The archived code-quality plan remains unchanged and is not this plan's authority.

This scope comprises the three checks and refactoring needed to satisfy them.
Performance benchmarking, database/pool redesign, recipe caching and a separate
tool installation/version-enforcement project are not part of it. Ordinary Cargo
installation of the selected development tools is permitted by the existing user
instructions; do not download private toolchains or system binaries.

## Required checks

| Check | Scope and acceptance |
| --- | --- |
| Modularity / architecture | Analyze both `src/main.rs` (runtime) and `src/lib.rs` (UI/shared types), including their child modules. UI/shared wire data must not depend on Store/Game/runtime; model/content/wire data must not depend on web/MCP; persistence must not depend on web/MCP/Game; game operations must not depend on web/MCP. Check declared module relationships and demonstrate violations are detected. |
| Duplication | Scan maintained code in `src` and `scripts`, including tests. Use minimum fragments of 5 lines and 50 tokens, with a maximum duplicated-line ratio of 5%. Record scanned files, total and duplicated lines, ratio and clone locations. Do not silently substitute token ratio for line ratio. |
| Complexity | Measure functions in maintained `src` and supported source files in `scripts`, including tests. Cyclomatic and cognitive complexity must each be at most 15. Report each violating function with its location and both values. Report parser failures or unsupported files as coverage gaps. |

Exclude dependencies, generated output, model assets and offline SQL metadata;
the source scopes above already avoid those directories. Do not exclude a source
file because its results are inconvenient. Show production and test findings
separately for review, while retaining both in the stated acceptance scope.
Do not raise thresholds, introduce suppression/accepted-violation baselines, or
remove requirements to obtain a passing result. If a result appears incorrect or
fixing it would worsen the design, present the exact case to the user; it remains
unresolved until a decision, not silently complete.

## Approach and trade-offs

Use [archaven](https://github.com/mtanasiewicz/rust-archaven) (architecture),
[jscpd-rs](https://github.com/vv-bogdanov/jscpd-rs) (duplication) and
[big-code-analysis](https://github.com/dekobon/big-code-analysis) (complexity), declared as
dependencies of the detached `xtask` crate and run as `cargo xtask quality`. The original
requirement named ArchTest, which cannot read this repository's module layout (see
Measurements); the user chose to try archaven and cargo-pup, and archaven was selected
because cargo-pup needs a pinned nightly toolchain.
Verify their actual CLI/configuration and parser support before writing commands;
configuration filenames do not prove a tool read them or covered this code.

| Choice | Benefits | Costs / risks | Decision |
| --- | --- | --- | --- |
| Manual review alone | Understands intent and ownership | Cannot reproduce measurements or reliably detect later regressions | Retain review alongside automated checks. |
| Named static tools with project configuration | Reuses existing analyzers; produces locations and repeatable results without model inference | Parser/module resolution and metric semantics need verification | Selected. Prove coverage and failure detection before trusting results. |
| Custom analyzer or production-wide module relocation first | Could accommodate tool limitations | Adds maintained code or unrelated restructuring before any evidence | Avoid; report a concrete compatibility blocker before proposing an alternative. |

For architecture, archaven scans the whole `src` tree, so both roots are covered by one
set of rules, with no module moves to accommodate the tool. Check aliases, re-exports and
qualified paths against the tool's actual analysis; record unsupported forms.
Do not add blanket cycle/parent-access rules without tracing them to a required
boundary. Current bidirectional implementation dependencies are not automatically
permission to weaken the boundaries above.

## Implementation order

### Establish measurements and prove the checks

- Read current module ownership and imports, and map the required boundaries to
  actual modules. Record any conflict with design.md before changing code.
- Configure the named tools and capture an initial report under `target/quality`.
  Include the commit, dirty-tree status, tool versions, commands, file coverage
  and elapsed analysis time. This is measurement evidence, not an exemption for
  existing violations. Summarize counts and concrete hotspots in the plan while
  the work is pending so results are not lost with temporary output.
- Prove detection using temporary fixtures under `target/quality`: a forbidden
  dependency in each Rust root, a copied fragment exceeding the configured
  minimums, and functions exceeding each complexity limit. Confirm clean controls
  pass. Use the same analyzer/configuration as the application check; clean up
  fixtures and do not introduce violations into another agent's active files.
- Match the scanned-file inventory against maintained source. Count shared files
  once in duplication reports. An empty or UI-only architecture pass is failure
  to establish coverage, not success. A tool compatibility problem blocks this
  increment; it does not remove the requirement.

### Correct the measured problems in coherent feature slices

- Review each forbidden dependency, clone group and complex function in context.
  Identify the real responsibility, data owner and reason for repetition or
  branching. List the intended behaviour and affected use cases before editing.
- Fix architecture violations at their ownership boundary. Use existing shared
  data types and feature operations; do not create managers, wrapper layers or
  one function per metric point. A module move must establish a useful boundary.
- Consolidate duplicated operations at their existing feature owner. Similar
  syntax serving different rules is not evidence for a generic abstraction.
  Preserve separate fixtures when their differences express distinct use cases;
  share repeated setup through real production operations rather than copying
  production logic into test helpers.
- Simplify complex functions by separating real responsibilities and arranging
  construction/data flow so repeated checks become unnecessary. Do not scatter
  one decision across trivial helpers merely to lower a score.
- Address overlapping findings together when one ownership correction removes
  both duplication and branching. Re-measure each completed slice and preserve
  behavioural coverage. Do not undertake the other archived redesign proposals
  unless a concrete finding needs them and their scope is agreed.

### Make checks routine and verify completion

- Add the three checks to the existing quality workflow, using checked-in
  architecture rules and metric settings. Document the commands and source scope
  in README. Missing analysis or a violation must be visible as an unsuccessful
  check, not silently skipped. No separate tool provisioning framework is needed.
- Capture final reports using the same settings and source scope as the initial
  measurements. Record the before/after totals, remaining findings (must be none
  against the acceptance rules), coverage and elapsed time. A configuration change
  must not be presented as a code improvement.
- Verify relevant behaviour through existing production-path tests. Follow
  AGENTS.md's five-minute testing budget; static measurement does not require GPU
  inference. Prompt/context changes, if any are actually necessary, still require
  the prescribed real-chat verification and prompt review. Avoid unrelated test
  expansion or repeated full-suite runs between refactors.
- Update design.md for agreed structural changes and implementation_reference.md
  for implemented checks and boundaries. Perform self-review against the scope
  and acceptance table above as well as the standards; an edited-away requirement
  is not a completed requirement.

## Completion evidence

Mark complete and archive only when all three checks cover the required source,
negative fixtures demonstrate detection, the configured limits and boundaries
pass, affected behaviour is verified, and self-review passes. Keep the concise
measurement results and reproduction commands with the completion record.
Keep the old archived plan intact.
