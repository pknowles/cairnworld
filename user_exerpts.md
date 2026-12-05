# User Excerpts

Direct quotes that clarify design intent, too fine-grained for
user_declarations.md. Newest last.

## Chat history is the primary data, not a recording feature

> We just need LLM chat histories to exist somewhere. Not in some "recording
> backend" - in the regular flow of the game/database. Then we need an
> implicit way to reconstruct it.

> We will implicitly need to store chat histories so that the game works.
> Likely as separate messages/inference results.

Recording is a property of storing messages and assembling context, not a
layer added on top of inference.

## Failed inferences are recorded and visible

> Failed inference will be very interesting to capture. It should appear in
> the chat history as a failed output - definitely in the developer chat
> history - and be clickable and we need to be able to properly reconstruct
> the prompt that produced it.

## Design must follow the declarations

> I didn't write design.md. I wrote the user definitions. Design must be
> based on the user definitions and if there's a conflict it's your job to
> raise it (in case I'm the one that's wrong) and then fix it so that
> everything matches user declarations.

On the abstraction this rule was introduced to prevent:

> The problem was we were implementing some abstract recording concept that
> was totally unnecessary just to satisfy the plan. There was a disconnect
> between what was being implemented and what was implicitly required by
> user_declarations.md.

## Remove wrong-direction code outright

> I would prefer the bad code be removed entirely.

The biggest risk of leaving it is that a later agent reads it and makes bad
assumptions.

## Hide roll numbers; distinguish a failed call from a failed save

Observed 2026-07-27: given one hazard, Llama 3.1 8B called `save` three times
with identical arguments, re-rolling after each failure, then emitted a fourth
call as raw text with a difficulty it chose itself.

> to solve this I think we need to hide the number from the model and just
> report the textual result. One issue is we need to distinguish a failed tool
> call from a failed save. I suspect the model is confused. Are there better
> words we can use or can we just be more explicit about the tool call
> succeeding with the result that the save failed?

> I think we should test these ideas without just picking one

The roll value is theatre for the player, not information the model needs. A
tool call that completes is a success even when the save it resolved did not
pass, and the wording must not let those two read as the same thing.

## "Without storing it redundantly" means no whole-input blobs, not dedup

On why `text` should not be keyed by a content hash:

> the point of this was not to store the entire input text in its own field
> for EVERY inference. this would be absurd

> the chance that a model outputs identical text in different chats is so low
> that storing with the hash being the PK just doesn't make sense and will
> lead to more confusion. it's just not going to be worth it.

The recipe of references already satisfies the declaration. Deduplicating
identical strings was never asked for, saves almost nothing (only role prompts
and tool definitions are content-addressed), and buys a shared mutable row that
one edit could use to rewrite history for every inference referencing it. Use
an ordinary surrogate key.

## Safety bounds on the agent loop

> add two project wide configurable safety bounds: one max for individual
> chats and one max for the total llm inference calls that include recursive
> inference. when either is hit the result implicitly returns and propagates
> an error saying which was hit. this will land in the user's terminal since
> it will propagate and agents will not get a chance to respond to it

The bounds exist to stop a runaway, so hitting one is a hard error that
reaches the user - never something an agent can observe and react to.

# Decision Log

## 2026-09-06: Qwen3.5 is a configured evaluation candidate

> please try qwen 3.5

> can you just update the code to use 3.5?

Qwen3.5 4B is available as an explicitly selected development model. It does
not replace the configured default; model selection remains evidence-based on
a playable scenario.

## 2026-09-01: GM narration is already delivered context

> the player agent must see that it was narrated and know that it was sent to
> the player verbatim already. it can then ask me what I want to do. Could we
> even tag GM's narration as "GM"?

GM narration is a distinct, durable player-visible entry. The player agent
receives the exact narration only after it has been sent through that channel;
it must guide the player's next choice rather than repeat or invent the scene.

## 2026-09-05: Character ownership is not membership ownership

> today one membership owns exactly one player agent

> that's a bug and needs fixing. hard coded 1:1 is an intermediate
> implementation state that is wasted effort. I never called for it and it
> should not exist

Membership is the account's access relationship. Each player character owns
its own agent/history, allowing a member to have multiple characters without
crossing their state or chat histories.

## 2026-08-08: Exact compaction accounting

> we should not lie in values stored. be super explicit and use the exact right
> units where there is no trivial conversion to something common.

> how will this work when we don't know how many tokens a given number of tail
> messages will consume? ... we could linearly scan through, tokenizing messages
> but that would be rediculous

`compact_before_next_input_tokens` compares the exact model-reported input plus
output token counts of a completed inference. Their sum is the next inference's
starting context, including its static context, history, tools and generation
prompt. It is not a character count, a JSON serialization, or a conversion
estimate. Normal compaction reuses those recorded values; it never invokes a
second tokenizer pass merely to decide whether ordinary compaction is due.

`keep_tail_messages` retains an exact number of persisted raw message rows. It
does not promise a token budget. This avoids both a false conversion between
characters and tokens and tokenizing candidate messages one-by-one. A later
turn retries compaction when its recorded input reaches the trigger again.

Each recorded inference stores the model-reported `input_tokens` and
`output_tokens` for the debug view. Those are factual usage measurements and
together decide whether compaction is queued after a turn. The threshold is
kept below the fixed context capacity with room for the configured output, so a
turn that has not queued compaction can safely run again.

Compaction metadata belongs to the summary itself. When only the retained tail
remains, the pending job retires without a history event; capacity inability
remains an error.

## 2026-10-08: One compaction event

> creating a separate chat message to store metadata for an event sounds like
> a really bad idea. I would prefer consolidation in the storage, not just the
> UI, since it really is the same operation, no?

The summary activation is the one durable compaction event. Its reason and
retained-tail count are fields on `summary`; there is no second notice record.

## 2026-09-01: Capacity fallback tokenization

> The happy path tokenization will NOT run tokenization at all? This was the
> entire reason why I designed the compaction threhsold to happen immediately
> after inference - because we know exactly then

> if we tokenize once on the infrequent over-sized compaction fallback, we can
> guarantee being under input memory requirements whereas estimation can fail?

The ordinary trigger and summary path therefore use only completed-inference
usage. If the normal summary input cannot fit fixed KV capacity, its fallback
uses the loaded model's actual chat-template tokenizer to choose a fitting
linear prefix summary and verify progress; this is the sole tokenization path.

This is an agreed design decision that conflicts with the character-tail rule
currently recorded in `user_declarations.md`; that declaration needs a separate
reconciliation before the design can be committed as fully traceable.

## 2026-08-22: Build only durable vertical slices

> as long as there is minimal effort to make something work inbetween steps -
> just consolidate steps if this is the case. and the final result of course
> must be traced back to the top level user declarations to verify no spruious
> features were added

An intermediate increment may expose an incomplete feature only when it uses
the same durable data and component boundaries as the final feature. If it
would require a temporary relationship or a replacement implementation, merge
it with its dependencies into one complete vertical slice. Every proposed data
relationship and component must cite a user declaration before implementation.

## 2026-08-22: Character tool identifiers

> lets keep them numbers only and two digits unless we run out

Character names are not identifiers. A character receives an immutable `charN`
tool ID with a globally unique numeric suffix. Allocation chooses an unused
two-digit value from 10 through 99; after that pool is exhausted it widens to
three digits, and so on. The value is independent of character name and
creation order.

This is reflected in the Game state section of user_declarations.md.

## 2026-08-22: Character creation opens proactively

> The player's agent would already be given a system prompt telling it to guide
> the player through character creation. It would speak first.

An imported or newly joined Adventurer is blank. The player agent initiates the
ordinary chat-based creation conversation and, when appropriate, calls the
declared creation roll tools. Rust performs and persists each roll; the player
does not issue a special character-creation command.

## 2026-09-07: Developer Mode priority and exact inference inspection

> invitation links are for only invitation. once a player is in they're in and would need to be explicitly removed, not by removing the invitation link.

Invitation deletion and membership removal are independent operations. This
clarification did not specify post-removal link reuse or slot consumption.
The ban/reactivation decision below replaces that open question.

> the thing I really wanted to get to was developer mode. I need this asap so I can actually debug and play test

> would you be able to restructure the plans so they match what I wanted to build, completed items are archived and the order is easily followable without fabricated intermediate stages?

> Then begin work on developer mode - start by fleshing out the design. I'd like to be able to see and navigate the entire turn stack, click on inference items and see the entire prompt. We need testing to make sure what I end up being shown is identical to what was given to the agent (even if when I actuall view it it's reconstructed from database messages for efficiency)

Design interpretation: keep immutable inference recipes, prove reconstruction
against input captured on the actual inference path, and verify that the browser
exposes that same content. Include backend formatting evidence so application
messages are not mistaken for the final template-expanded model prompt.
Developer Mode is the next complete implementation feature; unrelated remaining
World detail declarations must not delay it.


## 2026-09-07: Bans, recording terminology and commit scope

> Lets call "removing" more just banning/disabling membership. We can hide the player from the list. They can't join until they're un-banned. We can have a discrete Ban list where world owners can reactivate banned/disabled players. This avoids the issue of a removed player immediately using an existing join link to re-join and the possibility of getting a brand new character generated.

This supersedes the earlier re-entry question and the declaration's return with
another link. The owner reactivates the existing membership and its characters;
an invitation cannot override a ban. The user must update user_declarations.md.

> sometimes bigger chunks make for more efficient/faster development because you skip having to make intermediate state work. Your call as you're the one that's going to be doing it either way.

> It needs better naming so I can understand it just by seeing the name

Actual model prompt recording names observation of the formatted input consumed
by the model. Input checksums are verification details, not separate declared
features; reconstruction itself uses the recorded messages and other inputs.


## 2026-09-07: Shared historical reconstruction

> can you confirm that this schema/recording extension does not have to capture redundant/additional/duplicate data? this is why I keep discussing reconstruction. I'm hoping we can 100% accurately rebuild ALL OF the chat history at any point in time, compaction points, prompt/inference input and output (that would then be appended to chats) etc

> Can you make sure the design makes my reconstruction clear and directly tied to both viewing the chat history and dev mode to view everything

Design decision: all history and inspection views resolve one authoritative
copy of original content. Inference outputs become chat entries, summaries or
narration through references, not copied payloads. Compaction preserves original
messages, earlier summaries, covered ranges and activation points. Inference
recipes retain exact historical inputs and formatting references; checksums
verify reconstruction but cannot replace the independent equality tests.


## 2026-09-09: Developer mode is an owner toggle, not one-way

> I removed the "cannot be disabled" part as I think players may need this in
> order to fix issues in their games. safer to allow

> it's fine if this is a toggle too

user_declarations.md was updated: developer mode is enabled and disabled by the
world owner, in either direction. The earlier "one-way operation" language is
removed (see the note the user added to user_declarations.md). Recording is
unaffected - it runs for every game regardless of the toggle; the toggle only
changes who can see the data. `world.developer_mode` is a plain boolean column.

## 2026-09-14: Plans specify implementation, not future design work

> The plan should concretely describe an implementation and ordering thereof
> for the overal features I need and each item must be traceable to user
> declarations.

> if you disagree with anything or have better alternative ideas, please
> suggest them/discuss with me about whether I should change or add them to
> the user declarations

Design owns the chosen data relationships, algorithms and behavior. Plans name
concrete code/data changes in dependency order, with declaration links and
verification. A step such as “specify the schema” is unfinished design, not an
implementation plan. Product alternatives remain explicit proposals until the
user decides; agents never edit user_declarations.md.

## 2026-09-18: Narration recipient policy accepted

design.md's Product decisions proposal - NPCs and connected PCs in the
interacting group receive narration; offline PCs do not - was accepted to
unblock Developer Mode plan D2 (presence) and D3/D4 (group narration/recipient
routing). This resolves the World detail page's open TODO ("Should GM
narrations be added to all PC chats even when not online? For now lets not,
but this needs testing.") as: no. The user should update
user_declarations.md's World detail page section to remove that TODO and state
the accepted policy directly, since design proposals do not themselves amend
declarations.

## 2026-09-25: Merged GM history order and checked SQL

> Treat it like a git history with merges.

Asked how to order a merged group's GM history. design.md's Context order now
reads every reachable branch once, in creation order (ancestors first), each in
position order - replacing per-parent ordinal order, which is ambiguous when a
shared ancestor is reachable through several parents.

> [compile-time checked SQL] sounds like a good decision

The code moves to sqlx's checked query macros to match design.md
(plans/code-quality.md).

## 2026-09-25: Inspect pane close/reopen

> the current desktop view also has a broken quirk where there is a "close"
> button that doesn't actually close the panel

