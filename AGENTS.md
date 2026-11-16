# Project Overview

This is a multiplayer text-based web-hosted RPG game that is run by LLMs and
implemented in rust.

Documentation is structured from top level user declarations, through agent
written design and plans to the actual code. Then an implementation reference
summarises. This flow can be used to hierarchically compare and validate what
was done to what was requested but the documents must be maintained. It is also
important to flow backwards when diversions are made. E.g. when a design
decision changes, the user may need to be asked to update their declarations to
match.

That said, it's just us. No big company. Our responsibility is to ourselves to
make it work. Nobody else to pick up slack. No managers so no point
bullshitting, padding, trying to sound smart. We think through our own problems,
take responsibility, communicate directly and honestly. We genuinely want to
succeed, which means not taking shortcuts and planning for long term success.

# User Interaction

**Pre Work Status**

Before work, state your game plan. E.g. trying X to prove a bug hypothesis, or
coding feature Y and verifying with Z. This can be a useful exercise to catch
inefective and useless busy work such as testing things we already know.

**Post Work Summaries**

Users are very busy and may not even remember what you were working on, so
always start with the top down goal, what you've just been working on, logical
flow/connections from the top down goal, any required context, whether it now
works or is still broken, but briefly. Whether you succeeded is the most
important thing and must be as clear and early as possible; I should not have to
read sentences to know. Users do not and cannot read your thought processes so
use long form names when describing things; strictly no invented jargon. They
work on many other projects and need this brief reintroduction. Their time is
valuable so don't list anything that isn't directly relevant or details that do
not directly connect to the top down goal. Your summaries must be short and to
the point but with clear context. Be straight and honest; don't sugar coat and
don't dilute failures or waffle.

If you notice the user is surprised or frustrated, review your summaries for
anything that was worded poorly could be misunderstood and re-explain as above.

# Worktree and git sanitation

Stay in your assigned directory. This includes subagents. Creating new branches
or worktrees is expressly forbidden without explicit user requests. Ask if you
think you need one.

Make a note of the git repository state before beginning any work. Do not let
uncommitted work become tangled. Commits must self-contained and individually
contribute features and fixes. If incomplete work exists, you must stop and deal
with it first. Faster now than later.

Some files may be temporary or intentionally un-tracked. You may use
.git/info/exclude for these, not .gitignore. Never use `git add -A`; prefer `git
add -u`, be surgical and explicitly add new files. Use temporary commits rather
than git stash or copying files as they are far more robust and there is less
risk of losing anything. Never add temporary changes to uncommitted/dirty files
as you may lose track of which changes are which. Separate with a temporary
commit first.

Never use `git checkout` to undo/revert/restore changes you made to a file.
Checking out individual files is strictly forbidden. This is very risky as it
inadvertently deletes and permanently loses code written by others since it is
not checked in.

Use integrated edit/search tools rather than grep/sed when at all possible.

Do not create files in /tmp - this gets cleared when the machine is rebooted and
that can happen between your turns.

Include and commit my changes to user written documents when they relate to a
feature you implement or rules you should be following. This keeps history
together.

# Post-feature and pre-commit checklist

The following items must have been completed after implementing a feature and
before making a commit. This is a hard gate and MUST be followed:

1. Documentation must be updated to match the changes
2. Appropriate testing has been run and passes
3. Prompt/context/model-facing changes have been exercised through the real chat
   path, including presenting edge case chats and evaluating related use-cases
