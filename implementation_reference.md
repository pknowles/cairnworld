# Implementation Reference

Index of what exists, mapped to design.md sections. Plans describe remaining
work; their completion claims do not override the source.

Cargo's package lint table denies warnings and forbids unsafe code for every
application target, including build.rs and tests. `scripts/check-quality.sh` and `scripts/run-tests.sh` (the whole suite, keeping its databases and logs)
checks formatting and server/WASM Clippy; dependency lints remain upstream-owned.

`cargo xtask quality` (the detached `xtask/` crate, run by `scripts/check-quality.sh`)
checks module boundaries (archaven rules in `xtask/src/main.rs`), duplicated lines (jscpd-rs, at
most 5%) and function complexity (big-code-analysis, at most 15) over `src` and `scripts`, with
reports in `target/quality`
([design](design.md#code-quality-boundaries)).
`.githooks/pre-commit` (optional; `git config core.hooksPath .githooks`) runs `cargo fmt --check` and `cargo xtask quality`.

## Current alignment boundary

Developer Mode implements recording, reconstruction and inspection with bounded
history ranges ([design](design.md#persistence-and-recording)). The following
constraints are enforced by the implementation:

- **Fixed:** `game/arbitration.rs`'s `Game::arbitrate` no longer mirrors durable resolution in a
  per-turn `Arc<Mutex<bool>>`. `Store::resolve_pending_action` is the sole
  authority: it returns a `ResolvedAction { id, approved, result_content_id }`
  whether newly applied or already resolved, never erroring on a conflicting
  decision. `approve_action`/`reject_action` compare their requested decision
  against the returned one - a match reports the recorded result, a mismatch
  becomes an ordinary `ToolOutcome::Rejected` naming the existing resolution,
  never a generic error, and never replaces the original result. The
  already-resolved lookup no longer re-derives `tool`/`args`/`character_id`
  through a six-table join (design.md's Chat schema: the caller never needed
  those fields, only the decision and result reference) - it reads
  `action.approved`/`result_content_id` directly. `resolve_tool_call_tx`
  (only needed by the old re-derivation) is removed.
- **Fixed:** the real-browser suite's fixture no longer recreates a parent
  tool_execution row per live-inference step. `web.rs`'s browser-only setup
  records and completes the one real tool-bearing parent call
  (`roll_hit_protection`'s `hp-roll`) once and exposes its
  `parent_tool_execution_id` directly in the fixture JSON; `start_live_inference`
  nests every synthetic child agent turn under that same already-recorded
  call instead of fabricating a fresh `tool_execution` row per JS request,
  which collided on `(inference_id, ordinal)` the moment the same parent was
  reused across steps (`check_developer_mode.cjs` calls it 5 times).
  `scripts/check_developer_mode.cjs` passes `fixture.parent_tool_execution_id`
  accordingly. `npm run test:hydration` passes in full, no assertions skipped.
- **Fixed:** `finish_chat_inference` no longer reads its own just-written
  output back and writes a second, distinct `recorded_content` row for the
  reply's assistant message. It calls `insert_message_with_content` directly
  with the existing `output` id (the same primitive narration delivery
  already used), so the inference's `output` column and its own message's
  `content` column are the same row - verified by
  `a_settled_reply_shares_its_content_row_with_the_inference_output`, which
  also confirms two independently produced equal-text replies still get
  distinct rows (no accidental interning). Separately, `resolve_raw_history_entry`
  now selects `inference.id` (not the enclosing `history_entry.id`, a
  different primary key) for a `FailedInference` row, and `ui.rs` renders it
  as a clickable link to that inference's view, matching the existing pattern
  for a summary's source-inference link.
- `store::history::AgentChat` carries validated ownership through turns,
  agent turns, deferred compaction and replay. A browser-selected chat is checked
  against its world by `chat_in_world` (`store/chat_history.rs`); stored jobs decode ownership from their history chat.
  The connection-based `chat_for_agent` query also works inside transactions.
  `reach()` supplies the shared bounded traversal.

D (interaction groups and their heads) and E (raw fields/evidence, including the
product-path verification against real model boundary captures) are complete.
F's navigation is in progress: the query-string `InspectSelection` adapter
(pushState/popstate, no history entries on back/forward) and the Close/reopen
fix are done - Close collapses the pane to a thin, always-visible strip on the
edge (never removed from the DOM, no separate reopen control elsewhere);
clicking the strip expands back to the last selection. Exact node
highlighting/history-position links, cursor-driven history and object paging,
and object search are done. At widths below `sm`, Chat and Inspect tabs use
CSS visibility to show one pane without unmounting either; an inspect
selection activates Inspect, and a tab switch preserves the chat draft and
its sole WebSocket. Planned behavior beyond that is not implied to exist here.

## Inference layer (design.md: Inference layer)

- `src/llm.rs` - the `Backend` trait, `Request`/`Response`/`Message`/
  `MessageContent`/`ToolDefinition`/`Sampling`/`Content`/`Usage` types. `Role`
  is `System` (position-0 directive only), `User`, `Assistant`, `Tool`, and
  `Narration` for a GM narration carried in a player agent's history; the
  backend maps `Narration` to a user-role message that names the GM.
- `src/mistralrs_backend.rs` - `MistralRsBackend`, the mistral.rs
  implementation of `Backend`. Loads a GGUF model via `GgufModelBuilder`
  (`cuda` feature). A configured `source_model` supplies the original model's
  configuration, tokenizer, and template when a native GGUF architecture such
  as Qwen3.5 does not carry sufficient metadata itself. `complete` drives
  `on_token` from
  `Model::stream_chat_request`'s `Chunk`s and assembles the final
  response. It logs model loading and inference lifecycle (request submitted,
  first stream chunk, completion or exact stream/model failure) with elapsed
  time and non-sensitive request counts, so a hung or failed model boundary is
  visible immediately.
  `Response`/`Usage` from the accumulated chunks - `stream_chat_request`
  never emits a terminal `Response::Done` (that variant is only sent on the
  non-streaming `send_chat_request` path), so there is nothing to read back.
  Sampling starts from `SamplingParams::neutral()`, not the crate's default
  `deterministic()` (which forces greedy `top_k = 1` independent of
  temperature), then applies the request's `temperature` and any of `top_p`,
  `top_k`, `min_p`, `presence_penalty` that are set, and `seed` (tests only; it needs the
  fork's request-seed commit). Truncation matters: a
  small model sampled from its full distribution at a normal temperature
  produces incoherent text and, with tools present, spurious tool calls. It
  maps native structured tool calls and reasoning deltas to the shared types,
  and applies the recorded `enable_thinking` setting. Tools
  are sent with `strict`, constraining generation to the argument schema.
- `src/tools.rs` - relationship-local tools distinguish a model-correctable
  rejected call (malformed or unavailable name, returned durably to the
  calling agent) from an actual execution failure, which propagates with its
  complete error context. It also rejects a model-facing tool schema unless it
  is an object with an explicit `properties` map; no-argument tools use `{}`.
  The agent loop does not run the last call of a reply that used its whole
  output allowance (`usage.output_tokens` at `max_output_tokens`): the call is
  incomplete, and its result says the reply reached its length limit.
- `third_party/mistral.rs` - submodule of https://github.com/pknowles/mistral.rs,
  depended on by path. It carries fixes for Qwen assistant tool-call rendering,
  a Qwen tool grammar with arbitrary parameters, structured paged-KV capacity
  rejections, and passing a stored tool call's `arguments` to the chat template
  as a decoded object (the HF convention; Qwen3.5's template iterates it as
  key/value pairs). Cairnworld's own schemas always explicitly declare their
  properties. Its upstream base provides native GGUF loading for supported
  architectures, including Qwen3.5, and CUDA 13.4 bindings. The Windows CUDA
  implementation enables the same paged-attention kernels, selects ARM64 import
  libraries, and uses explicit 64-bit cache indices and rotary stream handles.
  Dtype capability checks query the selected CUDA devices directly instead of
  parsing `nvidia-smi` output for unrelated devices.
  Numerical tests cover grouped-query attention at head dimensions 64/128/256,
  CUDA-graph replay, scale-update boundaries, and rotary position paths.
  `PromptObserver` supplies the normal generation prompt, token IDs, and retained
  `ChatTemplateFormat` before generation; an observer error aborts the request.
  The retained format preserves its clock, content transformations, and
  tokenizer-specific tool-output escaping for exact reconstruction. Application
  persistence remains in Cairnworld. Build prerequisites are in `README.md`.
  Clone with
  `--recurse-submodules`, or run `git submodule update --init` in an existing
  checkout.
- `templates/hermes-tools.jinja` - the Hermes 3 GGUF ships a bare ChatML
  template that silently drops tool definitions, so its tool surface is unusable
  without it. `[models.hermes]` supplies it automatically. It renders a stored
  tool call's object `arguments` with `| tojson`, matching the other templates.
- `templates/experimental/qwen35-text-tools.jinja` - EXPERIMENTAL, off by default: tools as plain-text
  signatures (-31% of the GM's tool tokens) but the player agent chose worse. Chosen like the lean one.
- `templates/experimental/qwen35-lean-tools.jinja` - EXPERIMENTAL, off by default. Qwen3.5's own
  template, copied whole (the setting takes a whole file), with only the tool loop changed: each
  tool is one JSON object of name, description, parameters and required (plus `$defs`), without
  the OpenAI wrapper, `type: object` or `additionalProperties`. Used only when chosen with
  a `--chat-template` flag (`serve`, chat and replay) or `CAIRNWORLD_CHAT_TEMPLATE` for the device
  tests. It cuts the tool block 8 to 13% (experiments/0006-context-size.md). Remove it by deleting
  the folder.
- `src/context.rs` - the only model-call boundary. It assembles a request from
  stored static prompt text and persisted agent messages, records the bounded
  input prompt parts before execution, then completes that same inference ID with
  either output or the full failure. The completion carries its `chat_turn_id`
  so every message, deferred compaction and capacity recovery it produces links
  back to the same triggering event. Its prompt parts identify the inference record so a
  compaction result can refer to the exact request that produced it. A
  structured fixed-KV rejection is recovered here by persisting and waiting for
  a compaction job before retrying the same prompt parts. The retry must report fewer
  required tokens. CUDA out-of-memory remains an ordinary model error because
  it does not establish that compaction can reduce the failed allocation.
- `src/agent.rs` - resolves one recorded chat turn: persists each assistant
  response, runs calls from the agent turn-local tool list, persists their
  results, and repeats until its final non-tool completion. A final reply and any due compaction
  job are committed together. `complete_with_call_context` explicitly finishes
  its agent turn on success/error. Its Agent turnGuard Drop only debug-asserts
  that finish was called; it does not persist cleanup on cancellation.
  `CallContext.parent_tool_execution_id` records the exact call causing nesting.
  `create_tool_executions` inserts the batch as `unexecuted`; `begin_tool_execution`
  marks each call `running`, so a call that never began is provably unexecuted.
  A failure aborts the turn, but `Store::close_failed_tool_calls` first gives
  every unanswered call a result: "Tool failed: <error>" for the failing call,
  "Not executed" for the rest. `src/store/interruption.rs` also holds startup
  cleanup (`close_interrupted_turns`, from `InferenceScheduler::resume`), one
  idempotent transaction: a begun call reports the outcome its `action` row
  proves (e.g. a roll), else "effects may already have been applied"; unbegun
  calls are "Not executed"; pending actions are rejected, as `finish_chat_turn`
  with an error also does. Players see a failed chat turn's `chat_turn.error` as a
  `Role::System` entry in `Store::player_chat_after` (a notice in the browser),
  ordered at `chat_turn.error_position`, the last history entry id when it failed
  (migration 0015), for failures descending from a trigger in their own or current interaction group's GM
  history. A failed turn broadcasts `ChatChange::Failed` to every tab; the live
  path (`send_chat_failure`) sends the error only to a tab whose cursor already
  passed its trigger, and the requester's handler skips its own error event when
  the error carries `FailedTurn` and is stored. A tab that rendered before the
  failure and connects after it can still miss the error until it reloads.
  `resolve_pending_action` returns an `ActionOutcome` (Applied, Rejected, or
  Failed: approved but not applicable, e.g. a missing item, recorded unapproved
  with a `failed: ` result). `approve_action` reports it to the GM; the acting
  player's call receives a Failed reason in place of its usual result and the
  turn continues. System errors still propagate and fail the turn.
- `src/inference.rs` - admits foreground work ahead of deferred compaction,
  capped by `max_concurrent_inferences`; mistral.rs batches admitted chat turns.
  At execution-host startup it marks unfinished inferences interrupted, without
  inventing usage or duration, then resumes pending jobs and keeps same-agent
  history ordered. Opening a database for replay does not interrupt live work.
  `InferenceScheduler`'s admission-tracking state (`deferred_chats`,
  `wait_for_chat`, `admit_deferred`) is keyed by chat_id. The `Backend`
  trait's `before_agent`/`after_agent` take an explicit `chat_id:
  Option<i64>`, `None` for every non-GM agent kind.
- `src/compaction.rs` - resolves a persisted compaction job as ordinary
  recorded summarisation, preserving `keep_raw_messages` newest raw rows; a job
  queued by a fixed-KV rejection halves that (down to none, with a warning
  logged) when the raw rows alone overflowed. The cut never leaves a tool
  result without its call: results at the start of the raw rows are summarised
  with the call (`Store::raw_split_for_chat`), and never covers the input of the inference
  being made, which is not history (`Store::history_end_for_chat`). `pending_compaction.reason`
  marks a capacity recovery, whose `cause_inference_id` is the rejected inference
  (`context::RejectedInference`), shown as a link on the compaction entry. The compaction inference and summary carry the job's `chat_turn_id`, so
  a summary links back to the reply that queued it. The input
  is the system text and per-request context of the inference that made the job due
  (`Store::standing_prompt_parts`; not its tools, since the summary must be text; none for a
  merge-time job), then the previous summary and that raw range, closed by the compaction
  instruction as a user-role message. If that request is rejected for capacity,
  it retains one more raw row and tries the real summary request again. If no
  older row remains on a threshold pass, it retires the no-op job; if recovering
  capacity, it fails. It never predicts token use or retries unchanged history.
  `run()` passes the job's own `chat_id` into `start_agent_turn`.
  `summary_prompt_parts`, `Store::latest_summary_for_chat` and
  `Store::raw_split_for_chat` take that same explicit chat_id; the
  agent_id-keyed `pending_compaction`/`latest_summary` remain only as thin
  test wrappers over `chat_for_agent`. The enqueue in
  `Store::finish_chat_inference` carries `ON CONFLICT(chat_id) DO NOTHING`,
  matching `enqueue_capacity_compaction`.
- `src/tools.rs` - the ordinary agent turn-local lookup used to derive
  `ToolDefinition`s and run the matching Rust callback. Each callback receives
  a `ToolCallContext` with the arguments and the already-created
  `tool_execution_id` for this exact call (not a raw inference id/call-id
  pair) - the model call's own id/name/arguments resolve back to the
  producing inference's output when needed (design.md: "Its model call
  ID/name/arguments resolve from the original output"), never duplicated
  onto the callback context. Game tools are added only with their related
  authenticated game state, never to the sandbox REPL.

## Persistence and recording (design.md: Persistence and recording)

- Fixed-shape application queries in `src/store.rs` and `src/store/` use SQLx
  checked macros and committed `.sqlx` metadata, including recording, history
  reconstruction and Developer Mode inspection. JSON encoding and semantic
  validation remain at the existing boundaries. `.cargo/config.toml` defaults builds
  to offline checking; `scripts/check-quality.sh` and `scripts/run-tests.sh` (the whole suite, then removing the kept test databases) validates metadata against
  migrations in `target/sqlx-schema.sqlite` (set up by SQLx CLI 0.8.6): `check-quality.sh`'s one Clippy compile runs
  online, writes the metadata and compares it with `.sqlx`.
  JSON summary extraction retains runtime type checking (`content?: _`) and
  rejects missing text before constructing a Summary.
  `export_item_types` binds the world ID while its private callers select the
  `item_type` or `spell_type` table; both dynamic forms are exercised by export tests.
  The variable-length chat-ownership query uses bound `QueryBuilder` values;
  reconstruction tests exercise empty, shared and foreign chat references.
- `src/store.rs` and `migrations/` - SQLite store, WAL mode,
  identity-only sandbox worlds and chat-history agents; OAuth email identities
  with non-unique display names; durable world-owner, membership,
  character-owned player-agent, NPC-agent, and interaction group relationships;
  world/character/location/connection/item/item-type/spell-type data with
  separate GM and Storyteller JSON notes. Blank player characters are named
  `AdventurerN` from their globally unique `charN` suffix. `"interaction group"(id, world_id, name,
  location_id, chat_id, gm_notes, storyteller_notes,
  retired_at)` points at its current chat, whose agent is its GM, and
  `chat.interaction_group_id` names the interaction group each of its chats belongs to, so a GM agent is one whose chat has an interaction group (migrations 0024, 0025); `character_interaction_group`
  replaces the removed `character_location` - every active character has
  exactly one interaction group. An interaction group has a name, a location and members and no description (migration 0019). A
  interaction group's fresh scene packet has one `characters` list: every character
  in it, however controlled, with the same fields (position text, sheet, GM notes and what it
  carries, from the one `Store::character_items` that also fills a player's and
  an NPC's own scene); and its role prompt tells the
  GM to narrate to the characters as an interaction group; an arbitration request
  names the acting character. `install_scenario` creates the entire initial
  relationship graph - including every scenario-declared
  interaction group with its GM agent and chat - in one transaction, and `export_scenario` exports
  only reusable scenario data, never a player's history or membership. The
  active-character lookup verifies the account, membership, world, and
  requested character together before any play access. `player_location_id`
  and `player_sheet` resolve location and sheet through that character
  relationship, and `Store::interaction_group_chat` gives the character's interaction group's GM chat
  (an `AgentChat`). `pending_action.gm_agent_id`/`gm_chat_id` record the acting
  character's resolved interaction group GM identity at submission time, used unchanged
  through arbitration and resolution. Store::open applies the forward migrations in `migrations/` through SQLx.

- Ordered raw history (design.md: Chat schema; plan slice B). Every chat agent
  (player, NPC, Storyteller) owns one `chat` at construction
  (`Store::create_agent`'s single choke point, and `install_scenario`'s direct
  NPC/player-agent inserts, all through the shared `create_agent_history`
  helper) plus one `agent_history` row naming its current writable chat;
  `chat.agent_id` is unique, so every agent has one chat. An interaction group's GM
  agent is made the same way (`Store::new_gm_chat`), and `chat_source` links
  chats across agents of one world (a trigger rejects another world). `AgentChat` proves the selected world, agent and chat once;
  `agent::Turn`/`context::prompt_parts`/`store::live_prompt_parts` carry that proof,
  so a GM call cannot fall back to an unrelated agent-history chat.
  `Store::agent_chat`, `interaction_group_chat` and `chat` resolve ownership
  from durable relationships.
  `history_entry(chat_id, position, kind)` is the
  one ordered index every message, inference start, and summary activation
  appends to (`src/store/history.rs`'s `allocate_position`/
  `append_history_entry`, using `UPDATE chat SET next_position =
  next_position + 1 ... RETURNING` in the same transaction as the row it
  backs). `message.id` is its own history_entry id;
  `inference.history_entry_id` and `summary.history_entry_id` are separate
  unique columns, since an inference's start and completion are the same row
  while a summary's activation is a distinct entry from the message range it
  covers (`summary.covered_ranges`, JSON `[{chat_id, first_position,
  last_position}, ...]`). `chat_source(chat_id, ordinal, source_chat_id,
  through_position)` is the bounded source list `split_group`/`move_to_group` populate
  (`Store::close_chat`/`open_chat`, `spawn_interaction_group_chat`): an interaction group whose characters change has its chat closed at once
  and, once all of the reply's calls are applied (`Continuations`, `finish_membership_changes`), gets a new chat continuing it (each chat is a new GM agent's), plus the source's chat when characters join; an interaction group left with no characters is retired and gets none; a new
  interaction group's chat continues the source's. A chat records its interaction group's name (`chat.interaction_group_name`) and its characters as IDs
  (`chat_participant`, migration 0027) when it stops being the interaction group's current chat, for the history
  labels; `Store::live_prompt_parts_for` cuts a merged history to the chats the asking character (by ID) was in,
  for a GM answering their ask; each chat is labelled `GM history for <its characters' names>:`. A trigger makes both
  chats share one world, and `CHECK (source_chat_id < chat_id)` makes cycles
  unrepresentable, so readers never check either. When a reply's grouping calls apply, the chats they make continue the reply's chat through its last
  entry, after the calls' results (`apply_membership_changes`). `Store::request_for_prompt_parts` accepts
  only message ranges and summaries of the agent's own chat or one it continues
  (`own_and_continued_chats`).
  `reach(AgentChat, cut)` traverses bounded sources with one recursive query,
  taking the furthest cut for each reached chat. Source IDs precede child IDs,
  so ordering by chat ID gives ancestor-first traversal without a visited set.
  `history_live_prompt_parts(AgentChat)` instead selects each reached chat's
  newest summary within its cut, then only messages outside that summary's
  covered range on that chat. Each merged source contributes its own summary
  and uncovered messages; summary activation positions do not stand in for coverage.
  `Store::live_prompt_parts(AgentChat)` delegates to this shared selector.
  `raw_split_for_chat` and the compaction operations use the same chat
  position space. Pending compaction is keyed by chat, including each GM head.
  `check_message_range_ownership(agent_id, prompt_parts)` validates all referenced
  chats with one parameterized QueryBuilder query before assembling a request.
- `Store::finish_chat_inference` and `finish_summary_inference` are the two
  single-transaction completion operations design.md's Chat schema
  describes (`finish_inference` stays the plain outcome-only op, used only by
  detached replay/`cairnworld replay`). `finish_chat_inference` completes the
  inference row and appends its assistant message using the same recorded-content
  reference. Tool results instead go through
  `complete_tool_result`. It enqueues compaction only when the
  outcome settled with `Content::Text` and its exact next-context size
  (input+output, no re-tokenizing) reaches the caller's `CompactionPolicy`.
  `finish_summary_inference` completes the inference row and, only on
  success, writes the summary activation and retires the
  `pending_compaction` job atomically; a capacity-rejected attempt still
  records its failed inference in full but leaves the job untouched so
  `compaction::run`'s retry loop can resubmit smaller prompt parts. `context.rs`'s
  `run_prompt_parts` is the shared "assemble, start, execute" step under both;
  `complete_prompt_parts`/`complete_summary_prompt_parts` are its two finishing wrappers,
  and `RunOutcome.result` keeps the original `anyhow::Error` (not a
  re-wrapped string) so a caller can still `downcast_ref::<ContextCapacityExceeded>`
  through it.
- `resolve_raw_history_entry` resolves each history entry's payload for `store/chat_history.rs`'s pages
  (message, summary activation, or an inference that is not in the chat). A failed inference resolves its own
  real `inference.id` (not the `history_entry.id` primary key its row shares) as the ID a browser
  inference-view link must name.
  The chat graph (design.md "Developer navigation"). Positions are fixed on the server when a chat is made:
  `attach_chat` calls `Store::position_chat` (`store/graph_layout.rs`) in the writer's transaction, which gives each GM
  chat the next row of its world and a column, and each source edge a rail, by `chat_graph_geometry::place` (the
  rule), into `graph_node`, `graph_column`, `graph_edge` and the R*Tree `graph_edge_span` (migration 0043). Nothing
  placed is ever moved. A chat whose every rail is its source's own column (nearly every chat) is placed by `place_in_own_columns`, which reads only those columns by key, so its cost does not grow with the columns an old fan left behind; any other chat reads every column and uses `place` (`a_straight_continuation_costs_the_same_after_a_wide_history_as_after_a_narrow_one`; a randomized test checks the two rules agree). `Store::open` runs `backfill_graph_layout` for chats made earlier: batches of 5,000 chats go through the same `place_chats` as a new chat (a batch of one), which keeps each world's columns in memory and writes one insert per table per batch.
  `Store::chat_graph_window(viewer_id, world_id, request, limit)` (`store/graph_window.rs`, route
  `GET /world/{id}/inspect/chats?around=|from=&limit=`) reads, in one transaction on one connection, consecutive rows
  with their labels (`participants_by_chat`, `store/participants.rs`: closed chats count their recorded
  `chat_participant` characters, current chats their group's) and every edge crossing them (through the spatial
  index, ends in the window or not) as `ChatGraphWindow`; a request around a chat that is not in the graph is
  answered with the newest rows and `missing_chat`. `ui/chat_graph.rs`'s `ChatGraphView` (the pane's `Chats`
  selection, `?inspect=chats`; the pane only marks it, as for the agent list) holds a window of rows sized by the height
  of its view (`window_rows`: two pages more than are visible or twice as many, at most 1,000) in a
  `chat_graph_state::ChatGraphState` (plain data: the one request on its way, which `finish` takes only if it is that
  request, and `older_ask`, `newer_ask` and `refresh_ask`, each a window with a page more at one end, dropping rows at
  the other) and draws it with `chat_graph_geometry::Drawing`: every chat's dot and every edge's straight pieces
  (`strokes`, in the world's own coordinates, so a piece is the same in every window) as keyed SVG layers (vertical
  lines, horizontal lines over background halos, junction ports, dots) beside keyed labels. The graph opens at the
  newest chats, or around the chat of `?inspect=chats&chat=` (the GM history's "Show in graph") in one request however
  far back it is; the top and bottom sentinels (`ui/sentinel.rs`) read a window with a page more; a change of game data
  (`refresh_when_changed`) reads the window again, and `ui/refresh.rs`'s `anchored`/`keeping_view` keep what is on
  screen where it was; an update that lands before the scroll that follows opening has run only sets the data
  (`Graph.opening`), and a linked chat that is not in the graph is said by the view (`Graph.missing`) until the link
  changes. Group colours are `chat_graph_state::edge_group` and `group_color`; chat dots are one grey.
  Scalability is shown by counting: `reading_and_writing_the_graph_cost_the_same_in_a_short_history_and_a_long_one`
  (SQLite instructions through sqlx's progress handler), `what_the_page_reads_and_draws_for_each_use_does_not_depend_on_the_length_of_the_history`
  (requests, chats and edges received, rows created and removed) and `scripts/check_chat_graph_window.cjs`
  (a 400-chat world: the window never passes its size, resizing, replies that arrive after the reader has scrolled
  away, Back and Forward, a link makes one request, dots are where the server placed
  them) and `scripts/check_chat_graph_live.cjs` (a chat made after the first read and before the socket listens, while
  the socket is down, and while a window request is on its way appears without a reload; a resync reads in place; `scripts/check_chat_graph_window.cjs` also holds a read made for a reader at the bottom while they scroll up: `Graph::take` drops that reply and reads again, so the rows they are reading stay). The pane saves the graph's reading position (`GraphAnchor`: first chat on screen and its pixel offset, from `refresh::reading_position` on the pane's `scrollend`) in the history entry's state beside the scroll offset, written as the reader scrolls (`save_reading_position`, so leaving by browser Back keeps it) and when the pane leaves the entry; Back reads it from the popstate (`Inspector` `restore_anchor`) and `ChatGraphView` opens the window around that chat and puts it back at its offset (`How::Open { offset }`), while the URL's chat stays the highlighted one. A reply's agent names and its failure or success are applied with its view, after the stale check (`ViewRequest::read`), a turn open when an inference starts is read again by the in-flight guard (`refetch_when_idle`, so a new agent is named while it runs), and a change to no selection invalidates replies on their way as a change to another does (`scripts/check_inspector_races.cjs`). The "Loading chats" line always takes its height, so its coming and going moves nothing. A check that waits for requests to end releases the ones a navigation abandons (`browser_check.cjs` `releaseOnNavigation`) and fails after 20 s naming a request that never ends. `scripts/check_chat_graph.cjs` checks the drawing of the fixture's split against the real route and saves
  `target/tmp/chat-graph.png`. The view fills the pane below its controls and has the graph's one scroll area (`data-chat-graph-scroll`, both ways; `ui/refresh.rs` finds it, or the pane for other views, by `data-scrollport`), measured by `watch_height`. On a wide screen the developer drags the pane's left edge to resize it (`resize_handle` in `ui.rs`: 28rem until dragged, between 20rem and 65% of the screen, kept across views until the page is reloaded). The labels are 16rem (half a narrow view) or all the drawing leaves, stuck to the right edge over the far side of a wider drawing, so they are never squeezed; opening or linking scrolls sideways until that chat's dot is out from under them (`reveal_dot`). `scripts/check_chat_graph_wide.cjs` (chats with 29 and with 300 children, on a narrow screen short and tall, links also at 1280 px; elements under 10,000) checks the shown dot, pane and label width, dots level with labels, the sideways scrollbar on screen, the far lanes reachable and clicking. A window that would take the chat being read off the page is dropped and one around that chat read instead (`Graph::dropped_from`); a resize during a request is applied after it (`Graph.refit`). In the graph and in a history alike, a reader at an end with more beyond it gets that page before a waiting read of what changed (`Graph::page_wanted`, `HistoryList`), or steady changes would keep scrolling from ever loading; neither asks again until the reader's place is back. Keeping the reader's place moves the view by as far as the content moved, from wherever it is by then, so a scroll made in between stands. The three graph checks assert the graph makes no `/inspect/agents` request (and that the
  Agents tab makes one, so the count can see it). Beyond the routine suite: `store/graph_acceptance.rs` (ignored tests
  at 10k to 300k chats per world: window and append instruction counts and rows written, the query plan, capped degree,
  large world ids, live load, backfill; `GRAPH_ACCEPTANCE_MAX`. Their times are a benchmark that never fails: `compare`
  prints average and maximum against the smallest size and flags a ratio over `AVERAGE_RATIO_LIMIT` or
  `MAXIMUM_RATIO_LIMIT`, `report_flags` lists the flags last, and live load is reported only) and `scripts/check_chat_graph_scale.cjs` (opt-in with
  `CAIRNWORLD_GRAPH_SCALE_CHATS`: the hydrated graph on a 10,000-chat baseline and on that many chats: a hundred windows
  each way, DOM and heap plateau, appends while following and while reading deep, links, one request per window, no
  agent-list reads, and a minute of up to five character moves a second while scrolling, reading and following links.
  Each move creates two GM chats through the store's group membership code. The fixture moves one character between
  two groups and keeps the same cast throughout. The move transaction uses `interaction_group_active_by_world`
  (migration 0045) to find empty active groups. New-chat, character-move, window and link times are a benchmark of
  the large history against the baseline, with the same comparison and limits as the Store's. The report goes to
  stdout and `target/tmp/graph_scale_browser.txt`).
  The inspector's views find agent names in `ui.rs`'s `AgentNames`, by agent or by chat id, which each response adds to.
  `store/chat_history.rs` reads a chat's history for Developer Mode in the form its kind of chat has: `Store::open_history`
  (`GET /world/{id}/inspect/history?chat=&entry=`) answers `HistoryWindow::Linear` for a player, NPC or role agent and
  `HistoryWindow::Path` for a GM (a chat with an interaction group). A player, NPC or role agent has one chat that never
  splits or merges, so `linear_window`/`linear_continue` (`GET .../inspect/history/linear`, `?chat=&entry=` opens,
  `?after=<LinearCursor json>` continues one end) read only its entries as a `LinearPage{rows, earlier, later, agents}`
  with plain position cursors, and a window keeps reading on to entries made after it opened. It also holds the
  entry reads the path uses (`entries_after`, `entries_up_to`). Every page carries `agents`: the `AgentInfo` of the
  chats its rows name (`Store::agents_of_chats(world_id, chat_ids)`, which starts from the chat ids and finds each chat and
  agent by key), which the browser adds to what it knows, so a chat made after the inspector opened is named by its own page. `store/history_path.rs` composes them for a GM's
  chat (`GET .../inspect/history/path`, `?after=<HistoryCursor json>`):
  `HistoryPage{rows, earlier, later, agents}` where a row is a chat's entry, a `Start` (the first chat of the window, with its members) or a
  `Crossing{earlier, later, alternatives}`: the two chats as `ChatSide{chat_id, interaction_group_id, members}` and a `ChatLink`
  (chat, `Successor` or `Source`, the `characters` who travel between it and the crossing, which is empty for a group's continuation with other characters, boundary entry) for each chat the path did not follow. At a split or merge the path takes
  the chat with the most recorded player characters, then the most characters (`chat_participant`, or the
  group's own for a chat still in use), then the lowest chat ID (`choose`); a source's cut
  (`through_position`) bounds the rows read from it. A cursor records the exit chosen on entering a chat and
  the newest chat and entry when the window opened, so later requests neither change path nor reach newer
  data; a page holds at most its limit of rows plus the crossing that ends it, so a chain of empty chats
  still ends a page. Every request rechecks Developer Mode, membership and that the cursor's chat is in
  the world, and an exit must be a real edge. `chat_source_by_source` (migration 0041) serves the forward
  lookup. `character_interaction_group_by_group` and `interaction_group_by_chat` (migration 0042) serve the
  participant counts of a page of chats; without them a page scanned every group. `build.rs` reruns when `migrations/`
  changes, since the migrations are embedded at compile time. `Store::chat_entries` (tests) reads a chat's own entries the way
  the browser does.
  `AgentInfo` carries each agent's one chat (`chat_one_per_agent`), which is how the browser goes from an agent to its
  history. Each view is sent the agents it names, and the pane teaches them to `agents` (`learn_agents`) and clears them
  when the selection changes: history pages carry them for their rows (above), `ChatTurnInspection.agents` and
  `InferenceInspection.agents` for the agents of the inferences shown (`Store::agents_named`, by agent id), and the chat
  graph needs none (`WindowChat` has its group's name). The pane reads no agent list of its own. `world_agents` is the Agents
  tab's list only: the agents that are not game masters (a world has one GM agent per graph chat, and a GM chat is reached
  through the chat graph), read through the partial index `agent_list_chats` on chats with no interaction group (migration
  0044, `store/agent_list_chats.sql`), so it does not grow with the GM chats. `reading_agents_costs_the_same_in_a_short_history_and_a_long_one`
  counts the three reads' instructions and `the_agent_reads_use_keys_and_the_partial_index` checks the plan.
- `src/store/content.rs` - `recorded_content.body` serializes one event's
  whole `MessageContent` and reasoning together (`ContentBody`), written
  fresh on every `content_in` call with **no uniqueness constraint**: two
  independently produced events with equal text get distinct rows (design.md's
  Chat schema; verified by
  `repeated_equal_text_stays_distinct_as_events`). `text` now interns only
  immutable prompt/schema/formatter artifacts (role prompts, tool-definition
  JSON, the compaction prompt) - ordinary conversational content no longer
  routes through it. `message.content` and `tool_execution.result_content_id`
  are bare recorded_content IDs. No
  producer needs a typed sub-selection of a content row, since reasoning is
  always read alongside its own content (never referenced independently by a
  different history entry). `insert_message`
  and `insert_message_with_content` (store.rs) are the two ways a
  message row is written - the latter takes an already-resolved content id
  directly rather than re-interning, used by `append_interaction_group_narration` so
  every recipient of one narrated text shares one `recorded_content` row
  and carries the narrating GM inference as `source_inference_id`
  (verified by `narration_delivered_to_several_recipients_shares_one_content_row`
  and `player_take_is_approved_by_its_location_gm_and_transferred_by_rust`).
  `chat_for_agent_tx`/`recorded_content_tx` are transaction-scoped
  counterparts to `chat_for_agent`/`recorded_content`, required because the
  store's SQLite pool is one connection: any `&self.pool` query issued while
  a transaction is already open on that same connection deadlocks waiting for
  a connection the open transaction holds.
- Message, action and notice provenance. `message.source_inference_id` and
  `source_tool_execution_id` name the inference and, for a tool result, the
  `tool_execution` row that produced an entry; delivered narration carries the
  narrating inference but no tool execution. Player input carries `trigger_chat_turn_id` instead - the chat turn
  it began, named directly since no inference exists yet at that point to
  resolve it through. `action` references `requesting_tool_execution_id` (the
  player call, nullable only for the server-driven test path with no
  inference) and `approving_tool_execution_id` (the GM call that arbitrated
  it, when one did); its `tool`/`args`/`result` text columns are gone -
  those resolve transitively through the requesting call's producing
  inference output (design.md: "Its model call ID/name/arguments resolve from
  the original output") and `result_content_id`. `action.approved` records
  whether this resolution actually ran the state mutation.
- GM arbitration (`src/game/arbitration.rs`, `Game::arbitrate`) resolves through
  `resolve_pending_action`'s transaction as the sole authority (design.md:
  "They cannot be approved twice"); no in-memory flag mirrors that state. Its
  approve/reject tool closures compare the decision they requested against
  the decision `resolve_pending_action` actually returns - a match reports
  that recorded outcome, a conflicting decision becomes an ordinary tool
  rejection describing the existing resolution.
  `action.pending_action_id` (not a foreign key - the source `pending_action`
  row is deleted on resolve) lets that idempotent-retry lookup find the
  already-resolved row. `pending_compaction.chat_turn_id` and
  `summary.inference_id` complete the compaction trail. The
  `chat_turn_inference_ids`, `inference_message_ids` and `inference_actions`
  read helpers walk these links for Developer Mode inspection.
- Execution ancestry (design.md's Durable execution relationships).
  `chat_turn(started_at, finished_at, error)` finishes on the root,
  player-triggered agent turn's return - `game/chat_turn.rs`'s `ChatTurn` (used by
  `resolve_player_message`, `resolve_enter`, the reply and presence deadlines) captures the entire body (not only
  `agent::complete_with_call_context`'s own result) as one `Result` so a
  setup failure before the agent ever runs still finishes the chat turn,
  rather than leaving `finished_at` permanently NULL. `agent_turn(chat_turn_id,
  agent_id, chat_id, parent_tool_execution_id, cause_inference_id,
  next_inference_ordinal, finished_at, outcome)` is one agent loop; root
  agent turns have `parent_tool_execution_id` NULL, deferred compaction's own
  agent turn has `cause_inference_id` set instead and does not extend the
  triggering chat turn's wall time. `inference.agent_turn_id`/`ordinal` order
  successive inferences within an agent turn - `ordinal` is allocated via
  `UPDATE agent turn SET next_inference_ordinal = next_inference_ordinal + 1
  ... RETURNING next_inference_ordinal - 1` (one point update, matching
  `allocate_position`'s existing idiom) rather than a `COUNT(*)` rescan of
  every prior inference. `tool_execution(inference_id, ordinal,
  result_content_id, status, error)` uniquely identifies each returned call;
  status is unexecuted (not begun)/running/completed/rejected/failed. Every write that
  finishes one of these lifecycle rows treats a failure to finish as
  secondary to whatever error it was recording - `AgentTurnGuard::finish`,
  `ChatTurn::finish`, `compaction.rs`'s
  `finish_agent_turn` call, and `main.rs`'s replay path all log and continue
  rather than let a finish-time error (e.g. an unexpected double-finish race)
  replace the real cause of the turn's own failure.
- Developer Mode inspection. `world.developer_mode` is an owner-controlled
  boolean toggle set by `set_developer_mode`; recording runs regardless.
  `inspecting(viewer_id, world_id)` is the one guard every inspection query
  calls first - it requires an active membership and the toggle on, so a
  disabled world or a removed member is rejected before any data query. The
  world-scoped queries `world_chat_turns` (cursor-paged), `chat_turn_tree`,
  `inference_evidence`, `world_agents`, `open_history`/`linear_continue`/`history_continue`
  (cursor-paged over a chat's ordered history entries - see above) and `world_objects` (world,
  character, location, item and path families with their notes - current
  state, never a `PromptPart`) each reject a record from another world by name.
- `src/store/prompt.rs` - model prompt formatting evidence. Mistral's normal
  tokenization path supplies the rendered prompt, token IDs and original template
  inputs. Its awaited observer retains one shared template artifact plus the
  call's original clock, output limit and independent text/token checksums before
  generation. It stores no assembled prompt or token-array copy. Reconstruction
  uses the bounded request and retained template/time and rejects a text checksum
  mismatch. `RecordedInference` carries the corresponding `PromptEvidenceView`
  (formatter artifact ID, clock, checksums and output limit), so the hydrated
  pane exposes the exact evidence it used without a second query. The GPU
  fidelity test drives a normal `Game` opening and compares its reconstructed
  request/prompt and retained token checksum with values observed at the model
  boundary. The ignored real-model browser check drives the normal creation
  tool round trip, compares the saved inference with the request, prompt and
  token evidence observed by the backend, and verifies that changing current
  world notes leaves that reconstruction intact. It opens the saved tool and
  the GM's entrance inference through the production play page. Chrome checks
  that the configured player entry and GM entrance appear as game instructions
  in inspection and that player chat hides the entry instruction. The
  regular browser fixture replays a reviewed response collection captured from the
  configured local model (the GM's opening converted to its scene and entrance
  narrate calls, the scene carrying the captured prose) through the same
  Game-recorded tool/reply/deferred-compaction chat turn and compares its raw request with the backend
  capture; its separately seeded history is only for live websocket events.
  `inference.model` already
  records the configured model name that served each call; no separate
  model/tokenizer identity or digest tracking is retained. This follows
  design.md's Exact model input and verification decision: the retained
  formatter artifact and boundary evidence reconstruct with the current runtime;
  historical formatter/tokenizer revision dispatch is deliberately out of scope.
- `src/inspection.rs` - the plain data types Developer Mode's server and
  browser both use: model request/response (`Request`, `Response`, `Message`,
  etc., moved from `src/llm.rs`, which re-exports them) and the inspection
  view types (`RecordedInference`, `ChatTurnNode`, `RawHistoryEntry`,
  `HistoryPage`/`HistoryRow`/`ChatSource`/`InteractionGroupLabel`, `WorldObjects`/`GameObject`/
  `ConnectionObject`, etc., moved from `src/store.rs`, which re-exports them).
  Exposed unconditionally through `lib.rs` (`pub mod inspection`) with no
  sqlx/tokio/mistralrs dependency, so the `hydrate` (browser/wasm) build can
  `use` these types directly instead of hand-mirroring a second, narrower copy
  that could silently drop a field - `src/store.rs` and `src/web.rs` remain
  the only code that builds them from the database or serves them over HTTP.
  `MessageOrigin` records a game-authored **Instruction** separately from a
  conversational message while retaining the model-facing `Role::User` where
  that is the correct chat-template role. Request reconstruction preserves
  `Message::origin`, and both raw history and inference input label instructions
  as such. Input verification hashes exclude this game-side metadata, retaining
  compatibility with existing saved inferences. `Store::player_chat_after` is
  the shared visibility query for live delivery, page snapshots and reconnects;
  it excludes instructions. Both delivery paths use `player_chat_entries` for
  the browser entry mapping. `Game::resolve_enter` stores its
  one-time player-entry instruction before the opening inference, so later
  player turns and compaction process it as ordinary history; only the current
  player system prompt remains input-only. `RecordedInference` carries the
  existing compaction `cause_inference_id` so the browser does not infer that
  meaning from text.
  Opening GM narration, presence narration and action arbitration also record
  their game-authored requests with `append_instruction`.
  `PlayerChat` restores an inspect URL after hydrating the server's closed pane
  layout, so reloading an inference link opens its content visibly.

## Dev CLI (design.md: Dev CLI: chat, replay)

- GPU model loading calls mistral.rs's `validate_cuda_prompt_capacity` before
  publishing the game model as ready. It estimates attention workspace for the
  configured context at full scheduler concurrency, allows another workspace
  for allocator retention/in-flight buffers, adds the existing CUDA maintenance
  safety margin and accounts for reusable pool memory. Insufficient available
  capacity fails loading with required/available byte counts. This is a startup
  capacity check, not a physical reservation or a guarantee against other
  processes consuming memory later. It implements the bounded-allocation launch
  check in the Memory Usage declaration.

- `src/main.rs` - `cairnworld chat [--model <name|path>] [--temperature <f32>]
  [--enable-thinking <bool>] [--system <text>] [--database <path>]
  [--chat-template <path>]` creates a sandbox world and agent, then resolves
  each turn through the agent loop. `--temperature` and `--enable-thinking`
  override the resolved model's configured sampling; the other knobs come only
  from configuration. `chat`, `replay`, and `serve` require the selected GGUF to
  fit entirely on the GPU; `--allow-cpu` explicitly permits a CPU/GPU split.
  `serve [--model <name|path>]` shares the same selection path.
  **To read what a model actually received** in any recorded run, including a real-model test's
  database under `target/tmp/test-databases`, use `replay` on it (on a copy, since it records
  the replay): it prints the verified "Actual model prompt" and the recorded output, then loads
  the model and runs it again. Do not rebuild a prompt by hand or write code to capture one.
  `cairnworld
  replay [--model <name|path>] [--database <path>]
  <inference-id>` reconstructs and validates the recorded prompt parts, displays its
  response or error and verified model prompt when available, and records the replay by calling the same context
  boundary. `cairnworld import-scenario --owner-email <email> --owner-name
  <name> [--database <path>] <scenario.json>` initializes a fresh scenario
  world without loading model settings; `export-scenario [--database <path>]
  <world-id> <output.json>` writes its reusable scenario template.
  `generate-world [--database <path>] [--temperature <t>] [--minutes <n>] <seed>` creates a
  world (or continues the one in the database that is still being made) and runs its
  generation to ready or failed with the real model, printing the phase, inferences and
  objects whenever they change, then the objects (`serve` on the same database shows it in
  Developer Mode). After `--minutes` (default 5, 0 for no limit) it exits with code 2, and
  running it again continues. `serve` and `generate-world` both run
  `Store::close_interrupted_turns` first, so a stopped run leaves nothing open. Agent roles
  come from their game relationships, not a `kind` switch.
- `src/scenario.rs` and `scenarios/bread_thief.json` - strict scenario JSON
  loader/validator and the checked-in Bread Thief setup: a shared hut location,
  Mara, Toma, flour and axe items, typed item data, and pre-written notes.
  `scenarios/bread_thief.md` describes the dispute over Toma's earned payment
  and the village's food shortage; neither NPC has a scripted settlement.
  Mechanics tests use `testdata/hut_scenario.json`, independently of story edits.
  `Store::owner_start` shares the existing owner-character selection
  between invitation acceptance, extra characters and export, using the caller's
  connection, and gives the owner's interaction group and position, which is where a joining player starts.
  Export reads both start names and the starting position from that one selected interaction group.
  A character is constructed with its position: scenario NPCs have a required `position`, a
  scenario a required `starting_position`, a Storyteller-created NPC a required `position`,
  and `character_interaction_group.description` refuses a blank one (migration 0026).
- `src/settings.rs` - `[models.<name>]` entries pair a GGUF path with the chat
  template that file needs, so `--model hermes` carries its template
  automatically. `--model` also accepts a path directly, and `--chat-template`
  overrides whatever the entry specifies. A common `[sampling]` block sets
  `temperature`, `top_p`, `top_k`, `min_p`, `presence_penalty`, and
  `enable_thinking`; `[models.<name>.sampling]` overrides any of those field by
  field, and `Settings::sampling` resolves the pair for a model.
  The interactive editor supports normal terminal history/editing, shows when
  a model is active, and renders recorded tool activity, compaction summaries,
  and notices after each turn.

## Configuration

- `build.rs` - on Windows ARM64 SSR builds, places the installed toolkit's
  `CUDA_PATH/lib/arm64` first in the final package's native-library search.
  This prevents transitive CUDA bindings' x64 defaults from selecting the wrong
  import libraries.
- `src/settings.rs` - `Settings`, loaded via the `config` crate (toml
  feature only) layering `default.toml` (checked in) under `local.toml`
  (gitignored, per-machine overrides), then runtime `CAIRNWORLD__` environment
  variables with `__` separating nested fields. Development OAuth values are
  exported from Git-excluded `secrets/dev.env`; tests use explicit sources and
  do not read machine-local configuration. Holds the `[models.<name>]` entries
  described above, `model` naming the default among them, and `limits`,
  including `max_concurrent_inferences`, `max_context_tokens`,
  `max_output_tokens`, `compact_before_next_input_tokens`, and
  `keep_raw_messages`. `[game]` (`GameSettings`) holds `characters_share_narration` and the
  required `player_response_timeout` (seconds; no code default, so a missing value fails startup).
  The fixed paged KV-cache reservation is
  `max_context_tokens` per concurrently admitted inference. A completed turn
  queues compaction only when its measured input plus output would make the
  next input reach the lazy threshold; that agent's next inference waits for
  it. The real-model compaction test checks that an enduring character goal
  survives summarization across ordinary player turns. This normal path and capacity recovery perform no tokenization. Model startup logs the configured token pool, CUDA memory before and
  after allocation, and their allocation delta; every inference logs its token capacity and actual
  input/output token use for the developer inference view. Temporary CUDA
  workspaces grow within configured context/concurrency bounds and are included
  in the startup capacity estimate alongside allocator and safety headroom;
  fixed KV capacity is only one component of that budget.
  Windows integrated-GPU availability comes from `cuMemGetInfo`, which includes
  dedicated and shared CUDA memory, rather than an estimate from free CPU RAM.
- Weights are not checked in; `models/` is gitignored.
- Cargo's development profile keeps Cairnworld debuggable while compiling its
  dependencies optimized without debug information. This keeps unchanged local
  runs fast and avoids duplicating dependency symbols in every test binary.
- `store::TestDatabase` gives each test an on-disk SQLite database under
  `target/tmp/test-databases`, named `<test name>.<prefix>-<n>.test.sqlite`, apart from
  production's `cairnworld.sqlite`. A test's earlier file is replaced when that test runs again, a
  failing test's stays with a `.failed` marker beside it and every recorded inference in it, and
  a passing test removes its own where the system allows. Ordinary tests copy an empty database
  keyed by its migration checksums, and migration tests start from an unmigrated path. Test
  connections disable disk flushes. `scripts/run-tests.sh` keeps
  `target/tmp/build.log` and `target/tmp/test.log`.

## Web play (design.md: Web server and UI; Auth)

- `src/game.rs` - the membership-scoped game service used by browser events; its
  parts are `game/worker.rs` (a world's worker loop), `game/chat_turn.rs` (a
  foreground turn's lifecycle), `game/arbitration.rs` (the location GM's tools and
  turn, for an action or for an event through `Game::event_turn`), `game/narration.rs` (narrate tools),
  `game/npc.rs`, `game/object_tools.rs` and `game/generation.rs`.
  It serializes each world's events, opens a blank Adventurer's player agent
  proactively. Each GM opening, presence, or arbitration trigger is appended
  to its validated interaction group chat before inference, carrying the chat turn that
  began it; the stored event is therefore the newest GM history message and is
  visible in Developer Mode. The GM role prompt is one fixed text, while its
  rebuilt scene packet is a separate `PromptPart::Context` folded into the leading
  system message and never becomes history. The player agent's initial entry
  remains temporary because player chat correctly renders stored user messages
  as player speech. The ordinary agent loop executes any creation-roll
  calls and stores its final completion, including a deliberate empty text
  completion. The player agent's action tools (`speak`, `attempt`, `take`, built
  with `Tool::ending`) end its turn when a response containing them is done, with no
  further inference; plain text still ends a turn with no action, such as an answer.
  The tools are offered speech first (`action_kinds`). A failure later in a response
  still delivers the narration of the calls that completed. Empty player-agent completions end the turn without a chat
  entry; Developer Mode names them "No player-facing response." in turns,
  inference detail and raw history. `agent::FinalResponse` retains whether tools
  ran and the final inference ID, so an empty first reply logs durable
  chat turn/inference context as anomalous without blocking a player re-prompt.
  The first viewer starts one server-owned
  opening operation per character; concurrent reconnects wait on that same
  operation, then view its durable result rather than queueing game work.
  Completing character creation asks the character's resolved interaction group's GM
  (its `AgentChat`) for opening narration in that
  same tool turn, so beginning play never needs a second player message.
  `opening_narrations` first narrates the interaction group's initial scene to its NPCs if it
  has not been (`interaction_group.scene_narrated`, migration 0012; set by delivering that
  narration), then narrates the entrance with the entering character as the
  actor: they receive the scene, everyone else is told they arrive.
  Subsequent player messages expose creation or location-action tools
  according to durable character state. `attempt` (`kind` of
  look, investigate, open or gesture, plus a description) goes through the shared
  action path (`action_tools`); the GM reads the kind in the request and, once
  approved, it changes no state: the GM's narration is the result. `ask_gm`
  (`question`; takes no time, allowed while busy) is
  routed by `Game::arbitrate` (`asked_question`) to a request with `gm.ask_role` and
  only the `answer` tool (`NarrationTools::asking`) and `reject_action`; both end the
  turn and reach the asker alone. `take` and `speak` have their own arguments.
- Speech (design.md: Character perceptions and NPC responses; migrations 0004, 0007).
  `speak` (`words`, `to`, `private`: `to` is only a private speech's listeners; a public speech's addressee is in its words) is validated
  against the speaker's interaction group when submitted. On approval
  `Store::resolve_pending_action` plans the hearers in `src/store/speech.rs`
  (everyone in the interaction group for public speech, the listeners for private, adjusted by the
  GM's `approve_speech` include/exclude (`approve_action` takes an action id and `seconds`), plus an optional short `prefix` shown to every hearer before the words; an
  unknown or contradictory name, or an overlong prefix, is refused as
  `InvalidHearing` without resolving) and, in the same transaction
  as the action row, records a `speech` row and a `Role::Speech`
  message in each hearer's history, sharing the action's result content (the
  speaker's authored text, unchanged; older records also hold an addressee character id and frozen name, which
  new speech does not write). Actions are submitted for a `CharacterActor` (the acting
  character; `Store::player_actor` verifies a player's membership into one).
  PCs hear it with no browser open; NPCs receive it in their own
  history. A player speaker has no copy: the words are in their call and its tool
  result says who heard them (`Store::speech_outcome`); the result is tied to the
  speech (`show_speech_with_result`) so the player's chat shows the words once.
  An NPC speaker still gets a copy until its tool result reports the outcome. The GM learns through its approval result.
  GM narration of a speech action is delivered only to the speaker and PCs who
  heard it (`Store::speech_audience`). `character_may_act` is rechecked when an
  action is submitted and when it is applied, so access lost since the actor
  was built is honoured. `agent::complete_with_call_context` runs tool
  deliveries (narration, the speaker's copy) after every call of a batch has its
  result.
  `Store::speech_content` is the one reader for a speech message, for model
  context, player chat and raw inspection: `MessageContent::Speech`
  (`SpeechContent`: speaker id and frozen name, an addressee only on older records, kind, GM prefix,
  authored text) for utterances with `speech.text_format = 'authored'`, which
  the backend presents as a user-role JSON object and the browser shows as the
  prefixed authored text under a header naming the speaker (the player's own character is marked and right-aligned in its own colour, a whisper says so; `ChatEntry.mine`/`whispered`); legacy utterances keep the fixed
  "Name says to X: ..." text so recorded requests reconstruct exactly.
  Presence narration keeps its
  connected-PC audience.
- World generation (design.md: Storyteller world creation; plans/storyteller-worlds.md
  step 1; migration 0016; `src/store/generation.rs`, `src/game/generation.rs`). Every
  world has `world.generation_stage` (`complete` for scenario imports by column default).
  `Store::create_world_to_generate` (web `POST /worlds/generate`, optional seed prompt)
  creates the world, its owner's membership with a blank Adventurer in no interaction group
  (`join_world_unplaced`; `place_adventurer` completes a join), and one Questioner and
  one Storyteller agent (`world_role_agent`) with loop progress in `world_generation`.
  The world worker takes one step per stage after NPC steps (`Store::next_generation`,
  `Game::run_generation_step`, which has no inference limits; an interrupted step is closed
  without an error and runs again, and `World.failure` is set only once the stage is `failed`).
  The world page and the landing page keep what they show up to date while open (`src/world_page.rs` holds the data
  they share with the browser: `WorldPage` with its members and, for the owner, invitations, and `WorldLink`). A member's
  page hears from `GET /world/{id}/changes/ws`, a signed-in user's landing page from `GET /changes/ws`: each sends
  "changed" for every `Store::changes()` bump and nothing else (a member's socket ends once they stop being one), and the page
  reads once when the socket opens, for what changed since it was rendered. The `WorldPageLive` and `LandingWorlds` islands
  (`ui/world_page.rs`) then read `GET /world/{id}/page` (a member only) or `GET /worlds/list` (the user's own worlds) through
  `refresh_when_changed` and redraw only when the data differs; their lists are plain mapped lists, since a keyed `<For>` did
  not hydrate cleanly from server HTML. The generation panel no longer reloads the page when the world is ready: the
  live page reads that itself. The world page shows `Store::generation_progress` in the `GenerationProgressPanel` island,
  kept current by the `/world/{id}/progress/ws` socket (a `ServerEvent::Progress`, like chat): the
  Questioner answers `questioner.example_questions` and `meta_questions` once (its
  history keeps them), then one `ask` turn: `ask_questions` runs the Storyteller inside the call
  (`Game::summary_round`; its turns nest under the call) and returns the Storyteller's note of the change, a second side inference of about 20 words (the
  current summary is in the Questioner's per-request context), so the Questioner keeps asking in the same turn until it calls the terminal
  `world_summary_complete`. The Storyteller answers each question as text in its one chat
  (migration 0017; both roles have exactly one chat), seeing the seed and the one current summary
  as per-request context. Its summary is a side inference (`agent::complete_aside`):
  the request and reply never enter its chat, so it never sees a replaced summary;
  Developer Mode lists it in its history as a labelled "Side inference"
  (`RawHistoryEntry::Inference.aside`). Per-request context (`agent::DynamicContext::Fresh`, read before
  every inference, appended to the system message) appears only in the inference view. The reply becomes
  `storyteller_summary` (`Store::save_world_summary`), and after
  `world_summary_complete` the Storyteller's reply becomes the name. `Store::advance_generation` is the
  one transition table; a failing step fails the world with the error on its
  chat turn. `Game::admit`/`queue_player_message` refuse input until `world_is_ready`;
  players can open the play page, whose chat says the world is being created until
  it is ready (`PlaySession::open` in `src/web.rs`). The world page shows the status,
  failure and expandable seed, and with Developer Mode on hosts the Inspect panel
  (`WorldInspector` island; `ui.rs`'s `Inspector` is shared with `PlayerChat`).
  After the name the Storyteller creates the world's objects (the stage stored as `create_objects`) with three
  tools that take an `object` kind and the IDs the tools return: `create_object` (every kind requires a
  description), `update_object` (the same fields, described once in `create_object`) and `delete_object`
  (object and ID only; what depends on an object blocks the delete and is listed in the refusal)
  (`game/object_tools.rs`), `group_npcs` and `give_item`. An interaction group has no tool of its own: a new NPC starts in an interaction group of its
  own, named after it, at its `location_id` (`Store::start_interaction_group`); `group_npcs` (`Store::interaction_group_npcs`) makes a new
  interaction group at a location, moves the listed NPCs into it with a description written to each of them, and an interaction group
  left without a member is flagged deleted, so no interaction group is ever empty. Names of interaction groups, connections and the
  other named kinds are unique, and only IDs identify an object. Its schema is `Fields`, and
  `ObjectKind::fields(creating)` is the one list of what each kind takes when it is created or changed,
  which the tool refuses to go beyond. A connection has a name, and its ends can change (`Store::ensure_ends` applies the creation checks). A refused call's result begins "Not created.",
  "Not changed." or "Not deleted." The stage is driven by `Game::storyteller_creates_first_objects`: a locations
  and connections request, then a "next NPC" request repeated until a turn makes no NPC, one request to group the NPCs, and one for the items. The summary's unused `[[Name]]`
  marks are only listed as a reminder in each request. An item is created at a location, and `give_item` (`Store::give_item`) puts it in an NPC's hands. `Store::change_object` creates
  (`store/authoring.rs`, sharing its per-object inserts with `install_scenario`), updates and deletes
  (`store/editing.rs`); a delete only sets `deleted`, and the gameplay queries that enumerate characters,
  items, locations and connections skip deleted ones; Developer Mode lists them labelled. A result says
  only what that call created, changed or deleted; the Storyteller and the Questioner see which objects exist, and how many of each kind, in their
  per-request context (the Storyteller's list has no interaction group lines: each NPC line shows its location, its position and who it interacts with, from `Store::interaction_group_locations`, and each connection line the two locations it joins and its travel time, from `Store::connection_ends`; the stats line has no interaction group count, for either agent). The Questioner reviews (`review`, `store/review.rs`): `read_object` (one object, so the context never holds more than a few; an NPC shows its interaction group, the interaction group's location and its own position there),
  `mark_object_reviewed`, `ask_questions` (runs the Storyteller's response to the questions inside the call, `Game::objects_round`;
  the result lists the objects it added, changed or removed; Storyteller tools work in the object-creation and review stages)
  or the terminal `core_objects_created`. Reviewed flags are
  `object_reviewed` rows, cleared when an object or what it holds changes. `Store::core_object_problems`
  is the one readiness check, run by the tool and again by `advance_generation`, which then marks the
  world `complete` and places waiting Adventurers in its first interaction group that still has members (interim, until entry placement).
  Rule refusals are `Rejected` errors, shown to the agent as tool results. Every request to create objects shows the
  Storyteller the objects that exist; the Questioner's review request lists the summary's `[[Name]]`
  marks that no object has (found by code, as is the same reminder given to the Storyteller). The first
  round of Storyteller answers uses `first_round_temperature`; each world samples `sample_size` example
  and meta-questions.

  A chat summary reaches the model as the first user-role message after the system message, so a
  compacted request always has the user turn chat templates require. The summary request is the
  history to replace and the summary prompt (no role text: a role such as the Storyteller's was followed instead of summarising) (under 150 words, beginning with the last request the
  agent was given, leaving out the world state
  that is shown again with each request): its tools stay out because a model given them answers by
  calling one. The Storyteller's four tools are about 4 thousand characters, guarded by a test (under 4,200). Real-model
  tests (ignored, GPU, device-test settings: 4096-token context): `a_world_is_generated_from_a_seed_by_the_real_model`
  runs the whole flow from a seed to a ready world; `a_summary_of_a_stuck_tool_loop_keeps_the_task_in_progress`
  and `the_real_model_questioner_catches_what_the_storyteller_left_out` cover the summary and the review;
  `the_real_storyteller_creates_objects_without_naming_ids_of_its_own` runs only the Storyteller creating objects
  and prints counts of replies, rejected calls and objects made, `a_summary_of_the_storytellers_response_to_questions_mentions_a_note`
  measures what a compaction summary keeps (known failing, plans/agent-tuning.md),
  `the_storyteller_responds_to_the_questioners_questions_in_one_turn` runs one real response to the questions (`Game::storyteller_answers`, the
  `ask_questions` path without the Questioner) on fixed questions and fails on a refused call or a note outside
  10 to 60 words (open requirement); the generation tests step the
  world by calling `run_generation_step` themselves (`run_generation_by_hand`), with no worker or waiting; and `cairnworld generate-world` runs the real
  worker without the browser.
  Not built yet: the extended summary and detail phases.
- NPC speech responses (design.md: Character perceptions and NPC responses; migrations
  0005-0006; `src/store/npc_responses.rs`, `src/game/npc.rs`). Committing speech
  (`commit_speech`) opens an `npc_response_collection` whose candidates are the NPCs who heard
  it. The world worker runs one `NpcResponseStep` at a time at lowest priority
  (`Store::next_npc_step`, none while draining): Refresh (stale
  `interaction_group.scene_revision`), Decide (one recorded inference per NPC, exactly one
  `do_nothing` or an action, the same `action_kinds` a player is offered plus eagerness 1 to 3;
  every decision ends with the `npc.before_deciding` question, so a character that has said its
  piece lets others act), Select (highest
  eagerness; a tie of speech all win, any other tie is picked at random), Execute (one selected utterance per step:
  a pending action for that NPC and an ordinary single-action GM turn through
  `arbitrate`, so tied responses are approved one at a time and the round stays
  selected until all are done; the selected set's own speech does not
  supersede it, human input or other speech does, and the follow-up round
  waits for the set to finish). Discussions share the root turn's `Budget`
  (`Budget::restore`/`spent`) and fail visibly through a failure chat turn
  (`ensure_discussion_failed`; `chat_turn_cause` links it to the human turn so
  `player_chat_errors` shows it there). A round answers the messages that reached
  NPC histories (`npc_response_source.message_id`, migration 0011), added by
  `offer_npc_responses` when something is delivered; the speaker's own copy is
  never a source. A chat turn's cause (`chat_turn_cause`) is either a tool call
  (an NPC's proposal) or a message, and an NPC's decision names only messages
  that NPC received. A collection runs once the chat turn that produced each source
  message has finished. Developer Mode shows the links:
  `Store::chat_turn_inspection` returns `ChatTurnInspection { caused_by, nodes }`
  and the turn view lists "Caused by" turns; an NPC speech turn also starts with the NPC decision turn's inferences. `interaction_group.scene_revision` advances in
  the writers that change what an NPC sees: an applied `take`, committed speech
  (the selected set's own speech counts as its progress) and a player character
  joining an interaction group, and GM narration an NPC receives. Narration reaches the NPCs
  in the interaction group like the connected PCs (`append_interaction_group_narration`), limited by each
  text's recipients and, after speech, to those who heard it; the NPC whose own
  action it narrates receives it but is not offered a response to it. Presence
  narration offers the NPCs a response the same way, and its chat turn finishes
  through `finish_chat_turn_with_npc_responses` so that discussion has a budget. Narration of a
  say/whisper that was not delivered reaches only its speaker. Startup recovery
  (`fail_interrupted_discussions`) fails a discussion with an interrupted step
  instead of replaying it.
- Character time (design.md: Unified game time and activities; migrations 0032 and 0033,
  `src/store/character_time.rs`, `src/game/activity.rs`). There is no world clock:
  `character.move_ready` and `action_ready` are a character's short-action ready times in whole
  seconds (0 is midnight), and `character_activity` has a row only while the character is busy
  with a long activity. No other time is stored: `CharacterClock` (read by `Store::character_clock`
  from the ready times, activity and check) computes a character's own time (its activity end while
  busy, otherwise the earlier ready time) and its wake time (a busy character's next check or end),
  and `next_due_work` orders the clocks of a group in Rust: an ended activity is resolved, and an
  idle NPC is asked what it would like to do (`Store::begin_npc_turn`, a response collection with no
  message to answer and the NPC as its one candidate, so the response steps decide and execute it).
  `DecisionClaim::unprompted` makes `npc.what_to_do` the last message the NPC reads. If the model
  calls `do_nothing` its result is the error `npc.cannot_do_nothing` (`Store::reject_npc_decision`) and
  it is asked again in the same turn; the third `do_nothing` fails the turn, which ends the NPC's turn
  (`Store::end_failed_npc_turns`).
  Idle NPCs hold time back only in a group with an active player. An approved short action uses the
  character's move (a `move`) or its action (anything else but `ask_gm`), once each per ten seconds
  (`CharacterClock::ready_after_using`); one already used is refused with the time it is ready. `end_turn` (`[shared_tools.end_turn]`, not a GM-judged action) calls
  `Store::end_turn`, which moves both ready times to at least ten seconds after the character's time
  and never earlier. A player agent calls it in `Game::action_tools`; an NPC offers it as one of its
  decisions (`Decision::EndTurn`), applied once in `Game::ask_npc`. A busy character's actions other
  than `speak` and `ask_gm` are refused in `create_pending_action_in` with the time it is busy until
  (`refuse_while_busy`). The world worker's `Automatic::ActivityEnds` runs when
  `Store::next_due_activity` finds an activity whose end is no later than every idle player's time
  and every other activity end in its interaction group (idle NPCs do not hold time back yet);
  `Game::resolve_activity` begins an "activity ends" chat turn, consumes the activity first
  (`Store::finish_activity`, raising ready times to its end, so a failure cannot resolve it twice),
  and has the group's GM narrate it (`gm.activity_request`). Two things start one, both through
  `Store::start_activity` (from the character's own time): an approval whose `seconds` is over
  ten (`approve_action` and `approve_move` both require `seconds`, which the GM gives for `attempt`,
  `move`, `take` and `wait`; the `Approval` enum carries it to `execute_approved_action`, which
  refuses if the character became busy meanwhile, and `Game::approve` raises a time under ten to
  ten and tells the GM, `gm.time_raised`). `approve_move` also says where the character will be
  once the move is over: a short move sets it at once, a longer one stores it in
  `activity_destination` (migration 0035) and `Store::finish_activity` applies it when the
  activity ends, while an interrupted move drops it (`begin_queued_activity`). Anything the GM
  approves as long may also be checked before it ends: `approve_action` and `approve_move` take an
  optional `check_after` (seconds after it begins, rejected in `Game::approve` unless it falls
  inside the activity), which inserts an `activity_check` row (migration 0036), and the GM's
  `update_activity_check_time` (`game/activity.rs`; `Store::set_activity_check`) sets the next;
  its `update_position` (`Store::set_character_position`) says how far a move got. A group
  changes only when a move is over, so the approval of a longer move starts no group change
  (`Moved` in `game/arbitration.rs`, whose result says `gm.move_begun_next`). The
  world worker's `Automatic::ActivityDue` fires at the earlier of a check and the end
  (`Store::next_due_activity`); `Game::resolve_due_activity` runs a check as an "activity check"
  GM turn (`Store::take_activity_check` consumes it first and moves `character_activity.checked`
  up to it; `gm.activity_check_request`), in which the GM may regroup, replace the activity or
  set the next check, or lets the activity run to its end. The GM's
  `replace_activity` (`replace_activity_tool` in `game/activity.rs`, characters of its group only).
  Every GM turn that is not judging an action (an activity ending, being interrupted or beginning,
  characters arriving or leaving, the opening, an arrival in a new interaction group) is
  `Game::event_turn` in `game/arbitration.rs`: the same turn as judging an action, so the GM has
  every tool, with nothing presented to decide (a `GmEvent`; an action with id 0 matches none). A
  move that has just ended (`Store::finish_activity` says so) lets the GM regroup characters
  with `split_group` and `move_to_group` as when it approves a move. On a busy
  character `Store::replace_activity` queues it in `character_next_activity` (migrations 0034, 0039,
  one row per character: the time it was cut short, and the replacement if there is one);
  `Automatic::ActivityReplaced` (`Store::next_queued_replacement`) then runs
  `Game::resolve_replaced_activity`: `Store::begin_queued_activity` swaps the activity in one
  transaction, then an "activity interrupted" turn narrates the result of the old one
  (`gm.activity_interrupted_request`, with when it began, was planned to end and was cut) and, if
  something replaced it, an "activity begins" turn the new one
  (`gm.activity_start_request`); the tool result is `gm.activity_queued`. A busy character's own
  approved action (anything but `ask_gm`) queues the same way in `execute_approved_action`
  (`Store::queue_interruption`), at `Store::interruption_time`: the earliest wake-up of its other group
  members within the activity's span since `checked`; the GM's scene lists each character's `activity`.
  Busy characters and NPCs are offered every action. A character's effects are rows of `character_effect` (migration 0038,
  `store/character_effect.rs`): the GM's `add_effect` (a group member, `seconds` or none for a
  lasting one) and `remove_effect` (`game/activity.rs`), listed on each character in the GM's scene
  with their ids. The earliest ended effect is a second wake time in `Store::next_due_work`
  (`DueWork::Effect`, `Automatic::EffectDue`, ties after activities); `Game::resolve_ended_effect`
  marks it `asked`, runs an "effect ends" GM turn (`gm.effect_request`, all GM tools), and removes
  it only when that turn succeeded, so a failed turn keeps it and does not ask again. Interruption,
  combat and initiative are the rest of plans/unified-game-time.md.
- Request size guard: `templates/qwen35-lean-tools.jinja` (Qwen3.5's template with each tool as one
  JSON line) is the dev model's `chat_template` in `default.toml`. The GM tool JSON is limited to
  8,500 bytes. The real-model suite's "gm request size" scenario (`gm_request_tokens_by_part`)
  tokenizes the first Bread Thief GM request by part and limits it to 3,400 tokens. The suite also
  fails if a scenario exceeds the context and recovers by compaction (`rejected_output`).
- Character sheet stats and saves (migration 0040, `store/character_sheet.rs`). A character's `sheet`
  stays one JSON object; `hp`, `str`, `dex` and `wil` in it are `Stat` values written `current/max`
  (such as `5/12`), decoded by `CharacterSheet` and checked by `CharacterSheet::check` whenever a
  sheet is stored (scenario or Storyteller NPC, `update_npc`); everything else in the sheet is left
  as written, and single values change in place with `set_sheet_value`. Character creation's rolls
  and `ready_to_begin` use the same type. `Store::save` rolls a d20 for an attribute plus the GM's
  modifier (`Save::new`: 1 always passes, 20 always fails) and records it in `save_roll` with the
  GM's tool call; the GM's `save` tool (`game/rules.rs`) tells the GM only passed or failed.
  `approve_action` and `approve_move` take an optional `required_save` (`SaveRequest`, checked by
  `rules::check` as for the `save` tool), which `Store::carry_out` rolls in the transaction that
  resolves the action. A failed one leaves the action approved and its time spent, but applies no
  effect or destination, and its activity says the save failed; a repeated approval reads the
  failure back from `save_roll` (`ResolvedAction::save_failed`). Not exercised on the real model.
- Prompts (`prompts.toml`, `src/prompts.rs`). All model-facing roles,
  per-event request templates, tool descriptions and tool-argument descriptions
  are in `prompts.toml`, grouped by agent (`[gm]`, `[player]`, `[npc]`,
  `[compaction]`, `[shared]` for the speech tools players and NPCs both call).
  `prompts::current()` rereads it when its modification time changes;
  `prompts::fill` fills `{placeholders}` and fails if the template and the game
  disagree; `Tools::tool` builds a `ToolDefinition` from a schema, requiring
  text for every argument and rejecting extras. Argument structs keep plain `//`
  comments so no description is derived from code. Tool results and rejection
  messages built from live data stay in code.
- Presence (Developer Mode plan D2; design.md's Membership and presence).
  `world::World::load` constructs shared world values before model loading.
  Every `World` owns its action queue, Developer Mode/chat channels, opening
  turns and presence. `GameLoad` and `Game` share that same world map. `Game`
  owns the model-backed workers in a `JoinSet` (dropping it aborts them, the
  last-resort teardown); idle workers hold only a weak game reference. World installation is serialized with model
  readiness: `GameLoad::finish` constructs Game after backend loading, and later
  installations pass their World directly to `Game::start_world`. Queue-completion
  checks cover workers installed before and after readiness.
  `Game::connect`/`disconnect` hold the world's presence lock across
  each durable zero/one transition and update the connection set only after a
  successful write. Changed characters are coalesced in a set and signalled by
  `Notify`, independently of the bounded action queue. The worker drains changes
  by current interaction group and processes deadlines between actions. It queries the earliest
  durable active interaction group deadline on each wake, with no duplicate timer map or
  detached timer tasks. Already-due deadlines run before later actions.
  Routine shutdown (design.md's Server shutdown and crashes): `web::serve`
  waits for Ctrl+C (SIGTERM on Unix), then `GameLoad::shutdown` tells browser
  streams to close (`ServerEvent::Stopping`; developer-event sockets just close)
  and runs `Game::shutdown` inside Axum's graceful-shutdown future, so HTTP stays
  up until accepted work has drained. `Game::shutdown` refuses new input in
  `Game::admit` (the one admission point for `player_message`/`enter`), makes each
  world worker close its queue and finish what is queued (workers skip presence
  work once stopping, leaving its durable schedule for startup), joins the
  workers, then waits for admitted deferred compactions
  (`ScheduledBackend::stop_independent_work`/`finish_deferred_jobs`; a new
  obligation stays pending in SQLite). A second Ctrl+C exits at once.
  Event errors are logged with world/character or interaction group identity even when a
  requesting connection has gone. Arrival into an occupied interaction group narrates
  immediately; departures and empty-period arrivals share a deadline. A deadline
  with an unchanged online set clears the transition without inference.
  `handle_presence_deadline` consumes the matching generation before inference,
  preventing automatic retries on failure. Presence
  narration uses an ordinary recorded GM turn ending in a narrate tool and delivers
  it to connected active PCs in the interaction group. Only creation-ready PCs participate.
  `party_presence()` returns interaction group membership and current connection presence.
  `serve` calls `Store::recover_presence` before accepting connections, releasing
  former process connections while preserving narrated sets and pending deadlines.
  Migration 0003 adds `waiting_for_return`: empty periods retain last-narrated
  membership, and returns start a shared window even for the same returning set.
  An interaction group change gives each resulting interaction group the snapshot of its characters and the earliest
  pending deadline of the interaction groups involved, within the membership transaction; an interaction group that
  persists keeps its row.
- GM narration tools (`src/game/narration.rs`, `[gm.tools.narrate_*]` in
  `prompts.toml`). Every GM turn (action arbitration, opening, presence) ends with
  exactly one terminal tool: `narrate_group`, `narrate_actor_and_others` (offered
  only when the turn has an actor), `narrate_characters` or `narrate_nothing`.
  `Tool::terminal` marks a tool whose completed call ends the turn with no closing
  inference; `tools::execute` rejects it unless it is the last call of its
  response and no earlier call in it was rejected, and `Turn::terminal_reminder` makes a plain-text answer an error: it is
  logged, flagged (`message.reply_rejected`, migration 0010, shown with rejected
  tool calls as `output_rejected` in Developer Mode) and answered with the
  `narrate_reminder` instruction. Request assembly (`Store`'s history loader) shows a refused reply
  longer than 400 characters by its start plus `history.refused_reply_cut`: a model that sees its own
  long failed output repeats it (the Questioner's endless question list). The record keeps it all. The tool validates the call against the interaction group
  read from the acting character when the call is made, and rejects narrating
  before the action is approved or rejected. A valid call is captured in
  `NarrationTools` and delivered after the player agent settles as `NarrationText`
  entries (`only` / `except` recipients); `Narration::restrict_to` keeps speech
  privacy. The GM scene packet carries character ids and leaves out empty fields (`prompts::drop_blanks`), and
  `other_interaction_groups`: each other active interaction group at the location as id and its characters (id, name,
  position text) so the GM can merge; an interaction group's name is for Developer Mode, not shown to models. The global
  `[game] characters_share_narration` rule (`GameSettings`, on by default) is never told to
  the GM: `Narration::players_share` makes `append_interaction_group_narration_in` show every perceiving
  player character the first account a player received; `narrate_characters` is exempt.
  Compaction obligations also
  arise from a lone terminal call (`CompactionPolicy::ending_tools`).
- Tentative and committed actions, InterventionCheck (`arbitrate` in
  `src/game/arbitration.rs`). `take` carries `committed` (default false), which the GM reads in
  the recorded request; Rust does not act on it. The GM's `intervention_check`
  names the presented action and characters in the actor's interaction group. Every character but the
  actor is asked at once; the result says that the actor was not asked. Each player gets a
  `pending_reply` and the question in their chat (`Store::ask_player`, `gm.intervention_request`)
  before any NPC inference; each NPC is asked in the GM's call as a child agent turn
  (`Game::ask_npc`, the same decision a response collection asks for), answers do_nothing or an
  action, and the strongest proposals become pending actions of their own
  (`Store::create_reaction_action`, linked by `reacts_to`). With players asked the call returns
  `ToolOutcome::Waiting`: it ends the GM's turn, calls after it in the response do not run
  (`Store::close_unrun_tool_calls`), `arbitrate` returns `None` and the actor's call is told
  the GM is waiting. A player's next input answers (`Game::reply_tools`: `do_nothing` or an
  action tool, proposed as a reaction); a passed deadline records do-nothing (`WorldEvent::ReplyDeadline`,
  `Store::next_reply_deadline`, the persisted earliest-deadline wake of the world worker in `src/game/worker.rs`) and counts a miss
  per membership (`world_member.missed_replies`, `[game] player_response_timeout`);
  `AFK_AFTER_MISSES` in a row broadcast `ChatChange::Away`, which ends the connection
  (`ServerEvent::Away`) and the WorldDetail page says why. The settle that closes the last
  open reply runs `Game::decide_after_replies`: the question moves to the deciding chat turn
  and the GM's next turn starts from `gm.answers_request` with every reaction presented.
  The GM approves or rejects each with the ordinary tools, and narration is refused
  until every presented action is decided. Nobody is blocked by proposing, and a
  committed retry is the GM's to approve. Nested work spends the turn's budget.
- Interaction group-scoped narration. `Store::append_interaction_group_narration` selects connected
  active PCs inside one transaction and commits every recipient reference together.
  `append_presence_narration` also advances the narrated snapshot in that transaction.
  Delivery rollback retains generated inference and completed actions. Thus
  sharing a physical location cannot leak narration on reload. After a membership-change
  tool batch, the GM's narration is delivered to the triggering character's
  resulting interaction group. The isolation test performs real split/action/GM tool rounds
  and checks both live delivery and reloaded histories; it no longer inserts
  interaction group state or sends test narration directly. Presence tests observe an
  event-queue completion barrier instead of fixed sleeps, with explicit deadline
  delivery for departure-window cases. Regression tests also cover more presence
  transitions than a full action queue can hold during inference, failed presence
  writes, and release of idle world ownership. `gm_scene` includes interaction group-local
  notes and one list of the interaction group's characters. The stable world chat channel carries only entry wake-ups
  and failed chat turn IDs. Existing sockets follow split/merge through their own
  authorized stored-history cursor. Failure details require current membership
  and player-agent or current interaction group agent turn authorization.
- Interaction group changes: `Store::resolve_membership_changes` constructs `MembershipChanges`
  from the recorded invoking Game Master's world. Private `WorldInteractionGroup` values
  scope both `agent::compact_merge_sources` and transaction writes; unavailable
  or foreign interaction groups reject the whole proposal before preparation. The tool loop
  preserves sibling results and proposal order. `SplitPlan` (`store/membership.rs`)
  rechecks mutable constraints, then replaces chats, retires an emptied interaction group and
  moves characters. Moving every character of an interaction group into another is the same call. The game
  regression covers foreign splits, missing IDs, compaction isolation and sibling results.
- `src/web.rs` - `cairnworld serve`'s Axum routes. Google OIDC discovers and
  exchanges through `openidconnect`; SQLite-backed `tower-sessions` holds the
  verified account id. The landing page updates only a non-unique display
  name; identity remains the verified email. The world detail page already
  creates, limits, lists, revokes, and accepts invitation links, and lets an
  owner remove an active member while retaining its durable association. It
  renders every retained membership with its characters nested below it; an
  active member can create another blank Adventurer when `[testing]
  create_character_button` is set (off by default; the POST is refused
  otherwise), and every entry link names
  its exact character. Landing,
  world, invitation, and membership routes all resolve access through `Store`
  rather than trusting a client user or agent id. The invitation page (`/invite/:token`, island
  `InvitationLive`) shows `Store::invitation_status` (open, used up, gone) and keeps it current through
  `/invite/:token/changes/ws` and `/invite/:token/status`; holding the link is the access. `POST
  /world/:id/developer-mode` is the owner-only toggle; the `GET
  /world/:id/inspect/*` routes (chat turns, one chat turn, one inference, agents,
  one agent's history, objects) each resolve the signed-in viewer and return
  JSON, deferring the active-membership-and-enabled-mode check to the `Store`
  query. World detail's native warning dialog gates the owner's enable POST;
  every active member sees the enabled indicator. Disabling is a plain form.
  `router()`
  builds the complete route table from an `App` and session store without
  binding a listener, so `web::tests` drives it directly with real
  `tower::ServiceExt::oneshot` requests against a real `Store` and session
  middleware - `Google` is a real client built from offline
  `ProviderMetadata::new`, never a network call, since these tests never
  exercise the OAuth handlers. `session_cookie` saves a real session through
  the same store the middleware reads, so a forged cookie names a real,
  loadable session exactly as a browser's would. This proves each
  `/inspect/*` route and the developer-mode toggle reject an unauthenticated,
  non-member, removed-member, developer-mode-off, non-owner, or foreign-world
  request at the HTTP boundary, not only in the underlying `Store` query. The
  authenticated
  `/world/:id/characters/:character_id/play` route loads that character's
  durable player-visible history and its final durable message id, while its
  websocket passes the same resolved membership and snapshot cursor into `Game`
  for each player message. After opening work settles, the socket sends every
  later durable entry before enabling submission, so SSR and a delayed socket
  neither lose nor duplicate a reply. The server emits typed
  activity while it is preparing the first response or resolving a player turn;
  the hydrated page renders that state separately from durable chat entries,
  clears it only on server readiness, reports a closed socket separately, and
  renders server errors as chat notices. It logs each attempted error delivery.
  GM narration is stored in every present character's history under the
  `Narration` role and delivered before the player-agent follow-up so the
  guide does not duplicate it.
  It serves the `cargo-leptos` browser package
  at `/pkg` plus checked-in artwork at `/media`. Browser pages use one valid
  document shell with viewport metadata, stylesheet and, only where needed,
  hydration scripts. `.cargo/config.toml` gives Leptos one Cargo-wide WASM
  output name, so a normal `cargo run` hydration script requests the package
  that `cargo-leptos` actually emits.
- A tool call whose arguments Rust rejects (`ToolOutcome::Rejected`) is an error to
  investigate, never a path to rely on: it is logged at error level, stored as
  `tool_execution.status = 'rejected'`, flagged `tool_call_rejected` on the raw
  history entry with a red badge in Developer Mode, and every real-model device
  scenario fails if one occurred.
- Player control (design.md Character perceptions and NPC responses): Interrupt raises the
  player's hand. `World` keeps the raised hands as (interaction group, character) pairs in memory;
  `Game::interrupt` / `never_mind` / `hand_raised` expose them. `next_npc_step` leaves
  out interaction groups with a hand raised, so a step already running finishes, nothing is
  cancelled and other interaction groups' NPCs continue. A hand comes down when its player sends,
  says Never mind or disconnects for the last time; another player's message leaves it
  up. Never mind without a hand does nothing. The player-chat socket reads
  `interrupt` / `never_mind` while a turn runs and reports `control { hand_raised }`; the
  page swaps Interrupt for Never mind only while the hand is up.
- `game::tests::device_suite` (ignored) loads the CUDA model once (`DeviceModel`, with a fixed
  sampler seed `DEVICE_TEST_SEED`, so a scenario repeats exactly at production sampling;
  shared by each scenario's `Game` through `SharedModel`) and runs the real-model
  scenarios from `mistralrs_backend::tests` and `game::tests` in turn, each with
  its own time limit and printed elapsed time, to keep the full test suite inside
  the `AGENTS.md` five-minute budget. NPC scenarios use `RealNpcsOnly`:
  the player agent and the GM are scripted, the NPCs are the real model;
  `RealPlayerOnly` (the "routing" scenario) makes the player agent the real model; both
  use `mechanical_gm` for the GM.
- `game::tests::real_model_gm_resolves_a_look_and_a_spoken_line` (the "gm turns" scenario) has the
  real GM resolve a look and a spoken line. `real_model_gm_regroups_characters` (ignored test
  `the_gm_regroups_characters_as_they_move`) puts three moves to the GM, each from its own known
  start, and reads who shares an interaction group afterwards; it is an open requirement (plans/agent-tuning.md).
  The creation scenario ends at the GM opening; committed-take cases share the player-routing scenario.
- Set `CAIRNWORLD_GM_PROMPTS=1` in the standalone risky-save and long-move tests to print the exact
  GM input from the recorded inference, verified against the hash recorded by the backend.
- `game::tests::each_kind_of_agent_is_offered_its_tools` (scripted, `one_request_per_kind_of_agent`)
  checks the tools the GM, player, asked player and NPC are each offered. Tools are exercised only
  by the real requests of the other device scenarios, not by asking the model to call them by name.
- `src/lib.rs` exports Leptos's required islands `hydrate()` entrypoint, which
  initializes the island hydrator before the generated loader invokes each
  island. `npm run test:hydration` builds the frontend and explicitly runs
  `web::tests::browser_checks` (excluded from ordinary unit-test runs because it
  requires the built package and Chrome). Each script is timed (no limit of
  ours; Playwright's own waits report a stuck page by name);
  `CAIRNWORLD_BROWSER_ONLY=check_a.cjs,check_b.cjs` runs just those scripts. The scripts connect to one shared Chrome
  (`scripts/browser_server.cjs`), each with its own context. They run in turn (`run_browser_scripts`), because any
  database write wakes every open inspector and checks count its reads; only checks that write nothing, and the
  injected-error runs, go beside them.
  Rust supplies the production `GamePage`, page shell, loader and assets, plus a real store/session/router
  for inspection. `scripts/browser_check.cjs` shares browser startup and error
  handling across the loading, player-chat, Developer Mode and world-detail
  scripts. Its `forward()` proxy relays a real incoming request's method,
  body and content-type verbatim when a script gives it no explicit synthetic
  body (rather than always issuing a GET), and uses `redirect: "manual"` to
  relay the real status and `Location` header instead of `fetch()`'s default
  auto-follow - required for `check_world_detail.cjs`, which exercises the
  developer-mode toggle's real `<form method="post">` submission and its real
  HTTP 303 through to the browser, not a fabricated fixture. Checks
  cover ready-page reload, bounded chat layout, focus and scroll, activity,
  transcript reload/reconnect, disconnects, exact inference text/action
  display while retaining the draft and one usable chat socket, and the
  developer-mode warning modal's open/cancel/confirm flow against real
  production routes. Negative cases
  inject browser exceptions, console errors and missing resources and require
  failing subprocess exits. Node scripts only supply controlled chat events and
  fixture history, not handwritten Leptos markup or inspection JSON. These are
  browser integration checks; the model-driven game and production socket-handler
  acceptance tests remain separate. No OAuth or model is needed for this suite.
- `src/ui.rs` and `src/lib.rs` - the shared, serializable browser chat event
  types and the small Leptos island used by the game page. The server projects
  the durable transcript into the island as opaque children; WASM hydrates only
  live input, transport, and subsequent entries. It keeps the input editable
  while a turn runs, disables only submission, and scrolls the chat on live
  additions. Its snapshot cursor lets the server fill the race between SSR and
  the live socket. This keeps SSR history and browser state from competing
  during hydration. This is the sole browser chat implementation; the page contains
  no parallel handwritten JavaScript loop.
  The loading island displays the complete server startup error when available
  rather than hiding it behind an HTTP status.
  `DeveloperModeEnableButton` renders a native dialog and confirmation form;
  HTML commands open/cancel it before hydration. Confirmation uses the normal
  POST to `/world/{id}/developer-mode`. The browser check holds JavaScript assets
  while opening/cancelling, then releases them before confirming.
  `ChatEntry`/`ServerEvent::Entry` carry an optional `id` and `chat_turn_id`
  for Developer Mode's chat-entry inspect button (design.md: Developer Mode).
  `web.rs::play_connection` tracks a message-id cursor across the whole
  connection and, after a player turn or a narration broadcast fires,
  `send_new_entries` re-fetches everything past that cursor through
  `Game::player_chat_after` (the same query SSR and reconnect use) rather than
  forwarding the bare broadcast text - a live entry is inspectable as soon as
  it is sent, not only after a page reload re-resolves it. Wake-ups are coalesced
  before fetching history; lag recovers stored entries through the same cursor
  and reports any missed error notifications. `message.trigger_chat_turn_id` records the
  chat turn a player message began, since no inference exists yet at that point
  to resolve it through; every other entry resolves its chat turn via
  `source_inference_id`.
  When Developer Mode is on, `PlayerChat` renders a two-column layout: the
  chat stays on the left, and clicking an inspectable entry (a `cursor-pointer`
  affordance marks these; a delegated click listener on `#chat` reads
  `data-inspect-chat_turn` from both live and SSR'd entries so the static
  history needs no reactivity of its own) opens `inspect_pane` on the right,
  a client-side `RwSignal<Option<InspectSelection>>` covering all four views
  user_declarations.md's Developer Mode section calls for; switching between
  them only re-fetches and re-renders the pane, never navigating or touching
  the chat's websocket. Its native URL/history adapter reports a listener or
  URL-serialization failure visibly rather than silently leaving navigation
  partially active; Back and Forward restore the existing pane selection
  without inserting replacement history entries.
  Chat-entry turn URLs retain the durable entry id (`entry=`), and the turn
  visibly retains that selected-entry context rather than relying on repeated
  text to identify it.
  - The turn view (`InspectSelection::ChatTurnRecord`) fetches
    `/world/{id}/inspect/chat_turns/{id}` and renders every inference in that
    turn's tree as its actor and generated output. A generated tool call
    contains its Rust execution result and any linked GM decision; it is not
    repeated as a separate action/message summary. Child inference links retain
    the agent turn nesting.
  - The inference view (`InspectSelection::Inference`) fetches
    `/world/{id}/inspect/inferences/{id}` and renders the same `InferenceCard`
    standalone, plus a link back to its turn - clicking an "inference N" badge
    anywhere (turn view, agent history) opens this, matching "messages in the
    debug view should link to an inference view."
  - The chat history view (`InspectSelection::History{chat_id, entry_id}`, URL `?inspect=history&chat=&entry=`;
    `HistoryWindow` from the server picks the view) fetches `/world/{id}/inspect/history?chat=&entry=` and shows the
    chat in layers. `ui/history.rs`'s `HistoryList` is generic over a form's rows and cursors (`HistoryItem`) and
    knows nothing about what a row shows: it loads the page above or below from its form's route when
    `ui/sentinel.rs`'s `watch_sentinel` (also used by the chat graph) sees its `IntersectionObserver` sentinel; rows
    are keyed by what they show so a row already shown is kept, a page opened at an entry scrolls that entry into
    view first, and rows added above keep what was on screen where it was (`scripts/check_history_scroll.cjs`
    holds that request and measures a row before and after). A world change does not reload an open history:
    `LiveInspector` counts it and the list reads again from its earliest still-running inference, or else its
    last entry, to the end, leaving the rows before it and the scroll position alone (the same script adds a
    reply to the long chat and checks both). A caller passes the row renderer. A player, NPC or role agent is one
    chat, shown by `AgentHistoryView` with entries only. A GM chat is shown by `ui/gm_history.rs`'s
    `GmHistoryView`, which implements `HistoryItem` for path rows and adds a junction row (`data-crossing`) where
    the path passes into another chat, as a barrier: the chat before above it, the chat after below it (each with its
    group's colour and members, `ChatBlock`) and between them a button (`data-alternative-chat`) for each chat the path did
    not follow, an arrow to the right for a split or from the right for a merge, with the characters who go or come, opening
    that chat at its side of the barrier. `StartRow` (`data-start`) lists the first chat's starting members. Both share the entry rows
    (raw messages with compaction summaries and inference failures inlined where they occurred) and the
    headline, the chat's agent. `EntryRow` makes every entry, including one that shows nothing (an inference whose
    reply is the message after it), a row with `history-entry-{entry id}` that a link opens the history at and
    highlights; a summary's `id` is its entry's. A summary entry's heading names every one of its `covered_ranges` as
    `chat {id} #{first}-#{last}` - each range's own chat_id and
    first_position, not only its last_position, since a summary made after a
    merge can cover ranges from more than one chat.
  - The world object/agent navigator (`InspectSelection::Agents`/`Objects`,
    `AgentsList`/`ObjectsView`) is always reachable from the pane header and
    fetches `/world/{id}/inspect/agents` (the agents that are not game masters) or a stable cursor page from
    `/world/{id}/inspect/objects`. The object index is ordered by typed
    `(type, id)` keys; the server filters name/type/ID searches before paging,
    and returns typed relationship targets (current holder/type, interaction group,
    location, connection, and members) as direct `?inspect=objects&type=…&id=…`
    links. The browser appends each requested page and preserves the active
    search while doing so; selecting a relationship reloads its exact target
    and highlights it. `ObjectsView` reads again what it shows whenever `DataChanged` counts up
    (`ObjectList::read_shown`: the same query, as many objects as are shown and on to the end if the list already
    reached it); the list is keyed by each object's contents, so only an object that changed or is new is drawn, the
    header reads from the same data, and the search typed and the pages loaded are left alone. The browser anchors
    scrolling to the rows that remain. `scripts/check_developer_mode.cjs` checks that an unchanged row remains the
    same element and scrolling after a rename retains the reader's position.
  History and inference views label an agent's own messages by who it is (the character for an NPC, "Name's agent" for a player agent, Game Master) and a tool answer "Tool result", once. `InferenceCard` lists the recorded tool definitions (name, description, schema) in an expandable "Tools" section above the input, shows reconstructed input before output, rendering a GM
  `Current scene packet` as labelled scene fields rather than JSON. Its model
  prompt, token usage and verification evidence live in the top-right `…`
  technical popover. Per-node usage and the cumulative current-Turn total are
  omitted when usage was not recorded rather than showing a misleading zero.
  `ContentBlock` renders model/message content without collapsing it to one
  string. Plain text and scene facts are copyable; a tool call leads with its
  name and arguments, while its execution result and linked GM decision are
  nested beneath it in a Turn. Opaque call IDs remain durable relationships and
  are not rendered. The HTTP endpoints still serialize `RecordedInference` for
  developer clients, but the human pane does not render transport JSON or its
  opaque hashes. Copy controls are compact accessible icons beside the exact
  text they copy.
  Step 6's live updates implement design.md's Live inspection protocol in
  full (Developer Inspection plan slice A). Each `World` owns its
  `broadcast::Sender<DevEvent>` from construction; there is no channel map or
  publisher in `Store`. `web::inspect_events` subscribes to this world channel
  before its initial access query, so model loading does not block inspection
  and a membership/mode change cannot fall between checking and listening.
  `Store::access_for(viewer_id, world_id) -> Access { active_member,
  developer_mode }` is the one indexed query behind every inspection
  authorization decision - both `inspecting` (HTTP routes) and the websocket
  build on it, so membership and mode stay authoritative from one source
  rather than a cache. `inspection::DevEvent` and
  `HistoryPage` are shared wire types for the runtime, routes and
  hydrated browser, rather than mirrored server/browser types.
  `World::set_developer_mode` and `remove_member` perform the authorized write
  and then publish its notifications. `context::Inference` retains a recorded
  inference's IDs and world channel from start through tokens and completion;
  finishing consumes that value. `run_prompt_parts` wraps the backend token callback,
  while chat/summary/replay paths publish completion after their respective
  transactions. `InferenceScheduler` passes the same channel into deferred jobs,
  including startup-resumed jobs. The Mistral backend only records prompt
  evidence; it has no world lookup or live-notification responsibility.
  `DevEvent` adds `AccessChanged` (a wake-up published
  after `set_developer_mode`/`remove_member` commit, never itself an
  authorization decision), `ChangedObject { chat_turn_id, inference_id }` (published
  by the operation after its inference/action completion commits), and
  `ResyncRequired { skipped }`, and `DataChanged`: the database reports each commit of game data (`Store::open` puts
  a commit hook and an update hook on its one connection: a transaction that changed a table other than the session
  library's `tower_sessions` bumps `Store::changes()` once at commit, a rollback forgets it), and
  `dev_events_connection` forwards each bump as a content-free `DataChanged` (to a viewer still in Developer Mode, after
  the same access recheck), and sends one `DataChanged` as soon as a connection is active (`DevSubscriptions` are
  subscribed before the access query), so a view that read before the socket was listening reads again. The pool has
  one connection, so a reader woken by it cannot run before the commit is complete. The pane counts them in `data_changes`; each view reads what is new when it counts up
  (`ui/refresh.rs`'s `refresh_when_changed` runs a fetch once per burst, with one more after it if changes arrived
  meanwhile). So far an open history (`HistoryList`), the chat graph, the objects view and the Agents tab (`AgentsList`
  owns the list it was opened with) update this way; the turn and inference views read their record again on `Changed`. `Token` now carries `offset` (the emitted
  UTF-8 byte count before this chunk, tracked by
  `context::run_prompt_parts` for every backend), letting a receiver that
  missed earlier chunks tell its accumulated text is short.
  `web.rs::inspect_events`/`dev_events_connection` retains `Store`/viewer/
  world identity and re-runs `access_for` before every private outbound
  frame (plain query, then plain `socket.send`, never a transaction or lock
  held across the send): a removed member's connection closes, a disabled
  mode sends `DeveloperModeChanged { enabled: false }` and suppresses
  everything else, and `RecvError::Lagged` rechecks access, sends the
  current mode, and - only if still authorized - `ResyncRequired` instead of
  continuing silently. A query or send failure logs full context and
  terminates the connection. On the client, `connect_dev_events`
  (hydrate-only, one per `PlayerChat` island) owns its `WebSocket` through a
  `DevSocket` handle (`Rc<RefCell<Option<DevSocket>>>`, matching the
  existing player-chat socket's ownership pattern); `on_error`/`on_close`
  report a visible `dev_error` with a `Reconnect` control
  (`dev_reconnect_nonce`) whose click bumps the nonce, closing the previous
  socket and re-running the same subscribe/snapshot handshake. Final
  teardown on navigation/unload is the browser's own, same as the existing
  player-chat socket - `wasm_bindgen::closure::Closure` cannot be held in
  Leptos's `Send + Sync`-bound `on_cleanup` without `unsafe`, which
  coding_standards.md forbids.
  `inspect_pane` tracks a `generation: RwSignal<u64>` bumped on every
  selection change; `fetch_selection` tags its request with the active
  generation, and a reply that arrives after the pane has moved on changes
  nothing, the pane's error message included (`ViewRequest::read`; a view that
  owns its error message reads through `fetch_json`). A `ChangedObject` event matching the open view refetches immediately, or - if
  a fetch for the current generation is already in flight
  (`fetch_in_flight`) - marks `invalidated_during_fetch` so the just-landed
  snapshot is refetched once more rather than trusted (never a refetch loop).
  `live_tokens` marks a byte-offset gap inline (`"…missing…"`) rather than
  silently rendering a short prefix as whole. `InferenceCompleted` refreshes
  either the open turn or a standalone inference view opened on that same
  inference. `ResyncRequired` shows a persistent `resync_notice`, clears
  `live_tokens`, and reloads the current selection (an open history or chat graph counts up `data_changes` and reads
  again in place instead, `LiveInspector::refetch`). `DeveloperModeChanged {
  enabled: false }` clears all pane state (`data`/`error`/`resync_notice`/
  `live_tokens`) and the selection itself, not just hiding the pane -
  independent of, and without touching, the chat's own websocket.
  Both the "Input" panel (turn/inference views) and the raw history show the
  exact, untruncated `request.messages`/message content, reasoning, and
  post-template `model_prompt` when recorded. `inspection::DevEvent` and
  `inspection::HistoryPage` are shared by the server and hydrated
  browser; inspect views render those shared records rather than maintaining
  narrower client-side wire mirrors. All inspect-pane code is
  `#[cfg(feature = "hydrate")]`-only, since it never renders anything
  server-side.
- `style/app.css`, `package.json`, and `package-lock.json` - Tailwind CSS 4
  with daisyUI's maintained component/theme layer. The default `forest` theme
  establishes the dark palette; the shared Leptos markup uses responsive
  layout primitives for the landing, management and chat pages. The chat's
  bounded central workspace leaves the page structure extensible for future
  developer inspection panels without inventing one early. `npm run
  build:frontend` runs the WASM package build followed by the stylesheet build,
  ensuring cargo-leptos's default blank CSS output cannot overwrite
  `/pkg/cairnworld.css`. Hydrated pages explain that live chat requires
  JavaScript when it is disabled.
- `Cargo.toml` - separates server (`ssr`) dependencies from the WASM
  `hydrate` target. `cargo-leptos build` builds both targets and emits the
  package consumed by the game-page hydration script. `disable-erase-components`
  keeps cargo-leptos's debug frontend rendering compatible with ordinary Cargo
  server/test builds; otherwise they disagree on hydration markers.