The Inspect pane's "Close" button only clears the current selection
(`selection.set(None)`); the `<aside>` panel itself is never conditionally
hidden, so it stays visible and empty. Asked to brainstorm; presented 10
options (fix-in-place with a reopen tab, floating/draggable panel, slim
collapsible sidebar, bottom drawer, separate browser tab, modal overlay,
resizable split, localStorage-persisted state, keyboard shortcut, and a
URL-selection-backed reopen button) with pros/cons for each.

> 1+3 sounds fine

Chosen: options 1 (fix-in-place with a reopen tab) and 3 (slim collapsible
sidebar) combined, not option 1 alone - over a floating/draggable panel, on
the grounds of fixing the actual bug with the least new surface area. Filed
as plans/developer-inspection.md's section F, item 3.

> [2026-09-28 correction] An earlier write-up of this entry named only
> option 1 (a separate chat-header reopen button) and was implemented that
> way. The user clarified "1+3" meant both combined: Close collapses the
> panel to a thin, always-visible strip (option 3) rather than removing it
> and relying on a separate button to bring it back (option 1 alone). Fixed
> in plans/developer-inspection.md and rebuilt.

## 2026-09-30: Developer Mode inspection clarity

> It's confusing knowing which view I'm currently looking at. "Agent 4" does
> not imply my player agent ... Similarly Agent 1 does not imply the GM.

> I see no "Turn" view ... I would expect "input" to be some part of the
> inference view, not muddled in the turn view. I would also expect input to
> come before output.

> Humans don't compute hashes ... Lets make "copy" just an tiny icon in the
> corner that doesn't take up any horizontal space.

Developer Mode must foreground game concepts over database identifiers. Agent
links and history headings name the player/NPC/Game Master role and character or
group context when applicable. A chat entry opens a titled Turn: an ordered
execution summary whose inference links lead to the detailed Inference view.
Only that detailed view shows the reconstructed input, before its output. Model,
timing, token, formatter and integrity evidence belong in a compact technical
details disclosure. Record serialization is an HTTP transport format, not an
inspection view, and is not rendered as raw JSON. Tool calls lead with their
tool name; opaque call IDs remain available only where needed to follow a real
relationship. Copying exact text remains available through an accessible icon.

## 2026-10-01: Developer Mode turn clarity

> The GM's inference has a "Current scene packet" in json which is not human
> readable ... Either way there is unnecessary duplication here.

> The GM appears to have narrated the user entrance before their character was
> ready or called begin game. What triggered this inference??

> Clicking on the GM's narration didn't work.

> Can we make technical details section hidden in a "..." triggered popover
> from the top right of the card?

> How can this tool call be better displayed where we see what the model
> generates and then tool call results. If there is nesting, then I would like
> the UI to be able to show that too visually nested.

GM scene state is model input rendered as labelled game facts, while the exact
backend-formatted prompt is technical evidence and must not duplicate it in the
main inference view. Only creation-ready characters participate in presence
narration. A delivered GM narration keeps its producing inference relationship
so it opens its Turn. A Turn shows each model-generated tool call once, with its
Rust result and linked GM decision nested beneath it; opaque call IDs remain
durable persistence validation, not user-facing content.

## 2026-10-04: Developer Mode finishing polish

> My messages in green are always printed twice ... Reloading the page shows
> just one message.

> The agent chat history does not update automatically when I have it open.

> [The GM opening] is not actually me, the user ... What about calling it an
> "instruction"?

> When I use the back button ... can we remember the scroll position or would
> that need to be recorded in the GET args and get messy?

Developer Mode reconciles the immediate local chat echo with its durable server
event, refreshes an open raw history after committed inspection changes, and
labels game-authored model input as **Instruction**. Scroll position belongs in
browser history state, so URLs continue to name only shareable inspection
records. Compaction has one yellow, collapsed presentation in turns and raw
history; the durable underlying timeline remains unchanged.

## 2026-10-06: Silent player-agent completions

> In developer mode I would like to see an empty response as something
> explicit. In chat, we just drop the empty response entirely and the player
> can type in their next message.

> An empty response as the first reply to a turn would be an error. Not fatal,
> because the player can re-prompt, but this would be highly unexpected from
> the agent and it should invite scrutiny to investigate why it happened.

An empty normal model completion ends a player-agent turn. It remains a durable
inference and assistant-history event for Developer Mode, which names it as no
player-facing response; player chat omits it. A completion with no preceding
tool call is anomalous rather than fatal and logs durable turn/inference context
for investigation. The player prompt explains the silent completion option
when another game message, such as a GM narration, already communicates the
result.

## 2026-10-17: Runtime boundaries and build output

> an app specific feature in mistral.rs?

Applied interpretation: application features and persistence belong in
Cairnworld; mistral.rs changes must provide generic runtime capabilities.

> can we not just have ONE build directory please without LLM sprawl??

Use Cargo's normal `target` output root rather than adding custom build roots.

> you needed to have told me you made changes there

Report dependency-repository changes and any required push explicitly so the
application is not left depending on an undisclosed unpublished commit.

> can we not have random installs littering this project and have the bare
> essentials installed by me globally?

> please clear your broken dependencies. I ONLY want a regular rust build dir

Development tools belong in the user's normal machine/user installations.
The user performs global installations. Ask before downloading or installing
additional tools; do not provision a private toolchain under `target`.

## 2026-10-18: Cargo tools and dependency changes

> you may use cargo to install normal cargo stuff. it is not a free pass to
> hack everything through cargo if it's not meant to be

Normal Cargo CLI installations are authorized. This does not authorize using
Cargo as a substitute installer for unrelated system tools.

> proceed. keep mistral.rs changes separate. you might want to fetch and see if
> upstream has what we need too

Keep inference-library changes and commits in the mistral.rs repository;
Cairnworld retains its dependency pin, application tests, and documentation.

## 2026-10-18: Development secrets

> new secret - save in  some ./secrets env file matching where it should be read
> from in the previous dev env

Keep development OAuth values in Git-excluded `secrets/dev.env`, exported as
`CAIRNWORLD__` environment overrides through the existing configuration library.

## 2026-10-18: Allocation work order

> Finish runtime restoration, then fix allocation separately

The measured growth of temporary CUDA workspaces after startup remains a gap
against the startup-only allocation declaration. Complete Windows runtime
restoration first, then address the complete working-set reservation in the next
plan. Fixed paged KV capacity remains required throughout.

Updated 2026-10-19: the user revised Memory Usage to require bounded allocation
and a launch-time capacity check: "I.e. we compute a maximum we will use and
make sure it's free." Full upfront allocation is preferred where supported,
rather than mandatory. This supersedes the startup-only requirement above.

## 2026-10-20: NPC speech, interruption and game-turn allowance

> Lets go with everyone hears for now by default, but the GM may override it.
> The GM chooses who may intervene. I may change this later after play testing.

> I guess the player needs a "oh nevermind" response to an accidental interrupt
> too. Can this simply be a button rather than a tool call?

The assistant proposed a direct Never mind button releasing the player's pause
without inference, undoing actions or restoring allowance. The user accepted:

> Good call. Once a player has finished their turn (e.g. using their action/move
> or with a call to Wait), we should mark their flags as consumed so they cannot
> delay arbitrarily.

This applies to the character's RPG game-turn, independently of agent chat-turns.
Closing a game-turn consumes its remaining move/action allowance. Interrupt and
Never mind do not reopen it; allowances reset only for the next game-turn.

> Can you update the todo to implement these features now? I think getting NPC
> interaction is the right next step. Maybe this needs moving items forward or
> maybe it can be inserted. Whatever fits most cleanly

NPC interaction precedes the coding-agent interface and the remaining rules
expansion. Existing browser and configured-model paths can verify it directly.

## 2026-10-20 Shutdown and crashes

The earlier request to continue interrupted operations was refined after
comparing arbitrary crash continuation with finishing turns before shutdown:

> perhaps server shutdown should just be made to happen outside of turns at
> pausable points so we don't have to save/restore or keep lots of state in the
> database? in this case a crash mid turn would be considered a failure and
> should be rare rather than common/expected.

The assistant recommended finishing accepted turns during planned shutdown,
preserving completed effects after exceptional crashes, and cleaning up
unanswered tool history without automatic replay. The user accepted:

> sounds good. please update the plan

This decision replaces automatic continuation of a crashed agent call stack.
Durable work already between safe steps may still resume after restart.

### 2026-10-20 Failure results in history

While reviewing crash cleanup the user stated how failures are recorded:

> all failures get inserted authentically in the chat. better to have an agent
> see an error than be confused. this follows our coding stanards

> yes, players should see the error as this is not a game state failure but a
> system failure

On how a failed action should reach its caller (the assistant first misread this
as the approval call itself failing; the user corrected it: the approval worked,
and the GM is shown the result of the thing approved, whatever it was):

> gm approved; the approval worked fine. the GM should always be shown results
> of things they approve whether success/fail/error; then the caller should
> receive the error instead of a result and can continue.

> I said the GM sees the *result*, regardless of whether it's an error or a
> regular result.

For system failures:

> yes, this should fail the whole turn and the player(s) should see the error.
> no contiuing. agents must also see this in their chats too, otherwise we run
> into the same issue of missing tool call results etc.

On where errors live:

> Errors should relate to items in the history so an error is always linked to
> the thing that was happening at the exact time it happened. this should also
> make displaying it straightforward. I.e. if a message is added to the chat
> history, it has already happened and thus no error. If a tool call happens
> that needs a result, we should always have a result or an error recorded in
> the chat history that is agent visible anyway.

Decision (2026-10-20): the assistant proposed storing player-visible system errors
either by deriving them from `sequence.error` and the trigger message
(`message.trigger_sequence_id`) or in a new error table. The user had first said
"I think we do need an error table for these cases... the actual error would be
tied to the system 'instruction' prompt. However without developer mode we should
still display system errors to players", then, shown that every sequence already
has such a trigger and error:

> 1 sounds good. lets record this discussion and decision in the plan too

Selected: derive from existing records, no table. See plans/archive/server-shutdown.md.

## 2026-10-21 NPC speech selection and GM approval

After considering sequential delivery without special overlap mechanics, the
user retained GM batch approval and simultaneous responses:

> I see - so we already have some batching for the GM's approval planned. I like
> this. You know what, lets keep the simltaneous response then. I think we need
> GM approval for speaking as who hears it and whether characters can speak is
> very fundamental. This is the point of the GM; there is no getting around it.

> I'd like eagerness to be small, to encourage occadional race conditions :).
> Maybe 1-3 only. Not 100.

The user also clarified that replacing GM-voiced NPC dialogue with NPC-agent
responses is implementation work, not a policy question:

> 4 isn't really a question.

The revised declaration permits the GM to describe overlap with a prefix.
Selected tied replies share their pre-response history and may be delivered in
any order. Keep mandatory GM approval; no automatic overlap marker is required.

### 2026-10-21 Individual approvals and expressive speech

This supersedes the batch-approval choice above, retaining tied speech composed
before hearing the other selected replies:

> Re. batching and whispers I think we should remove batching afterall. Cool
> idea but that we are finding awkward edge cases is the design trying to tell
> us we did it wrong.

On character-authored phrasing and delivery style:

> Giving player agents the ability to add style and phrasing will greatly
> improve an otherwise dry game. Moreover the GM and NPCs get to see how
> something is said which can add subtlety to the communication. Hard coding
> "Name says" was a mistake and not something I asked for.

The user accepted committed as the intent distinction:

> committed is great. updated

The declaration now allows individual GM approvals in any order for tied speech.
Tentative means willing to pause for an objection; committed means proceeding
despite objections, while actual prevention and ordinary action rules still
apply. ConditionalApprove remains speculative, not an implementation requirement.

## 2026-10-22 Code quality checks

The user requested a new plan, retaining the old archived plan:

> the first 3 sounds important. can you make a new code quality plan - leave the
> old one - that adds modularity/arch checks, complexity and duplication?

The scope clarification was:

> no idea where tooling enforcement came from. perf measurements are useful but
> I don't remember asking for it; same for many of the others

This authorizes the three checks and the changes needed to satisfy them. The
other removed architectural/performance proposals are not reinstated by this
request. The new plan retains the recorded numerical limits; any proposed change
to scope or limits must be presented to the user rather than made to obtain a pass.

## 2026-10-23 Interrupt is a raised hand

The user simplified the pause design and said what Interrupt means:

> it should be like putting your hand up in a teams meeting because you want to
> say something at the very next available opportunity. the interrupt button is
> toggled on
>
> it is tied to the player who interrupted. if another player says something
> before the interrupting player, inference moves on and the interrupting player
> may need to re-interrupt