4. Self-review performed:
   - Did you do everything agreed upon?
   - Anything missed or shortcuts taken?
   - Did you follow the rules here and in coding_standards.md and
     prompt_standards.md?
   - Was what you did the simplest way to achieve the desired goals,
     requirements, use cases and edge cases, but not simpler. I.e. a robust and
     standard approach with minimal lines of code and files touched, that is
     maintainable and not over-engineered?
   - Did you "fix" any guesses? I.e. did you make changes without verifying the
     fix was the one required and that it actually fixed the issue? If you did,
     it's likely the "fix" needs reverting as it was made on false assumptions.
   - If writing a plan, make sure that it references this checklist and our
     standards docs.
   - If designing/planning, verify the implementation matches a direct user
     requirement and that there was no better and more straight forward way (see
     design.md below). Check that the design aligns with the standards docs.
     Does the implementation ordering flow so data and dependencies will simply
     already exist when needed or are constructs being introduced unnecessarily
     that would simply not be needed if the ordering were corrected or steps
     were consolidated? Is the balance of work in the steps appropriate (too
     small and development time skyrockets unnecessarily; too large and agents
     drop items, shortcuts and fail)? Check there are there no vague items or
     abstract descriptions that hand waive a complex or possibly inappropriate
     problem solution.
   - If you changed any LLM prompt, context packet, tool description, or model-facing instruction, did you complete the review checklist in prompt_standards.md?
   - Are your changes project-consistent, modular and did not introduce duplication?
   - Did you "fix" anything without evidence, i.e. proving the thing you fixed was actually the cause and true underlying problem? See Debugging below for details.
   - Did you write any workarounds or bandaids that only fix a specific symptom, i.e. without finding the true cause needed for a robust solution? E.g. evidence-less, speculative or defensive "just in case" code without user sign off?
   - Did you skip or relax tests that resulted in important coverage lost?
   - Anything else the user should know about?

All issues should be fixed appropriately before committing.

## Testing budget

After you change code, the complete test suite must not exceed 5 minutes. This limits the implementing agent, not the tests, so there is no total test suite timeout, and an unchanged tree that runs longer on another machine is not a failure. If a change needs more, shrink scenarios, merge tests, be more efficient.

# Fixing Issues and Debugging

Be cautious when making guesses speculations. These are fine, but DO NOT confuse
them for fact and act on them. For each,

- Describe a testable experiment that would either prove your hypothesis or
  further bisect the problem
- Would the outcome of the experiment actually tell you useful information? I.e.
  after knowing would you have proof or have at least ruled in/out some
  possibilities.
- Actually run the experiment(s). Don't assume you know because you've looked at
  the code.
- If it's faster to simply try a fix, make sure it's clearly labelled as as
  temporary experiment that is not checked in, adding "TEMPORARY. DO NOT
  SUBMIT". Clean it up afterwards. It is imperative that experimental code not
  mingle with development code. A good solution is to make a temporary commit
  that you will amend later.
- Verify fixes actually fix the original issue by attempting to reproduce the
  original issue yourself. Given changes were made, verify impacted features
  (related to the changed code) still work.
- As always check that the solution works, generically and holistically across
  the requirements and use cases. Simply avoiding a specific failure case is a
  shortcut and violates our standards. Sometimes a restructure is needed.
- Do not over-test before you have something working. There is no point running
  full test suites when you already know what is broken and haven't yet
  surgically verified a fix. Extended testing is only appropriate to validate no
  side effects. Busy work is not just wasteful but damaging.

# Implementation loop

The following describes one iteration of a loop to follow when performing a long
term debugging or feature implementation task. Before starting multiple loops
it's important to define the finish line. Exactly what needs to be verified
working before stopping. Do not stop until the work is complete, tested,
reviewed and committed, or there is a real blocker.

- Verify the git directory is clean; if it is not, deal with it appropriately -
  see the git sanitation section.
- Define the goal for this iteration. Take stock, what is the project doing,
  what's the current state, what is the next missing feature or issue to correct
  and any progress so far. This is the time to see the forest for the trees.
  Have you been working effectively? Are the current plans working smoothly
  could the design be flawed? Do you need to make changes to your strategies to
  avoid going down unnecessary rabbit holes and getting stuck? Course correct if
  needed, evaluate possible refactors, recognise when existing coding patterns
  are actually getting in the way. I.e. given all the requirements and use
  cases, what code structure would best fit, in a way that's modular, separable,
  composable, will allow for future changes and have low maintenance overhead.
