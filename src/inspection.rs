//! The data shared between the server and the browser for Developer Mode
//! (user_declarations.md's "Developer Mode"): plain, `Serialize`/`Deserialize`
//! records of inferences, turns, raw agent history and world objects, with no
//! server-only dependency (sqlx, tokio, mistralrs). `store.rs` builds these
//! from the database and re-exports them; `ui.rs` renders them directly, so
//! the browser sees exactly the same shape the server produced - no
//! hand-mirrored, narrower struct in between that could silently drop a field.

use serde::{Deserialize, Serialize};

// --- Model request/response (moved from llm.rs, which re-exports these) ---

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Request {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub sampling: Sampling,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Response {
    pub content: Content,
    pub reasoning: String,
    pub usage: Usage,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "value")]
pub enum Content {
    Text(String),
    ToolCalls(Vec<ToolCall>),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum Role {
    /// The agent's standing directive. Only the first message of a request.
    System,
    User,
    Assistant,
    Tool,
    /// A GM narration delivered into this history. Every character present sees
    /// it; a backend presents it to the model as input attributed to the GM.
    Narration,
    /// Words a character said, delivered to each actual hearer. The message
    /// holds only the words; readers attribute them from its speech record.
    Speech,
}

/// Why a message was added to a chat history. This does not alter its model
/// role: an instruction remains a user turn to the model while inspection
/// names its actual game-side source.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrigin {
    #[default]
    Conversation,
    Instruction,
}

impl MessageOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Instruction => "instruction",
        }
    }
}

impl std::str::FromStr for MessageOrigin {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "conversation" => Ok(Self::Conversation),
            "instruction" => Ok(Self::Instruction),
            _ => Err(format!("unknown message origin {value:?}")),
        }
    }
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::Narration => "narration",
            Role::Speech => "speech",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Message {
    pub role: Role,
    /// Game-side provenance; the backend still uses `role` for the model.
    #[serde(default)]
    pub origin: MessageOrigin,
    pub content: MessageContent,
    pub reasoning: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", content = "value")]
pub enum MessageContent {
    Text(String),
    ToolCalls(Vec<ToolCall>),
    ToolResult {
        tool_call_id: String,
        content: String,
    },
    /// An utterance in a hearer's history: the speaker's authored text with
    /// who said it kept as structure.
    Speech(SpeechContent),
}

/// Speech as one character said it. The names are frozen at the time, and the
/// text is not rewritten to add the speaker.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SpeechContent {
    pub speaker_id: i64,
    pub speaker: String,
    pub addressee_id: Option<i64>,
    pub addressee: Option<String>,
    /// `say` or `whisper`.
    pub kind: String,
    /// What the GM showed hearers before the text, if anything.
    pub prefix: Option<String>,
    pub text: String,
}