and asked for no "paused group" concept, group lock or world lock: Interrupt only
stops NPC responses for now, and Never mind lets them continue. This replaces the
earlier per-character hold protocol with live pause acknowledgement.

Updated 2026-10-29: asked whether another player's message should clear a raised
hand or leave it up, the user chose to keep it raised ("Keep it raised") so the player
can finish typing. This replaces the "may need to re-interrupt" expectation above.

## 2026-10-24 Perceptions and narration audiences

The user clarified that delivery and response must be shared across action kinds:

> yes, start thinking holistically about how everything has to fit together when
> implemented, not just the current slice

The prefix remains content-specific:

> prefix is speech only. doesn't make sense for ALL actions. maybe for others
> but not all. like - I make an attack. how would yo think prefix makes sense

The user's correction to the self-response exclusion was:

> character’s own speech -> own action

For narration, the user identified the missing audience control:

> the GM currently has no tool to distinguish this I believe. I wonder if we
> need some narration that is given to the player making an action, a reaction
> or all players capable of perceiving. More generally, the GM occasionally
> needs to provide different narration to different characters.

After noting that narration currently comes from the GM's final text, the user
expressed a preference for distinct model-facing tools:

> Something for a description given exclusively to the character whos turn it
> is. Another that takes a second parameter for characters watching. It is my
> hope separate tool calls encourage the GM LLM to route appropriately as I
> expect it would otherwise over-use optional parameters.

Updated 2026-10-24: after discussing the agent loop and avoiding a useless
closing inference, the user superseded the separate-tool design:

> ok, I think the GM must use a structured final response then, probably much
> like its other tool calls I assume. Narration would always come last and it
> must do all narration in one batch, picking from one of a few structures,
> like I described

The standard form was clarified:

> The standard example would be one narration simply given to all characters
> in the group

Selected design: the GM's structured final answer contains one narration batch
with distinct group, actor-only and explicitly addressed forms. It is not a
tool call and requires no separate end call or closing inference. The earlier
separate narration tools are superseded; the distinction between audience forms
is retained. The shared-detail setting guides ordinary narration but never
widens an explicitly private delivery.

Updated 2026-10-24: the plan had written the final answer as an open-ended
array of narration entries. The user corrected it:

> I specifically said pick ONE narration configuration. It is not an unlimited
> batch. Some narrations take two outputs for different observers.

and, on the `kind` discriminator it used:

> should the structured output not be a tool such as "narrate_group": ...?
> unless "kind" is specifically what qwen was trained on.

Design interpretation: four terminal narration tools (group, actor and others,
addressed characters, nothing), exactly one per answer and at most two texts. The
model is trained on tool-call syntax, not on a custom JSON discriminator, and the
existing argument validation applies. The same exchange settled that "action"
keeps its meaning of any character action; Cairn's combat sense gets another name
(for example action allowance) when combat is implemented, without a glossary.

## 2026-10-24 Distinct names for general GM requests

The user clarified:

> Oh - one thing I've been noticing is agents thinking "look" is an appropriate
> generic action. it is not. it's a terrible name to use for general actions or
> questions.

After the assistant proposed separate Look, Investigate, Open and Ask tools
sharing implementation, the user accepted:

> that sounds good. please add that to the plan

Design interpretation: preserve the actual requested intent in tool names and
recorded GM requests, with shared schema/submission/arbitration. Ask is directed
to the GM; questions spoken to another character use Say/Whisper. Separate names
do not require separate action execution or perception systems.

## 2026-10-24 GM editing and incidental detail

The user required both whole-value writes and text editing from the first
working implementation:

> both - same tools you get for editing files. whole value is great for many
> fields but terrible when the fields are lareg and only a small change is needed

The initial use case was:

> the first working example should support player movement within a location,
> however do think about the design holistically as many more fields will exist
> for the GM to keep track of.

The user corrected the assistant's assumption that incidental detail needed
separate objects:

> I'm heading towards a hybrid of items in the database for stuff that really
> matters and incidental objects just stored as notes.

> In most cases I think the storyteller will be the one creating items. The GM
> would handle local interaction and add richness and detail to the world that
> is mostly inconsequential to the overall plot/setting

The user accepted recording changes before final narration. Existing placement
fields and GM notes hold current state separately from history; tools should
make committed edits available to the next inference. This does not authorize
a post-narration save loop or automatic object creation. The later declaration
also says not to start with a separate review stage. Ordinary read/edit tool
results are part of the agent loop, not an extra review system.

## 2026-10-24 Narration cases for review

On the narration tools:

> narrate_nothing  is fine. we can tweak later if it doesn't work.

and on naming:

> re. action - we have a word for action and the cairn action must be named
> differently - llike you said. don't introduce a glossary just for that lol.

Reviewing the proposed cases, the user corrected what `narrate_nothing` is for:

> sorry? how would an action be unnoticable to the character doing the action???
>
> lol. no; this is for the case where the GM believes the action is already
> narrated. a classic example is during conversation; the gm does not narrate who
> says what

On the opening narration and the meaning of the actor form:

> you mention opening narration. this would simply be a private narration to the
> character entering the scene.
>
> that's a point though - the GM should describe the initial scene to NPCs too.
> In fact, I'd prefer the GM gives a general narration to the group without any
> player present. Then the player joins the group and we can take the path of the
> GM narrating the player's entrance to the game. For the very first turn/entry of
> a new character, the player agent could be instructed to ask what the player
> wants to do after the GM's narration.

On an invalid narration:

> In developer mode there should be a visible failure. Not sure what you mean by
> no repair, but the GM should be given an error response to its final output and
> re-run inference. For development this failure must be addressed. In a live
> game, the GM may be able to recover in some rare cases. We should not treat this
> as normal. This should cause our test cases to fail.

Design interpretation: an invalid narration is an ordinary rejected tool call, or
for plain text an instruction message, answered to the GM, which runs again within
the usual limits. It is an error to investigate, logged, flagged in Developer
Mode and failing every real-model test, never a path to rely on. The scene-setting
and entrance proposal is recorded here as the user's idea; the plan does not yet
change the opening flow.

Decision, 2026-10-24: the user accepted the entrance flow and the actor definition:

> yes to entrance and actor

and deferred the open question on response opportunities after the scene is
narrated with no player present:

> I don't know yet how to handle response opportunities, so lets not build
> anything for this yet and just see what happenes. I need to think on it and
> possibly explore

The plan therefore narrates the scene to the group first, then the entrance with
the entering character as the actor, and adds no handling for NPC responses to
the scene narration.

## 2026-10-25 Narrate as the last call; InterventionCheck built

Decision for the user to confirm. The plan required the GM's narrate call to be
the only call in its response. On the real model that looped: the model sends
`approve_action` and a narrate call together and repeats the identical pair after
every rejection. The code now treats a narrate call as the last call of its
response, valid when every earlier call succeeded, and the GM is told in each
request and action result to end its turn with a narrate tool. The user's own
words on this: "can it trivially work if you just accept all tool calls with
narration as the final response?"

InterventionCheck and the `committed` flag on Take follow the plan's section on
the intervention lifecycle; the plan's verification cases for them were not
reviewed with the user first, so the scripted cases written are the ones in
`src/game.rs` (`a_warning_from_an_npc_can_stop_a_tentative_take_before_it_happens`,
`a_committed_take_goes_ahead_and_the_gm_is_told_it_is_committed`,
`an_intervention_check_only_asks_npcs_other_than_the_actor_about_the_presented_action`,
`a_proposed_reaction_must_be_decided_before_the_gm_narrates`,
`an_intervention_check_where_nobody_objects_changes_nothing`).

## 2026-10-26: Item transfers use intervention, not an acceptance step

Asked whether Give/Drop/Place was planned, the assistant said a give to a person
"must be accepted", which is what user_declarations.md says (Give/Drop/Place, and
the Accept action). The user replied: "not must be accepted. both take and give
can be intervened. The exact action could be for the reciever to say or gesture -
a clear no. Then the GM should reject the transfer." On the location description:
"this must be provided by the GM with the accept call. I already said this" (the
declaration says the GM provides it "with the approval"). On capacity: "this is
something for way later; I'll be happy if it just works now."

design.md and plans/playable-rules.md follow this: no Accept tool or transfer
continuation, only Travel keeps the suspended-consent protocol, and
`approve_action` carries the location description for a drop or place. The
declaration lines that still describe acceptance (Give/Drop/Place "If to a person
it must be accepted", Take/Request/Pickup's player-approval timeout, and Accept)
are now stale and need the user's update. Also earlier in the same conversation:
"Many have duplicate names for similar actions... the implementation should merge
them and have an enum to distinguish", which the `transfer` tool follows.

## 2026-10-26: InterventionCheck asks players; waiting is not pausing

The assistant said InterventionCheck only asked NPCs. The user: "no - this should
ask players too. can that be done?" (user_declarations.md: "asking players if they
wish to intervene and which action they will intervene with"). Of the two ways
offered, the user chose "Ask the human and wait for the answer", with: "Lets have
a required player response timeout config value. Make it 5 minutes to start with."

On wording: "I don't like the sound of 'pausing'. please make a note of this.
pausing implies the game is always running in the background, but it isn't. either
the server stays waiting, or we schedule a wake-up timeout job that chooses a
default response. the latter may be better in case the server crashes while
waiting for the timeout because on re-launch it'll recover the turn."

design.md ("Concurrency", "Player replies and coordinated travel") and
plans/playable-rules.md follow this: a stored deadline, a persisted wake-up that
records do_nothing, overdue replies answered first on restart, `[game]
player_response_timeout` required with no code default. The declaration's
one-minute window for travel and take-from-player is replaced by this setting.

The user then added to user_declarations.md (\"Players are expected to respond in a
timely manner\"): a configurable 5 minute timeout starts for a player only when the
game cannot progress because of them; at the end they automatically DoNothing/wait/
whatever idle response applies; after 3 in a row without any response they are
navigated back to the world detail page with a message that they were
disconnected for being AFK. design.md and plans/playable-rules.md follow this,
with the setting kept as `[game] player_response_timeout`.

On idle responses for travel: "I think an AFK character would travel with the
majority of the party, but otherwise do nothing and skip turns." This replaces the
design's earlier proposal that silent PCs join after 60 seconds.

Ties: "agreed. ties result in players staying".

## 2026-10-27: The GM is not told which characters are player- or NPC-controlled

user_declarations.md asks "Can we hide who is a PC and NPC from the GM?" and
frames it as a possible idea. The user then stated it as the rule: "the GM should
not know the difference. this is in my declarations. please fix this", and on
wording: "say 'player' where they mean character. I have made this mistake myself
a few times and this needs fixing". On controllers: "the player agent can act.
characters cant change" (a character keeps its controller; an away player is
covered by the player agent acting for them).

The GM scene packet is one `characters` list with the same fields for every
character; the GM prompts say character where they meant a controller; the
`[game]` setting is `characters_share_narration`. The player's and NPC's own scene
packets still differ in shape (`npcs` for a player, `present` for an NPC), and the
declaration could be updated to state the rule rather than ask it.

## 2026-10-28: NPC chatter: stop when there is nothing new, uniformly for characters

Asked to reduce NPCs endlessly answering each other: "I would ideally like NPCs to
say at most 2 things before calling do_nothing" (a limit, not a target: saying nothing
or one line is as good). On what should end a conversation: "once an NPC has said
what it has to say, there is no point rehashing the same old crap. this is what
should cause the conversation to wait for a player to respond. this is how
conversations work in every day life."

On how to frame the NPC: "I also have a hunch we should stop prompting NPCs that
they *are* the character and instead that they operate/control the character in an
RPG and it is their responsibility to play the best NPC they can." The measurements
(experiments/0005-npc-chatter.md) bore this out: the "operate" role is what lets an
addressed character answer while the closing question ends the exchange.

On the design: "one holistic solution. handle characters. not PCs vs NPCs" and "stopping
chatter is important though, and finding the right prompts to use is one of the
current higher priorities, beyond of course writing holistic simple code that does
not have edge cases and bandaids". So the question ends every NPC decision, with no
check on who spoke last. Open ideas the user suggested: answer when addressed or
when "a GM would have the character say or do something", and a "short and
to-the-point" preference.

## 2026-10-29: the shared-detail setting is invisible to the GM

The GM had been told the setting in a sentence of its scene text. The user, on seeing it:

> lol. that's not at all what I intended. how in the world did that happen?? can you
> remove that entirely and make it implicit? GM doesn't need to know about it at all!!!