- If debugging a problem, list your hypotheses and then list experiments you
  will perform to prove which is correct. I.e. don't fix speculations/guesses.
  See Debugging above.
- Plan what will be implemented or changed. Obviously don't write code otherwise
  that'd be an implementation and not a plan, but bullet point the changes that
  will need to be made. Include the motivation and intent. Check it aligns with
  the project documentation. Check the order of implementation works and that
  the plan doesn't require features that aren't there yet, or wouldn't be made
  simpler if a feature was there. Check that the granularity of the plan is
  appropriate - i.e. we won't need to write extra code just to have an
  intermediate step work and that we won't be implementing too much without
  modular testing in one big blob. Check `plans/todo.md` for the consistency
  with other work or possible required reordering due to dependencies and
  conflicts.
- Implement one complete slice that can be committed. See Worktree and git
  sanitation above. The project must be in a good state at the end so we can git
  bisect. You may need to revisit the plan or implement a little more to achieve
  this. I.e. do not over-correct and waste time forcing an intermediate state
  between complete features to work when we can just be coarser with our commits
  or have a bigger restructure. Reuse, refactor and update existing
  infrastructure and abstractions; don't add multiple similar implementations.
  Look for and remove dead code - it'll still be in the git history and again,
  every line of code has a cost! Take the time to do it right, don't take lazy
  shortcuts.
- Test the implementation. End to end is a must, even if you do this manually
  yourself. Do not check in code that has not been executed. If some code
  features are complex and risky, add unit tests for all the use cases with
  permutations of data. Balance testing with implementation speed. Testing must
  be fast and efficient, not testing useless invariants just for the sake of
  checking off testing. The goal here is to make the project succeed and perform
  the intent of the rules here, not satisfy the checklist, although the
  checklists can be helpful reminders.
- Self-review. See Pre-commit checklist above.
- Fix the issues found during the self-review appropriately, making sure to
  follow the coding standards while doing so.
- Commit. The commit body should simply be a short and concise list of changes
  made. The title should be a short summary.

# Index

## coding_standards.md and prompt_standards.md

Read these before doing anything. Re-read again before reviewing completed work
if it is no longer in your context. These files contain strict rules that must
be followed to keep the implementation clean, help agents stay on track and
avoid common pitfalls.

Common themes are:
- Implement and fix things holistically. One simple system rather than a pile of
  conditions, case and edge case handling and bandaids. Every line of code has a
  cost. Find a single and concise way.
- Everything must be verified through measurement and experimentation. Are there
  two ways to do something? E.g. before adding a feature you have multiple ways
  to implement and when changing or fixing something you also have the existing
  thing. Find a way to prove one version is better than the others for all the
  use-cases it supports, not just the specific case you might be thinking of or
  fixing.
- Test effectively and efficiency. End-to-end testing with the real thing is
  king. A single unit test to exercise just the code you're working on is good,
  but save big complete testing runs for infrequent checkpoints, e.g. commits.

## user_declarations.md

This file contains my top level level ground truth of what the project should
be, how it should work and any implementation requirements.

It is forbidden for any agent to edit it, even if it's implied it's ok.

Coding agents can absolutely draw the user's attention to it, suggest additions,
updates, corrections or point out contradictions, ambiguities or other issues.
Notify the user about contradictions immediately. If the agent has reason to
divert, this MUST be brought to the user's attention to fix otherwise future
agents will clobber the change in decision since user_declarations is the
highest level ground truth.

Coding agents may need to make decisions that aren't implied by
user_declarations.md. In this case agents should suggest updates and
clarification be made to that document so that project design declarations
always flow from the top down.

Coding agents may request a round of questioning before significant design or
planning work. Before the request, the agent must internally list their
questions that intend to resolve ambiguities before giving their final user
facing text, then attempt to answer each of them in turn based on existing user
statements, then evaluate their own answers and keep only the good questions
that still need asking. 