impl SpeechContent {
    /// What a player reads: the GM's prefix, then the authored text.
    pub fn display(&self) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix} {}", self.text),
            None => self.text.clone(),
        }
    }
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            origin: MessageOrigin::Conversation,
            content: MessageContent::Text(content.into()),
            reasoning: String::new(),
        }
    }

    pub fn assistant(content: Content, reasoning: String) -> Self {
        let content = match content {
            Content::Text(content) => MessageContent::Text(content),
            Content::ToolCalls(calls) => MessageContent::ToolCalls(calls),
        };
        Self {
            role: Role::Assistant,
            origin: MessageOrigin::Conversation,
            content,
            reasoning,
        }
    }

    pub fn tool_result(tool_call_id: String, content: String) -> Self {
        Self {
            role: Role::Tool,
            origin: MessageOrigin::Conversation,
            content: MessageContent::ToolResult {
                tool_call_id,
                content,
            },
            reasoning: String::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Sampling {
    pub temperature: f32,
    /// Nucleus, top-k, and minimum-probability cutoffs. `None` leaves that
    /// truncation off; sampling the full distribution of a small model at a
    /// normal temperature produces incoherent tails.
    pub top_p: Option<f32>,
    pub top_k: Option<usize>,
    pub min_p: Option<f32>,
    /// One-shot penalty applied to tokens that have already appeared.
    pub presence_penalty: Option<f32>,
    pub enable_thinking: bool,
    /// Fixes the sampler's random draws so the same request gives the same
    /// output. Tests set it; production leaves it unset, and an unset seed stays
    /// out of the record so existing inference hashes do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Usage {
    pub input_tokens: usize,
    pub output_tokens: usize,
}

// --- Chat history prompt parts (moved from store.rs, which re-exports these) ----

/// One stored piece of a model's input: static text, a range of chat messages, a summary or
/// interaction group provenance. An inference stores an ordered list of them and its request is
/// rebuilt from that list.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PromptPart {
    /// Frozen interaction group provenance for a historical chat, presented as a user turn.
    Provenance {
        provenance: i64,
    },
    Text {
        text: i64,
        role: Role,
    },
    /// Current state supplied for this inference, folded into the leading
    /// system message without becoming conversation history.
    Context {
        context: i64,
    },
    Tools {
        text: i64,
    },
    Summary {
        summary: i64,
    },
    Messages {
        messages: PositionRange,
    },
}

/// Live Developer Mode event shared by the server and hydrated browser.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DevEvent {
    DeveloperModeChanged {
        enabled: bool,
    },
    AccessChanged,
    InferenceStarted {
        inference_id: i64,
        agent_id: i64,
        chat_turn_id: Option<i64>,
        parent_inference_id: Option<i64>,
    },
    Token {
        inference_id: i64,
        offset: usize,
        text: String,
    },
    InferenceCompleted {
        inference_id: i64,
        error: Option<String>,
    },
    Changed {
        chat_turn_id: Option<i64>,
        inference_id: Option<i64>,
    },
    /// Game data changed somewhere: a view asks for what it shows that is new. It names no world, chat or table.
    DataChanged,
    ResyncRequired {
        skipped: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PositionRange {
    pub chat_id: i64,
    pub first_position: i64,
    pub last_position: i64,
}

// --- Developer Mode inspection view types (moved from store.rs) -----------

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum RecordedOutcome {
    Running,
    Response(Response),
    Error(String),
}

/// Independent evidence captured at the model boundary for a rendered prompt.
/// `None` on an inference means that backend did not supply prompt evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptEvidenceView {
    pub format_id: i64,
    pub rendered_at: String,
    pub prompt_hash: String,
    pub tokens_hash: String,
    pub max_output_tokens: usize,
}

/// The complete stored record of one model agent turn.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecordedInference {
    pub id: i64,
    pub agent_id: i64,
    pub chat_id: i64,
    pub history_entry_id: i64,
    pub chat_turn_id: Option<i64>,
    /// The inference whose tool call caused this one, resolved by joining
    /// this inference's agent turn back to its parent_tool_execution_id
    /// (design.md's actual nesting link, replacing the old direct
    /// inference-to-inference pointer). `None` for a root or deferred
    /// agent turn's inference, which has no requesting tool call.
    pub parent_inference_id: Option<i64>,
    /// Set only for a deferred compaction caused by a completed inference.
    pub cause_inference_id: Option<i64>,
    pub prompt_parts: Vec<PromptPart>,
    pub request: Request,
    pub model_prompt: Option<String>,
    pub prompt_evidence: Option<PromptEvidenceView>,
    pub outcome: RecordedOutcome,
    pub model: String,
    pub duration_ms: Option<u64>,
}

/// One chat entry an inference produced, with its provenance for the developer view.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct InferenceMessage {
    pub id: i64,
    pub role: Role,
    /// The tool_execution this entry answers, when it is a tool result.
    pub answers_tool_execution_id: Option<i64>,
}

/// One action (tool call) an inference produced, with its provenance for the
/// developer view - resolved from `action`/`tool_execution` join, not stored
/// on the inference row itself.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecordedAction {
    pub id: i64,
    pub call_id: Option<String>,
    /// The GM inference that approved a character action, when one
    /// arbitrated it (resolved through its approving tool_execution).
    pub approval_inference_id: Option<i64>,
    pub tool: String,
    pub args: String,
    pub result: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatTurnSummary {
    pub id: i64,
    pub trigger: String,
    pub started_at: String,
    pub inference_count: i64,
}