and, after a first misreading (choosing the GM's tools by the setting), clarified:

> narrate tools operate the way they're described regardless. ignore sharing entirely.
> then, adding sharing is simple. if any player character sees a narration that is not
> private, the same narration is showing to ALL player characters. done.

Implemented in delivery (`Narration::players_share`), not in the GM's tools or text.

## 2026-10-29: Bread Thief item types and attack damage

> I added MoraleCheck and Split/CombineItem. We'll need half flour sack ItemTypes
> prepared. Damage from attacks should all be handled by the code and NOT the GM.

## 2026-11-04: A summary is the agent itself, and could reuse its KV cache

On whether the compaction summary request is a different model or the agent itself:

> can you confirm the summary request is an execution of the agent itself, not some other
> LLM? this may even be able to reuse the kv cache since the operation is basically
> temporarily discarding the last few messages and asking for a summary; then dropping the
> summary request and splicing in the summary output

Status (assistant's note, not a quote): the summary is the same agent, model and sampling,
and now starts with the agent's role text. The KV-cache idea is not implemented: the
backend disables prefix caching (`with_prefix_cache_n(None)`), and the summary request omits
the tool definitions and dynamic context, so it shares only the role text with the agent's
normal requests. Reuse would need the summary request to keep the same leading context.

## 2026-11-05: World generation targets small cards, uses IDs, and keeps every tool

On whether world generation should need the larger context:

> less context. same tools. make it fit. this needs to run on a 3070 GPU with WAY less
> RAM! like 5gb
>
> we cannot sactifice tools. some progress has been made in the main worktree to reduce
> size too. we should merge and re-branch soon. I'm planning to once you have small worlds
> working

On tool identifiers (the assistant had built them by name; the answer chose IDs):

> Switch to IDs

On merging each create/update pair:

> switching to a generic tool and enums might help. we did that for at least one of the GM tools

On the summary request and tools:

> prob doesn't need tools, certainly not the full description. doesn't hurt. opportunity to
> save some tokens maybe. could think about listing tools without descriptions since what an
> agent can control would be great context to infer what info needs to be kept (this might
> be useful in user exerpts)

The last is an idea to try, not a decision: the summary request could list the agent's tool
names without descriptions, so the summarizer knows what the agent can do and so what to keep.
Measured so far: with the Questioner's full tools in the summary request, the model answered
by calling one instead of summarizing.

## 2026-11-05: Temporary first-group entry placement

On placing a player who joined during generation:

> for a temporary solution, sure, but make sure it's well commented as such and we do not accidentally keep this. I think ideally the storyteller should decide which groups players enter (possibly even a brand new one), which would then be handled by the GM as the PC joins the group

Status (assistant's note, not a quote): until the Storyteller gameplay plan supplies its
post-creation entry decision, core-generation completion places waiting Adventurers in the
first group. The implementation labels this temporary behaviour and names the replacement
flow.

On integration order:

> lets finish getting this branch up to scractch and make it possible to generate a small world that's playable. then I'll merge the branches and we can continue to the detailed world

## 2026-11-06: Per-run inference bounds are configuration, and generic names get a prefix

On the limit of 8 inferences per chat turn, which stopped a world build:

> oh - where is this in my user declarations!!??
>
> 8 is absurd for world gen. I hope you made it much larger.

The only record is the earlier request for two configurable safety bounds, where hitting
one is a hard error (see "Safety bounds on the agent loop"); the values 8 and 64 were an
agent's defaults. They are now 32 per chat and 256 per generation in `default.toml`.

On naming a field that said `kind` in the generic object tools:

> "kind" - it's a terrible name when there is no obvious thing it's a kind of. please make
> sure all kinds have a prefix if the containing object is not named too

The location's field is `location_kind`; the object's own kind argument is `object`.

## 2026-11-06: The questions are a call that returns the Storyteller's effect; one-shot context is visible once

On the Questioner's questions, seen in Developer Mode as an ending-the-turn tool that answered
"Questions recorded.":

> why is this a thing? "ends your turn"? the user decs say the question is a call that returns
> with the result of the storyteller updates. i.e. it updates the summary or makes changes to the
> world with tool calls
>
> why "recorded"??? we don't want to record questions. we want to ask them to the storyteller.

and, on the Storyteller's results reaching the Questioner:

> the result should be changes made to the world. NOT raw tool results from the storyteller's tool calls

`ask_questions` now runs the Storyteller inside the call. While the summary develops, the result
is the new summary; while reviewing, it lists the objects the Storyteller added, changed and
removed. `world_summary_complete` and `core_objects_created` are the only turn-ending calls.

On context that is supplied with a request but is not a chat message (the Storyteller's seed and
summary):

> one-shot context should be visible so I can see it and then complain to you that we should
> present this once and only once in the chat history. two issues found

Per-request context is not a chat message, so it stays out of the chat history and appears only
in the inference view, which shows the exact input. (A history card for it was tried and removed
the same day: "it is not something that appears in the chat history".)

## 2026-11-08: Follow the declared tools; groups; plain names; temperature

On the Storyteller's tools, after a dedicated group tool and a finishing tool were added that the
declarations do not list:

> this is NOT what I wrote. please remove them
>
> in fact in general, jutst follow AGENTS.md, user declarations and bring up contadictions or
> issues to discuss with me if there is something that sounds like it won't actually achieve my
> intent

and, on the finishing tool: "changes_complete ?? please read the user decs tools". The Storyteller
creates, updates and deletes locations, connections, NPCs, item types and items. It has no tool for
a group, and no finishing tool: its turn ends with a reply, which is its note to the Questioner.

On groups:

> there should be NO group update. makes no sense. NPC update with new group ID moves to another group.

> yes, IDs. groups do not have a sub-location description. [...] it only has a location ID
> groups do not have a description either. remove it if you mistakenly added it

> there is a name. if you have a reason to remove the name, let me know

An NPC joins a group (`group_id`) or starts a new one (`group_name` and `location_id`); the
declarations say "NPCs must have a group - either existing or created with their first NPC". A group
goes with its last NPC. The game's group table, scenario files and GM scene text still carry a group
description, which the declarations do not list: the user has been asked whether to remove it from the
whole game.

On naming:

> build means compiling. pplease don't make up confusing shit

> yes I want bad words for shit renamed

The Storyteller creating the world's objects is the `create_objects` stage, and prompts, code and
documents no longer call it "build".

On temperature:

> the questioner should have the normal project low temperature always. only the very initial
> storyteller questions should have a higher (but not too high) temperature

On tool design and prompt fixes:

> best to avoid failures before they happen

> expecting empty optional arguments is bad for LLMs

> ffs. what a waste of time. can you act on this?

The create tool requires `description`; the update tool carries field names and types only. Real-model
runs use the production temperature only, and results are checked while a run is still going.

On the group description, asked three times:

> yes, for the 3rd time

The game's groups no longer have a description: the column, the scenario field, the GM's scene text
and the `split_group` and `merge_groups` arguments are gone (migration 0019). A character's own
placement in a group (`character_group.description`) is a separate field and stays.

On where a new character enters a finished world:

> the storyteller must decide where new characters enter the world as part of the character ready call

The player's `ready_to_begin` call will ask the Storyteller for the entry location and group
(plans/storyteller-gameplay.md). Until that is built, waiting Adventurers are put in the world's
first group when generation completes (`place_waiting_adventurers`, marked TEMPORARY).

On what a tool result says, after the Storyteller's update came back with the world's counts:

> why is the tool result for the storyteller listing unrelated shit to the tool call. the result should be the result of the tool call. it's in the name already
>
> the result of the storyteller's actions need summarising to the questioner, we do not summarise to the storyteller after explicit individual actions

A Storyteller tool result says only what that call did ("Changed npc 2."). The counts of each kind of object
are context: the Questioner and the Storyteller are given them in their per-request context
(`user_declarations.md` now says so), and the Questioner receives a summary of the Storyteller's actions as
the result of `ask_questions`.


On how tools take their inputs (2026-11-09):

> don't ask for stuff that can conflict. a valid tool call is correct by design, not validated at runtime

> objects must be complete at construction. review your tools to verify you aren't asking for bullshit duplicate inputs

> group_name can NEVER be used to identify a group. that's what a group_id is for. the name is purely for dev mode and to help agents know which is which

Applied: an NPC takes only the location it starts at (its own group, named after it); `group_npcs` makes a
new group; an item is created at a location and `give_item` picks it up; `delete_object` takes only the
object, and what depends on it blocks the delete. Group names stay unique but are never looked up.

On the Storyteller creating NPCs the summary did not name:

> that prevents the storyteller from creating NPCs it forgot to name

Creation asks for the next NPC until a turn makes none; marked names are only a reminder, with no limit.

Tried on the real model (dev-qwen35, 4096 context) and did not help, so not kept (2026-11-09):

- A maximum of 5 on the Questioner's question list in the tool schema: it still asked 8 to 19 questions.
- Marking `name` required in the create schema, naming the field "unique, every object has one", or asking
  for a "named connection": connections still lacked a name in about 75% of the calls; the refusal and retry
  fixes it at the cost of one short turn. A separate request for connections made it slightly worse.
- A presence penalty of 1.5 for the repetition loop: the cause was the model copying its own long failed reply
  from its history; shortening a refused reply to its start fixed that.
- Rewording the per-name NPC request to name the tool: no change; the one prose answer was variance.
- Telling the model in a tool description to read "about five" objects at a time (or asking for "up to five"
  questions): the model ignores counts in tool text. Make the interface take one.
- `read_object` taking any number of objects: 18 at once overflowed the context. It takes one.

## 2026-11-03: separate tools, and evidence before changing a tool

On the GM's approval carrying speech-only options (the model placed them on non-speech
approvals 8% to 25% of the time; a separate speech approval made it 0 of 60):

> ok, go with separate. I added to user decs.

The declaration added: "LLMs do respond better to separate tool calls particularly when
optional arguments are involved that can change the meaning - LLMs will often
unnecessarily fill optionals." On not splitting `attempt` (required arguments only, no
measured problem):

> yeah if you don't have evidence to do this then we should not be doing it. optionals
> sound like a proven risk, but not something to blindly change everywhere

On asking players in an InterventionCheck: "yes, ask players now unless you have a good
reason not to, i.e. it is blocked by a future item" (plans/archive/player-replies.md).

## 2026-11-03: `ask` misuse is fixed at the source, not by a page of GM rules

The GM was approving anything sent as an `ask` (speech, actions, requests to others), and
tuning its judgement of what is a question did not hold across cases (experiments/0008).

> the initial failure is an agent using "ask" incorrectly. that should be the focus. it would
> be nice to have the GM get things back on track when they go wrong, but making them not go
> wrong in the first place is better
>
> lets keep what works best on balance (i.e. a page of rules is just not worth it as the GM
> already has a lot to contend with)

Earlier the same day, for the requirement itself: "ask invites an answer only - this is a
strict question to the GM", and an ask that "isn't a question or isn't something the gm can
or is allowed to answer" should be rejected with a reason. The GM now judges an ask in a
request of its own (answer or reject only); how reliably it rejects speech and requests to
other characters is not solved there.

## 2026-11-04: Player replies run in parallel and join; no stored continuation

Alternatives for waiting on a human in an InterventionCheck: (a) design.md's original
stored continuation, unwinding the GM loop, the player's `attempt` tool and the player agent
loop and resuming mid-response; (b) the GM's turn ends and a new turn runs on the answers.
Chosen (b), after the user's direction:

> This actually matches how we handle NPCs too I think where we first record all NPC
> responses and can do that in any order. The player responses (remember that we can have
> multiple) can be shown in parallel (do NOT serialize this) while we also run NPC
> inference. Then we join them all, waiting with a timeout for players that do not respond
> in time and finally process all responses.

design.md (Player replies and coordinated travel) and plans/archive/player-replies.md updated to match.

## 2026-11-05: Sampling, test seeds and chat templates

Production sampling temperature went from 0.7 to 0.5 (Qwen's model card gives 0.7 for ordinary
chat and nothing for tool calling; nearly every agent here picks a tool):

> lets tighten the temperature a bit in production to something practical for our use case

Tests must repeat exactly, with the production temperature (not greedy):

> lets make sure we are using a fixed seed for tests!!
> patch the fork in a standalone patch. sounds straightforward

Chat templates: a changed rendering of the tools needs a copy of Qwen's template, which the user
allows only as separate, optional, removable files:

> same as the lean json, we should keep it separate and optional
> lets drop the template changes for now - keep the optional/experimental code and the numbers
> you found so far - measured wins and costs/issues
> my hunch is we should stick to what the model was trained with for now and worry about it later
> after we have implemented the rest of the project

## 2026-11-05: What the GM sees of other groups, and when groups merge and split

The GM must know which other groups are at its location so it can merge. It sees only their
characters, and nothing relative within a location, because groups have no position:

> gms should see other groups at a location so they can call merge, yes. only characters and
> their location description

> - Group
>   - Location ID (no sub-Location position description since groups cannot move;
>     they only define interacting characters).
>
> It would be too confusing to have a relative position within a group or maintain a group location

When to merge and split, and how to avoid a split-and-merge storm when a party follows one player:

> merge happens when any characters of different groups could perceive each other. split happens
> when characters move away from a group. We may need some mechanism to batch splits so when all
> players follow one player (necessarily moving individually) that is just one split and not many
> splits and merges. maybe we can have a pending split time for a group and only resolve that
> split after all player game times (not implemented yet) move past the initial player's move time
> (plus a combat turn length for a margin). maybe this could all be done in the standard split
> tool call, where the initial split schedules a lazy pending split and we just delay resolving
> that tool call for a bit. the GM would then see the pending split and perhaps split could take a
> target group to transfer a character so it can effectively split and merge a single character to
> the new pending group in one call

The free-text group description is not shown to the GM about other groups (the user dropped it).
The pending, batched split depends on unified game time, which does not exist yet.

## 2026-11-09: Delete replaced groups; retain their chats

On keeping gameplay group objects after a split or merge:

> the group should be deleted. only the chat remains. why would the group still be needed

This supersedes the design/plan assumption that retired gameplay groups should
remain. The durable GM/chat history retains its participant IDs, label and
bounded source-chat relationships for inspection, inherited context and graph
navigation. Current membership and presence belong to the live group, which is
deleted when replaced. This is the agreed target; implementation remains pending
in plans/gm-per-group.md.

On compatibility with existing development databases:

> we don't really have existing databases I care about. it'd be a nice to have.

Target fresh databases for the ownership/lifetime correction rather than adding
historical membership reconstruction. Existing database files are left untouched.


## 2026-11-09: A group keeps its identity when characters join it; one chat type

While reviewing how a second move into the same group in one GM reply should be handled:

> moving two characters to a group sounds perfectly fucking fine. that the group identity changes
> when you add a character is the surprising bit. groups should only be deleted when the last
> character is moved out of it. calls in a turn should be resolved as a whole. if the last
> character leaves a group and a new character enters it, we need that call to still work based on
> the GM's intent - really this is a delete plus a new group but the GM will have used an ID for
> the target and that still makes sense to resolve.

This matches user_declarations.md ("Any characters joining become part of the group... If a
character or characters leave they form a new group"). **design.md's "Split and move" and the
current code disagree**: every split, move and merge there creates new groups and deletes the
source groups, even when one character joins. Update pending the user's answer on which history a
joining character brings into the group's chat.

On the stored chat:

> do we actually need a separate object for a branch? what does it do/why does it exist in code? I
> was expecting we'd simply have some chat type that could either be for a group's GM or a player
> agent or a NPC, whatever. GroupChat if you really need a name for it. something as simple as
> possible but not too simple

"Branch" is design.md's and the schema's name for one chat's list of messages
(`history_branch`, with `history_parent` links to the chats it continues from and `agent_history`
linking an ordinary agent to its one chat). It is not in user_declarations.md except as a
comparison for the group graph ("just like a git graph with branches and merges"). Its separate
id exists only because one world GM agent currently has a chat per group (plans/gm-per-group.md).

Leavers may join an existing group, and a joining group's GM gets the arriving characters' history
whatever it holds, not only the part since a compaction summary:

> yes, this is the point of a merge. a GM must have access to the chain of all characters' messages
> (up to the last compaction summary). otherwise how would it have context to resolve interaction
> between characters arriving from other groups

> unrelated to compaction summary. just gets the history, which in turn typically includes a
> summary and messages since

On how a join is stored, the user chose a join entry in the group's own chat (plans/gm-per-group.md,
option A):

> B is interesting and could be implemented without an explicit group table; merely an ID to
> combine chats might work. Still, until we need to separate groups and chats, it'll be simpler to
> keep it 1:1.

## 2026-11-10: The initial GM Group Chat implementation

Updates the 2026-11-09 choice of a join entry in the group's own chat (option A in
plans/gm-per-group.md): the user then called how a join is stored an implementation detail. What
matters is a Group Chat for a GM that is built from several earlier histories, from composable
pieces.