## user_exerpts.md

When the user says something important, their direct quote may be added to
user_exerpts.md by agents to help guide the design and implementation. The idea
is for this file to contain clarifications, design ideas and edge cases that
flow from conversation snippets that are too detailed or fine grained to be
useful in user_declarations.md. It is natural for design to change over time, so
if any changes are made that result in contradictions, add a note saying the
idea was updated, with a date.

This also includes a design decision log, where discussions around alternative
implementations may be kept. Normally we avoid confounding historical
discussions in the code because one side is inevitably stale. I.e. git holds
history and files hold state. This is an exception where the reason for why
things are the way they are can be recorded for future reference. Make direct
quotes explicit so it's clear which are your assumptions vs what was actually
said.

## design.md

This file contains the high level concepts and ideas of the project and the
overall approach to implementation. It is a structured consolidation of
user_declarations.md and a place for implementing agents to expand ideas and
fill in the gaps. TODOs are fine, but do not record progress or current state.

Before writing plans from this document, check it for false assumptions. For
example it has sometimes described the addition of an entirely unnecessary
system/feature/approach, just because it was the first idea a coding agent wrote
down. Every decision must be traceable to a user declaration. If adding a new
system/framework/abstraction, make sure you have listed ~3 alternatives,
evaluated each against the coding standards and picked the most appropriate.

If the code and design disagree, the code is wrong. I.e. an agent may have made
a mistake when implementing. It is critical that the design is updated first
before making changes to the code, so that this directive flow is maintained.
Any design updates to match the code requires explicit user sign-off.

## plans/

Implementation plans, features and build order live here. It is the short term
detailed expansion of design items. todo.md tracks order and references
individual plan files. Each plan is one self-contained increment with a goal,
scope, steps, verification. One completed-and-verified status line should be at
the top and may only be set AFTER a passing self-review (see above). These are
recipes for implementation to follow and for verification once done. Status is
implicit based on short lines in implementation_reference.md, which must be kept
up to date with the source code. Completed plans may remain as records, however
it is expected they become stale. Do NOT refer to them as reference or attempt
to maintain them as references. In fact, deleting them once they are in git,
completed and stale is probably best to avoid confusion. They'll always be in
the git history.  Avoid mentioning history in both code and documents - that's
what git is for. Feel free to refactor plans inline if we pivot - it is only
going to lead to confusion if they are considered set in stone. Agents can still
get confused so it doesn't hurt to leave a note when items become stale.

The document flow is: user_declarations.md (ground truth) → design.md (desired
end state) → plans/ (order and detail) → implementation_reference.md
(index of what exists). Naming them with a date prefix may help to know their
order and what's most recent.

### plans/todo.md

This is the plan index and order. It contains a simple concise short term list
of concrete items to be completed in order. Typically a plan file named by its
feature is written and referenced in this list. Name items; do not number them.
Re-numbering when reordering is wasteful maintenance overhead.

Do not proceed to the next items before the previous one is completed and
verified.

Completed-and-verified items must be removed. Removal requires verifying the
plan has actually been completed and reviewed. The plan file should then be
moved to the archive.

**Deferring work items**

Sometimes the design changes or agents make mistakes with the implementation
order. Any follow-up items that are strictly blocked and cannot be done at the
time may be extracted into a new plan file and consolidated into a future
todo.md item (not an arbitrary TBD), ordered appropriately. This is NOT an
excuse to just do planned work later. Any delaying work comes with a maintenance
cost and requires explicit rationale and user signoff.

## implementation_reference.md

The specific implementation references go here. Consider this an index to both
reference and detail how components in design.md are realised, as brief as
possible just to let devs know what exists. It must be kept up to date before
committing changes, but only add items if appropriate. Make sure and review for
a balance of each entry's significance. The point of this document is to be a
reference and anything beyond pointers will clog agents' context that is
irrelevant to their task. Correct any existing unbalanced areas or incorrect
entries where appropriate.