/// One turn as Developer Mode shows it: its inference tree, and the earlier
/// turns whose events caused it (an NPC reply is caused by the speech it
/// answers).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatTurnInspection {
    /// What began the turn, e.g. `player message`, or `npc response` for an
    /// NPC's decision (a proposal, not an action) and `npc speech` for the
    /// approval of one.
    pub trigger: String,
    pub caused_by: Vec<i64>,
    pub nodes: Vec<ChatTurnNode>,
}

/// One inference in a chat turn tree, with the entries it produced. The tree
/// shape comes from each node's `RecordedInference::parent_inference_id`, a
/// derived field resolved from `agent turn.parent_tool_execution_id` (see its
/// own doc comment) - not a raw `inference` table column.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatTurnNode {
    pub inference: RecordedInference,
    pub messages: Vec<InferenceMessage>,
    pub actions: Vec<RecordedAction>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AgentInfo {
    pub id: i64,
    /// The agent's one chat, which opens its history.
    pub chat_id: i64,
    pub role: String,
    pub character_name: Option<String>,
    /// The interaction group a GM agent is or was the GM of, as named when its chat closed.
    pub interaction_group_name: Option<String>,
}

/// One entry of a raw agent history page. Raw messages, summary markers that
/// anchor after a message, and failed inferences appear in recorded order.
/// Distinct from context assembly: no summary folding.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum RawHistoryEntry {
    Message {
        id: i64,
        role: Role,
        origin: MessageOrigin,
        content: MessageContent,
        reasoning: String,
        source_inference_id: Option<i64>,
        answers_tool_execution_id: Option<i64>,
        /// The tool result answers a call whose arguments Rust rejected: the
        /// model produced an invalid call. Never normal; worth investigating.
        /// The model's invalid output: a rejected tool call or a refused reply.
        output_rejected: bool,
    },
    Summary {
        /// The history entry, as a message's `id` is.
        id: i64,
        covered_ranges: Vec<PositionRange>,
        inference_id: i64,
        text: String,
        reason: String,
        retained_messages: i64,
        /// The inference that made this compaction due: the rejected request
        /// of a capacity recovery, or the reply that crossed the threshold.
        cause_inference_id: Option<i64>,
    },
    /// An inference of this agent that is not in its chat. A running one shows
    /// that it is working; a failed one shows its error; a successful side
    /// inference shows its reply, which the agent never sees in later calls.
    /// Any other successful inference is shown by the reply message it wrote.
    Inference {
        id: i64,
        history_entry_id: i64,
        error: Option<String>,
        aside: Option<MessageContent>,
        running: bool,
    },
}

/// One page of the world's GM chats, newest first: the nodes of Developer Mode's graph. The browser keeps
/// the pages it has loaded and draws the graph from them; the server keeps no layout state.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatGraphPage {
    /// The newest GM chat when the view opened. Each later page request sends it back, so chats made
    /// since then do not shift the pages.
    pub snapshot: i64,
    pub nodes: Vec<ChatGraphNode>,
    /// Ask for the next, older page with `before` set to this; absent on the oldest page.
    pub next_before: Option<i64>,
}

/// A GM chat in the graph. Its `sources` are the older chats it continues, in order: a split gives one,
/// a merge gives several.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatGraphNode {
    pub chat_id: i64,
    pub interaction_group_id: i64,
    /// The group's name when this chat ended, or its name now while the chat is current: a group can be renamed,
    /// and each chat says what the group was called then.
    pub interaction_group_name: String,
    /// True while the group still uses this chat; false once its characters changed and a newer chat
    /// replaced it.
    pub current: bool,
    pub sources: Vec<ChatSource>,
    /// Who was in the chat: recorded when it closed, or the group's characters while it is current.
    pub participants: Participants,
}