> this is an implementation detail and not a major design issue. somehow we need a Group Chat for a
> GM that can hold messages from multiple previous chats. there is no avoiding this that I can see.
> when a player joins a group you can model it however you want but the result is nearly identical.
> if you make a new chat object and delete the old one, that's really similar to just modifying the
> same object.

The non-linear history, and what compaction must be able to do with it:

> at the core of the issue is how you build chat history to show to the GM when the chat history is
> fundamentally non-linear. the GM needs to differentiate separate histories and compaction must be
> able to operate on individual tails before or after the join depending on how much needs
> compacting.

How histories combine, and game time:

> is it possible for the GM to see group IDs on messages that did not come from the current group?
> if we form group chats as characters join, we just stack their message histories, provided they
> are not already in the history (e.g. multiple characters from the same group join). Groups may
> have operated at different game times but i'm hoping this won't have any meaningful impact and we
> can simply ignore it.

How to build it (coding_standards.md already says objects are built for what they do):

> coding standards say we build objects based on what they do. make objects that are composable and
> fit them to how we use them. don't force an existing object to do something new. build the
> pieces and compose what you need from them.

Summarising across histories is required of the code, not only an idea. Of the idea to greedily
summarise or filter the history of characters joining a group (user_declarations.md), the user
said:

> this is an idea though. I want the code to be able to support summarising tails from separate
> histories too.

A chat is linear only because an LLM must be given it in order; what it is conceptually:

> only because it must be given to a LLM; conceptually it is still formed by the combined
> perceptions of participating characters

How earlier messages are referred to is left to the implementer:

> implementation detail; whatever makes sense. if you can refer to specific messages in the
> database, do what is most clear/least surprising/follows the coding standards

On the word "tail" (quoted above in "individual tails"), which the code also used for the newest
messages kept after a summary:

> this can be confusing and I think agents misunderstand how I use it. I think of the tail as the
> merged branch's length back in time, not the head of a chat. lets avoid using "tail" for this
> reason that it confuses terms. if it's already in the code it probably needs cleaning up

By "tail" the user means how far back in time a merged-in history reaches, not the end of a chat.
The code and documents now say "recent messages" for what follows a summary.

Agent notes, not said by the user: the Group Chat is composed from pieces that already exist (a
chat per history and the links between them) and from new pieces built for how it is used. The GM
is shown each included history under a label naming its group and participants (not an id on every
message), and a source already in the history is not stacked again. What an earlier message
refers to must have existed when the reference was made, so histories cannot loop. Compacting a
history before or after a join, or a summary across separate histories that keeps their details
separate, works on those pieces. Game time is ignored until unified game time exists.

