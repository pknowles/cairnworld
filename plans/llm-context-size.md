# Model context size: find and justify what is in it

Status: parked by the user (2026-11-05): "stick to what the model was trained with for now and worry
about it later after we have implemented the rest of the project". Done: schema metadata removed from
every tool (-10% of each request), `split_group` and `approve_action` slimmed, the repeatable
measurement (`context_size_by_agent_and_part`), the chat template's rendering of the tools measured, and
a merged real-model scenario that calls every tool. Kept but off: two optional chat templates in
`templates/experimental/` (plain text, -31%, changed the player agent's choices) and the lean JSON
template, which `[models.dev-qwen35]` now uses (2026-11-28, below). Results and costs are in
experiments/0006-context-size.md. To resume: find which change in the text rendering (type names,
description position, parameter lines) altered the player agent's choices, one change at a time with no
description edits, using the real-request device scenarios and `CAIRNWORLD_CHAT_TEMPLATE`; then the scene
packet. Every tool stays visible to the agent that can call it, so it can plan ahead (user, 2026-10-29);
reduce definition overhead without restricting tool visibility.

## Goal

Know what every part of the context each agent is sent costs, and whether each
part earns its place. The model has a fixed context of 4096 tokens in the
real-model tests, and prompt_standards.md says every addition has a cost. This
plan finds the waste; it does not choose the remedy yet, but we need figure one
out. Brainstorm with the user before implementing anything.

Every tool available to an agent's role remains in its context on every request.
Do not hide tools by action, require tool discovery, or load definitions only on
demand to save context. Existing role/permission boundaries remain authoritative.

The planned [shared subnotes](gm-editing.md) store situation facts once and link
them to relevant objects. They are not implemented lookup capabilities to rely
on during current reductions. When available, measure discovery and full reads
through captured game requests, deduplicate by subnote identity, and verify decisions
that depend on the facts. Loading fewer bodies is useful only if the agent can
still obtain the information it needs; matching tool names alone is insufficient.

Follow the [AGENTS.md checklist](../AGENTS.md#post-feature-and-pre-commit-checklist),
[coding standards](../coding_standards.md) and
[prompt standards](../prompt_standards.md). Any change to what a model receives
is model-facing: replay the captured requests on the real model before and after
and keep a change only if the measured behaviour does not get worse.

## Measurements so far

One GM request after approving a spoken line, as rendered for the model
(`experiments/0004-gm-narration-validity.md` has the captures): 12,380 characters.

| Part | Characters | Share |
|---|---|---|
| Tool definitions (nine tools) | 7,344 | 59% |
| Scene packet | 2,907 | 23% |
| Standard tool-calling text from the chat template | 817 | 7% |
| GM role | 374 | 3% |
| Everything else (the action request, the tool call and result) | about 850 | 7% |

Per tool, characters in total / of which description text: `split_group` 1,805 /
881, `approve_action` 1,105 / 479, `merge_groups` 858 / 361,
`intervention_check` 799 / 318, `narrate_actor_and_others` 768 / 223,
`reject_action` 567 / 158, `narrate_group` 588 / 141, `narrate_characters` 564 /
113, `narrate_nothing` 273 / 96. Description text is under 40% of the tool block.

GM requests late in a real-model run reached 3,500 to 3,700 input tokens against
the 4,096 limit. The player agent's and NPCs' contexts have not been measured.

2026-11-27: the GM has 16 tools, 8,398 characters of definitions (9,365 before the move-check
fields were made optional and the repeated group rules removed). Its request in one real-model
run needed 4,097 tokens after the GM's own first narration, so the opening scene overflowed and
compaction summarised the pending request away (the declared halving keeps no raw messages as
its last step); the largest request in the passing runs was 3,729 and 3,754 tokens. The unit
test `the_gm_tools_stay_within_their_share_of_the_context` fails above 8,500 characters.

2026-11-28: Save made it 17 GM tools and 9,090 characters (about 700 for Save; measured on the
real model, the first GM request is 3,744 tokens with it and 3,540 without, so 204), the budget in
the unit test is now 9,100. Stat text written `5/12` rather than
as an object costs about 12 tokens more than plain numbers in the Bread Thief scene. The hut
scene's first GM request was 3,808 tokens with stats as objects and the first Save text, and 3,721
with the string form and the trimmed text. In Bread Thief the GM's first request is 3,836 to 3,842 tokens, after
one tool round 3,931 to 3,993, and a second round or a rejected call goes over 4,096: in 3 of 6
runs the turn hit "needs 4097 tokens" and compaction, which now never summarises the pending
request, ended the turn with an error since nothing else could be dropped. The Bread Thief GM turn
does not fit the context.

2026-11-28 audit (user: "you need to be able to add tools without bloated token usage"), the GM's
first request in Bread Thief in the model's tokens (`gm_request_tokens_by_part`, a real-model suite
scenario that fails above 3,400): with Qwen's own template 3,804, with the lean template 3,316 (the
template is now configured for the dev model, `templates/qwen35-lean-tools.jinja`; the whole suite
passed with it, 324 s, and no scenario overflowed). Of the 3,316: the 17 tools 2,356, the role 213,
the scene packet 704 (location notes 225 and characters 350 are scenario text), the request and
template glue about 43. Of the tools, written text is 922 (argument text 539, descriptions 383) and
structure is 1,434, about 84 per tool: a tool with no arguments is 43 and each argument costs about
14 for its name, type and punctuation before any text. Trimming wording cannot make room for the
roughly eleven more GM tools the declarations list (SpawnItem, SpawnNPC, TakeDamage, RecoverDamage,
MoraleCheck, AddFatigue and RemoveFatigue, GroupTravel, UpdateStoryteller, note edits): at the
current 130 tokens each they need about 1,400 tokens against 780 free. The 4,096 context is the
8 GB test card's (settings `for_device_test`); the product default is 16,384.