/// What a graph a browser holds is missing: the chats made since the newest it holds, oldest first, and the
/// chats it holds that were current, as they are now (a chat stops being current once a newer one replaces it).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatGraphUpdate {
    pub newer: Vec<ChatGraphNode>,
    /// More chats are newer than the last of `newer`: the next request continues from it.
    pub more: bool,
    pub current: Vec<ChatGraphNode>,
}

/// What the browser asks for of the chat graph: the newest chats, the chats around one, or the chats from a row.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum ChatGraphWindowRequest {
    Latest,
    Around { chat_id: i64 },
    From { row: i64 },
}

/// A window of the world's GM chat graph: consecutive rows, oldest first, with where each chat is drawn and every
/// edge that crosses the window, including edges with neither end in it. Positions are fixed when a chat is made,
/// so the same chat is in the same row and column in every window.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatGraphWindow {
    /// The first row of the window and the row after its last.
    pub first_row: i64,
    pub end_row: i64,
    /// The world's newest row, or none while it has no GM chat.
    pub latest_row: Option<i64>,
    /// How many columns the world's graph uses, which is the width of the drawing.
    pub width: i64,
    pub chats: Vec<WindowChat>,
    pub edges: Vec<WindowEdge>,
}

/// A chat in a window: where it is drawn and what its label says.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WindowChat {
    pub chat_id: i64,
    pub row: i64,
    pub column: i64,
    pub interaction_group_id: i64,
    /// The group's name when this chat ended, or its name now while the chat is current.
    pub interaction_group_name: String,
    /// True while the group still uses this chat.
    pub current: bool,
    /// Who was in the chat: recorded when it closed, or the group's characters while it is current.
    pub participants: Participants,
}

/// The line from a chat to one of the older chats it continues: it leaves the source, runs down `rail` and
/// arrives at the chat. `group_id` is the group the line is drawn in.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WindowEdge {
    pub chat_id: i64,
    pub ordinal: i64,
    pub source_chat_id: i64,
    pub source_row: i64,
    pub source_column: i64,
    pub chat_row: i64,
    pub chat_column: i64,
    pub rail: i64,
    pub group_id: i64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Participants {
    /// Characters whose role is player character (PC); the rest of `total` are NPCs. A player, like an NPC's
    /// agent, controls a character; it is not another kind of participant.
    pub players: i64,
    /// Every character: player characters and NPCs.
    pub total: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatSource {
    pub chat_id: i64,
    pub through_position: i64,
}

/// How far a history path may read: the newest chat and history entry when its window opened. Every
/// later request carries them back, so chats and entries made since do not move the pages.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct PathBounds {
    pub upper_chat_id: i64,
    pub upper_entry_id: i64,
}

/// Which way a continuation reads along a history path, and what it has already decided.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathWay {
    /// Towards newer entries. The chat the path leaves into was chosen when the path entered this chat
    /// and is kept so the path does not change between requests; a path with none reads to the end of
    /// the chat.
    Later { exit_chat_id: Option<i64> },
    /// Towards older entries; the chat it continues into is chosen on reaching the start of this one.
    Earlier,
}

/// Where one end of a history window resumes: the chat, and the position to read next in `Later`
/// (or the highest position still to read in `Earlier`; -1 once this chat's entries are used up).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct HistoryCursor {
    pub chat_id: i64,
    pub position: i64,
    pub bounds: PathBounds,
    pub way: PathWay,
}

/// How a chat next to a crossing relates to the path.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRelation {
    /// An older chat the later chat of the crossing also continues (a merge).
    Source,
    /// Another chat that continues the earlier chat of the crossing (a split).
    Successor,
}

/// A chat as a junction shows it: the group that used it, and the names of the characters who were in it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatSide {
    pub chat_id: i64,
    pub interaction_group_id: Option<i64>,
    pub members: Vec<String>,
}

/// A chat the path did not follow, which a developer can open instead, at the end or start of it that
/// meets the crossing (`boundary_entry_id`; none when that chat has no entry there).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatLink {
    pub chat: ChatSide,
    pub relation: ChatRelation,
    /// The characters who travel between the crossing and `chat`: who left for it after a split, who came
    /// from it into a merge. Empty when the chat is a group's continuation with other characters.
    pub characters: Vec<String>,
    pub boundary_entry_id: Option<i64>,
}