Agent notes, not said by the user (2026-11-10, initial implementation): a group persists while it
has characters. Whenever a group's characters change, its chat is closed (recording the group name
and participants) and a new chat continues it, plus the source's chat on a join. This is the stored
form the user earlier called option B ("each join starts a new chat? this was option B ... we
decided not to go with"), chosen afterwards under "whatever makes sense" because the existing
immutable source references already express it. A group left with nobody is deleted once all of a
reply's calls are applied, so a later call in the same reply can still move characters into it.
Needs the user's confirmation; the alternative is a join entry inside one chat (option A).

Measured cost of this form (2026-11-11, temporary test, since deleted): assembling one GM history
takes about 1 ms per chat in the chain, mostly empty chats. 0 replacements: 0.5 ms; 20: 18 ms; 100:
126 ms; 400: 331 ms; 1000: 1.3 s. A model call takes seconds, so this is small unless a group
changes membership hundreds of times. Possible reduction, not done: link a new chat past empty
closed chats, and batch the per-chat queries.

## 2026-11-11: groups change only through a Move, and a GM narrates only its own group

From reviewing a live chat in which the GM regrouped after `look` actions and narrated to characters
of a group it was not the GM of:

> the GM should not narrate the actual split/join but if the split or join was caused by movement
> (it typically is) then there MUST be a narration for those that perceive it. e.g. a character
> enters or leaves appropriately based on how they enter or leave

> that's so fucking broken. we have a Move tool for a reason. The GM should not be able to change
> a characters permission if they only call look. the approval for move is the only thing I'd
> imagine can take a new location description. how did the GM even provide one

> GMs can ONLY narrate to their group. that's the whole fucking point

> how does a character leave a group without a move in that group that necessarily IS a turn for
> the gm to narrate that movement?

Agent notes, not said by the user: "permission" is read as a character's group and position, and "a
new location description" as the position text of the mover. So a character moves only by a `move`
action the GM approves with the new position text; `split_group` and `move_to_group` follow such an
approval in the same turn. The turn of the group being left narrates the departure to the
characters who remain; the group arrived in has its own GM, which narrates the arrival to its own
group in a turn of its own.

## 2026-11-12: the Storyteller answers with tool changes in the object phases; compaction mid-turn is a last resort

From debugging the Storyteller losing its task when its history was summarised part-way through a
turn (plans/agent-tuning.md). User statements:

> Should the Storyteller answer by changing objects with its tools and then send a short note,
> never by writing the answer as prose
> yes, but only in the phases where editing objects are appropriate

> it is intended to be delayed until after the turn if possible, but if the turn is not complete
> and cannot progress without compaction, then obviously we must compact

> you need to specify a desired range [for prompt text that limits output size or count]

Agent notes, not said by the user: "a short note" is stated to the model as a range (20 to 60 words
here). Anything the Storyteller must still know after its history is summarised belongs in standing
context (role, per-request state), not only in the request message, since a summary replaces the
request.

## 2026-11-14: a Questioner question during object creation may need no change; a group has only a location

From debugging the Storyteller's response to the Questioner's questions (plans/agent-tuning.md). User statements:

> "Where exactly do the six groups congregate?" this is a question for developing the world summary;
> or maybe NPC backgrounds. when asked during object creation, what about prompting the storyteller
> to FIRST answer the questions in a way that would make sense for the setting; then what changes
> could be made to the objects that would tell this story or improve/solidify the setting/make it
> more believable (not sure of the exact wording yet). make sure that the storyteller DOES always
> have the option of just explaining what the question is getting at doesn't make sense and
> reply/return an explanation. e.g. maybe NPCs already have locations and they are all set up just
> fine. the valid response is that the storyteller doesn't understand what more the questioner is
> actually asking

> groups do not have a sub-location description. characters do. it's only a location ID.

Agent notes, not said by the user: a candidate `fix_request` wording and the NPC read (shows group,
location and position) follow from this; the wording is not adopted until measured.

## 2026-11-15: Action-driven time and activity responses

User clarification while reviewing plans/unified-game-time.md:

> GMs do not advance game time. game time advances because players make actions. the current time is loosly considered to be the player with the oldest ready time. the oldest ready time should generally act first to keep characters together.

On hearing something during an activity:

> no but it gives the character an opportunity to stop if they wish!! otherwise a donothing call continuse digging. trivial. is this not implied in the user decs?

On conversation and replacement actions:

> a conversation may result in performing another action, but until the other action is done it doesn't change the long running action

> it has nothing to do with "short" interruptions that I can remember; pretty sure I don't distinguish this. it is definitely about compatibility, but more that a character can only do one thing at once. replying is not an action. initiating conversation IS.

On waking:

> gives opportunity; like hearing. in the case of waking, the GM could decide it wakes regardless and they'd have to go back to sleep but this distinction is minor

Agent interpretation: use oldest eligible ready time as the general ordering rule;
an active long activity does not become idle merely because a short resource is
unused. A perceived event offers a decision without automatically stopping the
activity. Initiating conversation is an action and interrupts the initiator's
long activity; the recipient may reply without stopping theirs. This is
consistent with the declaration's interruption rule, not a replacement for it.

On implementation order for parallel player actions:

> leave the parallel actions for players until one of the last items. please update

## 2026-11-15: what a group is, what the Storyteller's response may be, how results are recorded

From debugging the Storyteller's response to the Questioner's questions and the Questioner's review
(experiments/0012-storyteller-response-to-questioner-questions.md). User statements:

> Give groups a description? why? that would add confusion when it doesn't satisfy the occupants.
> groups are about interaction. maybe you didnt imply why groups are a thing to the storyteller?
> they do not group categories of characters for example

> no. interact. talking may be impossible at distance but you can still see or hear interaction

> my expectation is the storyteller should probably add some description to an npc's background or a
> location at most; it could toss it back to the questioner saying it doesn't have any updates worth
> making. the bug was that the storyteller kept trying to do something dumb in response to a dumb
> question. it needs to be able to handle bad questions.

> say the question doesn't make sense / don't order it to do this; make it clear that it's a
> perfectly acceptable response

> what text describes the role of the questioner to the storyteller - that it is NOT asking literal
> questions but that the questions asked are purely to improve the quality of the setting. the
> questioner doesn't personally want the answer.

> does it understand that the response is only tool calls and a summary of what it did; that
> non-tool calls have absolutely no effect on the game?

> world creation needs storyteller notes, but maybe you haven't implemented it yet. it must have NPC
> background text though, that defines most of what the npc actually is

> all objects don't need a description. there should ideally be a way to enforce it only for the
> objects that require it.

Process statements:

> make sure you do not try to definitively say why something happens or state things you hypothesize
> as fact. list only specific experimental results. do not jump to conclusions

> The database should have the results, NOT the logs.

> stop focusing on passing tests. focus on the underlying issues and bugs.

Agent notes, not said by the user: a test is passing or failing only as cargo reports it; counts from
runs are taken from the recorded inferences in the test database.

## 2026-11-16: object kinds are a tool-presentation workaround; the store is typed

From reviewing another agent's write-up on where per-kind object code lives. The declaration on
separate tools (Say/Whisper/Lie) is the authority. User statements:

> "kind" only exists because the way agents are presented with tools sucks. if we had D exposed as
> tools they would receive duplicated schema. for that reason a translation layer from the tools to
> D sounds perfect.

(D: typed per-kind operations in the store instead of a kind plus a flat set of optional fields.)

On generating the translation from the typed structs instead of hand-writing it:

> disagree. the only reason we have it is because of the shitty schema interface. way too
> convoluted to generate and it means we lose the ability to hand code shitty-schema workarounds to
> try and cut down the context size.

> tables map to concrete types, not "kind" which is only a retarded intermediate because of the
> schema dupliation dumbfuckery

On the polymorphic `object_reviewed(kind, object_id)` table:

> what's the normal way to handle generic foreign keys where you can have flags for objects and
> whether they're reviewed or not. technically you could add a reviewed flag to every object but
> maybe keeping the data separate is cleaner; up to you

Decision (the agent's, as offered): a `reviewed` flag on each object's table, like `deleted`; it
changes with the object and the database keeps it valid. Rejected: one review table per type (six
tables for one flag), a shared parent table for all objects (changes how every ID is made), one
table with a column per type (all optional columns). Plan: plans/typed-object-operations.md.

Correction from the same discussion, after the agent claimed a group's location is "where they
are" and that a set of characters could be "travelling along a connection":

> the location ID is NOT where the character is; the location description is on the character and
> THAT is there it is. the location is purely a coarse grouping

> connections can't be travelled. characters cannot be in a connection. connections bridge
> locations. a path is a location with a connection at either end

> a group is not a position. interacting characters vs sub-location position. the object could have
> a location getter which is implicitly via the interacting character group purely to force
> interacting characters to share a Location

See user_declarations.md's Group, Location, Connection and Travel/Follow entries: the group's
location only forces its characters into one coarse Location; each character's position text is
where it is; the travel connection is the connection a Travel action will cross when it completes.

On renaming `agent::Turn`:

> a turn is a very specific thing in LLM terminology. are you renaming away from the right term?
> Invocation sounds like a once-off thing. a turn can have multiple inferences. be careful. get it
> right.

On how a player's character is identified before the in-game character exists (the agent had
proposed addressing the player by their agent's ID, because that ID exists both while the character
is being built and after):

> don't overload it. that'd be digging a deeper tangled hole. make an indirection table that maps
> the player's character list to the in-game character. just need a nice way to differentiate both
> in the code.

> why do you think I metioned indirection; the indirection can be null for when it's being created.
> you could have a separeate builder id entry. or make character support being partially there, but
> that might break RAII across the rest of the game. there's still the placeholder idea.

> eh. whatever I don't like reusing the agent ID. note the intent, reasoning, frustration. use it.
> move on

Intent: an ID names exactly one thing. Reusing the agent's ID to also mean "this player's character
slot" ties two lifetimes together and makes every later change to agents a change to player access.
The user was frustrated that the agent reached for reuse instead of the indirection the user had
already pointed to. Decision (plans/character-builder.md): `player_character` is the player's list
entry with its own ID; `player_character_in_game` maps it to the in-game `character` once it exists;
`character_builder` holds the sheet while building. Rejected: a partially built `character` (breaks
complete-at-initialization for the rest of the game); a placeholder location or set (a special case
every world query must skip).

On turns:

> chat turn and agent turn sound fine. make sure the distinction is documented. as always, plans
> must list their intent, reasoning and move those into comments in code

A chat-turn is everything one event triggers, across all agents (the declarations' chat-turn). An
agent turn is one agent's run of inferences and tool calls until it stops calling tools.

On the tool now called `group_npcs`. Agent proposals `make_npcs_interact`, `place_npcs_together`,
`let_npcs_interact` and `put_npcs_in_earshot` were each rejected:

> make_npcs_interact implies they ARE interacting

> place_npcs_together - sounds like it moves them into a location

> let_npcs_interact - closer, but this might be used to attempt to prevent npcs from interacting
> despite them being within interacting range

> we're going back to my suggestion [within_interaction_range]

Agent note, not said by the user: "range" can suggest distance, which the declarations do not model
(position is text); the user chose the name anyway.

## 2026-11-16: one-GM-per-group step 4, the group graph and scrolling

Asked whether the graph should draw one node per chat or collapse a group's chats into one node, and
whether scrolling past a chat's end should hop automatically or through a clickable boundary row.

> show the data authentically. if you store a name in the database for a thing, show the name if
> the name is on another object, only show it on that object. you may need to change how you
> visualize it. e.g. if a group has many chats then you need to visually show that container
> relationship with just one name (if it only has one name). if the name changes and is actually
> per chat then it should be per chat

> neither. the graph shows the network. there is no boundary per se; you just keep scrolling
> through branches. just like a git graph

Agent reading, not said by the user: the history view scrolls on across chats along one path
through the graph with the declared inline marker where it splits or merges; the preferred-path
rule only chooses a direction at a fork.

## 2026-11-16: participants are IDs; models read characters, not the group name

On recorded chat participants and what models are shown:

> participants must be character IDs. don't store text. useless

> models do not need to see the group name. it's just for dev mode. models care which characters
> are in a group

Asked whether models should also stop writing the group name (three tool arguments):

> lol what would populate it then. it is for dev mode. for me to see. I may or may not keep it -
> already said in the user decs

Result: `chat_participant` holds the character IDs of a closed chat; the group name stays stored
and written by the model for Developer Mode, and models are not shown it. On the privacy filter
that cut a merged history by character name: "this is something for you to fix, not report".

## 2026-11-17: There is no "now"; time belongs to the character

Correcting the agent's use of an undefined "turn time" and a world "now" while reviewing
plans/unified-game-time.md:

> correct; there is no now or global time. read user declarations to see how it works. characters
> have implicit time when they start actions

> time - daylight etc. is based on character time

> game time is happening in parallel with the other items

Agent reading, not said by the user: a character's "now" is the time at which it starts the action
(its own ready time); EndTurn's "ten seconds from now" is from that time; daylight, effect expiry and
activity ends are compared against the character's own time. The todo order is not to be changed for
game time.

On the starting time of day:

> zero is midnight I guess. characters don't haev to start at zero

On initiative lifetime:

> must re-roll. initiative can be null. it gets reset when you make a long non combat action. when
> there is any ambiguity about who goes first, we must implicitly roll initiative for the character
> (in code; not with a llm tool call)

On a new character's starting time:

> set by the storyteller

Then corrected (2026-11-17), as a starting idea to revise after playtesting:

> actually it should only be set by the storyteller if a character is the only one in a group. when
> a character joins a group, times probably need to be synced to the group they join (e.g. set to
> the earliest character time in the existing group). this is just an idea to get us started. we
> might need to change it after play testing

> yes, acceptable for now. actually in your example we probably don't want to change the duration so
> we might adjust things so that they carry over their busy time. if currenty available it syncs;
> otherwise add their remaining activity time before joining

## 2026-11-18: NPCs take turns, and a response to something observed is not a "reply"

Asked whether NPC responses to what they observe stay as they are with NPC turns added when an
NPC is next in time order, or are replaced by turns:

> 1. add turns

> but make sure you (and the code) does not call responses to things happening a "reply";
> characters have a chance to respond to things they observe in general. they may speak but they
> may act. it is not a "reply"

On NPCs and EndTurn, correcting the agent's claim that NPCs only decide in response to something
they heard:

> NPCs absolutely have an end_turn; how else would they end their turn in combat. "NPCs only decide
> in response to something they heard" is something you are hallucinating - I am the designer of
> this game; not you.

Agent note, not said by the user: `reply` remains in the code for a model's output and for a
player's answer to the GM's intervention question (`pending_reply`, `reply_deadline`); whether those
are renamed is for the user to decide.

## 2026-11-18: Keep immediate attacks while considering Cairn's combined damage later

On whether two attackers rolling 4 and 6 against one unarmored target should
apply damage separately or use Cairn's single highest result:

> lets go with the user declarations for now. we may want to change it later. it would encourage different gameplay, spreading damage rather than trying to target down individuals. not sure which would be better
>
> the only difference is that we would have to wait and resolve the round after all characters have given a response. honestly this sounds quite possible too. I might try implementing this later. for now, stick to user declarations

Agent reading, not said by the user: implement immediate, separate attacks as
already declared. Combined damage and waiting for round-wide declarations are
possible future experiments, not part of the current combat scope.

## 2026-11-18: Environmental damage targets an attribute

On Cairn's direct attribute damage outside combat:

> then TakeDamage should be an attribute and not HP to match? Does the character sheet need to record the maximum so it can be healed or is it permanent?

Agent reading, not said by the user: TakeDamage names an attribute, usually STR,
and reduces its current value directly while retaining its maximum. As the
project has no combat mode, this environmental-damage operation behaves the
same during a fight and while exploring. Cairn's ordinary attribute loss is
recoverable, usually with a week's rest and appropriate expertise; it is not
an automatic permanent reduction.

## 2026-11-18: Recovery is applied by the GM after rest or treatment

After agreeing that environmental damage reduces a recoverable attribute:

> sounds good. we need to add a recovery mechanism then, probably a RecoverDamage call that the GM can allow after the long action like resting or healing

Agent design, not said by the user: use the existing activity resolution and a
GM RecoverDamage tool to restore current HP or a named attribute up to its
recorded maximum. The rest/treatment and its source action explain the recovery;
starting the activity does not pre-apply its benefit. Existing interruption
rules still let the GM determine full, partial or absent effects.

## 2026-11-19: A GM duration under ten seconds is clamped, and AskGM takes no time

The user moved Ask out of `attempt` into its own AskGM tool in `user_declarations.md`
("it does not consume time"). Asked what a GM-given duration under ten seconds should do
for attempt, move and take:

> is invalid; clamp it. the result shown to the GM should say it was clamped. the gm should also be aware in its system prompt that all times for everything are at least 10 seconds

Agent design, not said by the user: the clamp lives in the one place that turns an
approval's duration into time, so every duration-taking tool shares it.

## 2026-11-19: Replacing a running activity queues it, and two GM turns follow

Asked how the GM should settle an interrupted activity before replacing it, without a
second agent invocation inside one chat turn. The user rejected a required text argument
holding the old activity's result ("the result is not text. it may be more tool calls. for
example ... healing some attribute damage. or learning a spell"), and prefers wording
"result" over "what it achieved" because "local models are very sensitive to word choice".
Then, on the proposal of a single next-activity slot:

> two replacements clobber the first since the first hasn't started yet
>
> what about delaying narration for activity replacement if there is a current activity. i.e. the tool result can explain that it is queued and the GM will then have two follow-up inferences: one to resolve the current activity and the next to narrate the start of the new activity (or narrate_nothing).

Alternatives weighed: instructions only in the replacement tool; a required result text
argument (rejected above); refusing the first replacement call and asking again (extra call
every time, relies on retry); the queue (chosen: one job per GM turn). Agent decisions, not
said by the user: the replacement begins where the interrupted activity did, since the GM has
no clock to say when it was interrupted; the follow-up turn for a result is offered the GM's
tools besides the narrate tools, as the user described ("it may be more tool calls"). Only
`replace_activity` exists to offer today, since healing and effects arrive with AddEffect and
combat recovery and join that turn when they exist. Measured on the real
model over three seeds: telling the first turn what the character "is now" made it narrate the
new activity too (twice in three); leaving that out gave the result only, three of three.

## 2026-11-20: GM-assigned durations, and offering only the approval that fits the action

Question: how does the GM give a duration when it approves a timed action? Today `approve_action`
(id only), `approve_speech` and `approve_move` are all offered every turn. A separate approval
for timed actions would add roughly 75 tokens (about 55 were measured for the speech split,
experiments/0008-attempt-misuse.md). The user:

> the approval tool is in the system prompt and not chat history, which means we can change it for every inference right? can we not provide ONLY the approval tool for the current action being requested?? this was my assumption

> clearly it's broken/retarded to think an agent can approve a reaction with only one approve tool that is obviously for a previous action. oh I see; this is still the broken everything-"approve" that does not match what I wanted
>
> what about providing an explicit approve_reaction?

> not until we have a need for it. context is VERY tight

> test first. make sure to record the possibility of the per-action approval idea. I think it has promise but I don't know if it's better yet. we may not do this immediately but I don't want to forget about the idea

The idea to keep, not to build yet: re-read the GM's tool list before every inference and offer
only the approval that fits each presented action (the action itself, and any reactions
presented to it), instead of every approval always. In the code the tool list is built once per
agent turn (`AgentTurn::tools`, `definitions` computed in `agent.rs`), so this needs the list to
be read per inference like `DynamicContext::Fresh`; nothing in mistral.rs fixes it
(`request_builder` rebuilds it per request). Agent notes, not said by the user: a reaction is an
ordinary action by another character, so an `approve_reaction` split by whose action it is
would not remove the need for a duration on timed reactions; a split by kind of action would.
Evidence needed first: whether the GM misuses a required duration on the shared approvals at
all (the measured misuse was of optional speech options). Measured: experiments/0014-gm-durations-valid.md (0013 was invalid).

## 2026-11-19: TakeDamage explicitly selects whether armor applies

After checking Cairn's trap rule that armor reduces damage only when applicable:

> yes - takedamage could have a flag for whether armor applies with the cairn rule instruction

Agent design, not said by the user: make `armor_applies` an explicit required
boolean on TakeDamage. Give the GM Cairn's applicability rule; Rust subtracts
applicable armor once when true, flooring damage at zero, then reduces the named
attribute. The supplied damage roll is before armor, so it is not subtracted twice.

## 2026-11-20: Full inventory makes HP read as zero without changing stored HP

On Cairn's full-inventory HP restriction and what happens after dropping items:

> we do not need to change the database for this. instead, reading the hp returns zero so that when they drop items they are back. it would be stupid for it not to work this way

Agent design, not said by the user: derive effective HP from occupied slots,
including Fatigue. Stored current/max HP remain intact. Attack damage uses the
zero effective HP while full and therefore goes to STR after armor; dropping
items exposes stored HP without undoing any STR damage. Recovery still updates
stored depleted values, with the same effective read applied afterward.

## 2026-11-21: Equipment slots and independent two-handed and bulky flags

After discussing carried, one-hand, both-hands and worn equipment states:

> ok, we should have slots for these. weapons/spellbooks need a two-handed flag and we need code to enforce the constraint
>
> a flag for bulky too for the count, which then affects hp I guess

Agent design, not said by the user: keep actual-item placement and two hand
slots, with Rust enforcing occupancy and required grip. ItemType's `two_handed`
and `bulky` flags are independent. Count each actual item once using its petty,
ordinary or bulky inventory cost, then derive effective HP from total occupied
slots. Equipment changes retain the GM's action-cost and situational judgment.

## 2026-11-21: Generic character effects resolved by the GM

On critical injuries, scars and consequences with game-time deadlines:

> I think we need to store "effects" on characters, so dies within an hour can be a thing. handled much like the current long action, but you can have multiple. I'd like these to be gneric so the gm resolves what happens.  this handles what you say about judgement. this means we momight move the unconscious state there
>
> death is already somewhat handled - the player should be given a new character
>
> can scars go in my effects list idea?

After discussing effects with deadlines or persistence until explicitly resolved,
GM resolution at deadlines, scars in the same list and reuse of death handling,
the user asked:

> please record out decisions then

Agent design, not said by the user: keep multiple generic effects independently
of the current activity. A deadline requests ordinary recorded GM resolution,
rather than silently deleting the effect. A scar may instead persist until the
GM judges its recovery condition satisfied. Keep explicit identities, sources,
active descriptions and history; consequences use normal tools and code-owned
rolls/mutations, once per resolution. Reuse the existing death/replacement path.
This updates the older AddEffect description that required a duration and
automatically removed effects at expiry. Only the user may revise that declaration.
Moving unconsciousness from the current activity to effects was proposed with
'might'; it is recorded as a possibility, not a separately approved change.

## 2026-11-21: A long move arrives when it ends

Told that a long move put the character at its destination when the GM approved it:

> please fix this. the action changes to moving and the GM should have the ability to update the player position on completion. maybe a new tool to update a character location description? try it first to make sure it works

> make sure you have the right expectation of the GM. use prompt standards

Agent design, not said by the user: a tool for the GM to set a position was tried on the real
GM; offered alone it was used in 0 of 8 runs, and in 4 to 6 of 8 once the request was worded for
it. The GM had already said where the character ends up when it approved the move, so code
applies that when the activity ends (`activity_destination`) and the tool was dropped. A tool for
how far an interrupted move got is not needed until an interruption knows how much time has
passed. Group changes (`split_group`, `move_to_group`) still happen when the move is approved.

## 2026-11-21: Every GM turn has every GM tool

After the turns for an activity's result were given only `replace_activity` and the narrate tools:

> the GM should not have its tool list filtered. not sure why you decided it should in the first place. it must be able to apply results appropriately. in fact the move may cause the character to encounter another gorup along the way

Agent design, not said by the user: every GM turn that is not judging an action (an activity
ending, being interrupted or beginning, characters arriving or leaving, the opening, an arrival in
a new interaction group) now runs as the same GM turn as judging an action (`Game::event_turn`),
with the same tools and nothing presented to decide. The turn for a move that has just ended may
call `split_group` and `move_to_group`. The user then asked for the other narration turns too
("yes!") and for the failing device-suite run to be debugged, not reported.

## 2026-11-21: Ten usable slots, exploratory effects and simple Fatigue drops

Updating the earlier full-inventory threshold decision from 2026-11-20, the user
rejected a penalty at exactly ten occupied slots:

> if you have 10 slots that means you have ten slots of usable inventry. to think you have 9 is retarded. just badly worded in the rules

Agent reading, not said by the user: use the declaration's above-ten threshold.
At ten or fewer slots expose stored HP; above ten expose zero. Stored HP remains
unchanged. This replaces the earlier at-ten threshold; ordinary carrying is not
rejected solely for exceeding ten.

On the declaration's exploratory indefinite-effects wording:

> i think'ts fine. wording allows exploration

On choosing which items Fatigue drops:

> have you thought that through or would you prefer my simpler random one to begin with?

The agent recommended the user's simpler initial random selection: positive-cost
unequipped items first, equipped fallback, enough space freed, character-position
placement and returned facts for narration. GM-selected drops are not required.
The user then requested updating the plan. Agent design, not said by the user:
if no droppable positive-cost items remain, retain Fatigue and expose the
above-ten HP penalty rather than discarding Fatigue or failing to record it.

The user's updated Equip declaration also says its possible combat-action cost
can be skipped for now. The plan uses no combat-action/time cost initially;
TakeDamage remains attribute-only, with HP support an idea to add only if needed.

## 2026-11-21: A long move that meets another group on the way

> I'm concerned about how the GM will actually handle this since it will not run inference mid-move. It may need to know to split the move into a partial move at which point it will re-evaluate and check if the groups meet. if they do not move it could replace the move with the next segment of travel. does this make sense? for this to work the GM would nee to know to use the current activity text and duration as a sort of self-scheduling mechanism
>
> if it can't figure that out we may want to add an explicit next-wakeup-and-check-time to the current player activity; this way the gm can keep track of the final destination but check at key points along the way. it works for any activity such as checking for events during the night as a player sleeps. thoughts?

Agent finding, not said by the user: in 12 of 12 real-GM runs it approved the whole walk as one
move and noticed no encounter (plans/agent-tuning.md). The proposal is recorded in
plans/unified-game-time.md step 5 as not decided.

## 2026-11-22: Checks on a long move, and where they come from

The user agreed to a check time on an activity ("sounds good") and declared it as
UpdateActivityCheckTime in user_declarations.md. The declaration says the idea "may not fit for
many actions" and that moving "is one activity that necessitates checks along the way"; it does
not limit checks to moves. On the file's line endings: "the important thing is the content, its
consistency and making it easy to read and maintain" (the user wants churn avoided for
traceability).

2026-11-29, on the check's arguments (an agent had added a note argument, minutes, and a limit to
moves, none of them declared):