## Problems to investigate

- How much of each tool definition is generated metadata rather than written
  text: the schema URL, the title, `additionalProperties`, `strict`, and an
  `int64` format on every id. About 940 characters across nine tools. Which of
  these the model or the constrained argument generation actually needs is not
  known.
- Whether every description sentence is needed. `split_group` is 881 characters
  of description for a rarely used tool. Several narrate tools repeat that they
  end the turn, which the role also says.
- Whether tools that overlap (`approve_action` and `reject_action`;
  `split_group` and `merge_groups`) cost more as separate definitions than the
  clarity they give the model.
- Whether the scene packet's contents are all used by the GM. It carries every
  NPC's full background, motive, ambition and private notes, the item list and
  each player's sheet on every request, including requests where none of it is
  relevant. Some notes contain dialogue written as if spoken
  ("Mara says: ..."), which the GM role says not to put in a character's mouth.
- How many times the same workflow instruction is stated. "End your turn with a
  narrate tool" now appears in the role, the action request and every approval
  result; whether each repetition changes behaviour has only been measured for
  the speech wording.
- How the history the GM keeps across many actions grows, and what it costs
  before compaction applies. Late-run requests are close to the limit.
- Whether player-agent and NPC contexts carry the same kind of overhead. Not
  measured.
- Whether the chat template's standard tool-calling text can be changed, and at
  what risk to tool-call reliability.
- Whether compaction can reuse the agent's KV cache (user idea, see
  user_exerpts.md 2026-11-04). The summary request is the agent's own chat with
  the last messages set aside and a summary request appended. If it kept the
  agent's normal leading content (role, context, tool definitions, history) and
  only added the request at the end, a prefix cache could skip re-reading all of
  it. Today the backend disables prefix caching (`with_prefix_cache_n(None)`) and
  the summary request omits tools and context. Measure first: how often
  compaction runs, what the summary request costs in time, and whether turning
  prefix caching on is safe with the fixed KV capacity and paged attention.
  The summary request keeps the agent's role text but not its tools or context.
  Measured on the real model: given the Questioner's tools, the summary request
  is answered with a tool call instead of a summary, so reusing the agent's whole
  leading content would first need a way to get text back. The 17 Storyteller
  tools are about 2,000 tokens (8,000 characters, of which only ~2,300 are
  hand-written text; the rest is schema structure), which does not fit the
  4096-token device-test context once a response of many tool calls lands; the
  product default is 16384. Merging each create/update pair would roughly halve
  the schema.

## Verification

- Captured requests retain the agent role's full tool set after context reductions.
- A repeatable measurement of the size of each agent's request by part, taken from
  the requests the real chat path produces, so a change can be seen in numbers.
- Replays of the captured failing requests (the speech turn, the opening, a take,
  split and merge) on the real model, a fixed number of samples before and after,
  with the same pass criteria as the device suite: no invalid output.
- The device suite still passes within the five-minute budget.