/// The place in a history where it passes from one chat to the next: the path's own two chats and the
/// other chats around them.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Crossing {
    pub earlier: ChatSide,
    pub later: ChatSide,
    pub alternatives: Vec<ChatLink>,
}

/// One row of a continuous history: an entry of a chat, a crossing between two chats, or the start of the
/// first chat, which says who was in it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum HistoryRow {
    Entry {
        chat_id: i64,
        entry: RawHistoryEntry,
    },
    Crossing(Crossing),
    Start(ChatSide),
}

/// Rows of a history in reading order, oldest first, with where each end continues. Opening a window
/// returns both ends; a continuation returns the end it was asked for. `agents` are the agents of the
/// chats the rows name, so a page can be shown whatever the browser knew before it, including chats made
/// since it opened.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Page<Row, Cursor> {
    pub rows: Vec<Row>,
    pub earlier: Option<Cursor>,
    pub later: Option<Cursor>,
    pub agents: Vec<AgentInfo>,
}

/// A GM chat's history: a path across chats, with crossings between them.
pub type HistoryPage = Page<HistoryRow, HistoryCursor>;

/// A player, NPC or role agent's chat history: the entries of the one chat.
pub type LinearPage = Page<RawHistoryEntry, LinearCursor>;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Earlier,
    Later,
}

/// Where one end of a linear chat's window resumes: the position to read next in `Later`, or the highest
/// position still to read in `Earlier`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct LinearCursor {
    pub chat_id: i64,
    pub position: i64,
    pub direction: Direction,
}

/// What opening a chat's history gives, by the kind of chat it is.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum HistoryWindow {
    Linear(LinearPage),
    Path(HistoryPage),
}

/// A stable object kind. Together with the database id this identifies one
/// current game object and makes a relationship navigable without guessing
/// from its display name.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectType {
    Character,
    Connection,
    #[serde(rename = "group")]
    InteractionGroup,
    Item,
    ItemType,
    Location,
}

impl ObjectType {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "character" => Some(Self::Character),
            "connection" => Some(Self::Connection),
            "group" => Some(Self::InteractionGroup),
            "item" => Some(Self::Item),
            "item_type" => Some(Self::ItemType),
            "location" => Some(Self::Location),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Character => "character",
            Self::Connection => "connection",
            Self::InteractionGroup => "group",
            Self::Item => "item",
            Self::ItemType => "item_type",
            Self::Location => "location",
        }
    }
}

/// An opaque stable boundary for the world-object index.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorldObjectCursor {
    pub object_type: ObjectType,
    pub id: i64,
}

/// A typed current-state reference, rendered as a direct object link.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ObjectLink {
    pub object_type: ObjectType,
    pub id: i64,
    pub label: String,
}

/// A verbatim current-state field whose value is not itself an object link.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ObjectField {
    pub label: String,
    pub value: String,
}

/// One current object. Present state only - never a `PromptPart`, never
/// assembled into a model request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GameObject {
    pub object_type: ObjectType,
    pub id: i64,
    pub name: String,
    pub description: String,
    pub gm_notes: String,
    pub storyteller_notes: String,
    pub fields: Vec<ObjectField>,
    pub relationships: Vec<ObjectLink>,
}

/// One stable page of a world's current objects and world-level notes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorldObjects {
    pub name: String,
    pub time: i64,
    pub initial_prompt: String,
    pub storyteller_summary: String,
    pub gm_notes: String,
    pub storyteller_notes: String,
    pub objects: Vec<GameObject>,
    pub cursor: Option<WorldObjectCursor>,
}

/// How far a world being made has got, for the people waiting for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GenerationProgress {
    /// What is being done now, in plain words.
    pub phase: String,
    /// Inferences the model has run for this world so far.
    pub inferences: i64,
    /// Objects made so far, such as "7 locations, 8 connections".
    pub objects: String,
    /// The world is no longer being made: it is ready, or it stopped.
    pub finished: bool,
}