> "seconds_into_move"?? can you stop fucking with arguments. this is not only for moving. what's wrong with you. tautological test scenarios. unnecessary arguments. where did "watch_for" come from?? did I have it in my user declarations?? NO!

> check_after, in seconds.
>
> good. keep that. don't fucking regress shit that aint broke. if you think I need to change user declarations and you have evidence fucking ask first

> nobodu is fucking using your broken code, we don't need nigrations. if you made clean git commits you could just git revert your broken stuff

## 2026-11-23: Characters who cross paths are interacting, so their groups merge

> seeing another character in another group is considered an interaction. the groups must be merged when characters cross paths. the GM should then decide who sees who first and narrate accordingly. characters that see other characters then get to choose if they want to respond, just like seeing any other event in the game

This settles the open question from 2026-11-22 (whether a moving party reaching hidden bandits, or
passing a neutral camp, merges): both merge, whoever sees whom. It is a rule for the GM, not a
hostile-ambush case.

## 2026-11-24: Time belongs to characters, so NPCs take turns of their own

> I would hope you have modelled time on characters, not players, then NPCs which are inherently Cs simly get all the same mechanics  the difference is that NPCs need an ordered inference rather than waiting for players to type a message to their player agents.  make sure we aren't storing time redundantly. the earliest time can generally be computed implicitly based on the next action finished or check times, like the earliest next wake-up-time. this could be implemented like a member function on a character object. no database time storage needed. then run inference in order of earliest time.

> that should be an action available in a response to an event. when the character needs to advance time it must use either wait or end_turn; do_nothing should continue the turn as a recovery in production but during testing would be a failure if it's their turn to advance time.

> "turn" is more combat phrasing. the classic phrase is "what would you like to do?" and the character's background should dictate what happens

> anything other than a move is an action. typically players move and attack. if a player really wants to pick something up mid combat then they trade their attack. same as every other RPG

> the point is to only allow moving and an action simultaneously for combat length turns. anything more than that you must choose between moving and acting and is intended for characters operating more independently like exploring a city, shopping, investigating whatever

> NPCs should themselves not blabber or speak too much. your testing environment should not necessarily invite speach either

Speech counting against the action is shelved (user, 2026-11-24). Agent finding, not said by the user:
the recovery for `do_nothing` when an NPC is asked what to do is built as the turn failing and the
NPC's ten seconds passing, which production survives and tests see as a failed turn; whether
"continue the turn" meant that or asking the NPC again is to be confirmed. An earlier agent's
`attempt` tool merged Look, Investigate, Open and gesture under a name that is not in the declarations.
User, 2026-11-26: "we need short tool text. if an enum-like switch between them is our only option then we
go with that." Four separate tools measured +329 characters for players and +770 (+21%) for NPCs, so it stays
one tool with kinds look, investigate, open and gesture. Renaming it `act` (user's suggestion) was measured on
the real model: the NPC-answers-a-question scenario passed 8 of 8 as `attempt` and 3 of 8 as `act` with the
same description text, the NPCs calling `act` with kind `speak`; the name stays `attempt`.

The player's agent and typed text (user, 2026-11-27): "it needs to know who typed what message and to expect that
occasionally the player can respond with unquoted text they intend to say and it's up to the player agent to interpret
whether the player is chatting to them (the player agent) or to another character in the scene". The scene wording in
`prompts.toml` now says this; measured in `plans/agent-tuning.md`. The user also said the scene should not describe what
a character sees: perception is the GM's narration.

Tool descriptions (user, 2026-11-27): "switch to using good descriptions that add to the tool call on a per-call basis,
following the logic of what the GM actually sees. does it know what a character position is already? does it know that
the position is not x/y/z but a text description? maybe 'replaces the text description that defines where a character
is' - long but precise and maybe helps the GM understand the above. maybe this isn't needed if it's said elsewhere."
This replaces an agent's rule of "keep only what the name and argument names do not say", which produced text such as
"Set where a character now is" that repeats the name (the user: "as bad as: x++; // increments x by one"). The test for
each description is what the model reading it already knows from the scene it is shown, and what the call needs that it
does not: what kind of value an argument is, what the call replaces, when it applies. The same user message found the
GM's tool text had grown with game time (about 4,100 characters on 11 November, about 6,600 on 27 November), which put
the GM's opening request at 4097 of 4096 tokens in one real-model run.

Progress of an interrupted activity (user, 2026-11-28): "the GM needs to be able to add a note to the location so this progress can be preserved. make sure this is commented in the code, or if it is not too hard we could add GM notes now". Note editing is the planned GM editing feature (plans/gm-editing.md), which is several checkpoints, so it is recorded there and in `Game::resolve_replaced_activity`, not built now.

Interruption by a busy character's own action (user, 2026-11-28, from the declarations): "the character just makes a tool call to do something else and the gm approves it and that becomes the new activity." Built so, with no new tool. Agent decisions, not said by the user: the time of the cut is the earliest wake-up of the other characters in the group, from the user's 2026-11-15 "the current time is loosely considered to be the player with the oldest ready time"; a short action cuts the activity and has no replacement; asking the GM and speech cut nothing.

Where a character's stats live (user, 2026-11-28): "why json and not database values, or is this not necessary? just saying you can change the code and refactor so it works smoothly and holistically things aren't set in stone, but do follow user declarations, the flow as given in AGENTS.md and our coding standards". Alternatives considered: database columns for the eight values; the typed `CharacterSheet` in the existing JSON `sheet` (what design.md says); a separate stats table. The sheet stayed JSON: the only writers are Rust code and the Storyteller's world-creation tools (the GM edits only GM notes, so nothing a model edits at play time can change a stat), nothing needs to query a stat relationally, `ready` is already read with `json_type`, and columns would split one sheet across two storage places and change scenario import and export, the Storyteller's NPC tool and the review pages. What changed is that each of HP, STR, DEX and WIL is a `current/max` text value, decoded and checked by `CharacterSheet`, so the declared "the current and maximum are recorded" holds and a malformed sheet fails when it is stored. The first form tried, an object with `current` and `max`, was about 190 characters (roughly 50 tokens, estimated from the characters) longer in the three-character Bread Thief scene than the text form, in a GM request that already has about 250 tokens to spare in Bread Thief.

Recovery is a fallback, not a way to pass (user, 2026-11-28, on a suite run that "recovers" from a context overflow): "\"recovers\" is a red flag. make things work the first time; not recover. any recovery is a production only fallback. tests fail if a recovery is needed, with the only exception of a test specifically validating recovery". So a real-model scenario that needs compaction to recover from a rejected request is a failure to fix by making the request fit; only scenarios whose purpose is to test compaction or capacity recovery may overflow.

Tools must not cost more context each time (user, 2026-11-28): "nah, you need to be able to add tools without bloated token usage audit what you did and figure it out", "it has to be done. we had a conversation about you adding bloat to gm text already and you listed how you'd fix it. my guess is you didn't fix it. you still need to. audit first". Audit of the GM's first request in Bread Thief, in the model's tokens (`gm_request_tokens_by_part`): 3,804 in all; the 17 tools 2,844 (75%); the system text 917 (role 213, scene packet 704); about 43 for the request and template. A tool with no arguments (`narrate_nothing`) costs 67; `approve_move` 260, `replace_activity` 206, `move_to_group` 205, `save` 204, `approve_speech` 199.

A save as part of approving (user, 2026-11-29, after an agent's prototype of a required `risk` argument on the approval tools): "oh i like that idea. \"risk\" is bad though. lets integrate \"save\" into approve though as a shorthand. maybe it could be useful to roll manually. maybe required_save. nearly self documenting". `user_declarations.md` (edited the same day) says approval "may be conditional on a Save".

Corrections to the first implementation (user, 2026-11-29). On a failed save: "it's an accept an a failure to perform the action", and "failing an action takes time". On its arguments: "save_modifier  should be a modifier that the GM applies to required_save. can you imagine if the GM added a modifier without the save?? the schema should be valid by construction/design. I think you confused that required in required save means the save is required to complete the action, not that the gm is required to add one".

## 2026-11-29: Climbing is the action; staying unnoticed is its own save

Asked whether a character who fails a save to climb in quietly stays outside or gets in and is
heard:

> the action is climb; save to climb. wtf
>
> however, maybe add a scenario for the player wanting to climb and not be noticed. then the GM should make a regular save call after the approve for the climb and if they fail THAT then it can narrate to the characters that heard them that they heard them

## 2026-11-29: The tool that carries the kinds is not an action of its own

On the wording "To speak to a character, use speak." and a description saying what the tool is
for attempting:

> lol really? this is needed or NPCs screw up?
>
> I remember saying "attempt" isn't a thing; it's a generic placeholder for a class of tools. then you go on to say this is to "attempt" something!? can it defer to the kind tools and not try to be its own thing?

## 2026-11-21: share components, do not inherit; the page updates incrementally

On how linear and GM chat histories share code:

> a common mistake is trying to build a tree of objects and use inheritance; inheritance is rarely the answer

> I don't actually care if a GM's history is composed on that, more that they share components and code that can be neatly shared. don't bend one object to satisfy two solutions. compose two objects out of appropriate common factored components. layer appropriately

On how the Developer Mode page changes while it is open:

> I want the webpage to behave dynamically, updating incrementally. no nonsense full refresh

On a design item an agent had added, which the user did not recognise:

> I have no idea what a cold deep link is; this is not a requirement I wrote.

On the page shown while the model loads (an agent had made a separate loading page):

> I never asked for a loading page. i expected to load the actual page and then have that page become ready when data arrives. a separate loading page at a different url is daft/idiotic. no website does that

On the Chats graph not updating itself (an agent said it did not):

> that is unacceptable. make sure the plan cannot end without this. how is this not implied?? everything in the web ui must update when there is new data

On the history view showing where its chat is in the graph (an agent had called it a "cold deep link"; the user's
wording for it, and the wish):

> "opening a chat's history from a URL, then making the graph scroll to where that chat is" this is a beautiful name. please communicate more like this from now on. "cold deep link" doesn't mean anything to me.

On the graph as first shown to the user (2026-11-22), after looking at it live:

> groups are all at the top. chats are at the bottom. how are there groups without chats? cant click on the groups. clicking on chats works but there's ZERO indication you can (no hover effects). it goes to a chat page but it's empty; makes no sense. there are colors but I don't see a connection.

> the split is backwards though (higher/newest index is on the top but bottom is obviously newest because that's the convention set by the main chat box

> why is it called "chats" when groups are shown there which are only GM related??

> the idea sounds useful and easy to add provided the underlying foundations are implemented well. if it's difficult to implement, it probably means the underlying features are implemented badly and need a refactor

On the GM history's junctions, the graph's colours and the agent list (2026-11-23), after looking at the graph and history live:

> this is a junction in the chat graph. it should be shown as such, clearly marking the boundary and the other paths. maybe with arrows and using the same theme/colors as the gm graph

> treat the barrier between chats as a barrier. give it an above section naming the chat, a below section naming the chat and an exiting or entering arrow in the middle: to the right or from the right, depending on split or merge and listing characters coming or going (clicking it takes you to the relevant split/merge boundary in the other chat. above the very first message of a chat you need to list the starting group members.

> how can I find which characters are in the chat? I'd expect to see who comes and goes in the actual chat view at the boundaries

> don't auto-scroll if the scroll isn't near the bottom. it's super frustrating

> it was the gm chat and the graph view that was auto scrolling; I expect everything does it

> hovering the arrow does nothing. why are you not applying visual hover rules to everything?

> you chop off the chat names with "..." but there's literally no way to see the rest, like hovering with title text

> please color the lines based on their groups and give all chats a generic grey in the graph. then you could remove the group lines on the left, which are taking up a lot of space when many exist at once

> how can "no characters" be an item???

> please remove game masters from the agents tab. this is the whole reason we have the GM graph; because listing groups as separate GMs can't work in any useful way

The 2026-11-22 remark above that a group's colour joins its dot and its container is superseded by the colour request of 2026-11-23.

On groups left with no characters (2026-11-23):

> groups without characters are invalid. they make no sense. a gm will never get requests; the groups is empty; I consider this state a bug. we must preserve history though. i.e. if a group has characters at some point we need to be able to see that in dev mode

> don't hide invalid objects in my codebase. not displaying something is not the answer

On the colour of the graph's lines (2026-11-23):

> use the color of the destination group after a split and the source group going into a merge. does this handle it consistently and intuitively?

On deleting groups and group notes (2026-11-24, replying to a check of what reads a retired group's row):

> groups shouldn't hold GM or storyteller notes

> so the group name is all that's really needed

> lets delay this idea of deleting groups until after I decide to drop group names. I expect that'll happen eventually. please update the plan

Agent note, not said by the user: this defers, and does not replace, the 2026-11-09 declaration that a replaced group is deleted; the code still retires the row (plans/gm-per-group.md, Open items).

## 2026-11-24: bounded GM graph scrolling and navigation

On discovering that later pages still rebuild accumulated history:

> continuous scrolling isn't constant time still

The user rejected a proposal that retained growing work and let columns shift
when more existing history was loaded, and instructed the reviewing agent to
correct the design. Agent interpretation: work per visible page must not grow
with the history already traversed, and showing a distant chat must not replay
intervening pages. `plans/gm-chat-graph-bounded-scrolling.md` records the derived
layout index and bounded browser window selected to meet those requirements.
Agent note, updated 2026-11-24: the earlier complete-layout rebuild on each
topology revision was superseded by the incremental-write recipe below; moving
growing work to a background task did not solve continuous additions.

On practical scale and selecting an established implementation as a reference:

> so one place to get architecture ideas. find something that can run in reasonable time. if it can display git it's presumably good. i.e. repositories can have hundreds of thousands of patches. if a tool freezes when loading or displaying that, then it's garbage and nobody would use it. do you need to keep looking?

> one difference to git is we are continuously adding nodes to our graph as chats

On adapting gitk's incremental mechanisms to an application that owns the data:

> please verify these are in fact incremental. we don't need an F5 and maybe not even an explicit refresh. the code that does the incremental updating may simply just happen. remember we control both writing and reading whereas gitk is a reader only. make sense?

> please work on updating the plan to correctly handle the DAG without scalability issues using the implementation handed to you as a reference

Agent design decision, not a user quote: use gitk's separation of incremental
topology changes and visible drawing, but do not copy its suffix invalidation
or shortened long edges. The plan specifies append-only positioned nodes and
routed edges in the chat's own transaction, plus indexed visible-edge reads.
This adaptation has a retained SQLite feasibility probe; the Rust/browser
implementation and its sustained-load verification remain pending.

## Chat graph: speed, width and testing (2026-11-27 to 2026-11-29)

> the main point is as always continuous scrolling and gm chat display needs to work and be fast, i.e. no scaling
> issues.

> testing must finish in 5 minutes

> like all of testing

> I prefer both average and maximum time thresholds. don't forget this runs on many machines and you can't have tests
> fail on absolute values. either you write benchmarks, not perf "tests", or you find some logic that holds true on
> any machine by being relative

> you might want some way to calculate relative perf outliers to stop future agents assuming all is good when numbers
> are bad because they don't know any better

> please try to make this happen without a pile of machinery/code. KISS. no bloat

Agent interpretation: timings are benchmarks that compare the average and the maximum with the smallest history of
the same run and flag large ratios; nothing fails on a time (coding_standards.md).

On being told that in a graph more than about 12 lanes wide, dots sat under the labels until scrolled to:

> the UI then needs to support quite a wide graph it sounds like

Agent design decision, not a user quote: while the graph shows, the side pane takes 60% of a wide screen, the labels
keep a fixed readable width, and opening or linking to a chat scrolls sideways until its dot is in view. Considered:
a divider the user drags (another control and its state), and narrower lanes (lines run together). The user has not
reviewed the 60%.

Updated 2026-11-30, replacing the 60% above. Asked whether they were happy with the side pane taking 60% of a wide
screen while the graph shows:

> not really; can we make it so the user can trivially drag to resize it?

Agent design decision, not a user quote: a handle on the pane's left edge, for every view, dragged by mouse or touch
(pointer events). Considered: CSS `resize` (its grip is only at a corner, and grows the pane the wrong way for one on
the right) and a splitter library (a dependency for about forty lines). The width lasts until the page is reloaded.
