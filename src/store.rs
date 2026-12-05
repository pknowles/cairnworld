mod authoring;
mod character_effect;
mod character_sheet;
mod character_time;
mod chat_history;
mod content;
mod editing;
mod generation;
#[cfg(test)]
pub(crate) mod graph_acceptance;
#[cfg(test)]
mod graph_fixtures;
mod graph_layout;
mod graph_window;
pub use graph_window::MAX_WINDOW_ROWS;
mod history;
mod history_path;
mod interaction_group;
mod interruption;
mod npc_responses;
mod participants;
mod prompt;
mod reply;
mod review;
mod speech;
use authoring::Holder;
pub use authoring::{Fields, ObjectKind};
pub use character_effect::Effect;
pub use character_sheet::{Attribute, CharacterSheet, Stat};
use character_time::Successor;
pub use character_time::{
    Activity, DescribedArguments, DueWork, Replacement, SHORT_TURN_SECONDS, game_clock,
};
pub use editing::ObjectChange;
pub use generation::{FinishedStep, Generation, GenerationStage};
use history::EntryKind;
pub use history::{AgentChat, PositionRange};
pub use interaction_group::AcceptedInteractionGroupChanges;
pub use npc_responses::{Decision, NpcResponseStep, ResponseCollection, with_eagerness};
pub use prompt::PromptEvidence;
pub use reply::{AFK_AFTER_MISSES, ReplyDeadline};
pub use review::ReviewEntry;
pub use speech::{Hearing, InvalidHearing, MAX_PREFIX_CHARS, SpeakAction};

// Developer Mode's inspection view types are shared with the browser; see
// crate::inspection's doc comment. Re-exported here since this module's
// queries build and return them.
pub use crate::inspection::{
    AgentInfo, ChatTurnInspection, ChatTurnNode, ChatTurnSummary, GameObject, InferenceInspection,
    InferenceMessage, MessageOrigin, ObjectField, ObjectLink, ObjectType, PromptPart,
    RawHistoryEntry, RecordedAction, RecordedInference, RecordedOutcome, WorldObjectCursor,
    WorldObjects,
};

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use rand::{Rng, distr::Alphanumeric};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{
    FromRow, Sqlite, SqliteConnection, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    types::Json,
};
use tokio::sync::watch;

use crate::llm::{
    Content, Message, MessageContent, Request, Response, Role, Sampling, ToolCall, ToolDefinition,
    Usage,
};
use crate::scenario::{
    Connection as ScenarioConnection, InteractionGroup as ScenarioInteractionGroup, Item, ItemType,
    Location, Notes, Npc, Scenario,
};
use cairnworld::world_page::InvitationStatus;

/// The result of `Store::access_for`, the one indexed query every inspection
/// authorization decision is based on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub active_member: bool,
    pub developer_mode: bool,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    /// Counts the commits that changed game data. The database reports each one itself (see `open`), so
    /// nothing that writes has to announce it.
    changes: Arc<watch::Sender<u64>>,
}

/// The session library's table: a request refreshes its session there, which is not game data.
const SESSION_TABLE: &str = "tower_sessions";

/// Hash model input without game-side provenance. Preserve the original wire
/// shape so saved inference hashes still verify when inspection gains metadata.
fn inference_input_hash(request: &Request) -> Result<String> {
    #[derive(Serialize)]
    struct InputMessage<'a> {
        role: &'a Role,
        content: &'a MessageContent,
        reasoning: &'a str,
    }
    #[derive(Serialize)]
    struct Input<'a> {
        messages: Vec<InputMessage<'a>>,
        tools: &'a [ToolDefinition],
        sampling: &'a Sampling,
    }
    let input = Input {
        messages: request
            .messages
            .iter()
            .map(|message| InputMessage {
                role: &message.role,
                content: &message.content,
                reasoning: &message.reasoning,
            })
            .collect(),
        tools: &request.tools,
        sampling: &request.sampling,
    };
    let bytes = serde_json::to_vec(&input).context("serializing inference input")?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

/// A test database at a unique path that nothing deletes: its recorded
/// inferences are the telemetry for debugging a failure or a model run. Each
/// test process gets its own directory under `target/tmp/test-databases`;
/// `scripts/run-tests.sh` replaces them at the start of the next whole-suite run.
/// Where tests keep their scratch files: inside the project, not the system
/// temporary directory, so nothing depends on the environment and a reboot
/// cannot delete a run's files.
#[cfg(test)]
pub(crate) fn test_scratch_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("tmp")
}

/// A scratch directory removed when dropped, including when its test fails, so
/// failed runs do not leave files behind.
#[cfg(test)]
pub(crate) struct ScratchDir(std::path::PathBuf);

#[cfg(test)]
impl ScratchDir {
    pub(crate) fn new(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = test_scratch_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("creating scratch directory");
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An empty database with every migration applied, named by the migrations it holds so a changed
/// migration makes a new one. Running 33 migrations took a quarter of a second per test and slowed
/// down further when tests ran at once, so tests copy this instead. Built once, by whichever test
/// needs it first, in a file other test processes can reuse.
#[cfg(test)]
fn migrated_template(directory: &std::path::Path) -> &'static std::path::Path {
    use std::hash::{Hash, Hasher};
    static TEMPLATE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for migration in sqlx::migrate!("./migrations").iter() {
            (migration.version, &*migration.checksum).hash(&mut hasher);
        }
        let template = directory.join(format!("template-{:016x}.sqlite", hasher.finish()));
        if template.exists() {
            return template;
        }
        let scratch = ScratchDir::new("migrating-test-database");
        let building = scratch.path().join("template.sqlite");
        let built = building.clone();
        // Its own thread and runtime: the test that needs this is already inside one.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("building the template's runtime")
                .block_on(async {
                    let store = Store::open(&built).await.expect("migrating the template");
                    store.pool.close().await;
                })
        })
        .join()
        .expect("migrating the template");
        match std::fs::hard_link(&building, &template) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("publishing the migrated template: {error}"),
        }
        template
    })
}

/// A database for one test, kept apart from production's (`cairnworld.sqlite`) by its directory
/// and its `.test.sqlite` name, which carries the test's own name. A failing test's stays, marked
/// by a `.failed` file beside it, with every recorded inference, until that test runs again. A
/// passing test removes its own where the system allows it while the store still has it open.
#[cfg(test)]
pub(crate) struct TestDatabase {
    path: std::path::PathBuf,
}

#[cfg(test)]
impl TestDatabase {
    /// A database with every migration applied.
    pub(crate) fn new(prefix: &str) -> Self {
        let database = Self::unmigrated(prefix);
        let directory = database
            .path
            .parent()
            .expect("a test database has a directory");
        std::fs::copy(migrated_template(directory), &database.path)
            .expect("copying the migrated template");
        database
    }

    /// A path where no database exists yet, for tests that apply migrations themselves.
    pub(crate) fn unmigrated(prefix: &str) -> Self {
        use std::{cell::Cell, sync::Once};
        thread_local! {
            static OPENED_BY_THIS_TEST: Cell<u64> = const { Cell::new(0) };
        }
        static CLEANED: Once = Once::new();
        let directory = test_scratch_dir().join("test-databases");
        std::fs::create_dir_all(&directory).expect("creating test database directory");
        CLEANED.call_once(|| {
            // Only database files live here.
            for entry in std::fs::read_dir(&directory).expect("listing test databases") {
                let entry = entry.expect("reading a test database entry").path();
                if entry.is_dir() {
                    std::fs::remove_dir_all(&entry).expect("removing a stray test directory");
                }
            }
        });
        let test: String = std::thread::current()
            .name()
            .unwrap_or("unnamed-test")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let number = OPENED_BY_THIS_TEST.with(|opened| {
            let number = opened.get();
            opened.set(number + 1);
            number
        });
        if number == 0 {
            // The test is running again: what its last run kept is replaced.
            for entry in std::fs::read_dir(&directory).expect("listing test databases") {
                let entry = entry.expect("reading a test database entry").path();
                let named = entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&format!("{test}.")));
                if named {
                    std::fs::remove_file(&entry).expect("removing the test's earlier database");
                }
            }
        }
        Self {
            path: directory.join(format!("{test}.{prefix}-{number}.test.sqlite")),
        }
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(test)]
impl Drop for TestDatabase {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // The database may still be open, so it cannot be renamed; a marker says it failed.
            let _ = std::fs::write(format!("{}.failed", self.path.display()), "");
            return;
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

/// A scratch database in which one owner has installed the hut scenario
/// (`testdata/hut_scenario.json`), built with the real store operations. Tests
/// destructure it and keep `db` bound so the database file lasts the test.
#[cfg(test)]
pub(crate) struct TestWorld {
    pub(crate) db: TestDatabase,
    pub(crate) store: Store,
    pub(crate) owner: User,
    pub(crate) scenario: crate::scenario::Scenario,
    pub(crate) installed: InstalledWorld,
}

#[cfg(test)]
impl TestWorld {
    pub(crate) async fn hut(prefix: &str, owner_email: &str, owner_name: &str) -> Self {
        let db = TestDatabase::new(prefix);
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user(owner_email, owner_name)
            .await
            .unwrap();
        let scenario = crate::scenario::Scenario::hut();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        // An idle NPC is asked what to do when its time comes, so a test that is not about
        // that parks its NPCs far in the future.
        sqlx::query("UPDATE character SET move_ready = ?1, action_ready = ?1 WHERE role = 'npc'")
            .bind(NPCS_PARKED)
            .execute(&store.pool())
            .await
            .unwrap();
        Self {
            db,
            store,
            owner,
            scenario,
            installed,
        }
    }
}

/// When parked NPCs next need the world: never, within a test.
#[cfg(test)]
pub(crate) const NPCS_PARKED: i64 = 1_000_000;

/// A new interaction group in the world's first location, with its own chat continuing `sources`
/// (each a chat and the last position of it that this chat continues). A group always has a character, so
/// the group has one new NPC named for it. Returns the new chat's ID.
#[cfg(test)]
pub(crate) async fn add_test_chat(
    store: &Store,
    world_id: i64,
    name: &str,
    sources: &[(i64, i64)],
) -> i64 {
    add_test_group(
        store,
        world_id,
        name,
        &[&format!("Member of {name}")],
        sources,
    )
    .await
    .1
}

/// `add_test_chat` with the given named characters as the group's members. Returns the group and its chat.
#[cfg(test)]
pub(crate) async fn add_test_group(
    store: &Store,
    world_id: i64,
    name: &str,
    members: &[&str],
    sources: &[(i64, i64)],
) -> (i64, i64) {
    let location_id: i64 =
        sqlx::query_scalar("SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1")
            .bind(world_id)
            .fetch_one(&store.pool())
            .await
            .unwrap();
    let mut transaction = store.pool().begin().await.unwrap();
    let (interaction_group_id, chat_id) =
        Store::spawn_interaction_group_chat(&mut transaction, world_id, location_id, name, sources)
            .await
            .unwrap();
    for member in members {
        Store::insert_npc(
            &mut transaction,
            world_id,
            interaction_group_id,
            &crate::scenario::Npc {
                name: member.to_string(),
                interaction_group: name.to_string(),
                position: "in the middle of the room".to_string(),
                description: "A test character.".to_string(),
                background: String::new(),
                motive: String::new(),
                ambition: String::new(),
                sheet: serde_json::json!({}),
                notes: Notes::default(),
            },
        )
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();
    (interaction_group_id, chat_id)
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub display_name: String,
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct PlayerAgent {
    pub member_id: i64,
    pub world_id: i64,
    pub user_id: i64,
    pub character_id: i64,
    pub agent_id: i64,
}

/// One character in `party_presence()`'s result: identity, display name and
/// current online state.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PartyMember {
    pub character_id: i64,
    pub name: String,
    pub online: bool,
}

/// An interaction group's announced online set and any outstanding arrival/departure
/// transition (design.md's `presence_narration`).
#[derive(Clone, Debug, PartialEq)]
pub struct PresenceNarration {
    pub interaction_group_id: i64,
    pub last_announced_character_ids: Vec<i64>,
    pub due_at: Option<String>,
    pub generation: i64,
    pub waiting_for_return: bool,
}

/// One text of a GM narration and the characters of the interaction group who may receive
/// it: `only` limits it to those characters when set, `except` removes some.
pub struct NarrationText {
    pub text: String,
    pub only: Option<Vec<i64>>,
    pub except: Vec<i64>,
}

/// A GM narration ready to deliver.
pub struct Narration {
    pub interaction_group_id: i64,
    /// The inference whose narrate call produced the texts.
    pub inference_id: i64,
    /// The chat turn delivering them; NPC responses to them belong to its
    /// discussion.
    pub chat_turn_id: i64,
    /// The character whose action is narrated, who is not offered a response
    /// to the narration of their own action.
    pub actor: Option<i64>,
    /// Who perceived it: the characters in the interaction group when the GM narrated, wherever they are now.
    pub audience: Vec<i64>,
    /// Whether this is the narration of the interaction group's initial scene.
    pub opens_scene: bool,
    /// Whether every player character who perceives any of the texts is shown
    /// the same one (the global shared-detail rule), which a narration to
    /// chosen characters is not.
    pub players_share: bool,
    pub texts: Vec<NarrationText>,
}

impl Narration {
    /// Limit every text to `audience`, such as the characters who heard
    /// private speech, so no text can describe it to anyone else.
    pub fn restrict_to(&mut self, audience: Vec<i64>) {
        for text in &mut self.texts {
            text.only = Some(match text.only.take() {
                Some(only) => only
                    .into_iter()
                    .filter(|id| audience.contains(id))
                    .collect(),
                None => audience.clone(),
            });
        }
    }
}

#[derive(FromRow)]
struct PresenceNarrationRow {
    interaction_group_id: i64,
    last_announced_character_ids: String,
    due_at: Option<String>,
    generation: i64,
    waiting_for_return: bool,
}

impl TryFrom<PresenceNarrationRow> for PresenceNarration {
    type Error = anyhow::Error;

    fn try_from(row: PresenceNarrationRow) -> Result<Self> {
        Ok(Self {
            interaction_group_id: row.interaction_group_id,
            last_announced_character_ids: serde_json::from_str(&row.last_announced_character_ids)
                .context("decoding announced character ids")?,
            due_at: row.due_at,
            generation: row.generation,
            waiting_for_return: row.waiting_for_return,
        })
    }
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct Invitation {
    pub token: String,
    pub world_id: i64,
    pub max_uses: Option<i64>,
    pub uses: i64,
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct World {
    pub id: i64,
    pub name: String,
    pub owner_id: i64,
    /// Owner-controlled inspection toggle. See `set_developer_mode`.
    pub developer_mode: bool,
    /// The optional seed prompt the owner gave when creating the world.
    pub seed: String,
    /// Initialization is finished and players can act.
    pub ready: bool,
    /// Why initialization stopped, once it failed.
    pub failure: Option<String>,
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct WorldMember {
    pub user_id: i64,
    pub display_name: String,
    pub access: String,
    /// Missed too many response deadlines in a row, so was disconnected as away.
    pub away: bool,
    pub characters: Vec<WorldCharacter>,
}

#[derive(Clone, Debug, FromRow, PartialEq)]
pub struct WorldCharacter {
    pub id: i64,
    pub name: String,
}

#[derive(FromRow)]
struct WorldMemberCharacterRow {
    member_id: i64,
    user_id: i64,
    display_name: String,
    access: String,
    away: bool,
    character_id: i64,
    character_name: String,
}

#[derive(Debug, FromRow)]
struct PlayerChatRow {
    id: i64,
    role: String,
    content: i64,
    action_id: Option<i64>,
    trigger_chat_turn_id: Option<i64>,
    inference_chat_turn_id: Option<i64>,
}

/// A character who may be told a narration: a connected player or an NPC in
/// the narrated interaction group.
struct Hearer {
    agent_id: i64,
    character_id: i64,
    is_npc: bool,
}

/// Who receives each text of a narration. Each text names who may receive it,
/// so narration of private speech cannot describe the speech to anyone else.
fn who_hears_each_text<'a>(narration: &Narration, hearers: &'a [Hearer]) -> Vec<Vec<&'a Hearer>> {
    let mut receiving: Vec<Vec<&Hearer>> = narration
        .texts
        .iter()
        .map(|text| {
            hearers
                .iter()
                .filter(|hearer| {
                    text.only
                        .as_ref()
                        .is_none_or(|only| only.contains(&hearer.character_id))
                        && !text.except.contains(&hearer.character_id)
                })
                .collect()
        })
        .collect();
    if narration.players_share {
        share_first_player_account(&mut receiving);
    }
    receiving
}

/// Every player character who perceives the event is shown the first account
/// a player was given; characters keep their own.
fn share_first_player_account(receiving: &mut [Vec<&Hearer>]) {
    let Some(shown) = receiving
        .iter()
        .position(|each| each.iter().any(|hearer| !hearer.is_npc))
    else {
        return;
    };
    let mut players = Vec::new();
    for each in receiving.iter_mut() {
        for hearer in std::mem::take(each) {
            if hearer.is_npc {
                each.push(hearer);
            } else {
                players.push(hearer);
            }
        }
    }
    receiving[shown].extend(players);
}

/// A text entry safe to render in the player-facing chat. Tool calls and tool
/// results remain in the stored agent history but never cross this boundary.
/// `Role::System` is a system error, not a message.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerChatEntry {
    pub id: i64,
    pub role: Role,
    pub text: String,
    /// Who said it, for speech whose authored text does not carry attribution.
    pub speaker: Option<String>,
    /// Speech by this player's own character.
    pub mine: bool,
    /// Speech only some of the interaction group heard.
    pub whispered: bool,
    /// The chat turn this entry belongs to, for Developer Mode's chat-entry
    /// inspect button: `trigger_chat_turn_id` for player input that began a
    /// turn, or the producing inference's chat turn for anything an inference
    /// emitted. `None` only for content with neither, such as a manually
    /// inserted fixture message.
    pub chat_turn_id: Option<i64>,
}

/// The record of one started chat turn: everything one external event (a player message, entering
/// the world, a deadline) triggers across all agents. It is the `chat_turn` row; the game's `ChatTurn`
/// holds it while the turn runs, and `AgentTurn`s nest inside it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatTurnRecord {
    pub id: i64,
    pub world_id: i64,
    pub trigger: String,
}

/// The character an action is submitted for. Actions belong to characters, not
/// to browser memberships: a player's membership is verified once to produce
/// one (`Store::player_actor`) and the action path works from the character.
/// Only trusted code builds one; it is never taken from browser or model input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterActor {
    world_id: i64,
    character_id: i64,
}

impl CharacterActor {
    pub fn character_id(&self) -> i64 {
        self.character_id
    }

    /// Any character as an actor, for tests that need an NPC's action.
    #[cfg(test)]
    pub fn for_test(world_id: i64, character_id: i64) -> Self {
        Self {
            world_id,
            character_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingAction {
    pub world_id: i64,
    pub id: i64,
    pub chat_turn_id: i64,
    /// The player's tool_execution row that submitted this action; its model
    /// call ID/name/arguments resolve from its inference's output when
    /// needed (design.md: "point to the original call").
    pub requesting_tool_execution_id: i64,
    pub character_id: i64,
    pub gm_agent_id: i64,
    pub gm_chat_id: i64,
    pub tool: String,
    pub args: String,
}

/// The action a submitted call asks for. `attempt` is not an action: it is the tool that carries
/// several, and its `kind` names which, so everything after this sees that action and its other
/// arguments (design.md).
fn carried_action(tool: &str, args: &str) -> Result<(String, String)> {
    if tool != "attempt" {
        return Ok((tool.to_string(), args.to_string()));
    }
    let mut arguments: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(args).context("parsing the arguments of an attempt call")?;
    let kind = match arguments.remove("kind") {
        Some(serde_json::Value::String(kind)) => kind,
        other => anyhow::bail!("an attempt call names its action in `kind`, got {other:?}"),
    };
    let rest = serde_json::to_string(&arguments).context("encoding an action's arguments")?;
    Ok((kind, rest))
}

/// What the GM decides in approving an action besides approving it. An action over a short turn
/// makes its character busy for its `seconds`. The default is an ordinary short action.
pub enum Approval {
    /// Speech, heard as the hearing says.
    Speech(Hearing),
    Action {
        seconds: i64,
        /// When the GM is asked about it before it ends, in seconds after it begins.
        check_after: Option<i64>,
        /// The save the approval is conditional on.
        required_save: Option<SaveRequest>,
    },
    /// A move that leaves the character at `position` once it is over: at once when it is a
    /// short turn, otherwise when its activity ends.
    Move {
        seconds: i64,
        position: String,
        check_after: Option<i64>,
        /// The save the approval is conditional on.
        required_save: Option<SaveRequest>,
    },
}

impl Default for Approval {
    fn default() -> Self {
        Self::Action {
            seconds: SHORT_TURN_SECONDS,
            check_after: None,
            required_save: None,
        }
    }
}

impl Approval {
    /// Where an approved move ends.
    fn destination(&self) -> Option<&str> {
        match self {
            Self::Move { position, .. } => Some(position),
            Self::Speech(_) | Self::Action { .. } => None,
        }
    }

    pub fn check_after(&self) -> Option<i64> {
        match self {
            Self::Speech(_) => None,
            Self::Action { check_after, .. } | Self::Move { check_after, .. } => *check_after,
        }
    }

    pub fn seconds(&self) -> i64 {
        match self {
            Self::Speech(_) => SHORT_TURN_SECONDS,
            Self::Action { seconds, .. } | Self::Move { seconds, .. } => *seconds,
        }
    }

    pub fn required_save(&self) -> Option<&SaveRequest> {
        match self {
            Self::Speech(_) => None,
            Self::Action { required_save, .. } | Self::Move { required_save, .. } => {
                required_save.as_ref()
            }
        }
    }
}

/// A save as the GM asks for it: what an approval is conditional on, or the `save` tool's.
// No doc comments on its fields: they would be sent to the GM as part of its schema.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct SaveRequest {
    pub attribute: Attribute,
    // Added to the attribute for this save: positive eases it.
    pub modifier: i64,
    // What the save is for.
    pub reason: String,
}

/// What carrying out an approved action came to.
struct CarriedOut {
    /// What it changed, for the GM, and how its required save came out.
    effects: Vec<String>,
    /// What the character is doing while it takes its time.
    doing: String,
    /// The character failed the required save: tried, and not done.
    save_failed: bool,
}

/// An approval requiring a save of an attribute the character does not have. Nothing was
/// resolved, so the GM may decide again.
#[derive(Debug)]
pub struct NoAttribute(pub Attribute);

impl std::fmt::Display for NoAttribute {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "the character has no {}", self.0.key().to_uppercase())
    }
}

impl std::error::Error for NoAttribute {}

/// The persisted, authoritative outcome of resolving one pending action -
/// `resolve_pending_action`'s sole return shape whether this call newly
/// applied the decision or the action was already resolved. The caller
/// compares `approved` against the decision it requested rather than
/// `resolve_pending_action` itself erroring on a mismatch, so a conflicting
/// second resolve becomes an ordinary tool rejection at the call site, not a
/// generic infrastructure error.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedAction {
    pub id: i64,
    pub outcome: ActionOutcome,
    pub result_content_id: i64,
    /// Who heard it, when this call committed an utterance (not when it
    /// returns an earlier resolution).
    pub heard_by: Vec<String>,
    /// The character failed the save the approval required: the action was tried, taking its
    /// time, and not done.
    pub save_failed: bool,
}

/// How a resolved action ended. Stored as `action.approved` plus its result
/// text: an approved action that could not be applied is recorded unapproved,
/// since its mutation did not run, with a `failed: ` result.
#[derive(Clone, Debug, PartialEq)]
pub enum ActionOutcome {
    /// Approved and applied; the recorded result.
    Applied(String),
    /// The GM rejected it; the recorded result.
    Rejected(String),
    /// The GM approved it but applying it failed; the reason.
    Failed(String),
}

impl ActionOutcome {
    const FAILED_PREFIX: &'static str = "failed: ";

    fn from_record(approved: bool, text: String) -> Self {
        if approved {
            Self::Applied(text)
        } else if let Some(reason) = text.strip_prefix(Self::FAILED_PREFIX) {
            Self::Failed(reason.to_string())
        } else {
            Self::Rejected(text)
        }
    }

    fn record(&self) -> (bool, String) {
        match self {
            Self::Applied(text) => (true, text.clone()),
            Self::Rejected(text) => (false, text.clone()),
            Self::Failed(reason) => (false, format!("{}{reason}", Self::FAILED_PREFIX)),
        }
    }
}

/// Player-visible state at the member's current location. It is derived from
/// the relationship graph rather than accepted from the browser or a model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlayerScene {
    pub character_name: String,
    pub character_description: String,
    pub sheet: serde_json::Value,
    pub location_name: String,
    pub location_description: String,
    pub items: Vec<SceneItem>,
    pub inventory: Vec<SceneItem>,
    pub npcs: Vec<SceneNpc>,
}

#[derive(Clone, Debug, FromRow, PartialEq, Serialize)]
pub struct SceneItem {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, FromRow, PartialEq, Serialize)]
pub struct SceneNpc {
    pub name: String,
    pub description: String,
}

/// The location GM's stored scene packet. GM-only notes stay out of the
/// player packet even though both are assembled from the same world state.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GmScene {
    pub location_name: String,
    pub location_description: String,
    pub gm_notes: serde_json::Value,
    /// The interaction group's own GM notes - distinct from the physical
    /// location's, since multiple interaction groups may share one location (design.md's
    /// "Interaction groups and shared GM history").
    #[serde(rename = "group_gm_notes")]
    pub interaction_group_gm_notes: serde_json::Value,
    pub items: Vec<SceneItem>,
    /// Every character in the interaction group, however it is controlled: the GM judges
    /// them all alike.
    pub characters: Vec<GmSceneCharacter>,
    /// The other active interaction groups at this location, which this GM can merge with. An
    /// interaction group has no position within a location, so only its characters are shown. Its name
    /// is for Developer Mode, not the model.
    #[serde(rename = "other_groups")]
    pub other_interaction_groups: Vec<OtherInteractionGroup>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OtherInteractionGroup {
    pub id: i64,
    pub characters: Vec<InteractionGroupMember>,
}

/// A character in another interaction group: who they are and where in the location they are.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InteractionGroupMember {
    pub id: i64,
    pub name: String,
    pub position: String,
}

/// A character's long activity as the GM sees it, on the character's own clock.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SceneActivity {
    pub description: String,
    pub from: String,
    pub until: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
/// What the GM adjudicates with. A character's own agent plays its background,
/// motive and ambition, so the GM is not sent them.
pub struct GmSceneCharacter {
    pub id: i64,
    pub name: String,
    pub description: String,
    /// Where in the location the character is, in its own words, such as "up a tree".
    pub position: String,
    pub sheet: serde_json::Value,
    pub gm_notes: serde_json::Value,
    /// What the character carries, loaded the same way as a player's own scene.
    pub inventory: Vec<SceneItem>,
    /// Conditions the GM gave the character, with the id `remove_effect` takes.
    pub effects: Vec<Effect>,
    /// What the character is busy with, which anything else it does now would cut short.
    pub activity: Option<SceneActivity>,
}

#[derive(FromRow)]
struct GmSceneCharacterRow {
    id: i64,
    name: String,
    description: String,
    position: String,
    sheet: String,
    gm_notes: String,
}

#[derive(Debug, FromRow)]
struct PendingActionRow {
    world_id: i64,
    id: i64,
    chat_turn_id: i64,
    requesting_tool_execution_id: i64,
    character_id: i64,
    gm_agent_id: i64,
    gm_chat_id: i64,
    tool: String,
    args: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeItemArguments {
    item: String,
    // Tells the GM how firmly the character takes it; it does not change what
    // the take does once approved.
    #[serde(default, rename = "committed")]
    _committed: bool,
}

impl From<PendingActionRow> for PendingAction {
    fn from(row: PendingActionRow) -> Self {
        Self {
            world_id: row.world_id,
            id: row.id,
            chat_turn_id: row.chat_turn_id,
            requesting_tool_execution_id: row.requesting_tool_execution_id,
            character_id: row.character_id,
            gm_agent_id: row.gm_agent_id,
            gm_chat_id: row.gm_chat_id,
            tool: row.tool,
            args: row.args,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstalledWorld {
    pub world_id: i64,
    pub member: PlayerAgent,
    pub character_handle: String,
}

struct JoinedWorld {
    member_id: i64,
    character_id: i64,
    agent_id: i64,
    character_tool_id: i64,
}

struct CharacterSeed<'a> {
    role: &'a str,
    name: &'a str,
    description: &'a str,
    background: &'a str,
    motive: &'a str,
    ambition: &'a str,
    sheet: &'a serde_json::Value,
    notes: &'a Notes,
}

fn decode_notes(gm: &str, storyteller: &str) -> Result<Notes> {
    Ok(Notes {
        gm: serde_json::from_str(gm).context("decoding GM notes")?,
        storyteller: serde_json::from_str(storyteller).context("decoding Storyteller notes")?,
    })
}

#[derive(Debug)]
pub enum InferenceOutcome {
    Response(Response),
    Error(String),
}

/// Immutable input identity exists before execution, including failed attempts.
pub struct InferenceInput<'a> {
    pub agent_id: i64,
    pub chat_turn_id: Option<i64>,
    /// The agent turn this inference belongs to. Every inference, including a
    /// standalone prompt parts run outside a live agent loop (e.g. detached replay,
    /// `main.rs`'s `replay` command), runs inside one - `inference.agent_turn_id`
    /// is `NOT NULL` (design.md's `agent turn` is "one agent loop"; a detached
    /// replay still "needs its own throwaway chat turn/agent turn to satisfy
    /// `inference.agent_turn_id`"). Its ordinal within the agent turn is
    /// allocated automatically (design.md: "`inference.agent_turn_id` plus
    /// ordinal orders successive inferences within that agent turn").
    pub agent_turn_id: i64,
    pub prompt_parts: &'a [PromptPart],
    pub request: &'a Request,
    pub model: &'a str,
}

#[derive(Debug, FromRow)]
struct InferenceRow {
    id: i64,
    agent_id: i64,
    chat_id: i64,
    history_entry_id: i64,
    chat_turn_id: Option<i64>,
    agent_turn_id: i64,
    cause_inference_id: Option<i64>,
    prompt_parts: String,
    sampling: String,
    output: Option<i64>,
    error: Option<String>,
    input_hash: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    duration_ms: Option<i64>,
    model: String,
}

#[derive(Debug, FromRow)]
struct InferenceMessageRow {
    id: i64,
    role: String,
    source_tool_execution_id: Option<i64>,
}

impl TryFrom<InferenceMessageRow> for InferenceMessage {
    type Error = anyhow::Error;

    fn try_from(row: InferenceMessageRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            role: serde_json::from_str(&row.role).context("decoding message role")?,
            answers_tool_execution_id: row.source_tool_execution_id,
        })
    }
}

// design.md's `action` no longer copies `tool`/`args`/`result` text:
// `tool`/`args`/`call_id` resolve from the requesting tool_execution's
// originating inference output at its ordinal (`Store::resolve_tool_call`),
// and `result` from `result_content_id` - both decoded once by
// `inference_actions` rather than by every reader of `RecordedAction`.
#[derive(Debug, FromRow)]
struct RecordedActionRow {
    id: i64,
    /// `None` only for the server-driven test path with no requesting
    /// tool_execution at all (`action.requesting_tool_execution_id` NULL).
    request_inference_id: Option<i64>,
    request_ordinal: Option<i64>,
    request_output: Option<i64>,
    approval_inference_id: Option<i64>,
    result_content_id: i64,
}

// --- Developer Mode inspection view types (crate::inspection) -------------

#[derive(Debug, FromRow)]
struct ChatTurnSummaryRow {
    id: i64,
    trigger: String,
    started_at: String,
    inference_count: i64,
}

impl TryFrom<ChatTurnSummaryRow> for ChatTurnSummary {
    type Error = anyhow::Error;

    fn try_from(row: ChatTurnSummaryRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            trigger: row.trigger,
            started_at: row.started_at,
            inference_count: row.inference_count,
        })
    }
}

#[derive(Debug, FromRow)]
struct RawMessageRow {
    id: i64,
    role: String,
    origin: String,
    content: i64,
    source_inference_id: Option<i64>,
    source_tool_execution_id: Option<i64>,
    output_rejected: bool,
}

#[derive(Debug, FromRow)]
struct RawSummaryRow {
    covered_ranges: String,
    inference_id: i64,
    content: Option<String>,
    reason: String,
    retained_messages: i64,
    cause_inference_id: Option<i64>,
}

#[derive(Debug, FromRow)]
struct WorldObjectRow {
    name: String,
    initial_prompt: String,
    storyteller_summary: String,
    gm_notes: String,
    storyteller_notes: String,
}

#[derive(Debug, FromRow)]
struct ObjectIndexRow {
    object_type: String,
    id: i64,
    name: String,
    description: String,
    gm_notes: String,
    storyteller_notes: String,
}

#[derive(Debug, FromRow)]
struct ObjectLinkRow {
    object_type: String,
    id: i64,
    label: String,
}

/// The filter and stable boundary for one current-world object page.
#[derive(Clone, Debug)]
pub struct WorldObjectsQuery {
    pub object_type: Option<ObjectType>,
    pub object_id: Option<i64>,
    pub search: Option<String>,
    pub after: Option<WorldObjectCursor>,
    pub limit: i64,
}

#[derive(Debug, FromRow)]
struct MessageRow {
    id: i64,
    role: String,
    origin: String,
    content: i64,
    reply_rejected: bool,
}

/// How much of a refused reply the model is shown again.
const REFUSED_REPLY_SHOWN_CHARS: usize = 400;

#[derive(Debug, FromRow)]
struct SummaryRow {
    id: i64,
    history_entry_id: i64,
    agent_id: i64,
    covered_ranges: String,
    content: Option<String>,
    inference_id: i64,
    reason: String,
    retained_messages: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub id: i64,
    pub history_entry_id: i64,
    pub agent_id: i64,
    pub covered_ranges: Vec<PositionRange>,
    pub content: String,
    pub inference_id: i64,
    pub reason: String,
    pub retained_messages: i64,
}

impl TryFrom<SummaryRow> for Summary {
    type Error = anyhow::Error;

    fn try_from(row: SummaryRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            history_entry_id: row.history_entry_id,
            agent_id: row.agent_id,
            covered_ranges: serde_json::from_str(&row.covered_ranges)
                .context("decoding summary covered ranges")?,
            content: row
                .content
                .with_context(|| format!("summary {} has no text content", row.id))?,
            inference_id: row.inference_id,
            reason: row.reason,
            retained_messages: row.retained_messages,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingCompaction {
    pub chat: AgentChat,
    /// The chat position this obligation covers: the reply (or
    /// capacity-rejected history) that made compaction due.
    pub position: i64,
    /// The chat turn whose final reply queued this job, carried onto the
    /// compaction inference. NULL for a fixed-KV recovery outside any chat turn.
    pub chat_turn_id: Option<i64>,
    /// The inference that made this job due, carried onto the deferred
    /// compaction agent turn as its `cause_inference_id`: the settled reply
    /// that crossed the threshold, or the rejected request of a capacity
    /// recovery. `None` for merge-time compaction, which no inference caused.
    pub cause_inference_id: Option<i64>,
    /// Queued by a request that did not fit (or by a merge), not by the
    /// lazy threshold.
    pub capacity_recovery: bool,
    pub next_input_tokens: usize,
    pub sampling: Sampling,
    pub model: String,
}

/// The compaction policy `finish_chat_inference` checks a turn-ending reply
/// against. Whether the outcome actually ended the turn - the only case that
/// can enqueue compaction - is decided from the outcome itself: a text reply,
/// or a lone call to one of `ending_tools`.
#[derive(Clone, Copy)]
pub struct CompactionPolicy<'a> {
    pub chat_turn_id: Option<i64>,
    pub compact_before_next_input_tokens: usize,
    pub sampling: &'a Sampling,
    pub model: &'a str,
    /// Names of the tools whose completed call ends an agent's turn.
    pub ending_tools: &'a [String],
}

#[derive(Debug, FromRow)]
struct PendingCompactionRow {
    world_id: i64,
    agent_id: i64,
    chat_id: i64,
    position: i64,
    chat_turn_id: Option<i64>,
    cause_inference_id: Option<i64>,
    reason: String,
    next_input_tokens: i64,
    sampling: String,
    model: String,
}

impl TryFrom<PendingCompactionRow> for PendingCompaction {
    type Error = anyhow::Error;

    fn try_from(row: PendingCompactionRow) -> Result<Self> {
        Ok(Self {
            chat: AgentChat {
                world_id: row.world_id,
                agent_id: row.agent_id,
                chat_id: row.chat_id,
            },
            position: row.position,
            chat_turn_id: row.chat_turn_id,
            cause_inference_id: row.cause_inference_id,
            capacity_recovery: row.reason == "capacity_recovery",
            next_input_tokens: usize::try_from(row.next_input_tokens)
                .context("pending compaction has a negative next-input token count")?,
            sampling: serde_json::from_str(&row.sampling)
                .context("deserializing pending compaction sampling")?,
            model: row.model,
        })
    }
}

impl Store {
    pub async fn world_ids(&self) -> Result<Vec<i64>> {
        sqlx::query_scalar!("SELECT id FROM world ORDER BY id",)
            .fetch_all(&self.pool)
            .await
            .context("loading worlds")
    }

    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating database directory {}", parent.display()))?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal);
        #[cfg(test)]
        let options = options.synchronous(sqlx::sqlite::SqliteSynchronous::Off);
        let changes = Arc::new(watch::channel(0).0);
        let reported = Arc::clone(&changes);
        // The pool has one connection, so a reader woken by a change cannot run until the commit that made it
        // has finished and sees the change.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |connection, _| {
                let reported = Arc::clone(&reported);
                Box::pin(async move {
                    // Whether the transaction in progress has changed game data; a rollback forgets it.
                    let touched = Arc::new(AtomicBool::new(false));
                    let mut handle = connection.lock_handle().await?;
                    let on_change = Arc::clone(&touched);
                    handle.set_update_hook(move |change| {
                        if change.table != SESSION_TABLE {
                            on_change.store(true, Ordering::Relaxed);
                        }
                    });
                    let on_rollback = Arc::clone(&touched);
                    handle.set_rollback_hook(move || on_rollback.store(false, Ordering::Relaxed));
                    handle.set_commit_hook(move || {
                        if touched.swap(false, Ordering::Relaxed) {
                            reported.send_modify(|commits| *commits += 1);
                        }
                        true
                    });
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .with_context(|| format!("opening SQLite database {}", path.display()))?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("running database migrations")?;
        Self::backfill_graph_layout(&pool).await?;
        Ok(Self { pool, changes })
    }

    /// Changes whenever a commit has changed game data; the value only says that something did. A reader
    /// that then queries sees the change.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Sessions and game records intentionally share SQLite's durability and
    /// process lifetime. The session crate owns its session tables; Store owns
    /// every Cairnworld table.
    pub fn pool(&self) -> SqlitePool {
        self.pool.clone()
    }

    pub async fn create_world(&self, name: &str) -> Result<i64> {
        let result = sqlx::query!("INSERT INTO world (name) VALUES (?)", name,)
            .execute(&self.pool)
            .await
            .context("creating world")?;
        Ok(result.last_insert_rowid())
    }

    pub async fn create_agent(&self, world_id: i64) -> Result<i64> {
        let mut transaction =
            self.pool.begin().await.with_context(|| {
                format!("starting agent creation transaction for world {world_id}")
            })?;
        let agent_id = sqlx::query!("INSERT INTO agent (world_id) VALUES (?)", world_id,)
            .execute(&mut *transaction)
            .await
            .with_context(|| format!("creating agent in world {world_id}"))?
            .last_insert_rowid();
        Self::create_agent_history(&mut transaction, agent_id).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing agent creation for world {world_id}"))?;
        Ok(agent_id)
    }

    /// Create the one writable history chat every chat agent needs
    /// (`create_agent`'s single choke point, plus scenario installation's
    /// direct `agent` inserts for location GMs, NPCs and the initial player
    /// character). A GM agent gets one as well, for its interaction group's chat.
    async fn create_agent_history(
        transaction: &mut Transaction<'_, Sqlite>,
        agent_id: i64,
    ) -> Result<i64> {
        let chat_id = sqlx::query!("INSERT INTO chat (agent_id) VALUES (?)", agent_id,)
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("creating history chat for agent {agent_id}"))?
            .last_insert_rowid();
        sqlx::query!(
            "INSERT INTO agent_history (agent_id, chat_id) VALUES (?, ?)",
            agent_id,
            chat_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("linking history chat for agent {agent_id}"))?;
        Ok(chat_id)
    }

    /// Toggle the world's developer inspection views, in either direction, as
    /// its owner. Recording is unaffected - it runs for every game regardless.
    /// Enabling only decides whether active members can open the inspection
    /// views, which expose complete internal game state.
    pub async fn set_developer_mode(
        &self,
        owner_id: i64,
        world_id: i64,
        enabled: bool,
    ) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE world SET developer_mode = ? \
             WHERE id = ? AND EXISTS (SELECT 1 FROM world_owner WHERE world_id = ? AND user_id = ?)",
            enabled,
            world_id,
            world_id,
            owner_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("setting developer mode for world {world_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "user {owner_id} does not own world {world_id}"
        );
        Ok(())
    }

    /// The one indexed query behind every inspection authorization decision:
    /// whether `viewer_id` is currently an active member of `world_id`, and
    /// whether that world's Developer Mode is currently enabled. Shared by
    /// `inspecting` (HTTP routes) and the live inspection websocket, which
    /// re-runs it before every private outbound frame - see design.md's
    /// "Live inspection protocol". A single query keeps membership and mode
    /// authoritative from one source rather than caching either half.
    pub async fn access_for(&self, viewer_id: i64, world_id: i64) -> Result<Access> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring a connection to check inspection access")?;
        Self::access_on(&mut connection, viewer_id, world_id).await
    }

    /// `access_for` on a connection the caller already holds, so a read that checks access and then reads in one
    /// transaction never asks the one-connection pool for a second connection.
    pub(super) async fn access_on(
        connection: &mut SqliteConnection,
        viewer_id: i64,
        world_id: i64,
    ) -> Result<Access> {
        let row = sqlx::query_scalar!(
            "SELECT world.developer_mode AS \"developer_mode: bool\" FROM world_member              JOIN world ON world.id = world_member.world_id              WHERE world_member.world_id = ? AND world_member.user_id = ?                AND world_member.access = 'active'",
            world_id,
            viewer_id,
        )
        .fetch_optional(connection)
        .await
        .with_context(|| format!("checking inspection access for user {viewer_id}"))?;
        Ok(match row {
            Some(developer_mode) => Access {
                active_member: true,
                developer_mode,
            },
            None => Access {
                active_member: false,
                developer_mode: false,
            },
        })
    }

    /// Fail unless `viewer_id` is an active member of `world_id` and its
    /// developer mode is enabled. Every inspection HTTP query calls this
    /// first, so a disabled world or a removed/banned member is rejected
    /// before any data query runs.
    async fn inspecting(&self, viewer_id: i64, world_id: i64) -> Result<()> {
        let access = self.access_for(viewer_id, world_id).await?;
        Self::ensure_inspecting(access, viewer_id, world_id)
    }

    /// One combined check and one message: a non-member must not learn whether the world exists or what its
    /// developer-mode state is.
    fn ensure_inspecting(access: Access, viewer_id: i64, world_id: i64) -> Result<()> {
        ensure!(
            access.active_member && access.developer_mode,
            "user {viewer_id} cannot inspect world {world_id}: not an active member, or developer mode is off"
        );
        Ok(())
    }

    /// Create a revocable, unguessable invitation as the world's owner. A
    /// membership remains the only long-lived access relationship.
    pub async fn create_invitation(
        &self,
        owner_id: i64,
        world_id: i64,
        max_uses: Option<i64>,
    ) -> Result<Invitation> {
        if let Some(max_uses) = max_uses {
            ensure!(max_uses > 0, "an invitation use limit must be positive");
        }
        let owns: Option<i64> = sqlx::query_scalar!(
            "SELECT 1 FROM world_owner WHERE world_id = ? AND user_id = ?",
            world_id,
            owner_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("checking ownership of world {world_id}"))?;
        ensure!(
            owns.is_some(),
            "user {owner_id} does not own world {world_id}"
        );
        let token = rand::rng()
            .sample_iter(Alphanumeric)
            .take(32)
            .map(char::from)
            .collect::<String>();
        sqlx::query!(
            "INSERT INTO world_invitation (token, world_id, max_uses) VALUES (?, ?, ?)",
            token,
            world_id,
            max_uses,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("creating invitation for world {world_id}"))?;
        Ok(Invitation {
            token,
            world_id,
            max_uses,
            uses: 0,
        })
    }

    /// Whether `accept_invitation` would let `user_id` (nobody, when not signed in) in through `token`: a
    /// player of the world already can whatever the uses left.
    pub async fn invitation_status(
        &self,
        token: &str,
        user_id: Option<i64>,
    ) -> Result<InvitationStatus> {
        let row = sqlx::query!(
            "SELECT (max_uses IS NULL OR uses < max_uses) AS \"has_slots!: bool\", \
                    EXISTS (SELECT 1 FROM world_member WHERE world_member.world_id = world_invitation.world_id \
                            AND world_member.user_id = ?) AS \"member!: bool\" \
             FROM world_invitation WHERE token = ?",
            user_id,
            token,
        )
        .fetch_optional(&self.pool)
        .await
        .context("loading an invitation's status")?;
        Ok(match row {
            None => InvitationStatus::Gone,
            Some(row) if row.has_slots || row.member => InvitationStatus::Open,
            Some(_) => InvitationStatus::UsedUp,
        })
    }

    /// Accept a live invitation. Existing memberships regain access rather
    /// than silently creating a second player history or Adventurer.
    pub async fn accept_invitation(&self, user: &User, token: &str) -> Result<PlayerAgent> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting invitation acceptance")?;
        let invitation: Invitation = sqlx::query_as!(
            Invitation,
            "SELECT token, world_id, max_uses, uses FROM world_invitation WHERE token = ?",
            token,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("loading invitation")?
        .with_context(|| format!("invitation `{token}` does not exist or was revoked"))?;
        let existing: Option<PlayerAgent> = sqlx::query_as!(
            PlayerAgent,
            "SELECT member.id AS member_id, member.world_id, member.user_id, player.character_id, player.agent_id \
             FROM world_member AS member \
             JOIN player_character AS player ON player.member_id = member.id \
             WHERE member.world_id = ? AND member.user_id = ?",
            invitation.world_id,
            user.id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("loading existing invitation membership")?;
        if let Some(member) = existing {
            sqlx::query!(
                "UPDATE world_member SET access = 'active' WHERE id = ? AND access = 'removed'",
                member.member_id,
            )
            .execute(&mut *transaction)
            .await
            .context("restoring invitation membership")?;
            transaction
                .commit()
                .await
                .context("committing returning member")?;
            return Ok(member);
        }
        let consumed = sqlx::query!(
            "UPDATE world_invitation SET uses = uses + 1 \
             WHERE token = ? AND (max_uses IS NULL OR uses < max_uses)",
            token,
        )
        .execute(&mut *transaction)
        .await
        .context("consuming invitation slot")?
        .rows_affected();
        ensure!(consumed == 1, "invitation `{token}` has no remaining slots");
        let (starting_interaction_group_id, starting_position) =
            Self::owner_start(&mut transaction, invitation.world_id)
                .await
                .context("finding invitation world starting interaction group")?
                .with_context(|| {
                    format!(
                        "world {} has no owner Adventurer group",
                        invitation.world_id
                    )
                })?;
        let joined = Self::join_world(
            &mut transaction,
            user,
            invitation.world_id,
            (starting_interaction_group_id, &starting_position),
        )
        .await
        .context("creating invited player membership")?;
        transaction
            .commit()
            .await
            .context("committing invitation acceptance")?;
        Ok(PlayerAgent {
            member_id: joined.member_id,
            world_id: invitation.world_id,
            user_id: user.id,
            character_id: joined.character_id,
            agent_id: joined.agent_id,
        })
    }

    pub async fn revoke_invitation(&self, owner_id: i64, world_id: i64, token: &str) -> Result<()> {
        let result = sqlx::query!(
            "DELETE FROM world_invitation WHERE token = ? AND world_id = ? \
             AND EXISTS (SELECT 1 FROM world_owner WHERE world_id = ? AND user_id = ?)",
            token,
            world_id,
            world_id,
            owner_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("revoking invitation `{token}` for world {world_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "invitation `{token}` is not owned by user {owner_id} in world {world_id}"
        );
        Ok(())
    }

    /// An owner may revoke a member's current access without deleting the
    /// membership, player history, or character it owns.
    pub async fn remove_member(&self, owner_id: i64, world_id: i64, user_id: i64) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE world_member SET access = 'removed' WHERE world_id = ? AND user_id = ? \
             AND access = 'active' AND user_id != (SELECT user_id FROM world_owner WHERE world_id = ?) \
             AND EXISTS (SELECT 1 FROM world_owner WHERE world_id = ? AND user_id = ?)",
            world_id,
            user_id,
            world_id,
            world_id,
            owner_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("removing user {user_id} from world {world_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "user {user_id} is not an active removable member of world {world_id} owned by user {owner_id}"
        );
        Ok(())
    }

    /// Start one externally visible event. All work it triggers carries this
    /// id, including recursive agent calls and their tool executions.
    pub async fn begin_chat_turn(&self, world_id: i64, trigger: &str) -> Result<ChatTurnRecord> {
        let result = sqlx::query!(
            "INSERT INTO chat_turn (world_id, trigger) VALUES (?, ?)",
            world_id,
            trigger,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("starting {trigger} chat turn in world {world_id}"))?;
        Ok(ChatTurnRecord {
            id: result.last_insert_rowid(),
            world_id,
            trigger: trigger.to_string(),
        })
    }

    /// Finish the chat turn when its foreground (root, player-triggered)
    /// agent turn returns. Deferred work caused by this chat turn's own reply
    /// (e.g. compaction) is not part of its wall time (design.md: "Pending
    /// compaction is shown as caused deferred work rather than extending the
    /// foreground reply's wall time").
    pub async fn finish_chat_turn(&self, chat_turn_id: i64, error: Option<&str>) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("finishing chat turn {chat_turn_id}"))?;
        Self::finish_chat_turn_in(&mut transaction, chat_turn_id, error).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("finishing chat turn {chat_turn_id}"))
    }

    pub(super) async fn finish_chat_turn_in(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_turn_id: i64,
        error: Option<&str>,
    ) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE chat_turn SET finished_at = CURRENT_TIMESTAMP, error = ?1, \
                    error_position = CASE WHEN ?1 IS NULL THEN NULL \
                        ELSE (SELECT COALESCE(MAX(id), 0) FROM history_entry) END \
             WHERE id = ?2 AND finished_at IS NULL",
            error,
            chat_turn_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("finishing chat turn {chat_turn_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "chat turn {chat_turn_id} is missing or already finished"
        );
        // A failed turn leaves no action for a later GM turn to approve.
        if let Some(error) = error {
            Self::close_pending_actions(
                transaction,
                chat_turn_id,
                &format!("the turn failed before the GM resolved this action: {error}"),
            )
            .await?;
        }
        Ok(())
    }

    /// Start one agent loop (design.md's `agent turn`): the root of a
    /// chat turn (`parent_tool_execution_id` NULL, `cause_inference_id` NULL),
    /// a nested call spawned by an exact tool_execution, or deferred
    /// compaction (its triggering inference as `cause_inference_id`).
    /// The selected chat fixes this agent turn's world and agent too.
    pub async fn start_agent_turn(
        &self,
        chat_turn_id: Option<i64>,
        chat: AgentChat,
        parent_tool_execution_id: Option<i64>,
        cause_inference_id: Option<i64>,
    ) -> Result<i64> {
        let agent_id = chat.agent_id();
        let chat_id = chat.chat_id();
        let result = sqlx::query!(
            "INSERT INTO agent_turn (chat_turn_id, agent_id, chat_id, parent_tool_execution_id, cause_inference_id) \
             VALUES (?, ?, ?, ?, ?)",
            chat_turn_id,
            agent_id,
            chat_id,
            parent_tool_execution_id,
            cause_inference_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("starting agent turn for agent {agent_id}"))?;
        Ok(result.last_insert_rowid())
    }

    /// Finish an agent turn's own outcome on every exit path, including
    /// schema rejection, execution error and safety-budget exhaustion
    /// (design.md: "An agent turn wrapper finishes its own outcome on every
    /// exit"). `outcome` is a short label ("settled", "error", "interrupted"),
    /// not a duplicate of the failing inference's own recorded error.
    pub async fn finish_agent_turn(&self, agent_turn_id: i64, outcome: &str) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE agent_turn SET finished_at = CURRENT_TIMESTAMP, outcome = ? \
             WHERE id = ? AND finished_at IS NULL",
            outcome,
            agent_turn_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("finishing agent turn {agent_turn_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "agent turn {agent_turn_id} is missing or already finished"
        );
        Ok(())
    }

    /// The inference whose tool call caused `agent_turn_id` to start, for
    /// display as an inference's `parent_inference_id` (the DevEvent/UI
    /// shape that consumed the old direct pointer). Resolved by joining this
    /// agent turn's `parent_tool_execution_id` back to the inference that
    /// produced it. `None` for a root or deferred-compaction agent turn.
    pub(crate) async fn agent_turn_parent_inference_id(
        &self,
        agent_turn_id: i64,
    ) -> Result<Option<i64>> {
        sqlx::query_scalar!(
            "SELECT tool_execution.inference_id FROM agent_turn \
             JOIN tool_execution ON tool_execution.id = agent_turn.parent_tool_execution_id \
             WHERE agent_turn.id = ?",
            agent_turn_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("resolving parent inference for agent turn {agent_turn_id}"))
    }

    /// Create an account only when its verified OAuth email is first seen.
    /// Display names deliberately participate in neither identity nor lookup.
    pub async fn find_or_create_user(&self, email: &str, display_name: &str) -> Result<User> {
        sqlx::query!(
            "INSERT INTO user (email, display_name) VALUES (?, ?) ON CONFLICT(email) DO NOTHING",
            email,
            display_name,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("creating user for {email}"))?;
        sqlx::query_as!(
            User,
            "SELECT id, email, display_name FROM user WHERE email = ?",
            email,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading user for {email}"))
    }

    pub async fn user(&self, user_id: i64) -> Result<Option<User>> {
        sqlx::query_as!(
            User,
            "SELECT id, email, display_name FROM user WHERE id = ?",
            user_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading user {user_id}"))
    }

    /// Change presentation only; OAuth email remains the account identity.
    pub async fn rename_user(&self, user_id: i64, display_name: &str) -> Result<User> {
        sqlx::query!(
            "UPDATE user SET display_name = ? WHERE id = ?",
            display_name,
            user_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("updating display name for user {user_id}"))?;
        self.user(user_id)
            .await?
            .with_context(|| format!("display-name update references missing user {user_id}"))
    }

    pub async fn owned_worlds(&self, owner_id: i64) -> Result<Vec<World>> {
        let world_ids = sqlx::query_scalar!(
            "SELECT world_id FROM world_owner WHERE user_id = ? ORDER BY world_id",
            owner_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading worlds owned by user {owner_id}"))?;
        let mut worlds = Vec::with_capacity(world_ids.len());
        for world_id in world_ids {
            worlds.push(
                self.world(world_id)
                    .await?
                    .with_context(|| format!("owner references missing world {world_id}"))?,
            );
        }
        Ok(worlds)
    }

    pub async fn world(&self, world_id: i64) -> Result<Option<World>> {
        sqlx::query_as!(
            World,
            "SELECT world.id, world.name, world_owner.user_id AS owner_id, world.developer_mode AS \"developer_mode: bool\", \
                    world.initial_prompt AS seed, world.generation_stage = 'complete' AS \"ready!: bool\", \
                    CASE WHEN world.generation_stage = 'failed' THEN \
                      (SELECT chat_turn.error FROM chat_turn WHERE chat_turn.world_id = world.id \
                         AND chat_turn.trigger = 'world generation' AND chat_turn.error IS NOT NULL \
                         ORDER BY chat_turn.id DESC LIMIT 1) END AS failure \
             FROM world JOIN world_owner ON world_owner.world_id = world.id WHERE world.id = ?",
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading world {world_id}"))
    }

    pub async fn world_members(&self, world_id: i64) -> Result<Vec<WorldMember>> {
        let rows: Vec<WorldMemberCharacterRow> = sqlx::query_as!(
            WorldMemberCharacterRow,
            "SELECT member.id AS member_id, member.user_id, user.display_name, member.access, member.missed_replies >= ? AS \"away: bool\", character.id AS character_id, character.name AS character_name \
             FROM world_member AS member \
             JOIN user ON user.id = member.user_id \
             JOIN player_character ON player_character.member_id = member.id \
             JOIN character ON character.id = player_character.character_id \
             WHERE member.world_id = ? ORDER BY member.id, character.id",
            AFK_AFTER_MISSES,
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading members of world {world_id}"))?;
        let mut members = Vec::<WorldMember>::new();
        let mut member_id = None;
        for row in rows {
            if member_id != Some(row.member_id) {
                member_id = Some(row.member_id);
                members.push(WorldMember {
                    user_id: row.user_id,
                    display_name: row.display_name,
                    access: row.access,
                    away: row.away,
                    characters: vec![],
                });
            }
            members
                .last_mut()
                .expect("member row was just added")
                .characters
                .push(WorldCharacter {
                    id: row.character_id,
                    name: row.character_name,
                });
        }
        Ok(members)
    }

    pub async fn invitations(&self, owner_id: i64, world_id: i64) -> Result<Vec<Invitation>> {
        sqlx::query_as!(
            Invitation,
            "SELECT invitation.token, invitation.world_id, invitation.max_uses, invitation.uses \
             FROM world_invitation AS invitation JOIN world_owner \
             ON world_owner.world_id = invitation.world_id \
             WHERE invitation.world_id = ? AND world_owner.user_id = ? ORDER BY invitation.rowid",
            world_id,
            owner_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading invitations for world {world_id}"))
    }

    /// Install a checked-in scenario and join its owner in one transaction.
    /// This is the same membership construction invitations will use: a real
    /// player world cannot exist without an active member, player history, and
    /// initial Adventurer.
    pub async fn install_scenario(
        &self,
        owner: &User,
        scenario: &Scenario,
    ) -> Result<InstalledWorld> {
        scenario.validate()?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("starting scenario transaction for {}", owner.email))?;
        let world_id = Self::insert_scenario_world(&mut transaction, owner, scenario).await?;
        let (locations, interaction_groups) =
            Self::insert_scenario_places(&mut transaction, world_id, scenario).await?;
        Self::insert_scenario_contents(
            &mut transaction,
            world_id,
            scenario,
            &locations,
            &interaction_groups,
        )
        .await?;
        let member = Self::join_world(
            &mut transaction,
            owner,
            world_id,
            (
                interaction_groups[scenario.starting_interaction_group.as_str()],
                &scenario.starting_position,
            ),
        )
        .await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing scenario world {world_id}"))?;
        Ok(InstalledWorld {
            world_id,
            character_handle: format!("char{}", member.character_tool_id),
            member: PlayerAgent {
                member_id: member.member_id,
                world_id,
                user_id: owner.id,
                character_id: member.character_id,
                agent_id: member.agent_id,
            },
        })
    }

    /// The world row and its owner.
    async fn insert_scenario_world(
        transaction: &mut Transaction<'_, Sqlite>,
        owner: &User,
        scenario: &Scenario,
    ) -> Result<i64> {
        let gm_notes = Json(&scenario.notes.gm);
        let storyteller_notes = Json(&scenario.notes.storyteller);
        let world_id = sqlx::query!(
            "INSERT INTO world (name, initial_prompt, storyteller_summary, gm_notes, storyteller_notes) \
             VALUES (?, ?, ?, ?, ?)",
            scenario.name,
            scenario.initial_prompt,
            scenario.storyteller_summary,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .context("creating scenario world")?
        .last_insert_rowid();
        sqlx::query!(
            "INSERT INTO world_owner (world_id, user_id) VALUES (?, ?)",
            world_id,
            owner.id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording owner for world {world_id}"))?;
        Ok(world_id)
    }

    /// The scenario's locations, the connections between them and its interaction groups, with the IDs
    /// they were given by name.
    async fn insert_scenario_places<'a>(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        scenario: &'a Scenario,
    ) -> Result<(HashMap<&'a str, i64>, HashMap<&'a str, i64>)> {
        let mut locations = HashMap::new();
        for location in &scenario.locations {
            let location_id = Self::insert_location(transaction, world_id, location).await?;
            locations.insert(location.name.as_str(), location_id);
        }
        for connection in &scenario.connections {
            Self::insert_connection(
                transaction,
                world_id,
                locations[connection.from.as_str()],
                locations[connection.to.as_str()],
                connection,
            )
            .await?;
        }
        let mut interaction_groups = HashMap::new();
        for interaction_group in &scenario.interaction_groups {
            let interaction_group_id = Self::insert_interaction_group(
                transaction,
                world_id,
                locations[interaction_group.location.as_str()],
                interaction_group,
            )
            .await?;
            interaction_groups.insert(interaction_group.name.as_str(), interaction_group_id);
        }
        Ok((locations, interaction_groups))
    }

    /// What is in the places: item types, spell types, items, NPCs, and where the world starts.
    async fn insert_scenario_contents(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        scenario: &Scenario,
        locations: &HashMap<&str, i64>,
        interaction_groups: &HashMap<&str, i64>,
    ) -> Result<()> {
        let mut item_types = HashMap::new();
        for item_type in &scenario.item_types {
            let item_type_id = Self::insert_item_type(transaction, world_id, item_type).await?;
            item_types.insert(item_type.name.as_str(), item_type_id);
        }
        for spell_type in &scenario.spell_types {
            let stats = Json(&spell_type.stats);
            let gm_notes = Json(&spell_type.notes.gm);
            let storyteller_notes = Json(&spell_type.notes.storyteller);
            sqlx::query!(
                "INSERT INTO spell_type (world_id, name, description, stats, gm_notes, storyteller_notes) VALUES (?, ?, ?, ?, ?, ?)",
                world_id,
                spell_type.name,
                spell_type.description,
                stats,
                gm_notes,
                storyteller_notes,
            )
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("creating spell type {}", spell_type.name))?;
        }
        for item in &scenario.items {
            Self::insert_item(
                transaction,
                world_id,
                item_types[item.item_type.as_str()],
                Holder::Location(locations[item.location.as_str()]),
                &item.name,
                &item.description,
                &item.notes,
            )
            .await?;
        }
        for npc in &scenario.npcs {
            Self::insert_npc(
                transaction,
                world_id,
                interaction_groups[npc.interaction_group.as_str()],
                npc,
            )
            .await?;
        }
        sqlx::query!(
            "INSERT INTO world_starting_location (world_id, location_id) VALUES (?, ?)",
            world_id,
            locations[scenario.starting_location.as_str()],
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording starting location for world {world_id}"))?;
        Ok(())
    }

    /// The single access lookup used before a member may read or affect a world.
    pub async fn active_player_character(
        &self,
        user_id: i64,
        world_id: i64,
        character_id: i64,
    ) -> Result<Option<PlayerAgent>> {
        sqlx::query_as!(
            PlayerAgent,
            "SELECT member.id AS member_id, member.world_id, member.user_id, player.character_id, player.agent_id \
             FROM world_member AS member \
             JOIN player_character AS player ON player.member_id = member.id \
             WHERE member.user_id = ? AND member.world_id = ? AND player.character_id = ? AND member.access = 'active'",
            user_id,
            world_id,
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| {
            format!("resolving active character {character_id} for user {user_id} in world {world_id}")
        })
    }

    pub async fn has_active_membership(&self, user_id: i64, world_id: i64) -> Result<bool> {
        Ok(sqlx::query_scalar!(
            "SELECT id FROM world_member WHERE user_id = ? AND world_id = ? AND access = 'active'",
            user_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking active membership")?
        .is_some())
    }

    /// Create a new blank Adventurer for an active membership. Each character
    /// receives its own player agent in the selected owner character's interaction group.
    pub async fn create_player_character(
        &self,
        user_id: i64,
        world_id: i64,
    ) -> Result<PlayerAgent> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting player-character creation")?;
        let member_id: i64 = sqlx::query_scalar!(
            "SELECT id FROM world_member WHERE user_id = ? AND world_id = ? AND access = 'active'",
            user_id,
            world_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("resolving active membership for new character")?
        .with_context(|| format!("user {user_id} has no active access to world {world_id}"))?;
        let (starting_interaction_group_id, starting_position) =
            Self::owner_start(&mut transaction, world_id)
                .await
                .context("loading world starting interaction group")?
                .with_context(|| format!("world {world_id} has no starting interaction group"))?;
        let (character_id, agent_id, _) =
            Self::create_adventurer(&mut transaction, member_id, world_id).await?;
        Self::place_adventurer(
            &mut transaction,
            character_id,
            (starting_interaction_group_id, &starting_position),
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing player-character creation")?;
        Ok(PlayerAgent {
            member_id,
            world_id,
            user_id,
            character_id,
            agent_id,
        })
    }

    /// Invitations, extra characters and scenario export share this existing
    /// owner-character selection rule, using the caller's actual connection.
    /// The interaction group the owner's character is in and where in its location, which is where a player
    /// who joins starts.
    async fn owner_start(
        connection: &mut SqliteConnection,
        world_id: i64,
    ) -> Result<Option<(i64, String)>> {
        sqlx::query!(
            "SELECT character_interaction_group.interaction_group_id, character_interaction_group.description FROM player_character \
             JOIN character_interaction_group ON character_interaction_group.character_id = player_character.character_id \
             JOIN world_member ON world_member.id = player_character.member_id \
             JOIN world_owner ON world_owner.world_id = world_member.world_id AND world_owner.user_id = world_member.user_id \
             WHERE world_member.world_id = ? ORDER BY player_character.member_id LIMIT 1",
            world_id,
        )
        .map(|row| (row.interaction_group_id, row.description))
        .fetch_optional(connection)
        .await
        .context("selecting owner starting interaction group")
    }

    /// Load exactly the player-visible state for the member's current location.
    /// It rechecks the membership relation so a stale browser connection cannot
    /// retain a scene after its access has been removed.
    pub async fn player_scene(&self, member: &PlayerAgent) -> Result<PlayerScene> {
        let (character_id, character_name, character_description, sheet, location_id, location_name, location_description):
            (i64, String, String, String, i64, String, String) = sqlx::query!(
                "SELECT character.id AS character_id, character.name AS character_name, character.description AS character_description, character.sheet, location.id AS location_id, location.name AS location_name, location.description AS location_description \
             FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             JOIN character ON character.id = player_character.character_id \
             JOIN character_interaction_group ON character_interaction_group.character_id = character.id \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN location ON location.id = interaction_group.location_id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? AND player_character.character_id = ? AND member.access = 'active'",
                member.member_id,
                member.world_id,
                member.user_id,
                member.character_id,
            ).map(|row| (row.character_id, row.character_name, row.character_description, row.sheet, row.location_id, row.location_name, row.location_description,))
        .fetch_optional(&self.pool)
        .await
        .context("loading player scene")?
        .with_context(|| format!("member {} has no active placed character", member.member_id))?;
        let items = Self::location_items(&self.pool, location_id).await?;
        let npcs = Self::location_npcs(&self.pool, location_id).await?;
        Ok(PlayerScene {
            character_name,
            character_description,
            sheet: serde_json::from_str(&sheet).context("decoding player character sheet")?,
            location_name,
            location_description,
            items,
            inventory: Self::character_items(&self.pool, character_id).await?,
            npcs,
        })
    }

    /// Read the active player's location for narration-isolation assertions.
    #[cfg(test)]
    pub async fn player_location_id(&self, member: &PlayerAgent) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT interaction_group.location_id FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             JOIN character_interaction_group ON character_interaction_group.character_id = player_character.character_id \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? AND player_character.character_id = ? AND member.access = 'active'",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("loading member location")?
        .with_context(|| format!("member {} has no active location", member.member_id))
    }

    /// Record a character's zero-to-one connected transition, bumping its
    /// presence generation so a later, now-stale timer event can recognize
    /// itself as superseded (design.md's Membership and presence). Returns
    /// the new generation.
    pub async fn mark_character_present(&self, character_id: i64) -> Result<i64> {
        sqlx::query_scalar!(
            "INSERT INTO character_presence (character_id, last_connected_at, absent_since, generation) \
             VALUES (?, CURRENT_TIMESTAMP, NULL, 1) \
             ON CONFLICT (character_id) DO UPDATE SET \
                 last_connected_at = CURRENT_TIMESTAMP, absent_since = NULL, generation = generation + 1 \
             RETURNING generation",
            character_id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("recording presence for character {character_id}"))
    }

    /// Record a character's one-to-zero connected transition. Returns the new
    /// generation.
    pub async fn mark_character_absent(&self, character_id: i64) -> Result<i64> {
        sqlx::query_scalar!(
            "UPDATE character_presence SET absent_since = CURRENT_TIMESTAMP, generation = generation + 1 \
             WHERE character_id = ? RETURNING generation",
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("recording absence for character {character_id}"))?
        .with_context(|| format!("character {character_id} was never marked present"))
    }

    /// The interaction group a character currently belongs to. Every active character
    /// (player or NPC) has exactly one.
    pub async fn character_interaction_group_id(&self, character_id: i64) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT interaction_group_id FROM character_interaction_group WHERE character_id = ?",
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading interaction group for character {character_id}"))?
        .with_context(|| format!("character {character_id} has no interaction group"))
    }

    /// The world an interaction group belongs to.
    pub async fn world_id_for_interaction_group(&self, interaction_group_id: i64) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT world_id FROM interaction_group WHERE id = ?",
            interaction_group_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("looking up world for interaction group {interaction_group_id}"))?
        .with_context(|| format!("interaction group {interaction_group_id} does not exist"))
    }

    /// Display names for a set of characters, in the order given by the
    /// database (not necessarily `character_ids`' own order) - used only to
    /// compose an arrival/departure narration prompt, never to identify a
    /// specific character positionally.
    pub async fn character_names(&self, character_ids: &[i64]) -> Result<Vec<String>> {
        if character_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(character_ids).context("serializing character ids")?;
        sqlx::query_scalar!(
            "SELECT character.name FROM character \
             JOIN json_each(?) AS requested ON requested.value = character.id \
             ORDER BY character.id",
            ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading character names")
    }

    /// The caller's interaction group's characters, their names and online state
    /// (design.md's `party_presence()`: "resolves the caller's interaction_group and
    /// returns character IDs, names and online state from this data"). Does
    /// not mutate interaction group membership.
    pub async fn party_presence(&self, character_id: i64) -> Result<Vec<PartyMember>> {
        let interaction_group_id = self.character_interaction_group_id(character_id).await?;
        // IS NULL predicates also yield a boolean when the presence row is absent.
        sqlx::query_as!(PartyMember,
            "SELECT character.id AS character_id, character.name, \
                    character_presence.character_id IS NOT NULL AND character_presence.absent_since IS NULL AS \"online!: bool\" \
             FROM character_interaction_group \
             JOIN character ON character.id = character_interaction_group.character_id \
             LEFT JOIN character_presence ON character_presence.character_id = character_interaction_group.character_id \
             WHERE character_interaction_group.interaction_group_id = ? AND character.deleted = 0 ORDER BY character.id",
            interaction_group_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading party presence for interaction group {interaction_group_id}"))
    }

    /// Creation-ready, connected characters participate in arrival/departure
    /// narration. Physical presence remains separately visible in party_presence.
    pub async fn interaction_group_ready_online_character_ids(
        &self,
        interaction_group_id: i64,
    ) -> Result<Vec<i64>> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring interaction group presence connection")?;
        Self::ready_online_characters(&mut connection, interaction_group_id).await
    }

    async fn ready_online_characters(
        connection: &mut SqliteConnection,
        interaction_group_id: i64,
    ) -> Result<Vec<i64>> {
        sqlx::query_scalar!(
            "SELECT character_interaction_group.character_id FROM character_interaction_group \
             JOIN character_presence USING (character_id) JOIN character ON character.id = character_interaction_group.character_id \
             WHERE interaction_group_id = ? AND absent_since IS NULL AND json_type(sheet, '$.ready') = 'true' \
             ORDER BY character_interaction_group.character_id",
            interaction_group_id,
        ).fetch_all(connection).await.with_context(|| format!("loading ready online characters for interaction group {interaction_group_id}"))
    }

    /// The current announced set and any outstanding transition deadline for
    /// an interaction group, creating the row (empty announced set, no deadline) if this
    /// is its first presence event.
    pub async fn presence_narration(&self, interaction_group_id: i64) -> Result<PresenceNarration> {
        sqlx::query_as!(
            PresenceNarrationRow,
            "INSERT INTO presence_narration (interaction_group_id) VALUES (?) \
             ON CONFLICT (interaction_group_id) DO UPDATE SET interaction_group_id = interaction_group_id \
             RETURNING interaction_group_id, last_announced_character_ids, due_at, generation, waiting_for_return AS \"waiting_for_return: bool\"",
            interaction_group_id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading presence narration state for interaction group {interaction_group_id}"))?
        .try_into()
    }

    /// Persist an interaction group's newly announced set, clearing any pending deadline
    /// (an immediate arrival, or a deadline firing with someone still
    /// online). Fails the update if `generation` no longer matches - a stale
    /// caller must reload and recheck rather than overwrite a newer change.
    pub async fn announce_presence(
        &self,
        interaction_group_id: i64,
        character_ids: &[i64],
        generation: i64,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting presence announcement")?;
        Self::announce_presence_in(
            &mut transaction,
            interaction_group_id,
            character_ids,
            generation,
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing presence announcement")
    }

    async fn announce_presence_in(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        character_ids: &[i64],
        generation: i64,
    ) -> Result<()> {
        let ids = serde_json::to_string(character_ids).context("serializing announced set")?;
        let waiting_for_return = character_ids.is_empty();
        let updated = sqlx::query!(
            "UPDATE presence_narration SET last_announced_character_ids = CASE WHEN ? THEN last_announced_character_ids ELSE ? END, \
             waiting_for_return = ?, due_at = NULL, generation = generation + 1 \
             WHERE interaction_group_id = ? AND generation = ?",
            waiting_for_return,
            ids,
            waiting_for_return,
            interaction_group_id,
            generation,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("announcing presence for interaction group {interaction_group_id}"))?
        .rows_affected();
        ensure!(
            updated == 1,
            "presence narration for group {interaction_group_id} changed before announcing"
        );
        Ok(())
    }

    /// Only the execution host calls recovery, before accepting connections.
    /// Inspection and command-line database readers must not change live presence.
    pub async fn recover_presence(&self) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting presence recovery")?;
        sqlx::query!(
            "UPDATE character_presence SET absent_since = CURRENT_TIMESTAMP, generation = generation + 1 WHERE absent_since IS NULL",
        )
            .execute(&mut *transaction).await.context("releasing lost process connections")?;
        sqlx::query!("UPDATE presence_narration SET waiting_for_return = 1",)
            .execute(&mut *transaction)
            .await
            .context("restoring empty-period presence state")?;
        transaction
            .commit()
            .await
            .context("committing presence recovery")
    }

    pub async fn next_presence_deadline(&self, world_id: i64) -> Result<Option<(i64, i64, i64)>> {
        let deadline = sqlx::query!(
            "SELECT presence_narration.interaction_group_id, presence_narration.generation, \
             max(0, unixepoch(due_at) - unixepoch('now')) AS \"after_seconds?: i64\" FROM presence_narration \
             JOIN interaction_group ON interaction_group.id = presence_narration.interaction_group_id \
             WHERE interaction_group.world_id = ? AND interaction_group.retired_at IS NULL AND due_at IS NOT NULL \
             ORDER BY due_at, presence_narration.interaction_group_id LIMIT 1",
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("selecting durable presence deadline")?;
        deadline
            .map(|row| {
                Ok((
                    row.interaction_group_id,
                    row.generation,
                    row.after_seconds.with_context(|| {
                        format!(
                            "group {} has an invalid presence deadline timestamp",
                            row.interaction_group_id
                        )
                    })?,
                ))
            })
            .transpose()
    }

    /// The player-visible system errors of failed chat turns, each placed where
    /// it happened (design.md's Server shutdown and crashes) for a failure
    /// descending from a trigger message in the player's own history, or - for
    /// work no player started, such as presence narration - one on their current interaction group's GM
    /// history. `Role::System` marks an error entry. Nothing is returned for a
    /// member without active access.
    // INTENT: an error is shown where it happened, after the messages that
    // existed when its chat turn failed (`chat turn.error_position`, set in the
    // same transaction that records the failure) and before any that came
    // later, both on reload and when resyncing a live socket. The player is
    // told about a failure only when it descends from one of their triggers.
    //
    // RISKS: the entry reuses that position as its `id`, so it shares an id
    // with the message it follows. That is harmless while an id only orders
    // entries and marks a resync cursor, and errors sort after messages of the
    // same id. The sockets' "entry.id <= cursor" check in `send_chat_failure`
    // depends on it, so change the two together. Positions come from a global
    // id timeline, so they may fall between messages the player cannot see.
    //
    // WISH: something simpler, a failure as an ordinary entry of the chat
    // timeline with its own id. That means a message row in the player agent's
    // history, which the model reads, so it waits on the failure-context
    // decision in design.md's Product decisions. Ordering by time instead was
    // rejected because timestamps have whole-second resolution.
    async fn player_chat_errors(
        &self,
        member: &PlayerAgent,
        after_message_id: i64,
        only_chat_turn_id: Option<i64>,
    ) -> Result<Vec<PlayerChatEntry>> {
        let rows = sqlx::query!(
            "WITH RECURSIVE ancestry(failed_id, ancestor_id) AS ( \
                 SELECT id, id FROM chat_turn WHERE error IS NOT NULL \
                 UNION \
                 SELECT ancestry.failed_id, inference.chat_turn_id FROM ancestry \
                 JOIN chat_turn_cause ON chat_turn_cause.child_chat_turn_id = ancestry.ancestor_id \
                 LEFT JOIN tool_execution ON tool_execution.id = chat_turn_cause.source_tool_execution_id \
                 LEFT JOIN message AS cause_message ON cause_message.id = chat_turn_cause.source_message_id \
                 JOIN inference ON inference.id = COALESCE(tool_execution.inference_id, cause_message.source_inference_id) \
                 WHERE inference.chat_turn_id IS NOT NULL \
                 UNION \
                 SELECT ancestry.failed_id, cause_message.trigger_chat_turn_id FROM ancestry \
                 JOIN chat_turn_cause ON chat_turn_cause.child_chat_turn_id = ancestry.ancestor_id \
                 JOIN message AS cause_message ON cause_message.id = chat_turn_cause.source_message_id \
                 WHERE cause_message.trigger_chat_turn_id IS NOT NULL) \
             SELECT chat_turn.id AS \"chat_turn_id!: i64\", chat_turn.error AS \"error!\", \
                    chat_turn.error_position AS \"position!: i64\" \
             FROM ancestry \
             JOIN chat_turn ON chat_turn.id = ancestry.failed_id \
             JOIN message ON message.trigger_chat_turn_id = ancestry.ancestor_id \
             JOIN history_entry ON history_entry.id = message.id \
             JOIN world_member ON world_member.world_id = chat_turn.world_id \
             JOIN player_character ON player_character.member_id = world_member.id \
             LEFT JOIN character_interaction_group ON character_interaction_group.character_id = player_character.character_id \
             LEFT JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id AND interaction_group.retired_at IS NULL \
             WHERE world_member.id = ? AND world_member.world_id = ? AND world_member.user_id = ? \
               AND world_member.access = 'active' \
               AND player_character.character_id = ? AND player_character.agent_id = ? \
               AND chat_turn.error IS NOT NULL AND (? IS NULL OR chat_turn.id = ?) \
               AND chat_turn.error_position > ? \
               AND (history_entry.chat_id = (SELECT chat_id FROM agent_history WHERE agent_id = player_character.agent_id) \
                    OR (history_entry.chat_id = interaction_group.chat_id \
                        AND NOT EXISTS (SELECT 1 FROM message AS player_turn \
                            JOIN history_entry AS player_entry ON player_entry.id = player_turn.id \
                            JOIN agent_history ON agent_history.chat_id = player_entry.chat_id \
                            JOIN player_character AS turn_owner ON turn_owner.agent_id = agent_history.agent_id \
                            WHERE player_turn.trigger_chat_turn_id = ancestry.ancestor_id))) \
             GROUP BY chat_turn.id ORDER BY chat_turn.error_position",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
            member.agent_id,
            only_chat_turn_id,
            only_chat_turn_id,
            after_message_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading player-visible system errors")?;
        Ok(rows
            .into_iter()
            .map(|row| PlayerChatEntry {
                id: row.position,
                role: Role::System,
                text: row.error,
                speaker: None,
                mine: false,
                whispered: false,
                chat_turn_id: Some(row.chat_turn_id),
            })
            .collect())
    }

    /// The system error entry of one failed chat turn, if this player may see it.
    pub async fn player_chat_error(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
    ) -> Result<Option<PlayerChatEntry>> {
        Ok(self
            .player_chat_errors(member, 0, Some(chat_turn_id))
            .await?
            .into_iter()
            .next())
    }

    /// Claim once before inference. An error must not turn an overdue row into
    /// an automatic model retry loop; the last narrated set remains unchanged.
    pub async fn consume_presence_deadline(
        &self,
        interaction_group_id: i64,
        generation: i64,
    ) -> Result<Option<PresenceNarration>> {
        sqlx::query_as!(
            PresenceNarrationRow,
            "UPDATE presence_narration SET due_at = NULL, generation = generation + 1 \
             WHERE interaction_group_id = ? AND generation = ? AND due_at IS NOT NULL \
             AND EXISTS (SELECT 1 FROM interaction_group WHERE id = interaction_group_id AND retired_at IS NULL) \
             RETURNING interaction_group_id, last_announced_character_ids, due_at, generation, waiting_for_return AS \"waiting_for_return: bool\"",
            interaction_group_id,
            generation,
        ).fetch_optional(&self.pool).await
            .context("consuming presence deadline")?.map(TryInto::try_into).transpose()
    }

    /// Schedule (or reschedule) an interaction group's pending deadline `after_seconds`
    /// from now, bumping its generation so an earlier-scheduled timer
    /// recognizes itself as stale. Fails if `generation` no longer matches -
    /// a stale caller must reload. Returns the new generation. The world
    /// worker selects this durable UTC deadline on its next wake.
    pub async fn schedule_presence_deadline(
        &self,
        interaction_group_id: i64,
        after_seconds: i64,
        generation: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "UPDATE presence_narration \
             SET due_at = datetime(CURRENT_TIMESTAMP, ? || ' seconds'), waiting_for_return = 0, generation = generation + 1 \
             WHERE interaction_group_id = ? AND generation = ? RETURNING generation",
            after_seconds,
            interaction_group_id,
            generation,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("scheduling presence deadline for interaction group {interaction_group_id}"))?
        .with_context(|| format!("presence narration for interaction group {interaction_group_id} changed before scheduling"))
    }

    /// The display name of one character, for attributing an action to the GM.
    pub async fn character_name(&self, character_id: i64) -> Result<String> {
        sqlx::query_scalar!("SELECT name FROM character WHERE id = ?", character_id,)
            .fetch_optional(&self.pool)
            .await
            .context("loading character name")?
            .with_context(|| format!("character {character_id} does not exist"))
    }

    /// Load the text-only portion of one active membership's player-agent
    /// history in stored message order. This is used by the game page on
    /// every reload; it does not rely on a websocket's in-memory lifetime.
    pub async fn player_chat(&self, member: &PlayerAgent) -> Result<Vec<PlayerChatEntry>> {
        self.player_chat_after(member, None).await
    }

    /// Whether this player agent has completed its opening turn. This is
    /// intentionally based on durable history rather than player chat: a
    /// normal empty assistant completion has no player-chat entry.
    pub async fn player_agent_has_assistant_reply(&self, agent_id: i64) -> Result<bool> {
        let assistant_json =
            serde_json::to_string(&Role::Assistant).context("encoding assistant role")?;
        let reply: Option<i64> = sqlx::query_scalar!(
            "SELECT 1 FROM agent_history \
             JOIN history_entry ON history_entry.chat_id = agent_history.chat_id \
             JOIN message ON message.id = history_entry.id \
             WHERE agent_history.agent_id = ? AND message.role = ? LIMIT 1",
            agent_id,
            assistant_json,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking player agent assistant history")?;
        Ok(reply.is_some())
    }

    async fn ensure_active_player_chat(&self, member: &PlayerAgent) -> Result<()> {
        let active: Option<i64> = sqlx::query_scalar!(
            "SELECT 1 FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? \
             AND player_character.character_id = ? AND player_character.agent_id = ? AND member.access = 'active'",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
            member.agent_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking active player chat membership")?;
        ensure!(
            active.is_some(),
            "member {} has no active player chat in world {}",
            member.member_id,
            member.world_id
        );
        Ok(())
    }

    /// What a player reads for one stored message, if it is meant for the
    /// player-facing chat at all.
    async fn player_chat_entry(
        &self,
        member: &PlayerAgent,
        row: PlayerChatRow,
    ) -> Result<Option<PlayerChatEntry>> {
        let mut role = serde_json::from_str(&row.role).context("decoding player chat role")?;
        // Heard speech, and the player's own, whose tool result is tied to it.
        let spoken = row.action_id.is_some() && matches!(role, Role::Speech | Role::Tool);
        if spoken {
            role = Role::Speech;
        }
        let (mut speaker, mut mine, mut whispered) = (None, false, false);
        let text = if spoken {
            let (text, speech) = self.speech_chat(row.id).await?;
            if let Some(speech) = speech {
                mine = speech.speaker_id == member.character_id;
                whispered = speech.kind == "whisper";
                speaker = Some(speech.speaker);
            }
            text
        } else if let (MessageContent::Text(text), _) = self.recorded_content(row.content).await? {
            text
        } else {
            return Ok(None);
        };
        let shown = matches!(
            role,
            Role::User | Role::Assistant | Role::Narration | Role::Speech
        ) && !(role == Role::Assistant && text.is_empty());
        Ok(shown.then(|| PlayerChatEntry {
            id: row.id,
            role,
            text,
            speaker,
            mine,
            whispered,
            chat_turn_id: row.trigger_chat_turn_id.or(row.inference_chat_turn_id),
        }))
    }

    /// Load player-visible chat entries newer than a stored message cursor.
    /// A browser renders a snapshot, then asks the websocket for this delta so
    /// work completed between rendering and connection is neither lost nor
    /// duplicated.
    pub async fn player_chat_after(
        &self,
        member: &PlayerAgent,
        after_message_id: Option<i64>,
    ) -> Result<Vec<PlayerChatEntry>> {
        self.ensure_active_player_chat(member).await?;
        let after_message_id = after_message_id.unwrap_or_default();
        let rows = sqlx::query_as!(
            PlayerChatRow,
            "SELECT message.id, message.role, message.content, message.action_id, message.trigger_chat_turn_id, inference.chat_turn_id AS inference_chat_turn_id \
             FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             JOIN agent_history ON agent_history.agent_id = player_character.agent_id \
             JOIN history_entry ON history_entry.chat_id = agent_history.chat_id \
             JOIN message ON message.id = history_entry.id \
             LEFT JOIN inference ON inference.id = message.source_inference_id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? \
             AND player_character.character_id = ? AND player_character.agent_id = ? AND member.access = 'active' AND message.id > ? \
             AND message.origin = 'conversation' \
             ORDER BY history_entry.position",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
            member.agent_id,
            after_message_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading player chat history")?;
        let mut entries = Vec::new();
        for row in rows {
            entries.extend(self.player_chat_entry(member, row).await?);
        }
        entries.extend(
            self.player_chat_errors(member, after_message_id, None)
                .await?,
        );
        // Ids share one space across histories, so they order the error among
        // the player's own entries; an error follows its trigger message.
        entries.sort_by_key(|entry| (entry.id, entry.role == Role::System));
        Ok(entries)
    }

    /// Persist the texts of one GM narration in the histories of the connected
    /// player agents and the NPCs in that interaction group who are meant to receive them,
    /// all of a text's recipients referencing one `recorded_content` row - not a
    /// fresh copy of the text per recipient. NPCs who received a text are
    /// offered a chance to respond. Call this only after the triggering player
    /// agent has settled, so its tool-call/result chat turn stays intact.
    pub async fn append_interaction_group_narration(
        &self,
        world_id: i64,
        narration: &Narration,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting interaction group narration delivery")?;
        Self::append_interaction_group_narration_in(&mut transaction, world_id, narration).await?;
        transaction
            .commit()
            .await
            .context("committing interaction group narration delivery")
    }

    pub async fn append_presence_narration(
        &self,
        world_id: i64,
        presence: &PresenceNarration,
        character_ids: &[i64],
        narration: &Narration,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting presence narration delivery")?;
        Self::append_interaction_group_narration_in(&mut transaction, world_id, narration).await?;
        Self::announce_presence_in(
            &mut transaction,
            presence.interaction_group_id,
            character_ids,
            presence.generation,
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing presence narration delivery")
    }

    async fn append_interaction_group_narration_in(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        narration: &Narration,
    ) -> Result<()> {
        let hearers = Self::narration_hearers(transaction, world_id, &narration.audience).await?;
        if narration.opens_scene {
            sqlx::query!(
                "UPDATE interaction_group SET scene_narrated = 1 WHERE id = ?",
                narration.interaction_group_id,
            )
            .execute(&mut **transaction)
            .await
            .context("recording that the interaction group's scene was narrated")?;
        }
        let heard_by_npcs = Self::store_narration_texts(
            transaction,
            narration,
            &who_hears_each_text(narration, &hearers),
        )
        .await?;
        if !heard_by_npcs.is_empty() {
            Self::offer_npc_responses(
                transaction,
                narration.interaction_group_id,
                narration.chat_turn_id,
                &heard_by_npcs,
            )
            .await?;
        }
        Ok(())
    }

    /// The NPCs and connected PCs in an interaction group (design.md's Membership and
    /// presence: offline PCs do not receive narration).
    async fn narration_hearers(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        audience: &[i64],
    ) -> Result<Vec<Hearer>> {
        let audience =
            serde_json::to_string(audience).context("serializing a narration's audience")?;
        let mut hearers: Vec<Hearer> = sqlx::query!(
            "SELECT player_character.agent_id, player_character.character_id FROM world_member \
             JOIN player_character ON player_character.member_id = world_member.id \
             JOIN character_presence ON character_presence.character_id = player_character.character_id \
             WHERE world_member.world_id = ? AND world_member.access = 'active' \
             AND player_character.character_id IN (SELECT value FROM json_each(?)) \
             AND character_presence.absent_since IS NULL \
             ORDER BY player_character.agent_id",
            world_id,
            audience,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding connected player agents in narrated interaction group")?
        .into_iter()
        .map(|row| Hearer {
            agent_id: row.agent_id,
            character_id: row.character_id,
            is_npc: false,
        })
        .collect();
        hearers.extend(
            sqlx::query!(
                "SELECT npc_agent.agent_id, npc_agent.character_id FROM npc_agent \
                 WHERE npc_agent.character_id IN (SELECT value FROM json_each(?)) \
                 ORDER BY npc_agent.agent_id",
                audience,
            )
            .fetch_all(&mut **transaction)
            .await
            .context("finding the NPCs in the narrated interaction group")?
            .into_iter()
            .map(|row| Hearer {
                agent_id: row.agent_id,
                character_id: row.character_id,
                is_npc: true,
            }),
        );
        Ok(hearers)
    }

    /// Write each text once and a message referencing it into each receiver's
    /// history. Returns the messages NPCs received, which may invite a response.
    async fn store_narration_texts(
        transaction: &mut Transaction<'_, Sqlite>,
        narration: &Narration,
        receiving: &[Vec<&Hearer>],
    ) -> Result<Vec<i64>> {
        let mut heard_by_npcs = Vec::new();
        for (text, receivers) in narration.texts.iter().zip(receiving) {
            if receivers.is_empty() {
                continue;
            }
            let content_id =
                Self::content_in(transaction, &MessageContent::Text(text.text.clone()), "").await?;
            for hearer in receivers {
                let chat_id = history::chat_for_agent(transaction, hearer.agent_id).await?;
                let message_id = Self::insert_message_with_content(
                    transaction,
                    chat_id,
                    (Role::Narration, MessageOrigin::Conversation),
                    content_id,
                    Some(narration.inference_id),
                    None,
                    None,
                )
                .await
                .with_context(|| {
                    format!("storing group narration for agent {}", hearer.agent_id)
                })?;
                // The character whose action this describes does not respond to
                // it, as with their own speech.
                if hearer.is_npc && Some(hearer.character_id) != narration.actor {
                    heard_by_npcs.push(message_id);
                }
            }
        }
        Ok(heard_by_npcs)
    }

    /// Whether the GM has already narrated the interaction group's initial scene.
    pub async fn interaction_group_scene_narrated(
        &self,
        interaction_group_id: i64,
    ) -> Result<bool> {
        sqlx::query_scalar!(
            "SELECT scene_narrated AS \"narrated!: bool\" FROM interaction_group WHERE id = ?",
            interaction_group_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| {
            format!("loading whether group {interaction_group_id} has its scene narrated")
        })?
        .with_context(|| format!("interaction group {interaction_group_id} does not exist"))
    }

    /// The NPCs currently in an interaction group.
    pub async fn interaction_group_npc_ids(&self, interaction_group_id: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar!(
            "SELECT character.id FROM character_interaction_group \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE character_interaction_group.interaction_group_id = ? AND character.role = 'npc' AND character.deleted = 0 \
             ORDER BY character.id",
            interaction_group_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the NPCs in interaction group {interaction_group_id}"))
    }

    /// The characters currently in an interaction group, players and NPCs.
    pub async fn interaction_group_character_ids(
        &self,
        interaction_group_id: i64,
    ) -> Result<Vec<i64>> {
        sqlx::query_scalar!(
            "SELECT character_id FROM character_interaction_group WHERE interaction_group_id = ? ORDER BY character_id",
            interaction_group_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the characters in interaction group {interaction_group_id}"))
    }

    /// Mark an agent's plain-text reply as refused, so Developer Mode flags it.
    pub async fn reject_reply(&self, inference_id: i64) -> Result<()> {
        sqlx::query!(
            "UPDATE message SET reply_rejected = 1 \
             WHERE source_inference_id = ? AND source_tool_execution_id IS NULL",
            inference_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("flagging the reply of inference {inference_id} as rejected"))?;
        Ok(())
    }

    /// Load the context an interaction group's GM may use to judge one action. This is
    /// addressed through the interaction group's own chat, never a model-provided
    /// location id.
    pub async fn gm_scene(&self, world_id: i64, chat_id: i64) -> Result<GmScene> {
        let (interaction_group_id, location_id, location_name, location_description, gm_notes, interaction_group_gm_notes): (
            i64,
            i64,
            String,
            String,
            String,
            String,
        ) = sqlx::query!(
            "SELECT interaction_group.id AS interaction_group_id, location.id AS location_id, location.name AS location_name, location.description AS location_description, location.gm_notes, \
                    interaction_group.gm_notes AS interaction_group_gm_notes \
             FROM interaction_group JOIN location ON location.id = interaction_group.location_id \
             WHERE interaction_group.chat_id = ? AND interaction_group.world_id = ?",
            chat_id,
            world_id,
        ).map(|row| (row.interaction_group_id, row.location_id, row.location_name, row.location_description, row.gm_notes, row.interaction_group_gm_notes,))
        .fetch_optional(&self.pool)
        .await
        .context("loading interaction group GM scene")?
        .with_context(|| format!("chat {chat_id} is not an interaction group's GM history in world {world_id}"))?;
        Ok(GmScene {
            location_name,
            location_description,
            gm_notes: serde_json::from_str(&gm_notes).context("decoding location GM notes")?,
            interaction_group_gm_notes: serde_json::from_str(&interaction_group_gm_notes)
                .context("decoding interaction group GM notes")?,
            items: Self::location_items(&self.pool, location_id).await?,
            characters: Self::interaction_group_gm_characters(&self.pool, interaction_group_id)
                .await?,
            other_interaction_groups: Self::other_interaction_groups_at(
                &self.pool,
                world_id,
                location_id,
                interaction_group_id,
            )
            .await?,
        })
    }

    async fn other_interaction_groups_at(
        pool: &SqlitePool,
        world_id: i64,
        location_id: i64,
        interaction_group_id: i64,
    ) -> Result<Vec<OtherInteractionGroup>> {
        let rows = sqlx::query!(
            "SELECT interaction_group.id AS interaction_group_id, character.id AS character_id, character.name AS name, character_interaction_group.description AS position              FROM interaction_group              JOIN character_interaction_group ON character_interaction_group.interaction_group_id = interaction_group.id              JOIN character ON character.id = character_interaction_group.character_id              WHERE interaction_group.world_id = ? AND interaction_group.location_id = ? AND interaction_group.id != ?                AND interaction_group.retired_at IS NULL              ORDER BY interaction_group.id, character.id",
            world_id,
            location_id,
            interaction_group_id,
        )
        .fetch_all(pool)
        .await
        .context("loading the other interaction groups at the GM's location")?;
        let mut interaction_groups: Vec<OtherInteractionGroup> = Vec::new();
        for row in rows {
            let member = InteractionGroupMember {
                id: row.character_id,
                name: row.name,
                position: row.position,
            };
            match interaction_groups.last_mut() {
                Some(interaction_group) if interaction_group.id == row.interaction_group_id => {
                    interaction_group.characters.push(member)
                }
                _ => interaction_groups.push(OtherInteractionGroup {
                    id: row.interaction_group_id,
                    characters: vec![member],
                }),
            }
        }
        Ok(interaction_groups)
    }

    async fn location_items(pool: &SqlitePool, location_id: i64) -> Result<Vec<SceneItem>> {
        sqlx::query_as!(
            SceneItem,
            "SELECT item.name, item.description FROM item_location \
             JOIN item ON item.id = item_location.item_id \
             WHERE item_location.location_id = ? AND item.deleted = 0 ORDER BY item.id",
            location_id,
        )
        .fetch_all(pool)
        .await
        .context("loading location items")
    }

    async fn character_items(pool: &SqlitePool, character_id: i64) -> Result<Vec<SceneItem>> {
        sqlx::query_as!(
            SceneItem,
            "SELECT item.name, item.description FROM item_character \
             JOIN item ON item.id = item_character.item_id \
             WHERE item_character.character_id = ? AND item.deleted = 0 ORDER BY item.id",
            character_id,
        )
        .fetch_all(pool)
        .await
        .context("loading character inventory")
    }

    async fn location_npcs(pool: &SqlitePool, location_id: i64) -> Result<Vec<SceneNpc>> {
        sqlx::query_as!(
            SceneNpc,
            "SELECT character.name, character.description FROM character_interaction_group \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE interaction_group.location_id = ? AND character.role = 'npc' AND character.deleted = 0 ORDER BY character.id",
            location_id,
        )
        .fetch_all(pool)
        .await
        .context("loading location NPCs")
    }

    async fn interaction_group_gm_characters(
        pool: &SqlitePool,
        interaction_group_id: i64,
    ) -> Result<Vec<GmSceneCharacter>> {
        let rows: Vec<GmSceneCharacterRow> = sqlx::query_as!(
            GmSceneCharacterRow,
            "SELECT character.id, character.name, character.description, character_interaction_group.description AS position, character.sheet, character.gm_notes              FROM character_interaction_group JOIN character ON character.id = character_interaction_group.character_id              WHERE character_interaction_group.interaction_group_id = ? AND character.deleted = 0 ORDER BY character.id",
            interaction_group_id,
        )
        .fetch_all(pool)
        .await
        .context("loading interaction group characters for GM")?;
        let mut characters = Vec::new();
        for row in rows {
            characters.push(GmSceneCharacter {
                inventory: Self::character_items(pool, row.id).await?,
                effects: Self::character_effects(pool, row.id).await?,
                activity: Self::current_activity(pool, row.id).await?.map(|activity| {
                    SceneActivity {
                        description: activity.description,
                        from: game_clock(activity.started),
                        until: game_clock(activity.ends),
                    }
                }),
                id: row.id,
                name: row.name,
                description: row.description,
                position: row.position,
                sheet: serde_json::from_str(&row.sheet)
                    .context("decoding character sheet for GM")?,
                gm_notes: serde_json::from_str(&row.gm_notes)
                    .context("decoding character GM notes")?,
            });
        }
        Ok(characters)
    }

    /// Roll the Adventurer's starting Hit Protection once. Repeating a tool
    /// call returns the stored result instead of offering a reroll.
    pub async fn roll_hit_protection(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
        call: Option<i64>,
    ) -> Result<i64> {
        let mut transaction = self.pool.begin().await.context("starting HP roll")?;
        let character_id = Self::player_character_id(&mut transaction, member)
            .await
            .context("loading Adventurer for HP roll")?;
        if let Some(hp) = Self::sheet_in(&mut transaction, character_id).await?.hp {
            transaction
                .commit()
                .await
                .context("committing existing HP roll")?;
            return Ok(hp.max);
        }
        let hp = rand::rng().random_range(1..=6);
        Self::set_sheet_value(
            &mut transaction,
            character_id,
            "hp",
            &serde_json::json!(Stat::full(hp)),
        )
        .await?;
        let result = Self::content_in(
            &mut transaction,
            &MessageContent::Text(format!(r#"{{"hp":{hp}}}"#)),
            "",
        )
        .await?;
        Self::record_action(&mut transaction, chat_turn_id, call, None, result).await?;
        transaction.commit().await.context("committing HP roll")?;
        Ok(hp)
    }

    /// Roll STR, DEX, and WIL in order, once, using Cairn's 3d6 rule.
    pub async fn roll_attributes(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
        call: Option<i64>,
    ) -> Result<(i64, i64, i64)> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting attribute rolls")?;
        let character_id = Self::player_character_id(&mut transaction, member)
            .await
            .context("loading Adventurer for attribute rolls")?;
        let sheet = Self::sheet_in(&mut transaction, character_id).await?;
        let values = [sheet.strength, sheet.dexterity, sheet.willpower];
        if let [Some(strength), Some(dexterity), Some(will)] = values {
            transaction
                .commit()
                .await
                .context("committing existing attribute rolls")?;
            return Ok((strength.max, dexterity.max, will.max));
        }
        ensure!(
            values.iter().all(Option::is_none),
            "Adventurer has a partial attribute roll"
        );
        let (strength, dexterity, will) = {
            let mut rng = rand::rng();
            let mut roll = || (0..3).map(|_| rng.random_range(1..=6)).sum::<i64>();
            (roll(), roll(), roll())
        };
        for (key, value) in [("str", strength), ("dex", dexterity), ("wil", will)] {
            Self::set_sheet_value(
                &mut transaction,
                character_id,
                key,
                &serde_json::json!(Stat::full(value)),
            )
            .await?;
        }
        let result = Self::content_in(
            &mut transaction,
            &MessageContent::Text(format!(
                r#"{{"str":{strength},"dex":{dexterity},"wil":{will}}}"#
            )),
            "",
        )
        .await?;
        Self::record_action(&mut transaction, chat_turn_id, call, None, result).await?;
        transaction
            .commit()
            .await
            .context("committing attribute rolls")?;
        Ok((strength, dexterity, will))
    }

    pub async fn ready_to_begin(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
        call: Option<i64>,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await.context("starting ready-to-begin")?;
        let character_id = Self::player_character_id(&mut transaction, member)
            .await
            .context("loading Adventurer to mark ready")?;
        ensure!(
            Self::sheet_in(&mut transaction, character_id)
                .await?
                .is_rolled(),
            "Adventurer must roll Hit Protection and all attributes before beginning"
        );
        Self::set_sheet_value(
            &mut transaction,
            character_id,
            "ready",
            &serde_json::json!(true),
        )
        .await?;
        let result = Self::content_in(
            &mut transaction,
            &MessageContent::Text(r#"{"ready":true}"#.to_string()),
            "",
        )
        .await?;
        Self::record_action(&mut transaction, chat_turn_id, call, None, result).await?;
        transaction
            .commit()
            .await
            .context("committing ready-to-begin")
    }

    pub async fn is_ready_to_begin(&self, member: &PlayerAgent) -> Result<bool> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("checking Adventurer readiness")?;
        let character_id = Self::player_character_id(&mut transaction, member).await?;
        let ready = Self::sheet_in(&mut transaction, character_id).await?.ready;
        transaction
            .commit()
            .await
            .context("committing Adventurer readiness check")?;
        Ok(ready)
    }

    /// The character a player may act as: their active membership's character,
    /// checked now rather than trusted from when the page loaded.
    pub async fn player_actor(&self, member: &PlayerAgent) -> Result<CharacterActor> {
        sqlx::query_scalar!(
            "SELECT player_character.character_id AS \"character_id!: i64\" \
             FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? \
               AND member.access = 'active' AND player_character.character_id = ? AND player_character.agent_id = ?",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
            member.agent_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking the player's active character")?
        .map(|character_id| CharacterActor {
            world_id: member.world_id,
            character_id,
        })
        .with_context(|| {
            format!(
                "member {} has no active character {} in world {}",
                member.member_id, member.character_id, member.world_id
            )
        })
    }

    /// Whether anyone currently controls this character: an NPC always, a PC
    /// only while its player's membership is active. Checked in the
    /// transactions that submit and apply an action, so access lost since the
    /// actor was built is honoured.
    async fn character_may_act(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
    ) -> Result<bool> {
        let controlled = sqlx::query_scalar!(
            "SELECT EXISTS( \
                 SELECT 1 FROM npc_agent WHERE character_id = ?1 \
                 UNION ALL \
                 SELECT 1 FROM player_character \
                 JOIN world_member ON world_member.id = player_character.member_id \
                 WHERE player_character.character_id = ?1 AND world_member.access = 'active') AS \"controlled!: bool\"",
            character_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("checking who controls the character")?;
        Ok(controlled)
    }

    /// Retain a validated character action and assign the next world-local id
    /// before forwarding it to the location GM. The actor's interaction group determines
    /// the GM, so neither can be selected by model or browser input.
    pub async fn create_pending_action(
        &self,
        actor: &CharacterActor,
        chat_turn_id: i64,
        requesting_tool_execution_id: i64,
        tool: &str,
        args: &str,
    ) -> Result<PendingAction> {
        let mut transaction = self.pool.begin().await.with_context(|| {
            format!(
                "starting pending {tool} action for character {}",
                actor.character_id
            )
        })?;
        let pending = Self::create_pending_action_in(
            &mut transaction,
            actor,
            chat_turn_id,
            requesting_tool_execution_id,
            (tool, args),
        )
        .await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing pending {tool} action {}", pending.id))?;
        Ok(pending)
    }

    pub(super) async fn create_pending_action_in(
        transaction: &mut Transaction<'_, Sqlite>,
        actor: &CharacterActor,
        chat_turn_id: i64,
        requesting_tool_execution_id: i64,
        (tool, args): (&str, &str),
    ) -> Result<PendingAction> {
        let (tool, args) = carried_action(tool, args)?;
        let (tool, args) = (tool.as_str(), args.as_str());
        let (character_id, gm_agent_id, gm_chat_id): (i64, i64, i64) = sqlx::query!(
            "SELECT character.id, chat.agent_id, interaction_group.chat_id \
             FROM character \
             JOIN character_interaction_group ON character_interaction_group.character_id = character.id \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN chat ON chat.id = interaction_group.chat_id \
             WHERE character.id = ? AND character.world_id = ?",
            actor.character_id,
            actor.world_id,
        )
        .map(|row| (row.id, row.agent_id, row.chat_id))
        .fetch_optional(&mut **transaction)
        .await
        .context("resolving action character and interaction group GM")?
        .context("the acting character has no interaction group and GM")?;
        ensure!(
            Self::character_may_act(transaction, character_id).await?,
            "character {character_id} has no active player and cannot act"
        );
        let chat_turn_matches: Option<i64> = sqlx::query_scalar!(
            "SELECT id FROM chat_turn WHERE id = ? AND world_id = ?",
            chat_turn_id,
            actor.world_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("checking action chat turn world")?;
        ensure!(
            chat_turn_matches.is_some(),
            "chat turn {chat_turn_id} is not in world {}",
            actor.world_id
        );
        let action_id: i64 = sqlx::query_scalar!(
            "UPDATE world SET next_action_id = next_action_id + 1 WHERE id = ? \
             RETURNING next_action_id",
            actor.world_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("allocating action id in world {}", actor.world_id))?;
        sqlx::query!(
            "INSERT INTO pending_action \
             (world_id, id, chat_turn_id, requesting_tool_execution_id, character_id, gm_agent_id, gm_chat_id, tool, args) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            actor.world_id,
            action_id,
            chat_turn_id,
            requesting_tool_execution_id,
            character_id,
            gm_agent_id,
            gm_chat_id,
            tool,
            args,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("storing pending {tool} action {action_id}"))?;
        Ok(PendingAction {
            world_id: actor.world_id,
            id: action_id,
            chat_turn_id,
            requesting_tool_execution_id,
            character_id,
            gm_agent_id,
            gm_chat_id,
            tool: tool.to_string(),
            args: args.to_string(),
        })
    }

    /// Resolve an action only from the GM relationship it was assigned to.
    /// Moving it into the immutable action log and retiring the pending row are
    /// one transaction, so a later call cannot execute its effect twice. This
    /// is the sole authority for action resolution (design.md: "They cannot be
    /// approved twice") - no caller-side flag mirrors this state. A repeated
    /// resolve attempt for an `action_id` that is no longer pending, because
    /// this exact GM already resolved it, returns the recorded outcome
    /// verbatim instead of failing or re-running `execute_approved_action`;
    /// the caller compares its requested decision against the returned one
    /// and reports a conflicting decision as an ordinary tool rejection, not
    /// an error - a later rejection reason can never replace the original
    /// result. An `action_id` that was never valid for this world still
    /// fails loudly.
    pub async fn resolve_pending_action(
        &self,
        gm_agent_id: i64,
        world_id: i64,
        action_id: i64,
        approving_tool_execution_id: i64,
        result: &str,
        approval: &Approval,
    ) -> Result<ResolvedAction> {
        let mut owned =
            self.pool.begin().await.with_context(|| {
                format!("resolving action {action_id} through GM {gm_agent_id}")
            })?;
        let transaction = &mut owned;
        let pending: Option<PendingAction> = sqlx::query_as!(
            PendingActionRow,
            "SELECT world_id, id, chat_turn_id, requesting_tool_execution_id, character_id, gm_agent_id, gm_chat_id, tool, args \
             FROM pending_action WHERE world_id = ? AND id = ? AND gm_agent_id = ?",
            world_id,
            action_id,
            gm_agent_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("loading pending action for interaction group GM")?
        .map(Into::into);
        let Some(action) = pending else {
            return Self::already_resolved_action(transaction, world_id, gm_agent_id, action_id)
                .await;
        };
        let (outcome, speech, save_failed) = Self::decide_outcome(
            transaction,
            &action,
            result,
            (approval, approving_tool_execution_id),
        )
        .await?;
        if action.tool == "take" && matches!(outcome, ActionOutcome::Applied(_)) && !save_failed {
            let interaction_group_id =
                Self::character_interaction_group_in(transaction, action.character_id).await?;
            Self::advance_scene_revision(transaction, interaction_group_id).await?;
        }
        let (result_content_id, heard_by) = Self::record_resolution(
            transaction,
            &action,
            approving_tool_execution_id,
            &outcome,
            speech.as_ref(),
        )
        .await?;
        let deleted = sqlx::query!(
            "DELETE FROM pending_action WHERE world_id = ? AND id = ? AND gm_agent_id = ?",
            world_id,
            action_id,
            gm_agent_id,
        )
        .execute(&mut **transaction)
        .await
        .context("retiring resolved pending action")?
        .rows_affected();
        ensure!(
            deleted == 1,
            "pending action {action_id} changed while resolving"
        );
        let resolved = ResolvedAction {
            id: action_id,
            outcome,
            result_content_id,
            heard_by,
            save_failed,
        };
        owned
            .commit()
            .await
            .with_context(|| format!("committing resolved action {action_id}"))?;
        Ok(resolved)
    }

    /// The recorded outcome of an action this GM already resolved, returned verbatim without
    /// re-executing anything. An `action_id` that was never valid for this world fails loudly.
    /// Only the decision and result reference are needed here, so this reads the settled
    /// `action` row directly rather than re-deriving tool/args/character_id through the
    /// original call.
    async fn already_resolved_action(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        gm_agent_id: i64,
        action_id: i64,
    ) -> Result<ResolvedAction> {
        // A save the approval rolled is recorded under the approving call.
        let resolved: Option<(bool, i64, bool)> = sqlx::query!(
            "SELECT action.approved AS \"approved: bool\", action.result_content_id, \
                    EXISTS (SELECT 1 FROM save_roll \
                            WHERE save_roll.source_tool_execution_id = action.approving_tool_execution_id \
                              AND save_roll.passed = 0) AS \"save_failed!: bool\" \
             FROM action \
             JOIN chat_turn ON chat_turn.id = action.chat_turn_id \
             JOIN tool_execution AS approving_tool_execution \
                 ON approving_tool_execution.id = action.approving_tool_execution_id \
             JOIN inference AS approving_inference \
                 ON approving_inference.id = approving_tool_execution.inference_id \
             WHERE chat_turn.world_id = ? AND action.pending_action_id = ? \
               AND approving_inference.agent_id = ?",
            world_id,
            action_id,
            gm_agent_id,
        )
        .map(|row| (row.approved, row.result_content_id, row.save_failed))
        .fetch_optional(&mut **transaction)
        .await
        .context("checking for an already-resolved action")?;
        let (approved, result_content_id, save_failed) = resolved.with_context(|| {
            format!(
                "action {action_id} is not pending for group GM {gm_agent_id} in world {world_id}"
            )
        })?;
        let MessageContent::Text(text) =
            Self::content_in_transaction(transaction, result_content_id).await?
        else {
            anyhow::bail!("recorded result of action {action_id} is not text");
        };
        Ok(ResolvedAction {
            id: action_id,
            outcome: ActionOutcome::from_record(approved, text),
            result_content_id,
            heard_by: Vec::new(),
            save_failed,
        })
    }

    /// What becomes of a pending action given the GM's decision: applied, rejected, or failed
    /// to apply. An approved speech action also yields the speech to deliver.
    async fn decide_outcome(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        result: &str,
        (approval, source): (&Approval, i64),
    ) -> Result<(ActionOutcome, Option<speech::SpeechPlan>, bool)> {
        if result != "approved" {
            return Ok((ActionOutcome::Rejected(result.to_string()), None, false));
        }
        if !Self::character_may_act(transaction, action.character_id).await? {
            return Ok((
                ActionOutcome::Failed("the character no longer has an active player".to_string()),
                None,
                false,
            ));
        }
        if action.tool == "speak" {
            let unheard = Hearing::default();
            let hearing = match approval {
                Approval::Speech(hearing) => hearing,
                Approval::Action { .. } | Approval::Move { .. } => &unheard,
            };
            return Ok(
                match Self::plan_speech(transaction, action, hearing).await? {
                    Ok(plan) => (
                        ActionOutcome::Applied(plan.words().to_string()),
                        Some(plan),
                        false,
                    ),
                    Err(reason) => (ActionOutcome::Failed(reason), None, false),
                },
            );
        }
        Ok(
            match Self::execute_approved_action(transaction, action, (approval, source)).await? {
                Ok((text, save_failed)) => (ActionOutcome::Applied(text), None, save_failed),
                Err(reason) => (ActionOutcome::Failed(reason), None, false),
            },
        )
    }

    /// Record the resolved action and deliver its speech. Returns the recorded result and who
    /// heard the speech.
    async fn record_resolution(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        approving_tool_execution_id: i64,
        outcome: &ActionOutcome,
        speech: Option<&speech::SpeechPlan>,
    ) -> Result<(i64, Vec<String>)> {
        let (approved, result_text) = outcome.record();
        let result_content_id =
            Self::content_in(transaction, &MessageContent::Text(result_text), "").await?;
        let recorded_action_id = sqlx::query_scalar!(
            "INSERT INTO action \
             (chat_turn_id, requesting_tool_execution_id, approving_tool_execution_id, result_content_id, approved, pending_action_id) \
             VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
            action.chat_turn_id,
            action.requesting_tool_execution_id,
            approving_tool_execution_id,
            result_content_id,
            approved,
            action.id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("recording resolved action {}", action.id))?;
        let mut heard_by = Vec::new();
        if let Some(plan) = speech {
            Self::commit_speech(
                transaction,
                plan,
                action.chat_turn_id,
                recorded_action_id,
                result_content_id,
            )
            .await?;
            heard_by = plan.hearer_names();
        }
        Ok((result_content_id, heard_by))
    }

    /// Why an action requested by this tool call was approved but could not be
    /// applied, if that is how it ended; the caller reports it as its result.
    pub async fn failed_action_reason(
        &self,
        requesting_tool_execution_id: i64,
    ) -> Result<Option<String>> {
        let row = sqlx::query!(
            "SELECT action.approved AS \"approved: bool\", \
                    json_extract(recorded_content.body, '$.content.value') AS \"result!: String\" \
             FROM action JOIN recorded_content ON recorded_content.id = action.result_content_id \
             WHERE action.requesting_tool_execution_id = ?",
            requesting_tool_execution_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("looking up the outcome of a requested action")?;
        Ok(row.and_then(
            |row| match ActionOutcome::from_record(row.approved, row.result) {
                ActionOutcome::Failed(reason) => Some(reason),
                ActionOutcome::Applied(_) | ActionOutcome::Rejected(_) => None,
            },
        ))
    }

    /// Apply the compact set of stateful actions from their stored pending
    /// rows. The GM never supplies an item or character id: the action's
    /// validated arguments and its membership-owned actor are the only input.
    /// An action that takes longer than a short turn, by the GM's `seconds`, also makes its
    /// character busy for that long. `Ok(Err(reason))` is an action that cannot happen in the
    /// current world (a game-state outcome reported to the GM and the caller); `Err` is a
    /// system failure.
    async fn execute_approved_action(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        (approval, source): (&Approval, i64),
    ) -> Result<std::result::Result<(String, bool), String>> {
        let seconds = approval.seconds();
        let lasting = seconds > SHORT_TURN_SECONDS;
        let interrupting = Self::interruption_of(transaction, action).await?;
        let used =
            match Self::short_action_ready_times(transaction, action, (lasting, interrupting))
                .await?
            {
                Ok(used) => used,
                Err(reason) => return Ok(Err(reason)),
            };
        let CarriedOut {
            mut effects,
            doing,
            save_failed,
        } = match Self::carry_out(transaction, action, (approval, source)).await? {
            Ok(carried_out) => carried_out,
            Err(reason) => return Ok(Err(reason)),
        };
        let successor = lasting.then_some(Successor {
            description: &doing,
            seconds,
            destination: approval.destination().filter(|_| !save_failed),
            check_after: approval.check_after().filter(|_| !save_failed),
        });
        effects.extend(
            Self::begin_or_interrupt(transaction, action.character_id, interrupting, successor)
                .await?,
        );
        if !lasting {
            Self::finish_short_action(
                transaction,
                action,
                (approval.destination().filter(|_| !save_failed), used),
            )
            .await?;
        }
        let result = match effects.as_slice() {
            [] => "approved".to_string(),
            effects => format!("approved: {}", effects.join(", ")),
        };
        Ok(Ok((result, save_failed)))
    }

    /// Do what an approved action does, first rolling the save the approval requires, if any:
    /// once, in the transaction that resolves the action.
    async fn carry_out(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        (approval, source): (&Approval, i64),
    ) -> Result<std::result::Result<CarriedOut, String>> {
        let Some(request) = approval.required_save() else {
            return Ok(Self::apply_action(transaction, action)
                .await?
                .map(|(effects, doing)| CarriedOut {
                    effects,
                    doing,
                    save_failed: false,
                }));
        };
        let save = Self::save_in(transaction, action.character_id, request, source)
            .await?
            .ok_or(NoAttribute(request.attribute))?;
        let attribute = request.attribute.key().to_uppercase();
        if !save.passed {
            // Tried and not done: nothing changes hands and a move arrives nowhere, but the
            // time is spent. The activity says so, for whoever resolves its end.
            let doing = Self::attempted(action)?;
            return Ok(Ok(CarriedOut {
                effects: vec![format!(
                    "failed the {attribute} save, so it was tried and not done"
                )],
                doing: format!("{doing} (failed the {attribute} save)"),
                save_failed: true,
            }));
        }
        Ok(Self::apply_action(transaction, action)
            .await?
            .map(|(mut effects, doing)| {
                effects.insert(0, format!("passed the {attribute} save"));
                CarriedOut {
                    effects,
                    doing,
                    save_failed: false,
                }
            }))
    }

    /// What the character was trying to do, for an action it did not manage.
    fn attempted(action: &PendingAction) -> Result<String> {
        let parsing = || format!("parsing stored {} action arguments", action.tool);
        Ok(if action.tool == "take" {
            let arguments: TakeItemArguments =
                serde_json::from_str(&action.args).with_context(parsing)?;
            format!("trying to take {}", arguments.item)
        } else {
            let described: character_time::DescribedArguments =
                serde_json::from_str(&action.args).with_context(parsing)?;
            described.description
        })
    }

    /// When the acting character's activity is cut short by this action: anything but a question
    /// to the GM, done while busy, cuts it where the group's time has got to. The GM then
    /// resolves what was done, and a long action begins from there.
    async fn interruption_of(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
    ) -> Result<Option<i64>> {
        let character_id = action.character_id;
        if action.tool == "ask_gm"
            || Self::current_activity(&mut **transaction, character_id)
                .await?
                .is_none()
        {
            return Ok(None);
        }
        Self::interruption_time(transaction, character_id)
            .await
            .map(Some)
    }

    /// A long action begins at once, or is queued behind the activity it cuts short; a short one
    /// only cuts the activity short. What to tell the GM.
    async fn begin_or_interrupt(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        interrupting: Option<i64>,
        successor: Option<Successor<'_>>,
    ) -> Result<Vec<String>> {
        match (interrupting, successor) {
            (Some(at), successor) => {
                Self::queue_interruption(transaction, character_id, at, successor).await?;
                Ok(vec![format!(
                    "interrupts its activity at {}, which is resolved first",
                    game_clock(at)
                )])
            }
            (None, Some(successor)) => {
                Ok(Self::begin_activity(transaction, character_id, &successor)
                    .await?
                    .1)
            }
            (None, None) => Ok(Vec::new()),
        }
    }

    /// A short move arrives at once, and the move or action it used is spent.
    async fn finish_short_action(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        (arriving, used): (Option<&str>, Option<(i64, i64)>),
    ) -> Result<()> {
        if let Some(position) = arriving {
            Self::set_position_in(transaction, action.character_id, position).await?;
        }
        if let Some(ready) = used {
            Self::set_ready_times(transaction, action.character_id, ready).await?;
        }
        Ok(())
    }

    /// A short action other than a question to the GM uses the character's move (a move) or its
    /// action (anything else), each once in a short turn: the ready times afterwards, or why it
    /// cannot be used yet. A long action starts an activity instead.
    async fn short_action_ready_times(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        (lasting, interrupting): (bool, Option<i64>),
    ) -> Result<std::result::Result<Option<(i64, i64)>, String>> {
        if lasting || action.tool == "ask_gm" {
            return Ok(Ok(None));
        }
        let slot = if action.tool == "move" {
            character_time::Slot::Move
        } else {
            character_time::Slot::Action
        };
        Ok(
            Self::ready_times_after_using(transaction, action.character_id, (slot, interrupting))
                .await?
                .map(Some),
        )
    }

    /// What a stored action does to the world, apart from taking time: what it changed, and what
    /// the character is doing for as long as it takes. Or why it cannot happen.
    async fn apply_action(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
    ) -> Result<std::result::Result<(Vec<String>, String), String>> {
        Ok(Ok(match action.tool.as_str() {
            // The question is answered by the GM's narration, and takes no time.
            "ask_gm" => (Vec::new(), String::new()),
            // These carry the character's intent to the GM; the GM's narration is their result.
            "move" | "look" | "investigate" | "open" | "gesture" | "wait" => {
                let described: character_time::DescribedArguments =
                    serde_json::from_str(&action.args).with_context(|| {
                        format!("parsing stored {} action arguments", action.tool)
                    })?;
                (Vec::new(), described.description)
            }
            "take" => match Self::take_item(transaction, action).await? {
                Ok(item) => (
                    vec![format!("{item} transferred")],
                    format!("taking {item}"),
                ),
                Err(reason) => return Ok(Err(reason)),
            },
            tool => anyhow::bail!("approved action has unsupported tool `{tool}`"),
        }))
    }

    /// The acting character takes the item named in a stored take action from the location it is
    /// in. Returns the item's name, or why the item cannot be taken.
    async fn take_item(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
    ) -> Result<std::result::Result<String, String>> {
        let arguments: TakeItemArguments =
            serde_json::from_str(&action.args).context("parsing stored take action arguments")?;
        ensure!(
            !arguments.item.trim().is_empty(),
            "stored take action has an empty item name"
        );
        let item_ids: Vec<i64> = sqlx::query_scalar!(
            "SELECT item.id FROM item \
             JOIN item_location ON item_location.item_id = item.id \
             JOIN character_interaction_group ON character_interaction_group.character_id = ? \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
                AND interaction_group.location_id = item_location.location_id \
             WHERE item.world_id = ? AND item.name = ? AND item.deleted = 0",
            action.character_id,
            action.world_id,
            arguments.item,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding requested item at acting character's location")?;
        let [item_id] = item_ids[..] else {
            return Ok(Err(format!(
                "item `{}` is not uniquely available at the acting character's location",
                arguments.item
            )));
        };
        let removed = sqlx::query!("DELETE FROM item_location WHERE item_id = ?", item_id,)
            .execute(&mut **transaction)
            .await
            .context("removing item from its location")?
            .rows_affected();
        ensure!(removed == 1, "item {item_id} changed before transfer");
        sqlx::query!(
            "INSERT INTO item_character (item_id, character_id) VALUES (?, ?)",
            item_id,
            action.character_id,
        )
        .execute(&mut **transaction)
        .await
        .context("transferring item to acting character")?;
        Ok(Ok(arguments.item))
    }

    /// The character becomes busy with the successor's activity for its seconds, from its own
    /// time. A move also records where it ends, and an activity the GM asked to be asked about
    /// records when. Returns the activity and what to tell the GM.
    async fn begin_activity(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        successor: &Successor<'_>,
    ) -> Result<(Activity, Vec<String>)> {
        let seconds = successor.seconds;
        let ends =
            Self::start_activity(transaction, character_id, successor.description, seconds).await?;
        let activity = Activity {
            description: successor.description.to_string(),
            started: ends - seconds,
            ends,
        };
        let mut told = vec![format!("busy until {}", game_clock(ends))];
        if let Some(position) = successor.destination {
            sqlx::query!(
                "INSERT INTO activity_destination (character_id, position) VALUES (?, ?)",
                character_id,
                position,
            )
            .execute(&mut **transaction)
            .await
            .context("recording where the move ends")?;
        }
        if let Some(check_after) = successor.check_after {
            let at = activity.started + check_after;
            sqlx::query!(
                "INSERT INTO activity_check (character_id, at) VALUES (?, ?)",
                character_id,
                at,
            )
            .execute(&mut **transaction)
            .await
            .context("recording when the activity is checked")?;
            told.push(format!("checked at {}", game_clock(at)));
        }
        Ok((activity, told))
    }

    /// Where the character now is within its location, as the GM says.
    pub async fn set_character_position(&self, character_id: i64, position: &str) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("moving character {character_id}"))?;
        Self::set_position_in(&mut transaction, character_id, position).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing character {character_id}'s position"))
    }

    /// Where the character now is within its location, as the GM said when it approved the move.
    async fn set_position_in(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        position: &str,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE character_interaction_group SET description = ? WHERE character_id = ?",
            position,
            character_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording character {character_id}'s position"))?;
        let interaction_group_id =
            Self::character_interaction_group_in(transaction, character_id).await?;
        Self::advance_scene_revision(transaction, interaction_group_id).await?;
        Ok(())
    }

    pub async fn has_pending_action(&self, world_id: i64, action_id: i64) -> Result<bool> {
        let found: Option<i64> = sqlx::query_scalar!(
            "SELECT id FROM pending_action WHERE world_id = ? AND id = ?",
            world_id,
            action_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking whether action remains pending")?;
        Ok(found.is_some())
    }

    /// Export static scenario data without player-specific memberships,
    /// characters, histories, or allocated handles. The result can initialize
    /// another fresh world rather than copying a particular playthrough.
    pub async fn export_scenario(&self, world_id: i64) -> Result<Scenario> {
        let held_items: i64 = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM item_character \
             JOIN item ON item.id = item_character.item_id WHERE item.world_id = ? AND item.deleted = 0",
            world_id,
        )
        .fetch_one(&self.pool)
        .await
        .context("checking scenario item holders")?;
        ensure!(
            held_items == 0,
            "world {world_id} has player-held items and cannot be exported as a fresh scenario"
        );
        let world = sqlx::query!(
            "SELECT name, initial_prompt, storyteller_summary, gm_notes, storyteller_notes FROM world WHERE id = ?",
            world_id,
        ).fetch_optional(&self.pool).await.context("loading scenario world")?
            .with_context(|| format!("world {world_id} does not exist"))?;
        let notes = decode_notes(&world.gm_notes, &world.storyteller_notes)?;
        let (starting_interaction_group, starting_location, starting_position) =
            self.scenario_start(world_id).await?;
        Ok(Scenario {
            name: world.name,
            initial_prompt: world.initial_prompt,
            storyteller_summary: world.storyteller_summary,
            notes,
            starting_location,
            starting_interaction_group,
            starting_position,
            locations: self.export_locations(world_id).await?,
            connections: self.export_connections(world_id).await?,
            interaction_groups: self.export_interaction_groups(world_id).await?,
            npcs: self.export_npcs(world_id).await?,
            item_types: self.export_item_types("item_type", world_id).await?,
            spell_types: self.export_item_types("spell_type", world_id).await?,
            items: self.export_items(world_id).await?,
        })
    }

    /// Where the owner's Adventurer starts: its interaction group, that interaction group's location and its position.
    async fn scenario_start(&self, world_id: i64) -> Result<(String, String, String)> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring scenario start connection")?;
        let (interaction_group_id, position) = Self::owner_start(&mut connection, world_id)
            .await
            .context("loading scenario start location")?
            .context("scenario world has no owner Adventurer location")?;
        let start = sqlx::query!(
            "SELECT interaction_group.name AS interaction_group_name, location.name AS location_name FROM interaction_group \
             JOIN location ON location.id = interaction_group.location_id WHERE interaction_group.id = ?",
            interaction_group_id,
        )
        .fetch_one(&mut *connection)
        .await
        .context("loading scenario starting interaction group and location")?;
        Ok((start.interaction_group_name, start.location_name, position))
    }

    async fn export_locations(&self, world_id: i64) -> Result<Vec<Location>> {
        sqlx::query!(
            "SELECT name, kind, description, gm_notes, storyteller_notes FROM location WHERE world_id = ? AND deleted = 0 ORDER BY id",
            world_id,
        ).fetch_all(&self.pool).await.context("loading scenario locations")?.into_iter()
            .map(|row| Ok(Location {
                name: row.name, kind: row.kind, description: row.description,
                notes: decode_notes(&row.gm_notes, &row.storyteller_notes)?,
            })).collect()
    }

    async fn export_connections(&self, world_id: i64) -> Result<Vec<ScenarioConnection>> {
        sqlx::query!(
            "SELECT connection.name, from_location.name AS from_name, to_location.name AS to_name, connection.travel_time, connection.description, connection.gm_notes, connection.storyteller_notes \
             FROM connection JOIN location AS from_location ON from_location.id = connection.from_location_id \
             JOIN location AS to_location ON to_location.id = connection.to_location_id WHERE connection.world_id = ? AND connection.deleted = 0 ORDER BY connection.id",
            world_id,
        ).fetch_all(&self.pool).await.context("loading scenario connections")?.into_iter()
            .map(|row| Ok(ScenarioConnection {
                name: row.name, from: row.from_name, to: row.to_name, travel_time: row.travel_time, description: row.description,
                notes: decode_notes(&row.gm_notes, &row.storyteller_notes)?,
            })).collect()
    }

    async fn export_interaction_groups(
        &self,
        world_id: i64,
    ) -> Result<Vec<ScenarioInteractionGroup>> {
        sqlx::query!(
            "SELECT interaction_group.name, location.name AS location_name, interaction_group.gm_notes, interaction_group.storyteller_notes \
             FROM interaction_group JOIN location ON location.id = interaction_group.location_id WHERE interaction_group.world_id = ? AND interaction_group.deleted = 0 ORDER BY interaction_group.id",
            world_id,
        ).fetch_all(&self.pool).await.context("loading scenario interaction groups")?.into_iter()
            .map(|row| Ok(ScenarioInteractionGroup {
                name: row.name, location: row.location_name,
                notes: decode_notes(&row.gm_notes, &row.storyteller_notes)?,
            })).collect()
    }

    async fn export_npcs(&self, world_id: i64) -> Result<Vec<Npc>> {
        sqlx::query!(
            "SELECT character.name, interaction_group.name AS interaction_group_name, character_interaction_group.description AS position, character.description, character.background, character.motive, character.ambition, character.sheet, character.gm_notes, character.storyteller_notes \
             FROM character JOIN character_interaction_group ON character_interaction_group.character_id = character.id \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id WHERE character.world_id = ? AND character.role = 'npc' AND character.deleted = 0 ORDER BY character.id",
            world_id,
        ).fetch_all(&self.pool).await.context("loading scenario NPCs")?.into_iter()
            .map(|row| Ok(Npc {
                name: row.name, interaction_group: row.interaction_group_name, position: row.position, description: row.description, background: row.background,
                motive: row.motive, ambition: row.ambition,
                sheet: serde_json::from_str(&row.sheet).context("decoding NPC sheet")?,
                notes: decode_notes(&row.gm_notes, &row.storyteller_notes)?,
            })).collect()
    }

    async fn export_items(&self, world_id: i64) -> Result<Vec<Item>> {
        sqlx::query!(
            "SELECT item.name, item_type.name AS item_type, location.name AS location_name, item.description, item.gm_notes, item.storyteller_notes \
             FROM item JOIN item_type ON item_type.id = item.item_type_id JOIN item_location ON item_location.item_id = item.id \
             JOIN location ON location.id = item_location.location_id WHERE item.world_id = ? AND item.deleted = 0 ORDER BY item.id",
            world_id,
        ).fetch_all(&self.pool).await.context("loading scenario items")?.into_iter()
            .map(|row| Ok(Item {
                name: row.name, item_type: row.item_type, location: row.location_name, description: row.description,
                notes: decode_notes(&row.gm_notes, &row.storyteller_notes)?,
            })).collect()
    }

    async fn export_item_types(&self, table: &str, world_id: i64) -> Result<Vec<ItemType>> {
        // Both tables have the same schema and the name is private, fixed code.
        let query = format!(
            "SELECT name, description, stats, gm_notes, storyteller_notes FROM {table} WHERE world_id = ? ORDER BY id"
        );
        sqlx::query_as::<_, (String, String, String, String, String)>(&query)
            .bind(world_id)
            .fetch_all(&self.pool)
            .await
            .with_context(|| format!("loading scenario {table}"))?
            .into_iter()
            .map(|(name, description, stats, gm, storyteller)| {
                Ok(ItemType {
                    name,
                    description,
                    stats: serde_json::from_str(&stats).context("decoding item type stats")?,
                    notes: decode_notes(&gm, &storyteller)?,
                })
            })
            .collect()
    }

    async fn join_world(
        transaction: &mut Transaction<'_, Sqlite>,
        user: &User,
        world_id: i64,
        start: (i64, &str),
    ) -> Result<JoinedWorld> {
        let joined = Self::join_world_unplaced(transaction, user, world_id).await?;
        Self::place_adventurer(transaction, joined.character_id, start).await?;
        Ok(joined)
    }

    /// Join with a blank Adventurer that is in no interaction group yet: a world still being
    /// initialized has none to offer. `place_adventurer` completes the join.
    async fn join_world_unplaced(
        transaction: &mut Transaction<'_, Sqlite>,
        user: &User,
        world_id: i64,
    ) -> Result<JoinedWorld> {
        let member_id = sqlx::query!(
            "INSERT INTO world_member (world_id, user_id, access) VALUES (?, ?, 'active')",
            world_id,
            user.id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("joining user {} to world {world_id}", user.email))?
        .last_insert_rowid();
        let (character_id, agent_id, character_tool_id) =
            Self::create_adventurer(transaction, member_id, world_id).await?;
        Ok(JoinedWorld {
            member_id,
            character_id,
            agent_id,
            character_tool_id,
        })
    }

    async fn create_adventurer(
        transaction: &mut Transaction<'_, Sqlite>,
        member_id: i64,
        world_id: i64,
    ) -> Result<(i64, i64, i64)> {
        let agent_id = sqlx::query!("INSERT INTO agent (world_id) VALUES (?)", world_id,)
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("creating player agent for world {world_id}"))?
            .last_insert_rowid();
        Self::create_agent_history(transaction, agent_id).await?;
        let sheet = serde_json::json!({});
        let notes = Notes::default();
        let tool_id = Self::next_character_tool_id(transaction).await?;
        let name = format!("Adventurer{tool_id}");
        let character_id = Self::insert_character_with_tool_id(
            transaction,
            world_id,
            tool_id,
            CharacterSeed {
                role: "pc",
                name: &name,
                description: "",
                background: "",
                motive: "",
                ambition: "",
                sheet: &sheet,
                notes: &notes,
            },
        )
        .await?;
        sqlx::query!(
            "INSERT INTO player_character (member_id, character_id, agent_id) VALUES (?, ?, ?)",
            member_id,
            character_id,
            agent_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("linking Adventurer for world {world_id}"))?;
        Ok((character_id, agent_id, tool_id))
    }

    /// The Adventurer is in the interaction group, and somewhere within its location.
    async fn place_adventurer(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        (interaction_group_id, position): (i64, &str),
    ) -> Result<()> {
        Self::replace_written_chat(transaction, interaction_group_id).await?;
        sqlx::query!(
            "INSERT INTO character_interaction_group (character_id, interaction_group_id, description) VALUES (?, ?, ?)",
            character_id,
            interaction_group_id,
            position,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("placing Adventurer {character_id} in interaction group {interaction_group_id}"))?;
        // NPCs in the interaction group now see one more character present.
        Self::advance_scene_revision(transaction, interaction_group_id).await?;
        Ok(())
    }

    async fn player_character_id(
        transaction: &mut Transaction<'_, Sqlite>,
        member: &PlayerAgent,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT character.id FROM world_member AS member \
             JOIN player_character ON player_character.member_id = member.id \
             JOIN character ON character.id = player_character.character_id \
             WHERE member.id = ? AND member.world_id = ? AND member.user_id = ? \
             AND member.access = 'active' AND player_character.character_id = ? AND player_character.agent_id = ?",
            member.member_id,
            member.world_id,
            member.user_id,
            member.character_id,
            member.agent_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("resolving active Adventurer")?
        .context("active membership has no Adventurer")
    }

    /// Record one consequential action row. `requesting_tool_execution_id` is
    /// the tool call that performed it (`None` only for the server-driven test
    /// path with no inference); `approving_tool_execution_id` is the GM call
    /// that arbitrated it, when one did. The caller has already recorded
    /// `result_content_id`'s content via `content_in` - this stays a thin
    /// insert, not a second place that decides how to record content. Every
    /// caller of this function (dice rolls, ready_to_begin) always performed
    /// its mutation unconditionally - only `resolve_pending_action`'s GM
    /// arbitration can reject, so `approved` is always true here.
    async fn record_action(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_turn_id: i64,
        requesting_tool_execution_id: Option<i64>,
        approving_tool_execution_id: Option<i64>,
        result_content_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "INSERT INTO action (chat_turn_id, requesting_tool_execution_id, approving_tool_execution_id, result_content_id, approved) \
             VALUES (?, ?, ?, ?, TRUE)",
            chat_turn_id,
            requesting_tool_execution_id,
            approving_tool_execution_id,
            result_content_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording action for chat turn {chat_turn_id}"))?;
        Ok(())
    }

    async fn insert_character(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        character: CharacterSeed<'_>,
    ) -> Result<i64> {
        let tool_id = Self::next_character_tool_id(transaction).await?;
        Self::insert_character_with_tool_id(transaction, world_id, tool_id, character).await
    }

    async fn insert_character_with_tool_id(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        tool_id: i64,
        character: CharacterSeed<'_>,
    ) -> Result<i64> {
        CharacterSheet::check(character.sheet)
            .with_context(|| format!("the sheet of character {}", character.name))?;
        let sheet = Json(character.sheet);
        let gm_notes = Json(&character.notes.gm);
        let storyteller_notes = Json(&character.notes.storyteller);
        Ok(sqlx::query!(
            "INSERT INTO character \
             (world_id, tool_id, name, role, description, background, motive, ambition, sheet, gm_notes, storyteller_notes) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            world_id,
            tool_id,
            character.name,
            character.role,
            character.description,
            character.background,
            character.motive,
            character.ambition,
            sheet,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("creating {} character {}", character.role, character.name))?
        .last_insert_rowid())
    }

    async fn next_character_tool_id(transaction: &mut Transaction<'_, Sqlite>) -> Result<i64> {
        let mut lower = 10_i64;
        loop {
            let upper = lower
                .checked_mul(10)
                .context("character handle range overflow")?;
            let used: Vec<i64> = sqlx::query_scalar!(
                "SELECT tool_id FROM character WHERE tool_id >= ? AND tool_id < ?",
                lower,
                upper,
            )
            .fetch_all(&mut **transaction)
            .await
            .context("loading allocated character handles")?;
            let candidates = (lower..upper)
                .filter(|candidate| !used.contains(candidate))
                .collect::<Vec<_>>();
            if !candidates.is_empty() {
                return Ok(candidates[rand::rng().random_range(0..candidates.len())]);
            }
            lower = upper;
        }
    }

    /// Append player input or delivered narration: content this agent's own
    /// inferences did not produce, so it carries no source inference.
    pub async fn append_message(&self, agent_id: i64, message: &Message) -> Result<i64> {
        self.append_message_from(agent_id, message, None, None, None)
            .await
    }

    /// Append player input that begins `trigger_chat_turn_id`, e.g. the message
    /// that started a player turn. No inference exists yet to resolve the
    /// chat turn through, so this entry names it directly.
    pub async fn append_message_with_chat_turn(
        &self,
        agent_id: i64,
        message: &Message,
        trigger_chat_turn_id: i64,
    ) -> Result<i64> {
        self.append_message_from(agent_id, message, None, None, Some(trigger_chat_turn_id))
            .await
    }

    /// Append a game-authored instruction that the model receives as a user
    /// turn. Its distinct origin prevents Developer Mode from calling it a
    /// human player's message.
    pub async fn append_instruction(
        &self,
        chat: AgentChat,
        message: &Message,
        trigger_chat_turn_id: i64,
    ) -> Result<i64> {
        let mut transaction = self.pool.begin().await.with_context(|| {
            format!(
                "starting event transaction for agent {} on chat {}",
                chat.agent_id(),
                chat.chat_id()
            )
        })?;
        let (message_id, _) = Self::insert_message(
            &mut transaction,
            chat.chat_id(),
            message,
            None,
            None,
            Some(trigger_chat_turn_id),
            MessageOrigin::Instruction,
        )
        .await?;
        transaction.commit().await.with_context(|| {
            format!(
                "committing event for agent {} on chat {}",
                chat.agent_id(),
                chat.chat_id()
            )
        })?;
        Ok(message_id)
    }

    async fn append_message_from(
        &self,
        agent_id: i64,
        message: &Message,
        source_inference_id: Option<i64>,
        source_tool_execution_id: Option<i64>,
        trigger_chat_turn_id: Option<i64>,
    ) -> Result<i64> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("starting message transaction for agent {agent_id}"))?;
        let chat_id = history::chat_for_agent(&mut transaction, agent_id).await?;
        let (message_id, _content_id) = Self::insert_message(
            &mut transaction,
            chat_id,
            message,
            source_inference_id,
            source_tool_execution_id,
            trigger_chat_turn_id,
            MessageOrigin::Conversation,
        )
        .await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing message for agent {agent_id}"))?;
        Ok(message_id)
    }

    /// Record one tool call's result: its message (referencing the exact
    /// `tool_execution` it answers) and that execution's own completion
    /// (`status`, `result_content_id`), in one transaction. `result_content_id`
    /// points at the same `recorded_content` row the message references -
    /// design.md's `tool_execution` shares this content write rather than
    /// duplicating it.
    pub async fn complete_tool_result(
        &self,
        source_inference_id: i64,
        tool_execution_id: i64,
        status: &str,
        message: &Message,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await.with_context(|| {
            format!("starting tool result transaction for tool_execution {tool_execution_id}")
        })?;
        // The chat the triggering inference's own history_entry lives on,
        // rather than a fresh agent_history lookup.
        let chat_id: i64 = sqlx::query_scalar!(
            "SELECT history_entry.chat_id FROM inference \
             JOIN history_entry ON history_entry.id = inference.history_entry_id \
             WHERE inference.id = ?",
            source_inference_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("loading tool result's source inference chat")?
        .with_context(|| format!("inference {source_inference_id} does not exist"))?;
        let (_message_id, content_id) = Self::insert_message(
            &mut transaction,
            chat_id,
            message,
            Some(source_inference_id),
            Some(tool_execution_id),
            None,
            MessageOrigin::Conversation,
        )
        .await?;
        let result = sqlx::query!(
            "UPDATE tool_execution SET status = ?, result_content_id = ?, finished_at = CURRENT_TIMESTAMP \
             WHERE id = ? AND finished_at IS NULL",
            status,
            content_id,
            tool_execution_id,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("completing tool_execution {tool_execution_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "tool_execution {tool_execution_id} is missing or already finished"
        );
        transaction.commit().await.with_context(|| {
            format!("committing tool result for tool_execution {tool_execution_id}")
        })?;
        Ok(())
    }

    /// Allocate this chat's next history entry and insert the message row
    /// sharing its id, inside an already-open transaction. Shared by every
    /// message-producing path (player input, tool-loop turns, and the final
    /// reply written by `finish_chat_inference`). Returns the message's own
    /// id (its history_entry id) and the `recorded_content` row it wrote, so
    /// a caller that also needs the content reference (`complete_tool_result`)
    /// does not re-derive or re-store it.
    async fn insert_message(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        message: &Message,
        source_inference_id: Option<i64>,
        source_tool_execution_id: Option<i64>,
        trigger_chat_turn_id: Option<i64>,
        origin: MessageOrigin,
    ) -> Result<(i64, i64)> {
        let content = Self::content_in(transaction, &message.content, &message.reasoning).await?;
        let message_id = Self::insert_message_with_content(
            transaction,
            chat_id,
            (message.role.clone(), origin),
            content,
            source_inference_id,
            source_tool_execution_id,
            trigger_chat_turn_id,
        )
        .await?;
        Ok((message_id, content))
    }

    /// As `insert_message`, but for an already-recorded content reference
    /// rather than original content to store fresh - e.g. GM narration
    /// delivered to several recipients, which all reference the one
    /// `recorded_content` row the GM's own reply already wrote (design.md's
    /// Chat schema: "every recipient references that same selection").
    async fn insert_message_with_content(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        (role, origin): (Role, MessageOrigin),
        content: i64,
        source_inference_id: Option<i64>,
        source_tool_execution_id: Option<i64>,
        trigger_chat_turn_id: Option<i64>,
    ) -> Result<i64> {
        let (history_entry_id, _position) =
            Self::append_history_entry(transaction, chat_id, EntryKind::Message).await?;
        let role = serde_json::to_string(&role).context("serializing message role")?;
        let origin = origin.as_str();
        sqlx::query!(
            "INSERT INTO message (id, role, origin, content, source_inference_id, source_tool_execution_id, trigger_chat_turn_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            history_entry_id,
            role,
            origin,
            content,
            source_inference_id,
            source_tool_execution_id,
            trigger_chat_turn_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("appending message {history_entry_id} on chat {chat_id}"))?;
        Ok(history_entry_id)
    }

    /// History chats retain their ownership after an interaction group is retired.
    /// Decode that identity once for both ordinary and GM compaction jobs.
    pub async fn pending_compactions(&self) -> Result<Vec<PendingCompaction>> {
        let rows = sqlx::query_as!(
            PendingCompactionRow,
            "SELECT agent.world_id, chat.agent_id, \
                    pending_compaction.chat_id, position, chat_turn_id, cause_inference_id, pending_compaction.reason, \
                    next_input_tokens, sampling, model \
             FROM pending_compaction \
             JOIN chat ON chat.id = pending_compaction.chat_id \
             JOIN agent ON agent.id = chat.agent_id \
             ORDER BY pending_compaction.chat_id",
        )
        .fetch_all(&self.pool)
        .await
        .context("loading pending compactions")?;
        rows.into_iter().map(PendingCompaction::try_from).collect()
    }

    /// As `pending_compaction_for_chat`, for test assertions on an ordinary
    /// agent's single history chat. Production callers must carry an
    /// explicit chat.
    #[cfg(test)]
    pub async fn pending_compaction(&self, agent_id: i64) -> Result<Option<PendingCompaction>> {
        self.pending_compaction_for_chat(self.agent_chat(agent_id).await?.chat_id())
            .await
    }

    /// As `pending_compactions`, for one already-known chat.
    pub async fn pending_compaction_for_chat(
        &self,
        chat_id: i64,
    ) -> Result<Option<PendingCompaction>> {
        sqlx::query_as!(
            PendingCompactionRow,
            "SELECT agent.world_id, chat.agent_id, \
                    pending_compaction.chat_id, position, chat_turn_id, cause_inference_id, pending_compaction.reason, \
                    next_input_tokens, sampling, model \
             FROM pending_compaction \
             JOIN chat ON chat.id = pending_compaction.chat_id \
             JOIN agent ON agent.id = chat.agent_id \
             WHERE pending_compaction.chat_id = ?",
            chat_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading pending compaction for chat {chat_id}"))?
        .map(PendingCompaction::try_from)
        .transpose()
    }

    /// Persist compaction required by a request the fixed KV cache rejected
    /// before it could produce a response. This is the exceptional counterpart
    /// to the compaction obligation `finish_chat_inference` enqueues for a
    /// settled reply: tool-loop history may have grown after the last
    /// completed inference, so there is no final reply to attach it to.
    /// `rejected_inference_id` is the failed inference, recorded as the cause of
    /// the compaction; `None` for a merge, which no inference caused.
    pub async fn enqueue_capacity_compaction(
        &self,
        chat: AgentChat,
        requested_tokens: usize,
        rejected_inference_id: Option<i64>,
        policy: CompactionPolicy<'_>,
    ) -> Result<()> {
        let chat_id = chat.chat_id();
        let agent_id = chat.agent_id();
        let position: i64 =
            sqlx::query_scalar!("SELECT next_position - 1 FROM chat WHERE id = ?", chat_id,)
                .fetch_one(&self.pool)
                .await
                .with_context(|| format!("finding history to compact for agent {agent_id}"))?;
        ensure!(
            position >= 0,
            "model request for agent {agent_id} exceeded fixed context capacity before any history existed to compact"
        );
        let sampling_json = serde_json::to_string(policy.sampling)
            .context("serializing capacity compaction sampling")?;
        let requested_tokens = i64::try_from(requested_tokens)
            .context("capacity-rejected input token count is too large")?;
        sqlx::query!(
            "INSERT INTO pending_compaction (chat_id, position, chat_turn_id, cause_inference_id, reason, next_input_tokens, sampling, model) VALUES (?, ?, ?, ?, 'capacity_recovery', ?, ?, ?) ON CONFLICT(chat_id) DO NOTHING",
            chat_id,
            position,
            policy.chat_turn_id,
            rejected_inference_id,
            requested_tokens,
            sampling_json,
            policy.model,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("enqueueing capacity recovery compaction for agent {agent_id}"))?;
        Ok(())
    }

    /// Store one static prompt piece and return the id prompt parts refer to.
    /// Rows are never updated, so the reference stays true to what was sent.
    pub async fn store_prompt_text(&self, content: &str) -> Result<i64> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting prompt text transaction")?;
        let id = Self::text_in(&mut transaction, content).await?;
        transaction
            .commit()
            .await
            .context("committing prompt text")?;
        Ok(id)
    }

    async fn text(&self, id: i64) -> Result<String> {
        sqlx::query_scalar!("SELECT content FROM text WHERE id = ?", id,)
            .fetch_optional(&self.pool)
            .await
            .context("loading prompt text")?
            .with_context(|| format!("inference references missing text {id}"))
    }

    /// The summary currently selected as this agent's live point-in-time
    /// replacement: the newest activation on its chat. A convenience over
    /// `latest_summary_for_chat`; production callers already have the chat_id and use that
    /// directly instead.
    #[cfg(test)]
    pub async fn latest_summary(&self, agent_id: i64) -> Result<Option<Summary>> {
        let chat_id = self.agent_chat(agent_id).await?.chat_id();
        self.latest_summary_for_chat(chat_id).await
    }

    /// As `latest_summary`, for an already-known chat.
    pub async fn latest_summary_for_chat(&self, chat_id: i64) -> Result<Option<Summary>> {
        let row = sqlx::query_as!(
            SummaryRow,
            "SELECT summary.id, summary.history_entry_id, summary.agent_id, summary.covered_ranges, \
                    json_extract(summary.body, '$.content.value') AS \"content?: _\", summary.inference_id, summary.reason, summary.retained_messages \
             FROM summary_content AS summary \
             JOIN history_entry ON history_entry.id = summary.history_entry_id \
             WHERE history_entry.chat_id = ? ORDER BY history_entry.position DESC LIMIT 1",
            chat_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading latest summary for chat {chat_id}"))?;
        row.map(Summary::try_from).transpose()
    }

    /// Load live history through a chat whose ownership was established at
    /// the turn/inspection boundary.
    #[cfg(test)]
    pub async fn live_prompt_parts(&self, chat: AgentChat) -> Result<Vec<PromptPart>> {
        self.history_live_prompt_parts(chat, None).await
    }

    /// As `live_prompt_parts`, for a GM answering the character `perceiver`: a merged
    /// history is cut to the interaction groups that character was in.
    pub async fn live_prompt_parts_for(
        &self,
        chat: AgentChat,
        perceiver: Option<i64>,
    ) -> Result<Vec<PromptPart>> {
        self.history_live_prompt_parts(chat, perceiver).await
    }

    /// This chat's own raw message count not yet covered by its own newest
    /// summary - its unique suffix, since a shared ancestor's messages live
    /// on the ancestor's own chat, never copied onto this one (design.md's
    /// merge eligibility check: "each incoming chat's unique suffix is
    /// eligible for compaction if its raw-message count exceeds
    /// merge_chat_messages").
    pub async fn uncovered_message_count(&self, chat_id: i64) -> Result<i64> {
        let covered = self
            .latest_summary_for_chat(chat_id)
            .await?
            .map_or(-1, |summary| {
                summary
                    .covered_ranges
                    .last()
                    .map_or(-1, |range| range.last_position)
            });
        sqlx::query_scalar!(
            "SELECT COUNT(*) FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND history_entry.position > ?",
            chat_id,
            covered,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("counting uncovered messages for chat {chat_id}"))
    }

    /// The newest position of a chat that is history. What follows is the input of the inference
    /// being made, which is not history yet: the instructions it was given, or, when the model
    /// called tools and nothing has come since, the call with its results. A summary is of
    /// history, so it never covers those. A call whose results were followed by a new instruction
    /// is history: that turn ended without the model reading them. -1 when nothing is history.
    pub async fn history_end_for_chat(&self, chat_id: i64) -> Result<i64> {
        let assistant =
            serde_json::to_string(&Role::Assistant).context("encoding the assistant role")?;
        let tool = serde_json::to_string(&Role::Tool).context("encoding the tool role")?;
        // The newest message that is not input: a model answer, or the results of its tool calls.
        let Some(last) = sqlx::query!(
            "SELECT history_entry.position AS \"position!: i64\", message.role AS \"role!: String\" \
             FROM message JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND message.role IN (?, ?) \
             ORDER BY history_entry.position DESC LIMIT 1",
            chat_id,
            assistant,
            tool,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("finding the last answer in chat {chat_id}"))?
        else {
            return Ok(-1);
        };
        if last.role != tool {
            return Ok(last.position);
        }
        let read_since = sqlx::query_scalar!(
            "SELECT EXISTS (SELECT 1 FROM message \
                            JOIN history_entry ON history_entry.id = message.id \
                            WHERE history_entry.chat_id = ? AND history_entry.position > ?) \
             AS \"found!: bool\"",
            chat_id,
            last.position,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("checking for input after the tool results of chat {chat_id}"))?;
        if read_since {
            return Ok(last.position);
        }
        let call = sqlx::query_scalar!(
            "SELECT MAX(history_entry.position) AS \"position: i64\" FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND message.role = ?",
            chat_id,
            assistant,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("finding the call of the tool results in chat {chat_id}"))?;
        Ok(call.map_or(-1, |call| call - 1))
    }

    /// Find the newest raw suffix containing exactly `keep_raw_messages`
    /// message entries, or every available one when there are fewer (none
    /// when it is zero, so everything uncovered is to be summarised). Returns
    /// the chat position just before that suffix starts (the new covered
    /// cut), or the already-covered position when there is nothing to split.
    pub async fn raw_split_for_chat(&self, chat_id: i64, keep_raw_messages: usize) -> Result<i64> {
        let covered = self
            .latest_summary_for_chat(chat_id)
            .await?
            .map_or(-1, |summary| {
                summary
                    .covered_ranges
                    .last()
                    .map_or(-1, |range| range.last_position)
            });
        let keep_raw_messages =
            i64::try_from(keep_raw_messages).context("raw message limit exceeds SQLite range")?;
        if keep_raw_messages == 0 {
            let newest = sqlx::query_scalar!(
                "SELECT MAX(history_entry.position) AS \"newest: i64\" FROM message \
                 JOIN history_entry ON history_entry.id = message.id \
                 WHERE history_entry.chat_id = ? AND history_entry.position > ?",
                chat_id,
                covered,
            )
            .fetch_one(&self.pool)
            .await
            .with_context(|| format!("finding the newest message of chat {chat_id}"))?;
            return Ok(newest.unwrap_or(covered));
        }
        let rows = sqlx::query_scalar!(
            "SELECT history_entry.position FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND history_entry.position > ? \
             ORDER BY history_entry.position DESC LIMIT ?",
            chat_id,
            covered,
            keep_raw_messages,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the recent raw messages of chat {chat_id}"))?;
        let split = rows.last().map_or(covered, |position| position - 1);
        if split <= covered {
            return Ok(split);
        }
        // A tool result is meaningless without the call it answers, so the cut
        // moves later past any results it would have left at the start of the
        // raw messages; they are summarised with their call.
        let tool = serde_json::to_string(&Role::Tool).context("encoding the tool role")?;
        let first_other = sqlx::query_scalar!(
            "SELECT MIN(history_entry.position) AS \"position: i64\" FROM history_entry              WHERE history_entry.chat_id = ? AND history_entry.position > ?                AND NOT EXISTS (SELECT 1 FROM message                                WHERE message.id = history_entry.id AND message.role = ?)",
            chat_id,
            split,
            tool,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("checking the cut of chat {chat_id} for tool results"))?;
        match first_other {
            Some(position) => Ok(position - 1),
            // Nothing but tool results follows, so all of it goes with its calls.
            None => sqlx::query_scalar!(
                "SELECT MAX(position) AS \"position!: i64\" FROM history_entry WHERE chat_id = ?",
                chat_id,
            )
            .fetch_one(&self.pool)
            .await
            .with_context(|| format!("finding the end of chat {chat_id}")),
        }
    }

    /// The chats an agent's history is made of, with their agents: its own and every chat it
    /// continues. An interaction group's GM continues the chats of other GMs (the interaction group it split from, or
    /// the interaction group that joined it), so what an inference may reference is this ancestry, not one
    /// agent's chat. Anything else, in this world or another, is foreign.
    async fn own_and_continued_chats(&self, agent_id: i64) -> Result<Vec<(i64, i64)>> {
        sqlx::query!(
            "WITH RECURSIVE ancestry(chat_id) AS ( \
                 SELECT chat_id FROM agent_history WHERE agent_id = ? \
                 UNION \
                 SELECT p.source_chat_id FROM chat_source p JOIN ancestry a ON p.chat_id = a.chat_id \
             ) \
             SELECT chat.id AS \"chat_id!: i64\", chat.agent_id \
             FROM ancestry JOIN chat ON chat.id = ancestry.chat_id",
            agent_id,
        )
        .map(|row| (row.chat_id, row.agent_id))
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the chats agent {agent_id} continues"))
    }

    pub async fn request_for_prompt_parts(
        &self,
        agent_id: i64,
        prompt_parts: &[PromptPart],
        sampling: Sampling,
    ) -> Result<Request> {
        let chats = self.own_and_continued_chats(agent_id).await?;
        let mut messages = Vec::new();
        let mut tools = Vec::new();
        for prompt_part in prompt_parts {
            self.add_prompt_part(agent_id, &chats, prompt_part, &mut messages, &mut tools)
                .await?;
        }
        Self::ensure_one_system_message_first(agent_id, &messages)?;
        Ok(Request {
            messages,
            tools,
            sampling,
        })
    }

    /// Add what one prompt part stands for to the request being assembled.
    async fn add_prompt_part(
        &self,
        agent_id: i64,
        chats: &[(i64, i64)],
        prompt_part: &PromptPart,
        messages: &mut Vec<Message>,
        tools: &mut Vec<ToolDefinition>,
    ) -> Result<()> {
        match prompt_part {
            PromptPart::Provenance { provenance } => {
                messages.push(Message::text(Role::User, self.text(*provenance).await?));
            }
            PromptPart::Text { text, role } => {
                messages.push(Message::text(role.clone(), self.text(*text).await?));
            }
            PromptPart::Context { context } => {
                Self::add_context(messages, self.text(*context).await?);
            }
            PromptPart::Tools { text } => {
                let definitions: Vec<ToolDefinition> =
                    serde_json::from_str(&self.text(*text).await?)
                        .context("deserializing tool definitions")?;
                tools.extend(definitions);
            }
            PromptPart::Summary { summary } => {
                messages.push(self.summary_message(agent_id, chats, *summary).await?);
            }
            PromptPart::Messages { messages: range } => {
                messages.extend(self.range_messages(agent_id, chats, range).await?);
            }
        }
        Ok(())
    }

    /// Current state folded into the leading system message, which it starts if there is none.
    fn add_context(messages: &mut Vec<Message>, context: String) {
        match messages.first_mut() {
            Some(Message {
                role: Role::System,
                content: MessageContent::Text(system),
                ..
            }) => {
                system.push_str("\n\n");
                system.push_str(&context);
            }
            _ => messages.insert(0, Message::text(Role::System, context)),
        }
    }

    /// The message a summary stands in as. `chats` are the (chat, agent) pairs the agent
    /// continues.
    async fn summary_message(
        &self,
        agent_id: i64,
        chats: &[(i64, i64)],
        summary: i64,
    ) -> Result<Message> {
        let row = sqlx::query_as!(
            SummaryRow,
            "SELECT summary.id, summary.history_entry_id, summary.agent_id, summary.covered_ranges, \
                    json_extract(summary.body, '$.content.value') AS \"content?: _\", summary.inference_id, summary.reason, summary.retained_messages \
             FROM summary_content AS summary WHERE summary.id = ?",
            summary,
        )
        .fetch_optional(&self.pool)
        .await
        .context("loading summary")?
        .with_context(|| format!("inference references missing summary {summary}"))?;
        let summary = Summary::try_from(row)?;
        ensure!(
            chats.iter().any(|(_, owner)| *owner == summary.agent_id),
            "inference for agent {agent_id} references summary {} from agent {}, whose chat it does not continue",
            summary.id,
            summary.agent_id
        );
        // The summary stands in for the oldest messages, which began
        // with the task, so it is a user turn: whatever messages are
        // kept after it, the conversation still has the user turn
        // that chat templates require.
        Ok(Message::text(
            Role::User,
            crate::prompts::fill(
                &crate::prompts::current()?.compaction.summary_message,
                &[("summary", &summary.content)],
            )?,
        ))
    }

    /// The messages in a range of a chat the agent continues. The range is a span of the
    /// chat's unified position index, not a contiguous run of messages: an inference
    /// start or summary activation between two messages occupies a position in range without
    /// being a message row. Only every message-kind entry in range missing its message row is
    /// real corruption.
    async fn range_messages(
        &self,
        agent_id: i64,
        chats: &[(i64, i64)],
        range: &PositionRange,
    ) -> Result<Vec<Message>> {
        ensure!(
            chats.iter().any(|(chat, _)| *chat == range.chat_id),
            "inference for agent {agent_id} references messages from chat {}, which it does not continue",
            range.chat_id
        );
        ensure!(
            range.first_position <= range.last_position,
            "message range {}..={} is invalid",
            range.first_position,
            range.last_position
        );
        let rows = sqlx::query_as!(
            MessageRow,
            "SELECT message.id, message.role, message.origin, message.content, \
                    message.reply_rejected AS \"reply_rejected: bool\" FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND history_entry.position BETWEEN ? AND ? \
             ORDER BY history_entry.position",
            range.chat_id,
            range.first_position,
            range.last_position,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| {
            format!(
                "loading messages {}..={} on chat {}",
                range.first_position, range.last_position, range.chat_id
            )
        })?;
        let expected: i64 = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM history_entry \
             WHERE chat_id = ? AND position BETWEEN ? AND ? AND kind = 'message'",
            range.chat_id,
            range.first_position,
            range.last_position,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| {
            format!(
                "counting message entries {}..={} on chat {}",
                range.first_position, range.last_position, range.chat_id
            )
        })?;
        ensure!(
            i64::try_from(rows.len()).context("message row count exceeds SQLite range")?
                == expected,
            "message range {}..={} on chat {} has missing rows",
            range.first_position,
            range.last_position,
            range.chat_id
        );
        let mut messages = Vec::new();
        for row in rows {
            messages.push(self.recorded_message(row).await?);
        }
        Ok(messages)
    }

    /// A stored message as the model is shown it.
    async fn recorded_message(&self, row: MessageRow) -> Result<Message> {
        let role: Role = serde_json::from_str(&row.role)
            .with_context(|| format!("deserializing role for message {}", row.id))?;
        let content = if role == Role::Speech {
            self.speech_content(row.id).await?
        } else {
            self.recorded_content(row.content).await?.0
        };
        let content = match content {
            // The record keeps the whole reply; the model is shown its start.
            MessageContent::Text(text)
                if row.reply_rejected && text.chars().count() > REFUSED_REPLY_SHOWN_CHARS =>
            {
                let shown: String = text.chars().take(REFUSED_REPLY_SHOWN_CHARS).collect();
                MessageContent::Text(shown + &crate::prompts::current()?.history.refused_reply_cut)
            }
            content => content,
        };
        Ok(Message {
            role,
            origin: row.origin.parse().map_err(anyhow::Error::msg)?,
            content,
            reasoning: String::new(),
        })
    }

    /// A well-formed conversation for any chat model: at most one system message, and only in
    /// first place. Strict templates (Qwen3.5) reject anything else outright; lenient ones hide
    /// the malformed input.
    fn ensure_one_system_message_first(agent_id: i64, messages: &[Message]) -> Result<()> {
        let system_positions = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role == Role::System)
            .map(|(index, _)| index)
            .collect::<Vec<usize>>();
        ensure!(
            system_positions.is_empty() || system_positions == [0],
            "assembled request for agent {agent_id} has system messages at {system_positions:?}, not only first"
        );
        Ok(())
    }

    /// Create one `unexecuted` tool_execution row per call in a returned batch,
    /// before any of them execute (design.md: "Create rows for every call
    /// before executing the batch"), keyed by output ordinal so two identical
    /// calls in one batch still resolve to distinct rows. Returns each row's
    /// id in the same order as `calls`.
    pub async fn create_tool_executions(
        &self,
        inference_id: i64,
        calls: usize,
    ) -> Result<Vec<i64>> {
        let mut transaction =
            self.pool.begin().await.with_context(|| {
                format!("starting tool executions for inference {inference_id}")
            })?;
        let mut ids = Vec::with_capacity(calls);
        for ordinal in 0..calls {
            let ordinal =
                i64::try_from(ordinal).context("tool call ordinal exceeds SQLite range")?;
            let result = sqlx::query!(
                "INSERT INTO tool_execution (inference_id, ordinal, status) VALUES (?, ?, 'unexecuted')",
                inference_id,
                ordinal,
            )
            .execute(&mut *transaction)
            .await
            .with_context(|| format!("creating tool_execution {ordinal} for inference {inference_id}"))?;
            ids.push(result.last_insert_rowid());
        }
        transaction
            .commit()
            .await
            .with_context(|| format!("committing tool executions for inference {inference_id}"))?;
        Ok(ids)
    }

    /// Mark a created tool_execution as begun. A call that never began is
    /// provably unexecuted; one that began may have taken effect before its
    /// result was recorded, which restart cleanup must not deny.
    pub async fn begin_tool_execution(&self, tool_execution_id: i64) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE tool_execution SET status = 'running'              WHERE id = ? AND status = 'unexecuted' AND finished_at IS NULL",
            tool_execution_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("beginning tool_execution {tool_execution_id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "tool_execution {tool_execution_id} is missing or already begun"
        );
        Ok(())
    }

    pub async fn start_inference(&self, input: InferenceInput<'_>) -> Result<i64> {
        let prompt_parts =
            serde_json::to_string(input.prompt_parts).context("serializing inference segments")?;
        let sampling = serde_json::to_string(&input.request.sampling)
            .context("serializing inference sampling")?;
        // Verification only: reconstruction uses the bounded prompt parts, never the hash.
        let input_hash = inference_input_hash(input.request)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting inference-start transaction")?;
        // The agent turn already resolved its chat at start_agent_turn time; every
        // inference within it appends to that same chat
        // (migrations/0001_recording.sql's agent turn.chat_id: "the chat
        // it started on; each inference within it records its own actual
        // chat").
        let chat_id: i64 = sqlx::query_scalar!(
            "SELECT chat_id FROM agent_turn WHERE id = ?",
            input.agent_turn_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("loading agent turn chat")?
        .with_context(|| format!("agent turn {} does not exist", input.agent_turn_id))?;
        let (history_entry_id, _position) =
            Self::append_history_entry(&mut transaction, chat_id, EntryKind::Inference).await?;
        // Successive inferences within one agent turn are ordered by ordinal
        // (design.md: "`inference.agent_turn_id` plus ordinal orders
        // successive inferences within that agent turn"); allocated as one
        // point update on agent turn.next_inference_ordinal (matching
        // allocate_position's UPDATE...RETURNING pattern) rather than a
        // COUNT(*) that rescans every prior inference in the agent turn.
        let ordinal: i64 = sqlx::query_scalar!(
            "UPDATE agent_turn SET next_inference_ordinal = next_inference_ordinal + 1 \
             WHERE id = ? RETURNING next_inference_ordinal - 1",
            input.agent_turn_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("allocating inference ordinal")?
        .with_context(|| format!("agent turn {} does not exist", input.agent_turn_id))?;
        let result = sqlx::query!(
            "INSERT INTO inference (history_entry_id, agent_id, chat_turn_id, agent_turn_id, ordinal, prompt_parts, sampling, input_hash, model) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            history_entry_id,
            input.agent_id,
            input.chat_turn_id,
            input.agent_turn_id,
            ordinal,
            prompt_parts,
            sampling,
            input_hash,
            input.model,
        )
            .execute(&mut *transaction).await.context("recording inference start")?;
        let inference_id = result.last_insert_rowid();
        transaction
            .commit()
            .await
            .context("committing inference start")?;
        Ok(inference_id)
    }

    #[cfg(test)]
    pub async fn world_id_for_agent(&self, agent_id: i64) -> Result<i64> {
        sqlx::query_scalar!("SELECT world_id FROM agent WHERE id = ?", agent_id,)
            .fetch_one(&self.pool)
            .await
            .with_context(|| format!("looking up world for agent {agent_id}"))
    }

    /// Compute the `inference` row's completion columns from an outcome,
    /// writing its content row when it succeeded. Shared by every path that
    /// completes an inference (`finish_inference`, `finish_chat_inference`,
    /// `finish_summary_inference`) so the outcome-to-columns mapping and its
    /// content write exist in exactly one place.
    async fn completion_columns(
        transaction: &mut Transaction<'_, Sqlite>,
        outcome: InferenceOutcome,
    ) -> Result<(Option<i64>, Option<String>, Option<i64>, Option<i64>)> {
        Ok(match outcome {
            InferenceOutcome::Response(response) => (
                Some(
                    Self::content_in(
                        transaction,
                        &Message::assistant(response.content, response.reasoning.clone()).content,
                        &response.reasoning,
                    )
                    .await?,
                ),
                None,
                Some(
                    i64::try_from(response.usage.input_tokens)
                        .context("input token count exceeds SQLite range")?,
                ),
                Some(
                    i64::try_from(response.usage.output_tokens)
                        .context("output token count exceeds SQLite range")?,
                ),
            ),
            InferenceOutcome::Error(error) => (None, Some(error), None, None),
        })
    }

    async fn update_inference_completion(
        transaction: &mut Transaction<'_, Sqlite>,
        id: i64,
        output: Option<i64>,
        error: Option<&str>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        duration_ms: i64,
    ) -> Result<()> {
        let result = sqlx::query!(
            "UPDATE inference SET output = ?, error = ?, input_tokens = ?, output_tokens = ?, duration_ms = ?, finished_at = CURRENT_TIMESTAMP WHERE id = ? AND finished_at IS NULL",
            output,
            error,
            input_tokens,
            output_tokens,
            duration_ms,
            id,
        )
            .execute(&mut **transaction).await.with_context(|| format!("completing inference {id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "inference {id} is missing or already completed"
        );
        Ok(())
    }

    /// Complete an inference with no other side effect: no message, no
    /// compaction obligation. Used only by detached replay (`reconstruct_inference`'s
    /// callers via the CLI `replay` command), which re-runs a historical
    /// prompt parts purely to compare outcomes and must not mutate live history.
    pub async fn finish_inference(
        &self,
        id: i64,
        outcome: InferenceOutcome,
        duration_ms: u64,
    ) -> Result<()> {
        let duration_ms =
            i64::try_from(duration_ms).context("inference duration exceeds SQLite range")?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting inference completion")?;
        let (output, error, input_tokens, output_tokens) =
            Self::completion_columns(&mut transaction, outcome).await?;
        Self::update_inference_completion(
            &mut transaction,
            id,
            output,
            error.as_deref(),
            input_tokens,
            output_tokens,
            duration_ms,
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing inference completion")?;
        Ok(())
    }

    /// Complete a normal chat inference: the outcome, its assistant message
    /// (a tool-calling turn's intermediate reply or the final reply) and any
    /// due compaction obligation, in one transaction (design.md's Inference
    /// records: "Normal chat completion writes the inference outcome, its
    /// assistant message reference and any due compaction obligation in one
    /// transaction"). The message is always the model's own reply (role
    /// Assistant) - a tool-calling turn's *result* messages are not an
    /// inference outcome and are written separately via
    /// `complete_tool_result`. Compaction is enqueued only when the
    /// outcome settled (`Content::Text`, not tool calls) and its exact
    /// next-context size (input plus generated output, with no re-tokenizing)
    /// reaches `policy.compact_before_next_input_tokens`.
    pub async fn finish_chat_inference(
        &self,
        id: i64,
        agent_id: i64,
        outcome: InferenceOutcome,
        duration_ms: u64,
        policy: CompactionPolicy<'_>,
    ) -> Result<()> {
        let duration_ms =
            i64::try_from(duration_ms).context("inference duration exceeds SQLite range")?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting chat inference completion")?;
        let next_input_tokens = Self::next_context_size(&outcome, &policy)?;
        let is_error = matches!(outcome, InferenceOutcome::Error(_));
        let (output, error, input_tokens, output_tokens) =
            Self::completion_columns(&mut transaction, outcome).await?;
        Self::update_inference_completion(
            &mut transaction,
            id,
            output,
            error.as_deref(),
            input_tokens,
            output_tokens,
            duration_ms,
        )
        .await?;
        // The chat this exact inference's own history_entry already lives
        // on, rather than a fresh agent_history lookup.
        let chat_id: i64 = sqlx::query_scalar!(
            "SELECT history_entry.chat_id FROM inference \
             JOIN history_entry ON history_entry.id = inference.history_entry_id \
             WHERE inference.id = ?",
            id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("loading inference's own chat")?
        .with_context(|| format!("inference {id} does not exist"))?;
        if !is_error {
            // The message reuses the output content row this inference
            // already wrote via completion_columns, rather than reading it
            // back and writing a second, distinct recorded_content row for
            // the same reply (design.md: "The same output reference supplies
            // any assistant message, summary or narration delivery derived
            // from that inference").
            let message_id = Self::insert_message_with_content(
                &mut transaction,
                chat_id,
                (Role::Assistant, MessageOrigin::Conversation),
                output.expect("response outcome has content"),
                Some(id),
                None,
                None,
            )
            .await?;
            if let Some(next_input_tokens) = next_input_tokens
                && next_input_tokens >= policy.compact_before_next_input_tokens
            {
                Self::enqueue_threshold_compaction(
                    &mut transaction,
                    (chat_id, message_id, id),
                    next_input_tokens,
                    &policy,
                )
                .await
                .with_context(|| format!("enqueueing compaction for agent {agent_id}"))?;
            }
        }
        transaction
            .commit()
            .await
            .context("committing chat inference completion")?;
        Ok(())
    }

    /// The exact size of the context after a reply that ends the turn: its input plus its
    /// output, with no re-tokenizing. None for an error or a reply that does not end the turn.
    fn next_context_size(
        outcome: &InferenceOutcome,
        policy: &CompactionPolicy<'_>,
    ) -> Result<Option<usize>> {
        let InferenceOutcome::Response(response) = outcome else {
            return Ok(None);
        };
        let ends_the_turn = match &response.content {
            Content::Text(_) => true,
            Content::ToolCalls(calls) => {
                matches!(calls.as_slice(), [call] if policy.ending_tools.contains(&call.name))
            }
        };
        if !ends_the_turn {
            return Ok(None);
        }
        response
            .usage
            .input_tokens
            .checked_add(response.usage.output_tokens)
            .map(Some)
            .context("completed inference input plus output token count overflowed")
    }

    /// Queue a compaction of the chat, caused by the inference whose reply is the message
    /// `(chat, message, inference)`, unless one is queued already.
    async fn enqueue_threshold_compaction(
        transaction: &mut Transaction<'_, Sqlite>,
        (chat_id, message_id, inference_id): (i64, i64, i64),
        next_input_tokens: usize,
        policy: &CompactionPolicy<'_>,
    ) -> Result<()> {
        let sampling_json =
            serde_json::to_string(policy.sampling).context("serializing compaction sampling")?;
        let next_input_tokens =
            i64::try_from(next_input_tokens).context("next-input token count is too large")?;
        sqlx::query!(
            "INSERT INTO pending_compaction (chat_id, position, chat_turn_id, cause_inference_id, next_input_tokens, sampling, model) VALUES (?, (SELECT position FROM history_entry WHERE id = ?), ?, ?, ?, ?, ?) ON CONFLICT(chat_id) DO NOTHING",
            chat_id,
            message_id,
            policy.chat_turn_id,
            inference_id,
            next_input_tokens,
            sampling_json,
            policy.model,
        )
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    /// Complete a compaction inference: the outcome, its summary activation
    /// (when an older range was eligible) and the completion of
    /// its `pending_compaction` obligation, in one transaction (design.md's
    /// Inference records: "Summary completion writes the outcome, summary
    /// activation and obligation removal together").
    /// A rejected (capacity-exceeded) attempt still records its failed
    /// inference in full - "Failures are as interesting as successes when
    /// debugging prompts and model behaviour" (design.md) - but leaves the
    /// obligation itself untouched, since the caller (compaction::run) is
    /// about to retry it with smaller prompt parts; only a successful summary
    /// writes the activation and retires the job.
    pub async fn finish_summary_inference(
        &self,
        id: i64,
        job: &PendingCompaction,
        outcome: InferenceOutcome,
        duration_ms: u64,
        covered_ranges: Option<&[PositionRange]>,
        (reason, retained_messages): (&str, i64),
    ) -> Result<()> {
        let chat_id = job.chat.chat_id();
        let duration_ms =
            i64::try_from(duration_ms).context("inference duration exceeds SQLite range")?;
        let is_error = matches!(outcome, InferenceOutcome::Error(_));
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting summary inference completion")?;
        let (output, error, input_tokens, output_tokens) =
            Self::completion_columns(&mut transaction, outcome).await?;
        Self::update_inference_completion(
            &mut transaction,
            id,
            output,
            error.as_deref(),
            input_tokens,
            output_tokens,
            duration_ms,
        )
        .await?;
        if !is_error {
            if let Some(covered_ranges) = covered_ranges {
                let (summary_entry_id, _position) = Self::append_history_entry(
                    &mut transaction,
                    job.chat.chat_id(),
                    EntryKind::Summary,
                )
                .await?;
                let covered_ranges_json = serde_json::to_string(covered_ranges)
                    .context("encoding summary covered ranges")?;
                sqlx::query!(
                    "INSERT INTO summary (history_entry_id, covered_ranges, inference_id, reason, retained_messages) VALUES (?, ?, ?, ?, ?)",
                    summary_entry_id,
                    covered_ranges_json,
                    id,
                    reason,
                    retained_messages,
                )
                .execute(&mut *transaction)
                .await
                .context("storing summary activation")?;
            }
            let result = sqlx::query!(
                "DELETE FROM pending_compaction WHERE chat_id = ? AND position = ?",
                chat_id,
                job.position,
            )
            .execute(&mut *transaction)
            .await
            .with_context(|| format!("retiring compaction job for chat {}", job.chat.chat_id()))?;
            ensure!(
                result.rows_affected() == 1,
                "compaction job for chat {} changed before it could complete",
                job.chat.chat_id()
            );
        }
        transaction
            .commit()
            .await
            .context("committing summary inference completion")?;
        Ok(())
    }

    /// Retire a compaction obligation with no history outside its retained
    /// recent messages. No compaction occurred, so it creates no history event.
    pub async fn abandon_pending_compaction(&self, job: &PendingCompaction) -> Result<()> {
        let chat_id = job.chat.chat_id();
        let mut transaction = self.pool.begin().await.with_context(|| {
            format!(
                "starting compaction abandonment for chat {}",
                job.chat.chat_id()
            )
        })?;
        let result = sqlx::query!(
            "DELETE FROM pending_compaction WHERE chat_id = ? AND position = ?",
            chat_id,
            job.position,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("retiring compaction job for chat {}", job.chat.chat_id()))?;
        ensure!(
            result.rows_affected() == 1,
            "compaction job for chat {} changed before it could complete",
            job.chat.chat_id()
        );
        transaction
            .commit()
            .await
            .context("committing compaction abandonment")
    }

    /// The parts of an inference's prompt parts that stand in front of the chat and tell the agent
    /// what is expected of it: its system text and the per-request context. Its tools are
    /// not among them.
    pub async fn standing_prompt_parts(&self, inference_id: i64) -> Result<Vec<PromptPart>> {
        let prompt_parts = sqlx::query_scalar!(
            "SELECT prompt_parts FROM inference WHERE id = ?",
            inference_id
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading the recipe of inference {inference_id}"))?;
        let prompt_parts: Vec<PromptPart> =
            serde_json::from_str(&prompt_parts).context("deserializing inference segments")?;
        Ok(prompt_parts
            .into_iter()
            .filter(|prompt_part| {
                matches!(
                    prompt_part,
                    PromptPart::Text {
                        role: Role::System,
                        ..
                    } | PromptPart::Context { .. }
                )
            })
            .collect())
    }

    pub async fn reconstruct_inference(&self, id: i64) -> Result<RecordedInference> {
        let row = sqlx::query_as!(
            InferenceRow,
            "SELECT inference.id, inference.agent_id, history_entry.chat_id, inference.history_entry_id, inference.chat_turn_id, inference.agent_turn_id, agent_turn.cause_inference_id, inference.prompt_parts, inference.sampling, inference.output, inference.error, inference.input_hash, inference.input_tokens, inference.output_tokens, inference.duration_ms, inference.model \
             FROM inference JOIN history_entry ON history_entry.id = inference.history_entry_id JOIN agent_turn ON agent_turn.id = inference.agent_turn_id WHERE inference.id = ?",
            id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading inference {id}"))?
        .with_context(|| format!("inference {id} does not exist"))?;
        let prompt_parts: Vec<PromptPart> =
            serde_json::from_str(&row.prompt_parts).context("deserializing inference segments")?;
        let sampling: Sampling =
            serde_json::from_str(&row.sampling).context("deserializing recorded sampling")?;
        let request = self
            .request_for_prompt_parts(row.agent_id, &prompt_parts, sampling)
            .await
            .with_context(|| format!("reassembling inference {} from its recipe", row.id))?;
        ensure!(
            inference_input_hash(&request)? == row.input_hash,
            "inference {} reconstructed input does not match its hash",
            row.id
        );
        let outcome = self
            .recorded_outcome(
                row.id,
                row.output,
                row.error,
                row.input_tokens,
                row.output_tokens,
            )
            .await?;
        let prompt_evidence = self.prompt_evidence(id).await?;
        let model_prompt = self
            .reconstruct_model_prompt(id, &request, prompt_evidence.as_ref())
            .await?;
        let parent_inference_id = self
            .agent_turn_parent_inference_id(row.agent_turn_id)
            .await?;
        Ok(RecordedInference {
            id: row.id,
            agent_id: row.agent_id,
            chat_id: row.chat_id,
            history_entry_id: row.history_entry_id,
            chat_turn_id: row.chat_turn_id,
            parent_inference_id,
            cause_inference_id: row.cause_inference_id,
            prompt_parts,
            request,
            model_prompt,
            prompt_evidence,
            outcome,
            model: row.model,
            duration_ms: row
                .duration_ms
                .map(u64::try_from)
                .transpose()
                .context("recorded inference duration is negative")?,
        })
    }

    /// How a recorded inference ended: the response, the error, or still running. Anything
    /// else is a corrupt record.
    async fn recorded_outcome(
        &self,
        id: i64,
        output: Option<i64>,
        error: Option<String>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
    ) -> Result<RecordedOutcome> {
        match (output, error, input_tokens, output_tokens) {
            (Some(output), None, Some(input_tokens), Some(output_tokens)) => {
                Ok(RecordedOutcome::Response(
                    self.recorded_response(id, output, input_tokens, output_tokens)
                        .await?,
                ))
            }
            (None, Some(error), None, None) => Ok(RecordedOutcome::Error(error)),
            (None, None, None, None) => Ok(RecordedOutcome::Running),
            _ => anyhow::bail!("inference {id} has an invalid success or failure outcome"),
        }
    }

    async fn recorded_response(
        &self,
        id: i64,
        output: i64,
        input_tokens: i64,
        output_tokens: i64,
    ) -> Result<Response> {
        let (content, reasoning) = self.recorded_content(output).await?;
        let content = match content {
            MessageContent::Text(text) => crate::llm::Content::Text(text),
            MessageContent::ToolCalls(calls) => crate::llm::Content::ToolCalls(calls),
            MessageContent::ToolResult { .. } | MessageContent::Speech(_) => {
                anyhow::bail!("inference {id} output is not a model reply")
            }
        };
        Ok(Response {
            content,
            reasoning,
            usage: Usage {
                input_tokens: usize::try_from(input_tokens)
                    .context("negative input token count")?,
                output_tokens: usize::try_from(output_tokens)
                    .context("negative output token count")?,
            },
        })
    }

    /// Every inference of a chat turn, in recorded order. The chat turn tree is
    /// then built from each inference's `parent_inference_id`. Consumed by the
    /// Developer Mode inspection queries.
    pub(crate) async fn chat_turn_inference_ids(&self, chat_turn_id: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar!(
            "SELECT id FROM inference WHERE chat_turn_id = ? ORDER BY created_at, id",
            chat_turn_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading inferences for chat turn {chat_turn_id}"))
    }

    /// The chat entries an inference produced: its assistant reply and, for a
    /// tool-calling turn, each tool result. Ordered by history position.
    pub(crate) async fn inference_message_ids(
        &self,
        inference_id: i64,
    ) -> Result<Vec<InferenceMessage>> {
        sqlx::query_as!(
            InferenceMessageRow,
            "SELECT id, role, source_tool_execution_id FROM message \
             WHERE source_inference_id = ? ORDER BY id",
            inference_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading messages produced by inference {inference_id}"))?
        .into_iter()
        .map(InferenceMessage::try_from)
        .collect()
    }

    /// Resolve one tool call's id/name/arguments from the `ToolCalls` output
    /// of the inference that produced it, at its recorded ordinal. The model
    /// call ID/name/arguments are never copied into `tool_execution` or
    /// `action`; they always resolve back to the original output (design.md:
    /// "Its model call ID/name/arguments resolve from the original output").
    async fn resolve_tool_call(
        &self,
        inference_id: i64,
        ordinal: i64,
        output: i64,
    ) -> Result<ToolCall> {
        let (content, _reasoning) = self.recorded_content(output).await?;
        Self::tool_call_at_ordinal(inference_id, ordinal, content)
    }

    fn tool_call_at_ordinal(
        inference_id: i64,
        ordinal: i64,
        content: MessageContent,
    ) -> Result<ToolCall> {
        let MessageContent::ToolCalls(calls) = content else {
            anyhow::bail!("inference {inference_id} output is not a tool call batch");
        };
        let ordinal = usize::try_from(ordinal).context("tool call ordinal is negative")?;
        calls.into_iter().nth(ordinal).with_context(|| {
            format!("inference {inference_id} has no tool call at ordinal {ordinal}")
        })
    }

    /// Actions performed by an inference's tool calls, in call order. Call order
    /// is the order of the calls in the producing inference's output; `call_id`
    /// keys each action to its exact call. `tool`/`args` resolve from the
    /// requesting tool_execution's originating call; `result` from its
    /// recorded result content.
    pub(crate) async fn inference_actions(&self, inference_id: i64) -> Result<Vec<RecordedAction>> {
        let rows = sqlx::query_as!(
            RecordedActionRow,
            "SELECT action.id, \
                    tool_execution.inference_id AS request_inference_id, \
                    tool_execution.ordinal AS request_ordinal, \
                    inference.output AS request_output, \
                    approving.inference_id AS approval_inference_id, \
                    action.result_content_id \
             FROM action \
             LEFT JOIN tool_execution ON tool_execution.id = action.requesting_tool_execution_id \
             LEFT JOIN inference ON inference.id = tool_execution.inference_id \
             LEFT JOIN tool_execution AS approving ON approving.id = action.approving_tool_execution_id \
             WHERE tool_execution.inference_id = ? ORDER BY action.id",
            inference_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading actions from inference {inference_id}"))?;
        let mut actions = Vec::with_capacity(rows.len());
        for row in rows {
            let (call_id, tool, args) = match (
                row.request_inference_id,
                row.request_ordinal,
                row.request_output,
            ) {
                (Some(inference_id), Some(ordinal), Some(output)) => {
                    let call = self
                        .resolve_tool_call(inference_id, ordinal, output)
                        .await?;
                    (Some(call.id), call.name, call.arguments)
                }
                _ => (None, String::new(), String::new()),
            };
            let result = {
                let (content, _reasoning) = self.recorded_content(row.result_content_id).await?;
                match content {
                    MessageContent::Text(text) => text,
                    other => anyhow::bail!(
                        "action {} result content {} is not text: {other:?}",
                        row.id,
                        row.result_content_id
                    ),
                }
            };
            actions.push(RecordedAction {
                id: row.id,
                call_id,
                approval_inference_id: row.approval_inference_id,
                tool,
                args,
                result,
            });
        }
        Ok(actions)
    }

    // --- Developer Mode inspection queries ---------------------------------
    // Every method here takes the viewer id first and calls `inspecting`
    // before touching data, and constrains every subsequent query to
    // `world_id`. A record belonging to another world is rejected by name
    // rather than returned.

    /// External game triggers for a world, newest first, cursor-paged by
    /// chat turn id. Each carries its trigger label and inference count.
    pub async fn world_chat_turns(
        &self,
        viewer_id: i64,
        world_id: i64,
        before_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ChatTurnSummary>> {
        self.inspecting(viewer_id, world_id).await?;
        let before_id = before_id.unwrap_or(i64::MAX);
        sqlx::query_as!(
            ChatTurnSummaryRow,
            "SELECT chat_turn.id, chat_turn.trigger, chat_turn.started_at, \
                    COUNT(inference.id) AS inference_count \
             FROM chat_turn LEFT JOIN inference ON inference.chat_turn_id = chat_turn.id \
             WHERE chat_turn.world_id = ? AND chat_turn.id < ? \
             GROUP BY chat_turn.id ORDER BY chat_turn.id DESC LIMIT ?",
            world_id,
            before_id,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading chat turns for world {world_id}"))?
        .into_iter()
        .map(ChatTurnSummary::try_from)
        .collect()
    }

    /// A turn's inference tree together with the earlier turns that caused it.
    pub async fn chat_turn_inspection(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_turn_id: i64,
    ) -> Result<ChatTurnInspection> {
        let own_nodes = self
            .chat_turn_tree(viewer_id, world_id, chat_turn_id)
            .await?;
        let trigger =
            sqlx::query_scalar!("SELECT trigger FROM chat_turn WHERE id = ?", chat_turn_id,)
                .fetch_one(&self.pool)
                .await
                .with_context(|| format!("loading chat turn {chat_turn_id}"))?;
        let caused_by = sqlx::query_scalar!(
            "SELECT DISTINCT COALESCE(cause_message.trigger_chat_turn_id, cause_inference.chat_turn_id) AS \"cause_chat_turn_id!: i64\" \
             FROM chat_turn_cause \
             LEFT JOIN tool_execution ON tool_execution.id = chat_turn_cause.source_tool_execution_id \
             LEFT JOIN message AS cause_message ON cause_message.id = chat_turn_cause.source_message_id \
             LEFT JOIN inference AS cause_inference \
                    ON cause_inference.id = COALESCE(tool_execution.inference_id, cause_message.source_inference_id) \
             WHERE chat_turn_cause.child_chat_turn_id = ? \
               AND COALESCE(cause_message.trigger_chat_turn_id, cause_inference.chat_turn_id) IS NOT NULL \
             ORDER BY 1",
            chat_turn_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading what caused chat turn {chat_turn_id}"))?;
        // An NPC's spoken response is the GM's approval of what the NPC decided to
        // say, so the turn a reader opens from the response starts with that
        // decision, where the words and the NPC's own input are.
        let mut nodes = Vec::new();
        if trigger == "npc speech" {
            for cause in &caused_by {
                nodes.extend(self.chat_turn_tree(viewer_id, world_id, *cause).await?);
            }
        }
        nodes.extend(own_nodes);
        let mut agent_ids: Vec<i64> = nodes.iter().map(|node| node.inference.agent_id).collect();
        agent_ids.sort_unstable();
        agent_ids.dedup();
        Ok(ChatTurnInspection {
            trigger,
            caused_by,
            nodes,
            agents: self.agents_named(world_id, &agent_ids).await?,
        })
    }

    /// The full tool-call stack for one trigger: every inference in recorded
    /// order with its parent link, agent, lifecycle and the messages and
    /// actions it produced.
    pub async fn chat_turn_tree(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_turn_id: i64,
    ) -> Result<Vec<ChatTurnNode>> {
        self.inspecting(viewer_id, world_id).await?;
        let in_world: Option<i64> = sqlx::query_scalar!(
            "SELECT 1 FROM chat_turn WHERE id = ? AND world_id = ?",
            chat_turn_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking chat turn world")?;
        ensure!(
            in_world.is_some(),
            "chat turn {chat_turn_id} is not in world {world_id}"
        );
        let mut nodes = Vec::new();
        for id in self.chat_turn_inference_ids(chat_turn_id).await? {
            let inference = self.reconstruct_inference(id).await?;
            nodes.push(ChatTurnNode {
                messages: self.inference_message_ids(id).await?,
                actions: self.inference_actions(id).await?,
                inference,
            });
        }
        Ok(nodes)
    }

    /// The exact reconstructed input and output for one inference, after
    /// checking its agent belongs to `world_id`.
    pub async fn inference_evidence(
        &self,
        viewer_id: i64,
        world_id: i64,
        inference_id: i64,
    ) -> Result<InferenceInspection> {
        self.inspecting(viewer_id, world_id).await?;
        let in_world: Option<i64> = sqlx::query_scalar!(
            "SELECT 1 FROM inference JOIN agent ON agent.id = inference.agent_id \
             WHERE inference.id = ? AND agent.world_id = ?",
            inference_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking inference world")?;
        ensure!(
            in_world.is_some(),
            "inference {inference_id} is not in world {world_id}"
        );
        let inference = self.reconstruct_inference(inference_id).await?;
        let agents = self.agents_named(world_id, &[inference.agent_id]).await?;
        Ok(InferenceInspection { inference, agents })
    }

    /// The agent list's chats, as SQL, so a test can ask SQLite for its plan.
    #[cfg(test)]
    pub(crate) const AGENT_LIST_CHATS_SQL: &'static str =
        include_str!("store/agent_list_chats.sql");

    /// The agents the Agents tab lists: every player, NPC, Storyteller and Questioner, with its game role. A game
    /// master is not listed, because a world has one for every chat of its graph; the graph shows those. Read from
    /// the chats that belong to no interaction group, so the cost does not grow with the GM chats.
    pub async fn world_agents(&self, viewer_id: i64, world_id: i64) -> Result<Vec<AgentInfo>> {
        self.inspecting(viewer_id, world_id).await?;
        let chat_ids = sqlx::query_file_scalar!("src/store/agent_list_chats.sql", world_id)
            .fetch_all(&self.pool)
            .await
            .with_context(|| format!("listing the agents of world {world_id}"))?;
        self.agents_of_chats(world_id, &chat_ids).await
    }

    /// Every agent in a world, game masters too, for tests that read all of their histories.
    #[cfg(test)]
    pub async fn every_agent_in_world(&self, world_id: i64) -> Result<Vec<AgentInfo>> {
        let chat_ids = sqlx::query_scalar!(
            "SELECT chat.id FROM chat JOIN agent ON agent.id = chat.agent_id WHERE agent.world_id = ?",
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("listing every chat of a world")?;
        self.agents_of_chats(world_id, &chat_ids).await
    }

    /// The agents with `agent_ids` in the world, as the inspection navigation names them: each agent's one chat is
    /// found by key.
    async fn agents_named(&self, world_id: i64, agent_ids: &[i64]) -> Result<Vec<AgentInfo>> {
        let agent_ids = serde_json::to_string(agent_ids).context("encoding agent ids")?;
        let chat_ids = sqlx::query_scalar!(
            "SELECT chat.id FROM json_each(?) AS wanted CROSS JOIN chat ON chat.agent_id = wanted.value",
            agent_ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("finding the chats of agents")?;
        self.agents_of_chats(world_id, &chat_ids).await
    }

    /// The agents of `chat_ids` in the world, as the inspection navigation names them. Found from the chat ids,
    /// by key, so the cost depends on how many are asked for and not on the size of the world.
    pub(super) async fn agents_of_chats(
        &self,
        world_id: i64,
        chat_ids: &[i64],
    ) -> Result<Vec<AgentInfo>> {
        if chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let chat_ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        // CROSS JOIN keeps the order written: the ids, then each chat and its agent by key.
        sqlx::query_as!(
            AgentInfo,
            "SELECT agent.id, agent_chat.id AS chat_id, \
                    CASE \
                      WHEN player_character.agent_id IS NOT NULL THEN 'player' \
                      WHEN npc_agent.agent_id IS NOT NULL THEN 'npc' \
                      WHEN agent_chat.interaction_group_id IS NOT NULL THEN 'gm' \
                      WHEN world_role_agent.agent_id IS NOT NULL THEN world_role_agent.role \
                      ELSE 'unknown' END AS \"role!: String\", \
                    COALESCE(pc.name, npc.name) AS character_name, \
                    COALESCE(agent_chat.interaction_group_name, chat_group.name) AS \"interaction_group_name?: String\" \
             FROM json_each(?2) AS wanted \
             CROSS JOIN chat AS agent_chat ON agent_chat.id = wanted.value \
             CROSS JOIN agent ON agent.id = agent_chat.agent_id AND agent.world_id = ?1 \
             LEFT JOIN player_character ON player_character.agent_id = agent.id \
             LEFT JOIN character AS pc ON pc.id = player_character.character_id \
             LEFT JOIN npc_agent ON npc_agent.agent_id = agent.id \
             LEFT JOIN character AS npc ON npc.id = npc_agent.character_id \
             LEFT JOIN interaction_group AS chat_group ON chat_group.id = agent_chat.interaction_group_id \
             LEFT JOIN world_role_agent ON world_role_agent.agent_id = agent.id \
             ORDER BY agent.id",
            world_id,
            chat_ids,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading agents for world {world_id}"))
    }

    async fn resolve_raw_history_entry(
        &self,
        entry: history::HistoryEntry,
    ) -> Result<RawHistoryEntry> {
        Ok(match entry.kind {
            history::EntryKind::Message => self.raw_message_entry(entry).await?,
            history::EntryKind::Summary => self.raw_summary_entry(entry).await?,
            history::EntryKind::Inference => self.raw_inference_entry(entry).await?,
        })
    }

    /// A message of a chat as the inspector shows it.
    async fn raw_message_entry(&self, entry: history::HistoryEntry) -> Result<RawHistoryEntry> {
        let row: RawMessageRow = sqlx::query_as!(
            RawMessageRow,
            "SELECT message.id, message.role, message.origin, message.content, message.source_inference_id, message.source_tool_execution_id,                             (COALESCE(tool_execution.status = 'rejected', 0) OR message.reply_rejected) AS \"output_rejected!: bool\"                      FROM message LEFT JOIN tool_execution ON tool_execution.id = message.source_tool_execution_id                      WHERE message.id = ?",
            entry.id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading raw history message {}", entry.id))?;
        let (mut content, reasoning) = self.recorded_content(row.content).await?;
        let role: Role = serde_json::from_str(&row.role).context("decoding raw message role")?;
        if role == Role::Speech {
            content = self.speech_content(row.id).await?;
        }
        Ok(RawHistoryEntry::Message {
            id: row.id,
            role,
            origin: row
                .origin
                .parse::<MessageOrigin>()
                .map_err(anyhow::Error::msg)
                .context("decoding raw message origin")?,
            content,
            reasoning,
            source_inference_id: row.source_inference_id,
            answers_tool_execution_id: row.source_tool_execution_id,
            output_rejected: row.output_rejected,
        })
    }

    /// A summary activation of a chat as the inspector shows it.
    async fn raw_summary_entry(&self, entry: history::HistoryEntry) -> Result<RawHistoryEntry> {
        let row: RawSummaryRow = sqlx::query_as!(
            RawSummaryRow,
            "SELECT summary.covered_ranges, summary.inference_id, summary.reason, summary.retained_messages, \
                    (SELECT agent_turn.cause_inference_id FROM inference \
                     JOIN agent_turn ON agent_turn.id = inference.agent_turn_id \
                     WHERE inference.id = summary.inference_id) AS cause_inference_id, \
                    json_extract(summary.body, '$.content.value') AS \"content?: _\" \
             FROM summary_content AS summary WHERE summary.history_entry_id = ?",
            entry.id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading raw history summary {}", entry.id))?;
        Ok(RawHistoryEntry::Summary {
            id: entry.id,
            covered_ranges: serde_json::from_str(&row.covered_ranges)
                .context("decoding raw history summary covered ranges")?,
            inference_id: row.inference_id,
            text: row
                .content
                .with_context(|| format!("summary entry {} has no text content", entry.id))?,
            reason: row.reason,
            retained_messages: row.retained_messages,
            cause_inference_id: row.cause_inference_id,
        })
    }

    /// An inference start of a chat as the inspector shows it.
    async fn raw_inference_entry(&self, entry: history::HistoryEntry) -> Result<RawHistoryEntry> {
        // A successful inference that wrote no message and no summary
        // is a side inference: its reply never entered this chat.
        let row = sqlx::query!(
            "SELECT inference.id, inference.error, \
                    (inference.output IS NULL AND inference.error IS NULL AND inference.finished_at IS NULL) AS \"running!: bool\", \
                    CASE WHEN inference.output IS NOT NULL \
                          AND NOT EXISTS (SELECT 1 FROM message WHERE message.source_inference_id = inference.id) \
                          AND NOT EXISTS (SELECT 1 FROM summary WHERE summary.inference_id = inference.id) \
                         THEN inference.output END AS \"aside_content?: i64\" \
             FROM inference WHERE inference.history_entry_id = ?",
            entry.id
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading raw history inference {}", entry.id))?;
        let aside = match row.aside_content {
            Some(content) => Some(self.recorded_content(content).await?.0),
            None => None,
        };
        Ok(RawHistoryEntry::Inference {
            id: row.id,
            history_entry_id: entry.id,
            error: row.error,
            aside,
            running: row.running,
        })
    }

    /// A world's current game objects and notes, for the inspection object
    /// navigator. This is present state, never historical context - it is
    /// deliberately not a `PromptPart` and is never assembled into a request.
    pub async fn world_objects(
        &self,
        viewer_id: i64,
        world_id: i64,
        query: WorldObjectsQuery,
    ) -> Result<WorldObjects> {
        self.inspecting(viewer_id, world_id).await?;
        let world: WorldObjectRow = sqlx::query_as!(
            WorldObjectRow,
            "SELECT name, initial_prompt, storyteller_summary, gm_notes, storyteller_notes \
             FROM world WHERE id = ?",
            world_id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading world object {world_id}"))?;
        let object_type = query.object_type.map(|value| value.as_str().to_owned());
        let search = query.search.filter(|value| !value.is_empty());
        let after_type = query
            .after
            .as_ref()
            .map(|cursor| cursor.object_type.as_str());
        let after_id = query.after.as_ref().map(|cursor| cursor.id);
        let limit_plus_one = query.limit + 1;
        let rows = sqlx::query_as!(
            ObjectIndexRow,
            "WITH object_index AS ( \
                SELECT 'character' AS object_type, id, name || IIF(deleted, ' (deleted)', '') AS name, description, gm_notes, storyteller_notes FROM character WHERE world_id = ? \
                UNION ALL SELECT 'connection', connection.id, connection.name || IIF(connection.deleted, ' (deleted)', ''), connection.description, connection.gm_notes, connection.storyteller_notes FROM connection WHERE connection.world_id = ? \
                UNION ALL SELECT 'group', id, name || IIF(deleted, ' (deleted)', ''), '', gm_notes, storyteller_notes FROM interaction_group WHERE world_id = ? \
                UNION ALL SELECT 'item', id, name || IIF(deleted, ' (deleted)', ''), description, gm_notes, storyteller_notes FROM item WHERE world_id = ? \
                UNION ALL SELECT 'item_type', id, name || IIF(deleted, ' (deleted)', ''), description, gm_notes, storyteller_notes FROM item_type WHERE world_id = ? \
                UNION ALL SELECT 'location', id, name || IIF(deleted, ' (deleted)', ''), description, gm_notes, storyteller_notes FROM location WHERE world_id = ? \
             ) SELECT object_type, id, name, description, gm_notes, storyteller_notes FROM object_index \
             WHERE (? IS NULL OR object_type = ?) \
               AND (? IS NULL OR id = ?) \
               AND (? IS NULL OR name LIKE '%' || ? || '%' OR object_type LIKE '%' || ? || '%' OR CAST(id AS TEXT) LIKE '%' || ? || '%') \
               AND (? IS NULL OR object_type > ? OR (object_type = ? AND id > ?)) \
             ORDER BY object_type, id LIMIT ?",
            world_id,
            world_id,
            world_id,
            world_id,
            world_id,
            world_id,
            object_type,
            object_type,
            query.object_id,
            query.object_id,
            search,
            search,
            search,
            search,
            after_type,
            after_type,
            after_type,
            after_id,
            limit_plus_one,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading paged world objects")?;
        let has_more = rows.len() as i64 > query.limit;
        let rows = rows
            .into_iter()
            .take(query.limit as usize)
            .collect::<Vec<_>>();
        let cursor = has_more.then(|| {
            let last = rows.last().expect("a page with more rows has a last row");
            WorldObjectCursor {
                object_type: ObjectType::parse(&last.object_type)
                    .expect("world object index only returns known object types"),
                id: last.id,
            }
        });
        let mut objects = Vec::with_capacity(rows.len());
        for row in rows {
            let object_type = ObjectType::parse(&row.object_type)
                .expect("world object index only returns known object types");
            let (fields, relationships) = self
                .world_object_details(world_id, object_type, row.id)
                .await?;
            objects.push(GameObject {
                object_type,
                id: row.id,
                name: row.name,
                description: row.description,
                gm_notes: row.gm_notes,
                storyteller_notes: row.storyteller_notes,
                fields,
                relationships,
            });
        }
        Ok(WorldObjects {
            name: world.name,
            initial_prompt: world.initial_prompt,
            storyteller_summary: world.storyteller_summary,
            gm_notes: world.gm_notes,
            storyteller_notes: world.storyteller_notes,
            objects,
            cursor,
        })
    }

    async fn world_object_details(
        &self,
        world_id: i64,
        object_type: ObjectType,
        id: i64,
    ) -> Result<(Vec<ObjectField>, Vec<ObjectLink>)> {
        let (fields, rows) = match object_type {
            ObjectType::Character => (
                Vec::new(),
                sqlx::query_as!(
                    ObjectLinkRow,
                    "SELECT 'group' AS object_type, interaction_group.id, interaction_group.name AS label FROM character_interaction_group JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id WHERE character_interaction_group.character_id = ?1",
                    id,
                ).fetch_all(&self.pool).await,
            ),
            ObjectType::Connection => {
                let travel_time: i64 = sqlx::query_scalar!(
                    "SELECT travel_time FROM connection WHERE id = ? AND world_id = ?",
                    id,
                    world_id,
                )
                .fetch_one(&self.pool)
                .await
                .with_context(|| format!("loading connection {id}"))?;
                (
                    vec![ObjectField {
                        label: "travel time".to_owned(),
                        value: travel_time.to_string(),
                    }],
                    sqlx::query_as!(
                        ObjectLinkRow,
                        "SELECT 'location' AS object_type, location.id, location.name AS label FROM connection JOIN location ON location.id IN (connection.from_location_id, connection.to_location_id) WHERE connection.id = ?1 ORDER BY location.id",
                        id,
                    ).fetch_all(&self.pool).await,
                )
            }
            ObjectType::InteractionGroup => (
                Vec::new(),
                sqlx::query_as!(
                    ObjectLinkRow,
                    "SELECT 'location' AS object_type, location.id, location.name AS label FROM interaction_group JOIN location ON location.id = interaction_group.location_id WHERE interaction_group.id = ?1 UNION ALL SELECT 'character', character.id, character.name FROM character_interaction_group JOIN character ON character.id = character_interaction_group.character_id WHERE character_interaction_group.interaction_group_id = ?1 ORDER BY object_type, id",
                    id,
                ).fetch_all(&self.pool).await,
            ),
            ObjectType::Item => (
                Vec::new(),
                sqlx::query_as!(
                    ObjectLinkRow,
                    "SELECT 'item_type' AS object_type, item_type.id, item_type.name AS label FROM item JOIN item_type ON item_type.id = item.item_type_id WHERE item.id = ?1 UNION ALL SELECT 'location', location.id, location.name FROM item_location JOIN location ON location.id = item_location.location_id WHERE item_location.item_id = ?1 UNION ALL SELECT 'character', character.id, character.name FROM item_character JOIN character ON character.id = item_character.character_id WHERE item_character.item_id = ?1 ORDER BY object_type, id",
                    id,
                ).fetch_all(&self.pool).await,
            ),
            ObjectType::ItemType => (
                Vec::new(),
                sqlx::query_as!(
                    ObjectLinkRow,
                    "SELECT 'item' AS object_type, id, name AS label FROM item WHERE item_type_id = ?1 ORDER BY id",
                    id,
                ).fetch_all(&self.pool).await,
            ),
            ObjectType::Location => (
                Vec::new(),
                sqlx::query_as!(
                    ObjectLinkRow,
                    "SELECT 'group' AS object_type, interaction_group.id, interaction_group.name AS label FROM interaction_group WHERE location_id = ?1 UNION ALL SELECT 'item', item.id, item.name FROM item_location JOIN item ON item.id = item_location.item_id WHERE item_location.location_id = ?1 UNION ALL SELECT 'connection', connection.id, connection.name FROM connection WHERE connection.from_location_id = ?1 OR connection.to_location_id = ?1 ORDER BY object_type, id",
                    id,
                ).fetch_all(&self.pool).await,
            ),
        };
        let rows = rows.context("loading world object relationships")?;
        let relationships = rows
            .into_iter()
            .map(|row| {
                Ok(ObjectLink {
                    object_type: ObjectType::parse(&row.object_type).with_context(|| {
                        format!("unknown related object type {}", row.object_type)
                    })?,
                    id: row.id,
                    label: row.label,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((fields, relationships))
    }

    #[cfg(test)]
    pub(crate) async fn message_source_inference_for_test(
        &self,
        agent_id: i64,
        position: i64,
    ) -> Option<i64> {
        let chat_id = self.agent_chat(agent_id).await.unwrap().chat_id();
        sqlx::query_scalar(
            "SELECT message.source_inference_id FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND history_entry.position = ?",
        )
        .bind(chat_id)
        .bind(position)
        .fetch_one(&self.pool)
        .await
        .expect("message row should exist")
    }

    #[cfg(test)]
    pub(crate) async fn inference_count(&self) -> Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM inference")
            .fetch_one(&self.pool)
            .await
            .context("counting inference rows")
    }

    #[cfg(test)]
    pub(crate) async fn action_counts(&self) -> Result<(i64, i64)> {
        let actions = sqlx::query_scalar("SELECT COUNT(*) FROM action")
            .fetch_one(&self.pool)
            .await
            .context("counting resolved actions")?;
        let pending = sqlx::query_scalar("SELECT COUNT(*) FROM pending_action")
            .fetch_one(&self.pool)
            .await
            .context("counting pending actions")?;
        Ok((actions, pending))
    }
}

#[cfg(test)]
pub(crate) async fn record_tool_call_for_test(
    store: &Store,
    chat: AgentChat,
    chat_turn_id: Option<i64>,
    call_id: &str,
    tool: &str,
    arguments: &str,
) -> i64 {
    let agent_id = chat.agent_id();
    let request = Request {
        messages: vec![],
        tools: vec![],
        sampling: Sampling {
            temperature: 0.0,
            ..Default::default()
        },
    };
    let chat_turn_id = match chat_turn_id {
        Some(id) => id,
        None => {
            store
                .begin_chat_turn(chat.world_id(), "test tool call")
                .await
                .unwrap()
                .id
        }
    };
    let agent_turn_id = store
        .start_agent_turn(Some(chat_turn_id), chat, None, None)
        .await
        .unwrap();
    let inference_id = store
        .start_inference(InferenceInput {
            agent_id,
            chat_turn_id: Some(chat_turn_id),
            agent_turn_id,
            prompt_parts: &[],
            request: &request,
            model: "scripted",
        })
        .await
        .unwrap();
    store
        .finish_inference(
            inference_id,
            InferenceOutcome::Response(Response {
                content: Content::ToolCalls(vec![ToolCall {
                    id: call_id.to_string(),
                    name: tool.to_string(),
                    arguments: arguments.to_string(),
                }]),
                reasoning: String::new(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
            }),
            0,
        )
        .await
        .unwrap();
    store.create_tool_executions(inference_id, 1).await.unwrap()[0]
}

#[cfg(test)]
/// A model turn that returned `names` as one tool batch: its assistant
/// message is stored and the execution rows exist unfinished, exactly the
/// state the agent loop leaves while the batch runs.
pub(crate) async fn record_tool_batch_for_test(
    store: &Store,
    chat: AgentChat,
    chat_turn_id: i64,
    names: &[&str],
) -> (i64, Vec<i64>) {
    let sampling = Sampling {
        temperature: 0.0,
        ..Default::default()
    };
    let agent_turn_id = store
        .start_agent_turn(Some(chat_turn_id), chat, None, None)
        .await
        .unwrap();
    let inference_id = store
        .start_inference(InferenceInput {
            agent_id: chat.agent_id(),
            chat_turn_id: Some(chat_turn_id),
            agent_turn_id,
            prompt_parts: &[],
            request: &crate::llm::Request {
                messages: vec![],
                tools: vec![],
                sampling: sampling.clone(),
            },
            model: "scripted",
        })
        .await
        .unwrap();
    let calls = names
        .iter()
        .map(|name| ToolCall {
            id: format!("call-{name}"),
            name: name.to_string(),
            arguments: "{}".to_string(),
        })
        .collect();
    store
        .finish_chat_inference(
            inference_id,
            chat.agent_id(),
            InferenceOutcome::Response(Response {
                content: Content::ToolCalls(calls),
                reasoning: String::new(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
            }),
            0,
            CompactionPolicy {
                chat_turn_id: Some(chat_turn_id),
                compact_before_next_input_tokens: usize::MAX,
                sampling: &sampling,
                model: "scripted",
                ending_tools: &[],
            },
        )
        .await
        .unwrap();
    let executions = store
        .create_tool_executions(inference_id, names.len())
        .await
        .unwrap();
    (inference_id, executions)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::interaction_group::{Continuations, WorldInteractionGroup};
    use super::*;
    use crate::llm::{Content, ToolCall};
    use crate::tools;

    async fn record_inference(
        store: &Store,
        agent_id: i64,
        prompt_parts: &[PromptPart],
        request: &Request,
        outcome: InferenceOutcome,
        model: &str,
        duration_ms: u64,
    ) -> Result<i64> {
        let chat = store.agent_chat(agent_id).await?;
        let chat_turn = store
            .begin_chat_turn(chat.world_id(), "test inference")
            .await?;
        let agent_turn_id = store
            .start_agent_turn(Some(chat_turn.id), chat, None, None)
            .await?;
        let inference_id = store
            .start_inference(InferenceInput {
                agent_id,
                chat_turn_id: Some(chat_turn.id),
                agent_turn_id,
                prompt_parts,
                request,
                model,
            })
            .await?;
        store
            .finish_inference(inference_id, outcome, duration_ms)
            .await?;
        Ok(inference_id)
    }

    pub(crate) async fn complete_summary(
        store: &Store,
        agent_id: i64,
        prompt_parts: &[PromptPart],
        request: &Request,
        content: &str,
        covers_through_position: i64,
    ) -> Result<i64> {
        let chat = store.agent_chat(agent_id).await?;
        let chat_id = chat.chat_id();
        let sampling = Sampling::default();
        store
            .enqueue_capacity_compaction(
                chat,
                1,
                None,
                CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: 1,
                    sampling: &sampling,
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await?;
        let job = store
            .pending_compaction_for_chat(chat_id)
            .await?
            .context("test summary did not queue compaction")?;
        let chat_turn = store
            .begin_chat_turn(chat.world_id(), "test summary")
            .await?;
        let agent_turn_id = store
            .start_agent_turn(Some(chat_turn.id), chat, None, None)
            .await?;
        let inference_id = store
            .start_inference(InferenceInput {
                agent_id,
                chat_turn_id: Some(chat_turn.id),
                agent_turn_id,
                prompt_parts,
                request,
                model: "test-model",
            })
            .await?;
        store
            .finish_summary_inference(
                inference_id,
                &job,
                InferenceOutcome::Response(Response {
                    content: Content::Text(content.to_owned()),
                    ..response()
                }),
                1,
                Some(&[PositionRange {
                    chat_id,
                    first_position: 0,
                    last_position: covers_through_position,
                }]),
                ("threshold", 2),
            )
            .await?;
        store
            .latest_summary_for_chat(chat_id)
            .await?
            .context("completed test summary was not activated")
            .map(|summary| summary.id)
    }

    fn database() -> super::TestDatabase {
        super::TestDatabase::new("store-test")
    }

    /// For tests that apply migrations one at a time.
    async fn unmigrated_database(foreign_keys: bool) -> (super::TestDatabase, SqlitePool) {
        let db = super::TestDatabase::unmigrated("store-test");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db.path())
                    .create_if_missing(true)
                    .foreign_keys(foreign_keys)
                    .synchronous(sqlx::sqlite::SqliteSynchronous::Off),
            )
            .await
            .unwrap();
        (db, pool)
    }

    #[tokio::test]
    async fn compaction_consolidation_migration_replaces_legacy_notice_schema() {
        let (_db, pool) = unmigrated_database(true).await;
        sqlx::raw_sql(include_str!("../migrations/0001_recording.sql"))
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!(
            "../migrations/0002_consolidate_compaction.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let legacy_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'chat_notice'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            legacy_table, 0,
            "the migration removes the second event table"
        );
        let summary_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('summary') ORDER BY cid")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            summary_columns.ends_with(&["reason".to_owned(), "retained_messages".to_owned()]),
            "the one summary record owns compaction metadata: {summary_columns:?}"
        );
        let view_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('summary_content') ORDER BY cid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            view_columns.contains(&"reason".to_owned())
                && view_columns.contains(&"retained_messages".to_owned()),
            "summary readers must see the migrated metadata: {view_columns:?}"
        );
    }

    #[tokio::test]
    async fn the_message_action_migration_keeps_which_action_each_speech_message_shows() {
        let (_db, pool) = unmigrated_database(false).await;
        for migration in [
            include_str!("../migrations/0001_recording.sql"),
            include_str!("../migrations/0002_consolidate_compaction.sql"),
            include_str!("../migrations/0003_presence_return.sql"),
            include_str!("../migrations/0004_speech.sql"),
            include_str!("../migrations/0005_npc_rounds.sql"),
            include_str!("../migrations/0006_individual_speech_approval.sql"),
            include_str!("../migrations/0007_authored_speech.sql"),
            include_str!("../migrations/0008_compaction_cause.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        // Two history messages; only the first shows a spoken action.
        for (id, role) in [(1, "Speech"), (2, "Narration")] {
            sqlx::query("INSERT INTO message (id, role, content) VALUES (?, ?, 1)")
                .bind(id)
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO speech_message (message_id, speech_action_id) VALUES (1, 7)")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../migrations/0009_message_action.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let shown: Vec<(i64, Option<i64>)> =
            sqlx::query_as("SELECT id, action_id FROM message ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(shown, [(1, Some(7)), (2, None)]);
        let old_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'speech_message'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(old_table, 0, "the link table is gone");
    }

    #[tokio::test]
    async fn the_response_source_migration_turns_speech_calls_into_the_messages_npcs_received() {
        let (_db, pool) = unmigrated_database(false).await;
        for migration in [
            include_str!("../migrations/0001_recording.sql"),
            include_str!("../migrations/0002_consolidate_compaction.sql"),
            include_str!("../migrations/0003_presence_return.sql"),
            include_str!("../migrations/0004_speech.sql"),
            include_str!("../migrations/0005_npc_rounds.sql"),
            include_str!("../migrations/0006_individual_speech_approval.sql"),
            include_str!("../migrations/0007_authored_speech.sql"),
            include_str!("../migrations/0008_compaction_cause.sql"),
            include_str!("../migrations/0009_message_action.sql"),
            include_str!("../migrations/0010_rejected_reply.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        // Character 1 (agent 10) spoke action 7, requested by call 70. Character
        // 2 (agent 20) is an NPC who heard it; agent 30 is a player who did too.
        for statement in [
            "INSERT INTO npc_agent (character_id, agent_id) VALUES (1, 10), (2, 20)",
            "INSERT INTO agent_history (agent_id, branch_id) VALUES (10, 100), (20, 200), (30, 300)",
            "INSERT INTO history_entry (id, branch_id, position, kind) VALUES \
             (10, 100, 0, 'message'), (11, 200, 0, 'message'), (12, 300, 0, 'message')",
            "INSERT INTO message (id, role, content, action_id) VALUES \
             (10, 'Speech', 1, 7), (11, 'Speech', 1, 7), (12, 'Speech', 1, 7)",
            "INSERT INTO action (id, sequence_id, requesting_tool_execution_id, result_content_id, approved) \
             VALUES (7, 1, 70, 1, 1)",
            "INSERT INTO speech (action_id, batch_id, speaker_character_id, speaker_name, kind) \
             VALUES (7, 1, 1, 'Mara', 'say')",
            "INSERT INTO npc_round (id, root_sequence_id, group_id, scene_revision, state) \
             VALUES (1, 1, 1, 0, 'collecting')",
            "INSERT INTO npc_round_source (round_id, source_tool_execution_id) VALUES (1, 70)",
            "INSERT INTO sequence_cause (child_sequence_id, source_tool_execution_id) VALUES (5, 70)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        sqlx::raw_sql(include_str!(
            "../migrations/0011_response_sources_are_messages.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let sources: Vec<(i64, i64)> =
            sqlx::query_as("SELECT round_id, message_id FROM npc_round_source")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            sources,
            [(1, 11)],
            "only the other NPC's message: not the speaker's copy, not a player's"
        );
        let causes: Vec<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT child_sequence_id, source_tool_execution_id, source_message_id FROM sequence_cause",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            causes,
            [(5, Some(70), None)],
            "earlier tool-call causes are kept"
        );
        assert!(
            sqlx::query(
                "INSERT INTO sequence_cause (child_sequence_id, source_tool_execution_id, source_message_id) VALUES (6, 70, 11)"
            )
            .execute(&pool)
            .await
            .is_err(),
            "a cause is a tool call or a message, never both"
        );
    }

    #[tokio::test]
    async fn the_collection_rename_keeps_pending_npc_work() {
        let (_db, pool) = unmigrated_database(false).await;
        for migration in [
            include_str!("../migrations/0001_recording.sql"),
            include_str!("../migrations/0002_consolidate_compaction.sql"),
            include_str!("../migrations/0003_presence_return.sql"),
            include_str!("../migrations/0004_speech.sql"),
            include_str!("../migrations/0005_npc_rounds.sql"),
            include_str!("../migrations/0006_individual_speech_approval.sql"),
            include_str!("../migrations/0007_authored_speech.sql"),
            include_str!("../migrations/0008_compaction_cause.sql"),
            include_str!("../migrations/0009_message_action.sql"),
            include_str!("../migrations/0010_rejected_reply.sql"),
            include_str!("../migrations/0011_response_sources_are_messages.sql"),
            include_str!("../migrations/0012_group_scene_narrated.sql"),
            include_str!("../migrations/0013_speech_without_batches.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        for statement in [
            "INSERT INTO npc_round (id, root_sequence_id, group_id, scene_revision, state) VALUES (4, 1, 2, 0, 'collecting')",
            "INSERT INTO npc_round_source (round_id, message_id) VALUES (4, 11)",
            "INSERT INTO npc_candidate (round_id, character_id) VALUES (4, 5)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        sqlx::raw_sql(include_str!(
            "../migrations/0014_npc_response_collections.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let kept: (i64, String, i64, i64) = sqlx::query_as(
            "SELECT npc_response_collection.id, npc_response_collection.state, npc_response_source.message_id, npc_candidate.character_id \
             FROM npc_response_collection \
             JOIN npc_response_source ON npc_response_source.collection_id = npc_response_collection.id \
             JOIN npc_candidate ON npc_candidate.collection_id = npc_response_collection.id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, (4, "collecting".to_string(), 11, 5));
    }

    #[tokio::test]
    async fn the_speech_batch_migration_keeps_every_utterance() {
        let (_db, pool) = unmigrated_database(false).await;
        for migration in [
            include_str!("../migrations/0001_recording.sql"),
            include_str!("../migrations/0002_consolidate_compaction.sql"),
            include_str!("../migrations/0003_presence_return.sql"),
            include_str!("../migrations/0004_speech.sql"),
            include_str!("../migrations/0005_npc_rounds.sql"),
            include_str!("../migrations/0006_individual_speech_approval.sql"),
            include_str!("../migrations/0007_authored_speech.sql"),
            include_str!("../migrations/0008_compaction_cause.sql"),
            include_str!("../migrations/0009_message_action.sql"),
            include_str!("../migrations/0010_rejected_reply.sql"),
            include_str!("../migrations/0011_response_sources_are_messages.sql"),
            include_str!("../migrations/0012_group_scene_narrated.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::query(
            "INSERT INTO speech (action_id, batch_id, speaker_character_id, speaker_name, kind, addressed_character_id, addressed_name, prefix) \
             VALUES (7, 1, 3, 'Mara', 'whisper', 4, 'Toma', '(Quietly)')",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::raw_sql(include_str!(
            "../migrations/0013_speech_without_batches.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let kept: (i64, i64, String, String, i64, String, String, String) = sqlx::query_as(
            "SELECT action_id, speaker_character_id, speaker_name, kind, addressed_character_id, addressed_name, prefix, text_format FROM speech",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            kept,
            (
                7,
                3,
                "Mara".into(),
                "whisper".into(),
                4,
                "Toma".into(),
                "(Quietly)".into(),
                "legacy".into()
            )
        );
        let batches: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'speech_batch'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(batches, 0);
    }

    fn response() -> Response {
        Response {
            content: Content::Text("A locked chest.".to_string()),
            reasoning: String::new(),
            usage: Usage {
                input_tokens: 12,
                output_tokens: 5,
            },
        }
    }

    fn test_scenario(name: &str) -> Scenario {
        Scenario {
            name: name.into(),
            initial_prompt: String::new(),
            storyteller_summary: String::new(),
            notes: Notes::default(),
            starting_location: "start".into(),
            starting_interaction_group: "start".into(),
            starting_position: "at the start".into(),
            locations: vec![crate::scenario::Location {
                name: "start".into(),
                kind: "test".into(),
                description: String::new(),
                notes: Notes::default(),
            }],
            connections: vec![],
            interaction_groups: vec![crate::scenario::InteractionGroup {
                name: "start".into(),
                location: "start".into(),
                notes: Notes::default(),
            }],
            npcs: vec![],
            item_types: vec![],
            spell_types: vec![],
            items: vec![],
        }
    }

    async fn store_with_history() -> (Store, super::TestDatabase, i64, Vec<PromptPart>, Request) {
        let db = database();
        let store = Store::open(db.path()).await.expect("store should open");
        let world = store
            .create_world("test world")
            .await
            .expect("world should persist");
        let agent = store
            .create_agent(world)
            .await
            .expect("agent should persist");
        store
            .append_message(
                agent,
                &Message::text(Role::User, "What is beneath the floorboards?"),
            )
            .await
            .expect("user message should persist");
        store
            .append_message(
                agent,
                &Message::assistant(
                    Content::Text("A locked chest.".to_string()),
                    "scratch work".to_string(),
                ),
            )
            .await
            .expect("assistant message should persist");
        let prompt = store
            .store_prompt_text("You are a careful guide.")
            .await
            .expect("prompt should persist");
        let prompt_parts = vec![
            PromptPart::Text {
                text: prompt,
                role: Role::System,
            },
            store
                .live_prompt_parts(store.agent_chat(agent).await.unwrap())
                .await
                .unwrap()
                .pop()
                .unwrap(),
        ];
        let request = store
            .request_for_prompt_parts(
                agent,
                &prompt_parts,
                Sampling {
                    temperature: 0.7,
                    ..Default::default()
                },
            )
            .await
            .expect("request should assemble");
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        let stored_reasoning: String = sqlx::query_scalar(
            "SELECT json_extract(recorded_content.body, '$.reasoning') FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             JOIN recorded_content ON recorded_content.id = message.content \
             WHERE history_entry.chat_id = ? AND history_entry.position = 1",
        )
        .bind(chat_id)
        .fetch_one(&store.pool)
        .await
        .expect("assistant reasoning should persist");
        assert_eq!(stored_reasoning, "scratch work");
        assert!(request.messages[1].reasoning.is_empty());
        (store, db, agent, prompt_parts, request)
    }

    #[tokio::test]
    async fn membership_resolves_only_the_authenticated_users_player_history() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let alex_one = store
            .find_or_create_user("alex.one@example.test", "Alex")
            .await
            .unwrap();
        let alex_two = store
            .find_or_create_user("alex.two@example.test", "Alex")
            .await
            .unwrap();
        let alex_one_returning = store
            .find_or_create_user("alex.one@example.test", "Not Alex")
            .await
            .unwrap();
        assert_ne!(
            alex_one.id, alex_two.id,
            "email, not display name, is identity"
        );
        assert_eq!(
            alex_one_returning.display_name, "Alex",
            "a later login must not overwrite a player-selected display name"
        );
        let renamed = store
            .rename_user(alex_one.id, "Alex the Bold")
            .await
            .unwrap();
        assert_eq!(renamed.email, "alex.one@example.test");
        assert_eq!(renamed.display_name, "Alex the Bold");
        assert_eq!(
            store
                .find_or_create_user("alex.one@example.test", "Different Google name")
                .await
                .unwrap()
                .display_name,
            "Alex the Bold",
            "a player-selected display name survives later OAuth logins"
        );

        let first = store
            .install_scenario(&alex_one, &test_scenario("first world"))
            .await
            .unwrap();
        let second = store
            .install_scenario(&alex_two, &test_scenario("second world"))
            .await
            .unwrap();
        let other_world_id = second.world_id;

        assert_eq!(
            store
                .active_player_character(alex_one.id, first.world_id, first.member.character_id)
                .await
                .unwrap(),
            Some(first.member.clone())
        );
        assert_eq!(
            store
                .active_player_character(alex_two.id, second.world_id, second.member.character_id)
                .await
                .unwrap(),
            Some(second.member.clone())
        );
        assert_eq!(
            store
                .active_player_character(alex_one.id, other_world_id, second.member.character_id)
                .await
                .unwrap(),
            None,
            "a world id alone must never select another user's player agent"
        );
    }

    #[tokio::test]
    async fn active_member_can_create_independent_player_characters() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("two characters"))
            .await
            .unwrap();
        let second = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        assert_ne!(installed.member.character_id, second.character_id);
        assert_ne!(installed.member.agent_id, second.agent_id);
        let characters: Vec<(String, i64)> = sqlx::query_as(
            "SELECT character.name, character.tool_id FROM player_character \
             JOIN character ON character.id = player_character.character_id \
             WHERE player_character.member_id = ? ORDER BY character.id",
        )
        .bind(installed.member.member_id)
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(characters.len(), 2);
        assert!(
            characters
                .iter()
                .all(|(name, tool_id)| { name == &format!("Adventurer{tool_id}") })
        );
        assert_eq!(
            store.player_chat(&second).await.unwrap(),
            vec![],
            "a new character never inherits another character's history"
        );
        store
            .append_message(
                installed.member.agent_id,
                &Message::text(Role::User, "First character speaks."),
            )
            .await
            .unwrap();
        assert_eq!(store.player_chat(&second).await.unwrap(), vec![]);
        let members = store.world_members(installed.world_id).await.unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].characters.len(), 2);
        let gm_history = store
            .interaction_group_chat(
                store
                    .character_interaction_group_id(installed.member.character_id)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        let gm_scene = store
            .gm_scene(installed.world_id, gm_history.chat_id())
            .await
            .unwrap();
        assert_eq!(
            gm_scene
                .characters
                .iter()
                .filter(|character| characters.iter().any(|(name, _)| *name == character.name))
                .map(|character| character.name.as_str())
                .collect::<Vec<_>>(),
            characters
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            "the GM packet must identify every character in the group"
        );
        assert_eq!(
            store
                .active_player_character(owner.id, installed.world_id, second.character_id)
                .await
                .unwrap(),
            Some(second)
        );
    }

    #[tokio::test]
    async fn player_chat_reloads_only_renderable_text_from_its_active_history() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("history@example.test", "History")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("history"))
            .await
            .unwrap();
        store
            .append_message(
                installed.member.agent_id,
                &Message::text(Role::User, "Look around."),
            )
            .await
            .unwrap();
        let chat = store.agent_chat(installed.member.agent_id).await.unwrap();
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "internal instruction")
            .await
            .unwrap();
        store
            .append_instruction(
                chat,
                &Message::text(Role::User, "Speak directly to the player."),
                chat_turn.id,
            )
            .await
            .unwrap();
        store
            .append_message(
                installed.member.agent_id,
                &Message::assistant(
                    Content::ToolCalls(vec![ToolCall {
                        id: "call-1".into(),
                        name: "attempt".into(),
                        arguments: r#"{"kind":"look","description":"around"}"#.into(),
                    }]),
                    String::new(),
                ),
            )
            .await
            .unwrap();
        store
            .append_message(
                installed.member.agent_id,
                &Message::tool_result("call-1".into(), "GM result".into()),
            )
            .await
            .unwrap();
        store
            .append_message(
                installed.member.agent_id,
                &Message::assistant(Content::Text("The hut is quiet.".into()), String::new()),
            )
            .await
            .unwrap();
        store
            .append_message(
                installed.member.agent_id,
                &Message::text(Role::Narration, "Toma watches from the doorway."),
            )
            .await
            .unwrap();

        let player_chat = store.player_chat(&installed.member).await.unwrap();
        assert_eq!(
            player_chat
                .iter()
                .map(|entry| (&entry.role, entry.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (&Role::User, "Look around."),
                (&Role::Assistant, "The hut is quiet."),
                (&Role::Narration, "Toma watches from the doorway."),
            ],
            "reloadable player chat must not leak raw tool syntax"
        );
        let delta = store
            .player_chat_after(&installed.member, Some(player_chat[0].id))
            .await
            .unwrap();
        assert_eq!(
            delta
                .iter()
                .map(|entry| (&entry.role, entry.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (&Role::Assistant, "The hut is quiet."),
                (&Role::Narration, "Toma watches from the doorway."),
            ],
            "a page snapshot cursor must receive each later visible entry once"
        );
    }

    async fn active_interaction_groups(store: &Store) -> Vec<(String, Vec<String>)> {
        let interaction_groups: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, name FROM interaction_group WHERE retired_at IS NULL ORDER BY id",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        let mut out = Vec::new();
        for (id, name) in interaction_groups {
            let members: Vec<String> = sqlx::query_scalar(
                "SELECT character.name FROM character_interaction_group JOIN character ON character.id = character_interaction_group.character_id WHERE interaction_group_id = ? ORDER BY character.name",
            )
            .bind(id)
            .fetch_all(&store.pool())
            .await
            .unwrap();
            out.push((name, members));
        }
        out
    }

    #[tokio::test]
    async fn characters_split_off_to_a_new_interaction_group_or_an_existing_one() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let character = |name: &'static str| {
            let pool = store.pool();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let (mara, toma) = (character("Mara").await, character("Toma").await);
        let adventurer = installed.member.character_id;
        let adventurer_name = character_name(&store, adventurer).await;
        let start = store
            .character_interaction_group_id(adventurer)
            .await
            .unwrap();
        let members = |names: &[&str]| {
            let mut names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            names.sort();
            names
        };

        // Toma leaves, and each interaction group has the name the GM gave it.
        store
            .split_interaction_group_for_test(
                start,
                None,
                vec![toma],
                ("outside the hut", "Toma by the fire"),
            )
            .await
            .unwrap();
        let interaction_groups = active_interaction_groups(&store).await;
        assert_eq!(interaction_groups.len(), 2, "{interaction_groups:?}");
        assert!(interaction_groups.contains(&(
            "outside the hut".to_string(),
            members(&["Mara", adventurer_name.as_str()])
        )));
        assert!(interaction_groups.contains(&("Toma by the fire".to_string(), members(&["Toma"]))));

        // Mara leaves the Adventurer to join Toma's interaction group: one new interaction group holds both.
        let adventurers_interaction_group = store
            .character_interaction_group_id(adventurer)
            .await
            .unwrap();
        let tomas_interaction_group = store.character_interaction_group_id(toma).await.unwrap();
        store
            .split_interaction_group_for_test(
                adventurers_interaction_group,
                Some(tomas_interaction_group),
                vec![mara],
                ("the Adventurer alone", "Mara and Toma at the fire"),
            )
            .await
            .unwrap();
        let interaction_groups = active_interaction_groups(&store).await;
        assert_eq!(interaction_groups.len(), 2, "{interaction_groups:?}");
        assert!(interaction_groups.contains(&(
            "Mara and Toma at the fire".to_string(),
            members(&["Mara", "Toma"])
        )));
        assert!(interaction_groups.contains(&(
            "the Adventurer alone".to_string(),
            members(&[adventurer_name.as_str()])
        )));
        // Both interaction groups keep their identity; only their characters and chats changed.
        assert_eq!(
            store.character_interaction_group_id(mara).await.unwrap(),
            tomas_interaction_group
        );
        assert_eq!(
            store
                .character_interaction_group_id(adventurer)
                .await
                .unwrap(),
            adventurers_interaction_group
        );
        // The interaction group joined has a new chat holding both sources, and the one it replaced says
        // whose it was.
        let together = store.character_interaction_group_id(toma).await.unwrap();
        let closed_chat = "(SELECT source_chat_id FROM chat_source WHERE chat_id = (SELECT chat_id FROM interaction_group WHERE id = ?) ORDER BY ordinal LIMIT 1)";
        let closed_name: String = sqlx::query_scalar(&format!(
            "SELECT interaction_group_name FROM chat WHERE id = {closed_chat}"
        ))
        .bind(together)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        let closed_participants: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT character_id FROM chat_participant WHERE chat_id = {closed_chat}"
        ))
        .bind(together)
        .fetch_all(&store.pool())
        .await
        .unwrap();
        assert_eq!(closed_name, "Toma by the fire");
        assert_eq!(closed_participants, vec![toma]);
        let sources: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_source WHERE chat_id = (SELECT chat_id FROM interaction_group WHERE id = ?)",
        )
        .bind(together)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(sources, 2);

        // Bad character lists, empty names and a target that is not another interaction group are
        // refused, and nothing changes.
        for (leaving, target, names, wanted) in [
            (vec![], None, ("a", "b"), "nonempty list"),
            (
                vec![adventurer],
                None,
                ("a", "b"),
                "distinct characters in group",
            ),
            (vec![mara, mara], None, ("a", "b"), "distinct characters"),
            (
                vec![mara],
                Some(together),
                ("a", "b"),
                "another group at this location",
            ),
            (vec![mara], None, ("a", " "), "must not be empty"),
        ] {
            let before = active_interaction_groups(&store).await;
            let refused = store
                .split_interaction_group_for_test(together, target, leaving, names)
                .await
                .unwrap_err();
            assert!(refused.contains(wanted), "{wanted}: {refused}");
            assert_eq!(
                active_interaction_groups(&store).await,
                before,
                "{wanted} changed groups"
            );
        }

        // A name another active interaction group has is made unique, not refused; a retired interaction group's is free.
        store
            .split_interaction_group_for_test(
                together,
                None,
                vec![mara],
                ("the Adventurer alone", "the Adventurer alone"),
            )
            .await
            .unwrap();
        let mut names: Vec<String> = active_interaction_groups(&store)
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "the Adventurer alone",
                "the Adventurer alone 2",
                "the Adventurer alone 3"
            ],
            "{names:?}"
        );

        // Everyone leaves: the one new interaction group holds them, and no interaction group is left behind.
        let marras = store.character_interaction_group_id(mara).await.unwrap();
        store
            .split_interaction_group_for_test(
                marras,
                None,
                vec![mara],
                ("unused", "Mara on her own"),
            )
            .await
            .unwrap();
        let interaction_groups = active_interaction_groups(&store).await;
        assert!(interaction_groups.contains(&("Mara on her own".to_string(), members(&["Mara"]))));
        assert!(
            !interaction_groups.iter().any(|(name, _)| name == "unused"),
            "{interaction_groups:?}"
        );
    }

    /// A reply's calls work on the interaction groups as earlier calls left them, and an interaction group is deleted only
    /// if it has nobody once all of them are applied.
    #[tokio::test]
    async fn a_interaction_group_emptied_by_one_call_can_be_refilled_by_the_next() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let adventurer = installed.member.character_id;
        let together = store
            .character_interaction_group_id(adventurer)
            .await
            .unwrap();
        store
            .split_interaction_group_for_test(
                together,
                None,
                vec![toma],
                ("hut door", "inside the hut"),
            )
            .await
            .unwrap();
        let outside = store
            .character_interaction_group_id(adventurer)
            .await
            .unwrap();
        let inside = store.character_interaction_group_id(toma).await.unwrap();
        let everyone_outside = store
            .interaction_group_character_ids(outside)
            .await
            .unwrap();

        let call = |interaction_group: i64, target: i64, ids: Vec<i64>| {
            let store = store.clone();
            async move {
                (
                    WorldInteractionGroup {
                        id: interaction_group,
                        chat: store
                            .interaction_group_chat(interaction_group)
                            .await
                            .unwrap(),
                    },
                    Some(WorldInteractionGroup {
                        id: target,
                        chat: store.interaction_group_chat(target).await.unwrap(),
                    }),
                    tools::SplitInteractionGroup {
                        character_ids: ids,
                        current_name: "left behind".into(),
                        target_name: "joined".into(),
                        continue_with_character_id: None,
                    },
                )
            }
        };
        // Both are scoped before either is applied, as a reply's calls are.
        let first = call(outside, inside, everyone_outside).await;
        let second = call(inside, outside, vec![toma]).await;
        let mut transaction = store.pool.begin().await.unwrap();
        let mut continuations = Continuations::default();
        // Everyone outside goes in, which empties the interaction group outside; then Toma comes out to it.
        let (interaction_group, target, split) = first;
        Store::apply_split(
            &mut transaction,
            interaction_group,
            target,
            split,
            60,
            &mut continuations,
        )
        .await
        .unwrap();
        let (interaction_group, target, split) = second;
        Store::apply_split(
            &mut transaction,
            interaction_group,
            target,
            split,
            60,
            &mut continuations,
        )
        .await
        .unwrap();
        Store::finish_membership_changes(&mut transaction, installed.world_id, continuations)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        assert_eq!(
            store.character_interaction_group_id(toma).await.unwrap(),
            outside
        );
        assert_eq!(
            store
                .character_interaction_group_id(adventurer)
                .await
                .unwrap(),
            inside
        );
        assert_eq!(active_interaction_groups(&store).await.len(), 2);
    }

    async fn character_name(store: &Store, id: i64) -> String {
        sqlx::query_scalar("SELECT name FROM character WHERE id = ?")
            .bind(id)
            .fetch_one(&store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn starting_interaction_group_lookup_sees_uncommitted_membership_and_preserves_rollback()
    {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let scenario = test_scenario("shared starting group");
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        let companion = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        let original = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let source = WorldInteractionGroup {
            id: original,
            chat: store.interaction_group_chat(original).await.unwrap(),
        };
        let mut transaction = store.pool.begin().await.unwrap();
        Store::apply_split(
            &mut transaction,
            source,
            None,
            tools::SplitInteractionGroup {
                character_ids: vec![installed.member.character_id],
                current_name: "first".into(),
                target_name: "second".into(),
                continue_with_character_id: None,
            },
            60,
            &mut Continuations::default(),
        )
        .await
        .unwrap();
        let (selected, _) = Store::owner_start(&mut transaction, installed.world_id)
            .await
            .unwrap()
            .unwrap();
        let new_interaction_groups: Vec<i64> =
            sqlx::query_scalar("SELECT interaction_group_id FROM character_interaction_group WHERE character_id IN (?, ?)")
                .bind(installed.member.character_id)
                .bind(companion.character_id)
                .fetch_all(&mut *transaction)
                .await
                .unwrap();
        assert_ne!(
            selected, original,
            "the lookup must see this transaction's uncommitted split"
        );
        assert!(new_interaction_groups.contains(&selected));
        transaction.rollback().await.unwrap();

        let invited = store
            .find_or_create_user("invited@example.test", "Invited")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(owner.id, installed.world_id, Some(1))
            .await
            .unwrap();
        // Deliberate write fault after the invitation slot and starting interaction group
        // have been resolved: neither membership nor slot may partially commit.
        sqlx::query(&format!("CREATE TRIGGER reject_invited_character BEFORE INSERT ON player_character WHEN (SELECT user_id FROM world_member WHERE id = NEW.member_id) = {} BEGIN SELECT RAISE(ABORT, 'invited character failure'); END", invited.id))
            .execute(&store.pool).await.unwrap();
        let error = store
            .accept_invitation(&invited, &invitation.token)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invited character failure"));
        assert!(
            !store
                .has_active_membership(invited.id, installed.world_id)
                .await
                .unwrap()
        );
        sqlx::query("DROP TRIGGER reject_invited_character")
            .execute(&store.pool)
            .await
            .unwrap();
        let invited = store
            .accept_invitation(&invited, &invitation.token)
            .await
            .expect("failed acceptance must leave the one invitation slot available");
        let extra = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        for member in [&installed.member, &companion, &invited, &extra] {
            assert_eq!(
                store
                    .character_interaction_group_id(member.character_id)
                    .await
                    .unwrap(),
                original
            );
        }
        assert_eq!(
            store.export_scenario(installed.world_id).await.unwrap(),
            scenario
        );
    }

    /// Open pages read what is new when this changes, so it must change for every commit of game data, once
    /// for a transaction, and for nothing else.
    #[tokio::test]
    async fn the_database_reports_each_commit_of_game_data_and_nothing_else() {
        let db = TestDatabase::new("changes");
        let store = Store::open(db.path()).await.unwrap();
        let changes = store.changes();
        let commits = || *changes.borrow();
        let start = commits();

        store.create_world("alone").await.unwrap();
        assert_eq!(commits(), start + 1, "a write on its own is a commit");

        let mut transaction = store.pool().begin().await.unwrap();
        for name in ["one", "two"] {
            sqlx::query("INSERT INTO world (name) VALUES (?)")
                .bind(name)
                .execute(&mut *transaction)
                .await
                .unwrap();
        }
        transaction.commit().await.unwrap();
        assert_eq!(commits(), start + 2, "a transaction is one commit");

        let mut transaction = store.pool().begin().await.unwrap();
        sqlx::query("INSERT INTO world (name) VALUES ('undone')")
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.rollback().await.unwrap();
        assert_eq!(
            commits(),
            start + 2,
            "a write that is rolled back is not reported"
        );

        // The session library's table is not game data, and what a rollback undid leaves nothing behind
        // that makes the next, unrelated commit report.
        sqlx::query("CREATE TABLE tower_sessions (id TEXT PRIMARY KEY, data BLOB)")
            .execute(&store.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO tower_sessions (id, data) VALUES ('s', x'00')")
            .execute(&store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE tower_sessions SET data = x'01'")
            .execute(&store.pool())
            .await
            .unwrap();
        assert_eq!(commits(), start + 2, "a session write is not a change");
    }

    #[tokio::test]
    async fn an_invitation_page_is_told_whether_its_link_still_works_for_the_viewer() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let invited = store
            .find_or_create_user("invited@example.test", "Invited")
            .await
            .unwrap();
        let outsider = store
            .find_or_create_user("outsider@example.test", "Outsider")
            .await
            .unwrap();
        let world = store
            .install_scenario(&owner, &test_scenario("invited world"))
            .await
            .unwrap();
        let invite = store
            .create_invitation(owner.id, world.world_id, Some(1))
            .await
            .unwrap();
        let status = |user: Option<i64>| store.invitation_status(&invite.token, user);
        assert_eq!(status(None).await.unwrap(), InvitationStatus::Open);
        assert_eq!(
            status(Some(outsider.id)).await.unwrap(),
            InvitationStatus::Open
        );
        store
            .accept_invitation(&invited, &invite.token)
            .await
            .unwrap();
        assert_eq!(status(None).await.unwrap(), InvitationStatus::UsedUp);
        assert_eq!(
            status(Some(outsider.id)).await.unwrap(),
            InvitationStatus::UsedUp
        );
        assert_eq!(
            status(Some(invited.id)).await.unwrap(),
            InvitationStatus::Open,
            "a player of the world can come back through a link with no uses left"
        );
        store
            .revoke_invitation(owner.id, world.world_id, &invite.token)
            .await
            .unwrap();
        assert_eq!(
            status(Some(invited.id)).await.unwrap(),
            InvitationStatus::Gone
        );
        assert_eq!(
            store.invitation_status("never-made", None).await.unwrap(),
            InvitationStatus::Gone
        );
    }

    #[tokio::test]
    async fn invitations_only_grant_the_invited_world_and_preserve_one_player_history() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let invited = store
            .find_or_create_user("invited@example.test", "Invited")
            .await
            .unwrap();
        let outsider = store
            .find_or_create_user("outsider@example.test", "Outsider")
            .await
            .unwrap();
        let world = store
            .install_scenario(&owner, &test_scenario("invited world"))
            .await
            .unwrap();
        let other_world = store
            .install_scenario(&owner, &test_scenario("other world"))
            .await
            .unwrap();
        let invite = store
            .create_invitation(owner.id, world.world_id, Some(1))
            .await
            .unwrap();
        let member = store
            .accept_invitation(&invited, &invite.token)
            .await
            .unwrap();
        assert_eq!(member.world_id, world.world_id);
        assert_eq!(
            store
                .active_player_character(
                    invited.id,
                    other_world.world_id,
                    other_world.member.character_id
                )
                .await
                .unwrap(),
            None,
            "an invite must not select or expose another world"
        );
        assert!(
            store
                .accept_invitation(&outsider, &invite.token)
                .await
                .is_err(),
            "the configured slot limit must be enforced when two people race to join"
        );
        store
            .remove_member(owner.id, world.world_id, invited.id)
            .await
            .unwrap();
        assert_eq!(
            store
                .active_player_character(invited.id, world.world_id, member.character_id)
                .await
                .unwrap(),
            None,
            "a removed member must no longer resolve to a playable history"
        );
        let members = store.world_members(world.world_id).await.unwrap();
        assert_eq!(
            members
                .iter()
                .map(|member| (
                    member.user_id,
                    member.display_name.as_str(),
                    member.access.as_str(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (owner.id, "Owner", "active"),
                (invited.id, "Invited", "removed")
            ],
            "the detail page must retain the removed membership and its character"
        );
        let names = members
            .iter()
            .map(|member| member.characters[0].name.as_str())
            .collect::<Vec<_>>();
        assert!(names.iter().all(|name| {
            name.strip_prefix("Adventurer")
                .is_some_and(|suffix| suffix.parse::<i64>().is_ok())
        }));
        assert_ne!(names[0], names[1]);
        let restored = store
            .accept_invitation(&invited, &invite.token)
            .await
            .unwrap();
        assert_eq!(
            restored, member,
            "rejoining restores the original player history"
        );
        assert!(
            store
                .remove_member(owner.id, world.world_id, owner.id)
                .await
                .is_err(),
            "the owner relationship cannot be converted into a removed membership"
        );
        store
            .revoke_invitation(owner.id, world.world_id, &invite.token)
            .await
            .unwrap();
        assert!(
            store
                .accept_invitation(&outsider, &invite.token)
                .await
                .is_err(),
            "a revoked link must not grant access"
        );
    }

    #[tokio::test]
    async fn character_creation_rolls_are_stored_and_ready_requires_them() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("roller@example.test", "Roller")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("creation"))
            .await
            .unwrap();
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        assert!(
            store
                .ready_to_begin(&installed.member, chat_turn.id, None)
                .await
                .is_err(),
            "a blank Adventurer must not skip the required rolls"
        );
        let hp = store
            .roll_hit_protection(&installed.member, chat_turn.id, None)
            .await
            .unwrap();
        assert!((1..=6).contains(&hp));
        assert_eq!(
            store
                .roll_hit_protection(&installed.member, chat_turn.id, None)
                .await
                .unwrap(),
            hp,
            "repeating a tool call must not create a player-selectable reroll"
        );
        let attributes = store
            .roll_attributes(&installed.member, chat_turn.id, None)
            .await
            .unwrap();
        assert!(
            [attributes.0, attributes.1, attributes.2]
                .iter()
                .all(|value| (3..=18).contains(value))
        );
        assert_eq!(
            store
                .roll_attributes(&installed.member, chat_turn.id, None)
                .await
                .unwrap(),
            attributes,
            "a second attribute call returns the same character sheet"
        );
        store
            .ready_to_begin(&installed.member, chat_turn.id, None)
            .await
            .unwrap();
        assert!(store.is_ready_to_begin(&installed.member).await.unwrap());
    }

    #[tokio::test]
    async fn installs_bread_thief_as_a_complete_playable_relationship_graph() {
        let TestWorld {
            db: _db,
            store,
            installed,
            scenario,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;

        assert!(installed.character_handle.starts_with("char"));
        assert_eq!(installed.character_handle.len(), 6);
        let (active_character, active_tool_id): (String, i64) = sqlx::query_as(
            "SELECT character.name, character.tool_id FROM player_character \
             JOIN character ON character.id = player_character.character_id \
             WHERE player_character.member_id = ?",
        )
        .bind(installed.member.member_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(active_character, format!("Adventurer{active_tool_id}"));
        let interaction_groups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM interaction_group WHERE world_id = ?")
                .bind(installed.world_id)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        let npc_agents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_agent \
             JOIN character ON character.id = npc_agent.character_id WHERE character.world_id = ?",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        let placed_items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_location \
             JOIN item ON item.id = item_location.item_id WHERE item.world_id = ?",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            interaction_groups, 1,
            "Bread Thief declares one starting group"
        );
        assert_eq!(npc_agents, 2, "Mara and Toma have distinct agent histories");
        assert_eq!(
            placed_items, 2,
            "the flour and cache can be found in the world"
        );
        let player_scene = store.player_scene(&installed.member).await.unwrap();
        assert_eq!(player_scene.character_name, active_character);
        assert_eq!(player_scene.location_name, "charcoal hut");
        assert!(player_scene.inventory.is_empty());
        assert_eq!(
            player_scene
                .items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["flour sack", "emergency cache"],
            "the player context must be derived from their actual location"
        );
        assert_eq!(
            player_scene
                .npcs
                .iter()
                .map(|npc| npc.name.as_str())
                .collect::<Vec<_>>(),
            ["Mara", "Toma"]
        );
        let gm_chat_id: i64 =
            sqlx::query_scalar("SELECT chat_id FROM interaction_group WHERE world_id = ?")
                .bind(installed.world_id)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        let gm_scene = store
            .gm_scene(installed.world_id, gm_chat_id)
            .await
            .unwrap();
        assert_eq!(gm_scene.location_name, player_scene.location_name);
        assert!(gm_scene.gm_notes.get("interior").is_some());
        assert!(
            gm_scene
                .interaction_group_gm_notes
                .get("grouping")
                .is_some(),
            "the group's own GM notes must be distinct from the location's"
        );
        let toma = gm_scene
            .characters
            .iter()
            .find(|character| character.name == "Toma")
            .unwrap();
        assert_eq!(
            toma.description,
            scenario
                .npcs
                .iter()
                .find(|npc| npc.name == "Toma")
                .unwrap()
                .description,
            "the GM sees Toma as described"
        );
        let sent = serde_json::to_string(&gm_scene).unwrap();
        assert!(
            !sent.contains("\"motive\"") && !sent.contains("\"ambition\""),
            "the GM adjudicates; each character's own agent plays its motive: {sent}"
        );
        assert!(toma.gm_notes.get("beliefs").is_some());
        assert_eq!(
            store.export_scenario(installed.world_id).await.unwrap(),
            scenario,
            "exported JSON must recreate the same scenario graph in a fresh world"
        );
    }

    #[tokio::test]
    async fn pending_actions_keep_the_validated_call_for_its_interaction_group_gm() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "player message")
            .await
            .unwrap();
        let args = r#"{"kind":"look","description":"look through the rear window"}"#;
        let requesting_tool_execution_id = record_tool_call_for_test(
            &store,
            store.agent_chat(installed.member.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "call-1",
            "attempt",
            args,
        )
        .await;
        let action = store
            .create_pending_action(
                &store.player_actor(&installed.member).await.unwrap(),
                chat_turn.id,
                requesting_tool_execution_id,
                "attempt",
                args,
            )
            .await
            .unwrap();
        assert_eq!(action.id, 1);
        // The saved action is the one the call's kind names.
        assert_eq!(action.tool, "look");
        assert_eq!(
            action.args,
            r#"{"description":"look through the rear window"}"#
        );
        assert_eq!(action.chat_turn_id, chat_turn.id);
        let interaction_group_gm: i64 = sqlx::query_scalar(
            "SELECT chat.agent_id FROM player_character \
             JOIN character_interaction_group ON character_interaction_group.character_id = player_character.character_id \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN chat ON chat.id = interaction_group.chat_id \
             WHERE player_character.member_id = ?",
        )
        .bind(installed.member.member_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(action.gm_agent_id, interaction_group_gm);

        let approving_tool_execution_id = record_tool_call_for_test(
            &store,
            store.chat(action.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "approve-1",
            "approve_action",
            "{}",
        )
        .await;
        let error = store
            .resolve_pending_action(
                installed.member.agent_id,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .expect_err("a player agent cannot resolve its own action");
        assert!(format!("{error:#}").contains("is not pending for group GM"));
        let resolved = store
            .resolve_pending_action(
                interaction_group_gm,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.id, action.id);
        assert!(matches!(resolved.outcome, ActionOutcome::Applied(_)));
        let recorded_result: String = sqlx::query_scalar(
            "SELECT json_extract(recorded_content.body, '$.content.value') \
             FROM action JOIN recorded_content ON recorded_content.id = action.result_content_id \
             WHERE action.chat_turn_id = ?",
        )
        .bind(chat_turn.id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(recorded_result, "approved");

        // A repeated resolve for the same action returns the recorded
        // outcome without re-inserting or re-executing anything (design.md:
        // "cannot be approved twice").
        let actions_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let resolved_again = store
            .resolve_pending_action(
                interaction_group_gm,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .unwrap();
        assert_eq!(resolved_again, resolved);
        let actions_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            actions_before, actions_after,
            "a repeated resolve must not insert a second action row"
        );

        let other_world = store.create_world("other").await.unwrap();
        let other_chat_turn = store
            .begin_chat_turn(other_world, "player message")
            .await
            .unwrap();
        let error = store
            .create_pending_action(
                &store.player_actor(&installed.member).await.unwrap(),
                other_chat_turn.id,
                requesting_tool_execution_id,
                "attempt",
                args,
            )
            .await
            .expect_err("an action cannot borrow a sequence from another world");
        assert!(format!("{error:#}").contains("is not in world"));
        let next_action_id: i64 =
            sqlx::query_scalar("SELECT next_action_id FROM world WHERE id = ?")
                .bind(installed.world_id)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(
            next_action_id, 1,
            "a rejected request consumes no action id"
        );
    }

    #[tokio::test]
    async fn an_approved_take_of_a_missing_item_is_a_recorded_failure_that_repeats_faithfully() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "taker@example.test", "Taker").await;
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "player message")
            .await
            .unwrap();
        let chat = store.agent_chat(installed.member.agent_id).await.unwrap();
        let requesting = record_tool_call_for_test(
            &store,
            chat,
            Some(chat_turn.id),
            "call-1",
            "take",
            r#"{"item":"moon cheese"}"#,
        )
        .await;
        let action = store
            .create_pending_action(
                &store.player_actor(&installed.member).await.unwrap(),
                chat_turn.id,
                requesting,
                "take",
                r#"{"item":"moon cheese"}"#,
            )
            .await
            .unwrap();
        let approving = record_tool_call_for_test(
            &store,
            store.chat(action.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "approve-1",
            "approve_action",
            "{}",
        )
        .await;

        let audience = Approval::default();
        let resolve = |decision: &'static str| {
            store.resolve_pending_action(
                action.gm_agent_id,
                installed.world_id,
                action.id,
                approving,
                decision,
                &audience,
            )
        };
        let first = resolve("approved").await.unwrap();
        assert!(
            matches!(&first.outcome, ActionOutcome::Failed(reason) if reason.contains("moon cheese")),
            "{first:?}"
        );
        assert_eq!(
            resolve("rejected: changed my mind").await.unwrap().outcome,
            first.outcome,
            "a later decision cannot rewrite the recorded failure"
        );
        assert_eq!(
            store
                .failed_action_reason(requesting)
                .await
                .unwrap()
                .as_deref(),
            Some("item `moon cheese` is not uniquely available at the acting character's location")
        );
        assert!(
            !store
                .has_pending_action(installed.world_id, action.id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn speech_naming_someone_no_longer_present_is_a_recorded_failure() {
        for (tool, args) in [("speak", r#"{"words":"Hi","private":true,"to":["Nobody"]}"#)] {
            let TestWorld {
                db: _db,
                store,
                installed,
                ..
            } = TestWorld::hut("store-test", "speaker@example.test", "Speaker").await;
            let chat_turn = store
                .begin_chat_turn(installed.world_id, "player message")
                .await
                .unwrap();
            let chat = store.agent_chat(installed.member.agent_id).await.unwrap();
            let requesting =
                record_tool_call_for_test(&store, chat, Some(chat_turn.id), "call-1", tool, args)
                    .await;
            let action = store
                .create_pending_action(
                    &store.player_actor(&installed.member).await.unwrap(),
                    chat_turn.id,
                    requesting,
                    tool,
                    args,
                )
                .await
                .unwrap();
            let approving = record_tool_call_for_test(
                &store,
                store.chat(action.gm_chat_id).await.unwrap(),
                Some(chat_turn.id),
                "approve-1",
                "approve_action",
                "{}",
            )
            .await;

            let resolved = store
                .resolve_pending_action(
                    action.gm_agent_id,
                    installed.world_id,
                    action.id,
                    approving,
                    "approved",
                    &Approval::default(),
                )
                .await
                .unwrap();

            assert!(
                matches!(&resolved.outcome, ActionOutcome::Failed(reason) if reason.contains("Nobody")),
                "{tool}: {resolved:?}"
            );
            let spoken: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM speech")
                .fetch_one(&store.pool)
                .await
                .unwrap();
            assert_eq!(spoken, 0, "{tool}: a failed utterance reaches nobody");
        }
    }

    #[tokio::test]
    async fn a_removed_members_character_cannot_submit_or_execute_actions() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("store-test", "owner@example.test", "Owner").await;
        let guest = store
            .find_or_create_user("guest@example.test", "Guest")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(owner.id, installed.world_id, None)
            .await
            .unwrap();
        let guest_member = store
            .accept_invitation(&guest, &invitation.token)
            .await
            .unwrap();
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "player message")
            .await
            .unwrap();
        let chat = store.agent_chat(guest_member.agent_id).await.unwrap();
        let args = r#"{"item":"flour sack"}"#;
        let call =
            record_tool_call_for_test(&store, chat, Some(chat_turn.id), "c1", "take", args).await;
        let actor = store.player_actor(&guest_member).await.unwrap();
        let pending = store
            .create_pending_action(&actor, chat_turn.id, call, "take", args)
            .await
            .unwrap();

        store
            .remove_member(owner.id, installed.world_id, guest.id)
            .await
            .unwrap();

        // Authority held from before the removal does not allow a new submission...
        let second_call =
            record_tool_call_for_test(&store, chat, Some(chat_turn.id), "c2", "take", args).await;
        store
            .create_pending_action(&actor, chat_turn.id, second_call, "take", args)
            .await
            .expect_err("a removed member's character cannot submit a new action");
        // ...or let an action submitted earlier take effect.
        let approving = record_tool_call_for_test(
            &store,
            store.chat(pending.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "a1",
            "approve_action",
            "{}",
        )
        .await;
        let resolved = store
            .resolve_pending_action(
                pending.gm_agent_id,
                installed.world_id,
                pending.id,
                approving,
                "approved",
                &Approval::default(),
            )
            .await
            .unwrap();
        assert!(
            matches!(resolved.outcome, ActionOutcome::Failed(_)),
            "{resolved:?}"
        );
        let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_character")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(held, 0, "the removed member's take must not move an item");
    }

    #[tokio::test]
    async fn approved_take_transfers_one_available_item_exactly_once() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "taker@example.test", "Taker").await;
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "player message")
            .await
            .unwrap();
        let requesting_tool_execution_id = record_tool_call_for_test(
            &store,
            store.agent_chat(installed.member.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "call-1",
            "take",
            r#"{"item":"flour sack"}"#,
        )
        .await;
        let action = store
            .create_pending_action(
                &store.player_actor(&installed.member).await.unwrap(),
                chat_turn.id,
                requesting_tool_execution_id,
                "take",
                r#"{"item":"flour sack"}"#,
            )
            .await
            .unwrap();
        let approving_tool_execution_id = record_tool_call_for_test(
            &store,
            store.chat(action.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "approve-1",
            "approve_action",
            "{}",
        )
        .await;
        store
            .resolve_pending_action(
                action.gm_agent_id,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .unwrap();
        let locations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_location JOIN item ON item.id = item_location.item_id \
             WHERE item.world_id = ? AND item.name = 'flour sack'",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        let holders: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.world_id = ? AND item.name = 'flour sack'",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(locations, 0);
        assert_eq!(holders, 1, "approval must transfer, not duplicate, flour");
        assert_eq!(
            store
                .player_scene(&installed.member)
                .await
                .unwrap()
                .inventory
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["flour sack"]
        );
        // A repeated resolve for the same action returns the recorded outcome
        // instead of erroring, and must not execute the transfer again
        // (design.md: "cannot be approved twice").
        let resolved_again = store
            .resolve_pending_action(
                action.gm_agent_id,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .expect("a repeated resolve must return the recorded outcome, not error");
        assert_eq!(resolved_again.id, action.id);
        assert!(matches!(resolved_again.outcome, ActionOutcome::Applied(_)));
        let holders_after_retry: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.world_id = ? AND item.name = 'flour sack'",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            holders_after_retry, 1,
            "a resolved action must not execute its transfer twice"
        );
    }

    /// design.md: "They cannot be approved twice" - a second resolve with a
    /// *different* outcome than the first (e.g. a GM calling approve_action
    /// then reject_action for the same action_id in one turn) is a real
    /// conflict, not a harmless retry. The store is the sole authority: it
    /// never re-executes the mutation and never reports the newly-requested
    /// outcome - it returns the original recorded decision verbatim, so the
    /// caller (the tool closure) can compare and reject the conflicting
    /// request itself rather than the store raising a generic error.
    #[tokio::test]
    async fn resolving_an_action_with_a_conflicting_outcome_returns_the_original_decision() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "taker@example.test", "Taker").await;
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "player message")
            .await
            .unwrap();
        let requesting_tool_execution_id = record_tool_call_for_test(
            &store,
            store.agent_chat(installed.member.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "call-1",
            "take",
            r#"{"item":"flour sack"}"#,
        )
        .await;
        let action = store
            .create_pending_action(
                &store.player_actor(&installed.member).await.unwrap(),
                chat_turn.id,
                requesting_tool_execution_id,
                "take",
                r#"{"item":"flour sack"}"#,
            )
            .await
            .unwrap();
        let approving_tool_execution_id = record_tool_call_for_test(
            &store,
            store.chat(action.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "approve-1",
            "approve_action",
            "{}",
        )
        .await;
        store
            .resolve_pending_action(
                action.gm_agent_id,
                installed.world_id,
                action.id,
                approving_tool_execution_id,
                "approved",
                &Approval::default(),
            )
            .await
            .unwrap();
        let reject_tool_execution_id = record_tool_call_for_test(
            &store,
            store.chat(action.gm_chat_id).await.unwrap(),
            Some(chat_turn.id),
            "reject-1",
            "reject_action",
            "{}",
        )
        .await;
        let resolved = store
            .resolve_pending_action(
                action.gm_agent_id,
                installed.world_id,
                action.id,
                reject_tool_execution_id,
                "rejected: changed my mind",
                &Approval::default(),
            )
            .await
            .expect("a conflicting resolve returns the original decision, it does not error");
        assert!(
            matches!(resolved.outcome, ActionOutcome::Applied(_)),
            "the store must report the original approval, not the newly-requested rejection"
        );
        let holders: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.world_id = ? AND item.name = 'flour sack'",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            holders, 1,
            "the original approval's transfer must remain committed, not undone or repeated by the conflicting resolve"
        );
    }

    #[tokio::test]
    async fn character_handles_are_unique_and_widen_only_after_two_digits_are_full() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("warden@example.test", "Warden")
            .await
            .unwrap();
        let scenario = test_scenario("handle allocation");
        let mut handles = std::collections::HashSet::new();
        for _ in 0..90 {
            let installed = store.install_scenario(&owner, &scenario).await.unwrap();
            assert_eq!(installed.character_handle.len(), 6);
            assert!(handles.insert(installed.character_handle));
        }
        let widened = store.install_scenario(&owner, &scenario).await.unwrap();
        assert_eq!(widened.character_handle.len(), 7);
    }

    #[tokio::test]
    async fn inference_identity_survives_execution_failure_and_restart() {
        let (store, db, agent, prompt_parts, request) = store_with_history().await;
        let agent_turn_id = store
            .start_agent_turn(None, store.agent_chat(agent).await.unwrap(), None, None)
            .await
            .unwrap();
        let id = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: None,
                agent_turn_id,
                prompt_parts: &prompt_parts,
                request: &request,
                model: "test-model",
            })
            .await
            .unwrap();
        let running = store.reconstruct_inference(id).await.unwrap();
        assert_eq!(running.outcome, RecordedOutcome::Running);
        assert_eq!(running.request, request);
        assert_eq!(running.prompt_evidence, None);
        assert_eq!(running.duration_ms, None);
        let reopened = Store::open(db.path()).await.unwrap();
        assert_eq!(
            reopened.reconstruct_inference(id).await.unwrap().outcome,
            RecordedOutcome::Running,
            "opening a database for inspection must not interrupt live work"
        );
        reopened.close_interrupted_turns().await.unwrap();
        let interrupted = reopened.reconstruct_inference(id).await.unwrap();
        assert_eq!(interrupted.request, request);
        assert_eq!(interrupted.duration_ms, None);
        assert_eq!(
            interrupted.outcome,
            RecordedOutcome::Error("Inference interrupted by process restart".into())
        );
        assert!(
            reopened
                .finish_inference(id, InferenceOutcome::Response(response()), 1)
                .await
                .is_err(),
            "late completion cannot rewrite a terminal record"
        );
    }

    /// design.md's Chat schema deliberately drops the old content-value
    /// uniqueness constraint: two independently produced events with equal
    /// text are still distinct events, not deduplicated rows. This replaces
    /// the old test asserting the opposite (text/reasoning interning), which
    /// was the pre-slice-B behavior this schema intentionally changed.
    #[tokio::test]
    async fn repeated_equal_text_stays_distinct_as_events() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        let response = response();
        let id = record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Response(response.clone()),
            "test-model",
            1,
        )
        .await
        .unwrap();
        let (output,): (i64,) = sqlx::query_as("SELECT output FROM inference WHERE id = ?")
            .bind(id)
            .fetch_one(&store.pool)
            .await
            .unwrap();

        // A second, independently produced event with the exact same text
        // and reasoning gets its own recorded_content row, not the inference
        // output's row.
        let assistant = Message::assistant(response.content.clone(), response.reasoning.clone());
        let message = store.append_message(agent, &assistant).await.unwrap();
        let (history,): (i64,) = sqlx::query_as("SELECT content FROM message WHERE id = ?")
            .bind(message)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_ne!(
            output, history,
            "an independently produced event with equal text/reasoning must be a distinct recorded_content row"
        );
        assert_eq!(
            store.recorded_content(output).await.unwrap().1,
            response.reasoning
        );
        assert_eq!(
            store.recorded_content(history).await.unwrap().1,
            response.reasoning
        );

        // A third event, again with the same text, also gets its own row -
        // repetition alone never collapses events onto one another.
        let MessageContent::Text(text) = &assistant.content else {
            panic!("text fixture required")
        };
        let narration = store
            .append_message(agent, &Message::text(Role::Narration, text.clone()))
            .await
            .unwrap();
        let (narration_content,): (i64,) =
            sqlx::query_as("SELECT content FROM message WHERE id = ?")
                .bind(narration)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_ne!(narration_content, output);
        assert_ne!(narration_content, history);

        assert_eq!(
            store.reconstruct_inference(id).await.unwrap().outcome,
            RecordedOutcome::Response(response)
        );
    }

    /// design.md's Inference records: "The same output reference supplies
    /// any assistant message, summary or narration delivery derived from
    /// that inference" - finish_chat_inference's own assistant-message row
    /// must reference the same recorded_content the inference's `output`
    /// column already points to, not a second, freshly-interned copy of the
    /// same reply.
    #[tokio::test]
    async fn a_settled_reply_shares_its_content_row_with_the_inference_output() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test world").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        let agent_turn = store
            .start_agent_turn(None, store.agent_chat(agent).await.unwrap(), None, None)
            .await
            .unwrap();
        let inference_id = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: None,
                agent_turn_id: agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "hello")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_chat_inference(
                inference_id,
                agent,
                InferenceOutcome::Response(Response {
                    content: Content::Text("a distinctive settled reply".into()),
                    ..response()
                }),
                1,
                CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: usize::MAX,
                    sampling: &Sampling::default(),
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let output: i64 = sqlx::query_scalar("SELECT output FROM inference WHERE id = ?")
            .bind(inference_id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let message_content: i64 =
            sqlx::query_scalar("SELECT content FROM message WHERE source_inference_id = ?")
                .bind(inference_id)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(
            output, message_content,
            "the settled reply's own message must reference the same recorded_content \
             row as inference.output, not a second copy"
        );
        // Two independent equal outputs must still get distinct rows
        // (design.md's Chat schema: "No uniqueness constraint on body") -
        // sharing must be an explicit reference, not accidental interning.
        let other_agent_turn = store
            .start_agent_turn(None, store.agent_chat(agent).await.unwrap(), None, None)
            .await
            .unwrap();
        let other_inference_id = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: None,
                agent_turn_id: other_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "hello again")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_chat_inference(
                other_inference_id,
                agent,
                InferenceOutcome::Response(Response {
                    content: Content::Text("a distinctive settled reply".into()),
                    ..response()
                }),
                1,
                CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: usize::MAX,
                    sampling: &Sampling::default(),
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let other_output: i64 = sqlx::query_scalar("SELECT output FROM inference WHERE id = ?")
            .bind(other_inference_id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_ne!(
            output, other_output,
            "an independently produced equal-text reply must still get its own content row"
        );
    }

    /// design.md's Chat schema: "every recipient references that same
    /// selection" - GM narration delivered to several present characters
    /// shares one original payload rather than a fresh copy per recipient.
    #[tokio::test]
    async fn narration_delivered_to_several_recipients_shares_one_content_row() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("narration sharing"))
            .await
            .unwrap();
        let second = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        let location_id = store.player_location_id(&installed.member).await.unwrap();
        assert_eq!(
            store.player_location_id(&second).await.unwrap(),
            location_id,
            "both characters must start at the same location for this test"
        );
        // Narration recipients are connected PCs (design.md's Membership and
        // presence); both characters must be online to receive it.
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        store
            .mark_character_present(second.character_id)
            .await
            .unwrap();

        let inference_id = record_inference(
            &store,
            installed.member.agent_id,
            &[],
            &Request {
                messages: vec![],
                tools: vec![],
                sampling: Sampling::default(),
            },
            InferenceOutcome::Response(response()),
            "test-model",
            1,
        )
        .await
        .unwrap();

        // One text for the whole interaction group, one only for the first character.
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "test narration")
            .await
            .unwrap();
        store
            .append_interaction_group_narration(
                installed.world_id,
                &Narration {
                    interaction_group_id: store
                        .character_interaction_group_id(installed.member.character_id)
                        .await
                        .unwrap(),
                    inference_id,
                    chat_turn_id: chat_turn.id,
                    actor: None,
                    audience: store
                        .interaction_group_character_ids(
                            store
                                .character_interaction_group_id(installed.member.character_id)
                                .await
                                .unwrap(),
                        )
                        .await
                        .unwrap(),
                    opens_scene: false,
                    players_share: false,
                    texts: vec![
                        NarrationText {
                            text: "A shadow crosses the doorway.".to_string(),
                            only: None,
                            except: vec![],
                        },
                        NarrationText {
                            text: "It is your own shadow.".to_string(),
                            only: Some(vec![installed.member.character_id]),
                            except: vec![],
                        },
                    ],
                },
            )
            .await
            .unwrap();

        let delivered: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT agent_history.agent_id, message.content FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             JOIN agent_history ON agent_history.chat_id = history_entry.chat_id \
             WHERE agent_history.agent_id IN (?, ?) AND message.role = ? \
             ORDER BY message.id",
        )
        .bind(installed.member.agent_id)
        .bind(second.agent_id)
        .bind(serde_json::to_string(&Role::Narration).unwrap())
        .fetch_all(&store.pool)
        .await
        .unwrap();
        let first = installed.member.agent_id;
        assert_eq!(
            delivered
                .iter()
                .map(|(agent, _)| *agent)
                .collect::<Vec<_>>(),
            [first, second.agent_id, first],
            "the group text reaches both characters; the private one only the first"
        );
        assert_eq!(
            delivered[0].1, delivered[1].1,
            "every recipient of a text must reference the same content row, not a copy"
        );
        assert_ne!(delivered[0].1, delivered[2].1);
    }

    #[tokio::test]
    async fn reconstructs_history_prompt_parts_without_copying_messages() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        let first = record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Response(response()),
            "test-model",
            14,
        )
        .await
        .expect("record should persist");
        let second = record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Response(response()),
            "test-model",
            15,
        )
        .await
        .expect("repeat record should persist");

        let recorded = store
            .reconstruct_inference(first)
            .await
            .expect("recorded request should reconstruct");
        assert_eq!(recorded.request, request);
        assert_eq!(recorded.outcome, RecordedOutcome::Response(response()));
        assert_eq!(store.inference_count().await.unwrap(), 2);
        assert_ne!(first, second);
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(messages, 2);
    }

    #[test]
    fn inference_hash_preserves_legacy_input_shape_and_ignores_provenance() {
        let mut request = Request {
            messages: vec![Message::text(Role::User, "Look.")],
            tools: vec![],
            sampling: Sampling::default(),
        };
        let legacy = br#"{"messages":[{"role":"User","content":{"type":"Text","value":"Look."},"reasoning":""}],"tools":[],"sampling":{"temperature":0.0,"top_p":null,"top_k":null,"min_p":null,"presence_penalty":null,"enable_thinking":false}}"#;
        let expected = blake3::hash(legacy).to_hex().to_string();
        assert_eq!(inference_input_hash(&request).unwrap(), expected);
        request.messages[0].origin = MessageOrigin::Instruction;
        assert_eq!(inference_input_hash(&request).unwrap(), expected);
    }

    #[tokio::test]
    async fn reconstruction_rejects_corrupt_or_invalid_references() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        let id = record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Response(response()),
            "test-model",
            14,
        )
        .await
        .expect("record should persist");
        let text = match &prompt_parts[0] {
            PromptPart::Text { text, .. } => text,
            _ => unreachable!(),
        };
        // Prompt rows are written once and never updated. Rewriting one is
        // therefore corruption, and `input_hash` over the whole reassembled
        // request is what catches it.
        sqlx::query("UPDATE text SET content = 'corrupt' WHERE id = ?")
            .bind(text)
            .execute(&store.pool)
            .await
            .unwrap();
        assert!(
            format!("{:#}", store.reconstruct_inference(id).await.unwrap_err())
                .contains("does not match")
        );

        sqlx::query("UPDATE text SET content = ? WHERE id = ?")
            .bind("You are a careful guide.")
            .bind(text)
            .execute(&store.pool)
            .await
            .unwrap();
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        sqlx::query(
            "DELETE FROM message WHERE id = (SELECT id FROM history_entry WHERE chat_id = ? AND position = 1)",
        )
        .bind(chat_id)
        .execute(&store.pool)
        .await
        .unwrap();
        assert!(
            format!("{:#}", store.reconstruct_inference(id).await.unwrap_err())
                .contains("missing rows")
        );

        // A corrupted recorded_content row (unparseable body) must be named
        // by its own id, not a generic decode failure.
        let content_id: i64 = sqlx::query_scalar("SELECT output FROM inference WHERE id = ?")
            .bind(id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE recorded_content SET body = 'not json' WHERE id = ?")
            .bind(content_id)
            .execute(&store.pool)
            .await
            .unwrap();
        let error = format!(
            "{:#}",
            store.recorded_content(content_id).await.unwrap_err()
        );
        assert!(
            error.contains(&content_id.to_string()),
            "corruption error must name the failing content id: {error}"
        );
    }

    #[tokio::test]
    async fn reconstruction_rejects_cross_agent_references_and_preserves_failures() {
        let (store, _db, agent, mut prompt_parts, request) = store_with_history().await;
        let world: i64 = sqlx::query_scalar("SELECT world_id FROM agent WHERE id = ?")
            .bind(agent)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let other = store.create_agent(world).await.unwrap();
        let other_chat = store.agent_chat(other).await.unwrap().chat_id();
        let own_chat = store.agent_chat(agent).await.unwrap().chat_id();
        if let PromptPart::Messages { messages } = &mut prompt_parts[1] {
            messages.chat_id = other_chat;
        }
        let id = record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Error("backend disconnected".to_string()),
            "test-model",
            14,
        )
        .await
        .expect("failed inference should persist");
        assert!(
            format!("{:#}", store.reconstruct_inference(id).await.unwrap_err())
                .contains("references messages from chat")
        );

        if let PromptPart::Messages { messages } = &mut prompt_parts[1] {
            messages.chat_id = own_chat;
        }
        sqlx::query("UPDATE inference SET prompt_parts = ? WHERE id = ?")
            .bind(serde_json::to_string(&prompt_parts).unwrap())
            .bind(id)
            .execute(&store.pool)
            .await
            .unwrap();
        let recorded = store.reconstruct_inference(id).await.unwrap();
        assert_eq!(
            recorded.outcome,
            RecordedOutcome::Error("backend disconnected".to_string())
        );
    }

    /// Every `PromptPart::Messages` range must be of the agent's own chat or one it continues -
    /// a merge's prompt parts can carry several. This proves it checks every one, not only the first.
    #[tokio::test]
    async fn request_for_prompt_parts_rejects_a_foreign_chat_among_several_message_ranges() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        record_inference(
            &store,
            agent,
            &prompt_parts,
            &request,
            InferenceOutcome::Response(response()),
            "test-model",
            14,
        )
        .await
        .unwrap();
        let world: i64 = sqlx::query_scalar("SELECT world_id FROM agent WHERE id = ?")
            .bind(agent)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let other = store.create_agent(world).await.unwrap();
        let other_chat = store.agent_chat(other).await.unwrap().chat_id();
        let PromptPart::Messages {
            messages: own_range,
        } = prompt_parts[1].clone()
        else {
            panic!("expected a message range segment");
        };
        let prompt_parts = vec![
            PromptPart::Messages {
                messages: own_range,
            },
            PromptPart::Messages {
                messages: PositionRange {
                    chat_id: other_chat,
                    first_position: 0,
                    last_position: 0,
                },
            },
        ];
        let error = store
            .request_for_prompt_parts(agent, &prompt_parts, Sampling::default())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("chat {other_chat}")),
            "the second, foreign range must be caught even though the first is agent's own: {error:#}"
        );
        // The valid range alone must still succeed, confirming the rejection
        // above is really about the foreign chat, not something else in
        // the prompt parts.
        store
            .request_for_prompt_parts(
                agent,
                &[PromptPart::Messages {
                    messages: own_range,
                }],
                Sampling::default(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn latest_summary_replaces_only_the_history_it_covers() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        let summary = complete_summary(
            &store,
            agent,
            &prompt_parts,
            &request,
            "The floorboards hide a locked chest.",
            0,
        )
        .await
        .unwrap();
        // A fresh event follows the summary, as one always does in production.
        store
            .append_message(agent, &Message::text(Role::User, "And the walls?"))
            .await
            .unwrap();
        let history = store
            .live_prompt_parts(store.agent_chat(agent).await.unwrap())
            .await
            .unwrap();
        // The summary covers only position 0 ("What is beneath the
        // floorboards?"), so the live range spans from the still-uncovered
        // assistant reply (position 1) through the newest message - even
        // though the summary's own activation entry sits at a later position
        // in the unified index (it was recorded after position 1).
        assert!(matches!(
            history.as_slice(),
            [
                PromptPart::Summary { summary: stored },
                PromptPart::Messages { messages: PositionRange { first_position: 1, .. } },
            ] if *stored == summary
        ));
        let prompt = store
            .store_prompt_text("You are a careful guide.")
            .await
            .unwrap();
        let mut prompt_parts = vec![PromptPart::Text {
            text: prompt,
            role: Role::System,
        }];
        prompt_parts.extend(history);
        let assembled = store
            .request_for_prompt_parts(
                agent,
                &prompt_parts,
                Sampling {
                    temperature: 0.7,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // The summary is a user turn after the one system message, so the
        // conversation has a user turn even when only the agent's own messages
        // were kept after it.
        assert!(matches!(assembled.messages.as_slice(), [
            Message { role: Role::System, content: MessageContent::Text(system), .. },
            Message { role: Role::User, content: MessageContent::Text(summary), .. },
            Message { role: Role::Assistant, .. },
            Message { role: Role::User, .. },
        ] if system == "You are a careful guide."
            && summary.contains("The floorboards hide a locked chest.")));
    }

    #[tokio::test]
    async fn deferred_compaction_links_its_summary_to_the_triggering_chat_turn() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test world").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        for turn in 0..3 {
            store
                .append_message(agent, &Message::text(Role::User, format!("q{turn}")))
                .await
                .unwrap();
            store
                .append_message(
                    agent,
                    &Message::assistant(Content::Text(format!("a{turn}")), String::new()),
                )
                .await
                .unwrap();
        }
        // The reply that crossed the threshold served this chat turn.
        let trigger = store
            .begin_chat_turn(world, "player message")
            .await
            .unwrap();
        let reply_agent_turn = store
            .start_agent_turn(
                Some(trigger.id),
                store.agent_chat(agent).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let reply_inference = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: Some(trigger.id),
                agent_turn_id: reply_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "q2")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_chat_inference(
                reply_inference,
                agent,
                InferenceOutcome::Response(Response {
                    content: Content::Text("final".into()),
                    ..response()
                }),
                1,
                CompactionPolicy {
                    chat_turn_id: Some(trigger.id),
                    compact_before_next_input_tokens: 1,
                    sampling: &Sampling::default(),
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let job = store
            .pending_compaction(agent)
            .await
            .unwrap()
            .expect("the over-threshold reply queued compaction");
        assert_eq!(
            job.chat_turn_id,
            Some(trigger.id),
            "the queued job records the sequence whose reply triggered it"
        );

        // Resolve the job through a real compaction inference that carries the
        // job's chat turn, as compaction::run does. Deferred compaction's
        // agent turn has no parent tool call; it records its triggering
        // inference as cause_inference_id instead (design.md).
        let compaction_agent_turn = store
            .start_agent_turn(
                job.chat_turn_id,
                store.agent_chat(agent).await.unwrap(),
                None,
                Some(reply_inference),
            )
            .await
            .unwrap();
        let summary_inference = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: job.chat_turn_id,
                agent_turn_id: compaction_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "summarise")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        store
            .finish_summary_inference(
                summary_inference,
                &job,
                InferenceOutcome::Response(Response {
                    content: Content::Text("Earlier: q0..q2.".into()),
                    ..response()
                }),
                1,
                Some(&[PositionRange {
                    chat_id,
                    first_position: 0,
                    last_position: job.position,
                }]),
                ("threshold", 2),
            )
            .await
            .unwrap();

        assert_eq!(
            store.chat_turn_inference_ids(trigger.id).await.unwrap(),
            vec![reply_inference, summary_inference],
            "the sequence owns both the reply and the compaction it triggered"
        );
        assert_eq!(
            store
                .latest_summary_for_chat(chat_id)
                .await
                .unwrap()
                .unwrap()
                .inference_id,
            summary_inference
        );
    }

    /// An interaction group's GM chat compacts like any other chat. Drives two real over-
    /// threshold replies on the same interaction group chat and confirms: the job is
    /// visible to both `pending_compaction_for_chat` and the unfiltered
    /// `pending_compactions()`; a second over-threshold reply while the first
    /// job is still pending does not collide (`ON CONFLICT DO NOTHING`); and
    /// resolving the job through `compaction::run`'s real shape (an
    /// agent turn started with the chat explicit) settles cleanly.
    #[tokio::test]
    async fn a_interaction_group_gms_chat_compacts_like_any_other_chat() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("warden@example.test", "Warden")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("world gm compaction"))
            .await
            .unwrap();
        let interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let gm_history = store
            .interaction_group_chat(interaction_group_id)
            .await
            .unwrap();

        assert_eq!(
            store.agent_chat(gm_history.agent_id()).await.unwrap(),
            gm_history,
            "a GM agent's chat is its agent_history, as for every agent"
        );
        assert!(
            store
                .pending_compaction_for_chat(gm_history.chat_id())
                .await
                .unwrap()
                .is_none(),
            "no compaction is pending before any over-threshold reply"
        );

        let trigger = store
            .begin_chat_turn(installed.world_id, "gm turn")
            .await
            .unwrap();
        let reply_agent_turn = store
            .start_agent_turn(
                Some(trigger.id),
                store.chat(gm_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let reply_inference = store
            .start_inference(InferenceInput {
                agent_id: gm_history.agent_id(),
                chat_turn_id: Some(trigger.id),
                agent_turn_id: reply_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "narrate")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_chat_inference(
                reply_inference,
                gm_history.agent_id(),
                InferenceOutcome::Response(Response {
                    content: Content::Text("A shadow crosses the doorway.".into()),
                    ..response()
                }),
                1,
                CompactionPolicy {
                    chat_turn_id: Some(trigger.id),
                    compact_before_next_input_tokens: 1,
                    sampling: &Sampling::default(),
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();

        let job = store
            .pending_compaction_for_chat(gm_history.chat_id())
            .await
            .unwrap()
            .expect("the over-threshold GM reply queued compaction on its own chat");
        assert_eq!(
            job.chat,
            store
                .interaction_group_chat(interaction_group_id)
                .await
                .unwrap()
        );
        assert!(
            store
                .pending_compactions()
                .await
                .unwrap()
                .iter()
                .any(|job| job.chat.chat_id() == gm_history.chat_id()),
            "the unfiltered listing (used at startup recovery) must also see a GM chat's job"
        );

        // A second over-threshold reply on the same chat while the first
        // job is still pending must not collide (finish_chat_inference's own
        // INSERT has ON CONFLICT(chat_id) DO NOTHING, matching
        // enqueue_capacity_compaction's sibling).
        let second_agent_turn = store
            .start_agent_turn(
                Some(trigger.id),
                store.chat(gm_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let second_inference = store
            .start_inference(InferenceInput {
                agent_id: gm_history.agent_id(),
                chat_turn_id: Some(trigger.id),
                agent_turn_id: second_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "narrate more")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_chat_inference(
                second_inference,
                gm_history.agent_id(),
                InferenceOutcome::Response(Response {
                    content: Content::Text("The floorboards creak.".into()),
                    ..response()
                }),
                1,
                CompactionPolicy {
                    chat_turn_id: Some(trigger.id),
                    compact_before_next_input_tokens: 1,
                    sampling: &Sampling::default(),
                    model: "test-model",
                    ending_tools: &[],
                },
            )
            .await
            .expect("a second over-threshold reply must not collide with the still-pending job");
        assert_eq!(
            store
                .pending_compaction_for_chat(gm_history.chat_id())
                .await
                .unwrap()
                .unwrap()
                .position,
            job.position,
            "the first job's row must stand unchanged, not be silently replaced"
        );

        // Resolve the job exactly as compaction::run does: an explicit chat on agent turn
        // start.
        let compaction_agent_turn = store
            .start_agent_turn(job.chat_turn_id, job.chat, None, Some(reply_inference))
            .await
            .unwrap();
        let summary_inference = store
            .start_inference(InferenceInput {
                agent_id: job.chat.agent_id(),
                chat_turn_id: job.chat_turn_id,
                agent_turn_id: compaction_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "summarise")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        store
            .finish_summary_inference(
                summary_inference,
                &job,
                InferenceOutcome::Response(Response {
                    content: Content::Text("Earlier: the doorway and floorboards.".into()),
                    ..response()
                }),
                1,
                Some(&[PositionRange {
                    chat_id: job.chat.chat_id(),
                    first_position: 0,
                    last_position: job.position,
                }]),
                ("threshold", 2),
            )
            .await
            .unwrap();

        assert!(
            store
                .pending_compaction_for_chat(gm_history.chat_id())
                .await
                .unwrap()
                .is_none(),
            "resolving the job must clear it"
        );
        assert_eq!(
            store
                .latest_summary_for_chat(gm_history.chat_id())
                .await
                .unwrap()
                .unwrap()
                .inference_id,
            summary_inference
        );
    }

    /// After a merge, the merged chat's sources each carry their own
    /// independent summary over their own disjoint range. `live_prompt_parts`
    /// must surface both - not just the single newest one across the whole
    /// traversal - or the model silently loses one parent's compaction and
    /// pays full raw-message cost for it (plans/developer-inspection.md's
    /// D5 "longest-disjoint-summary selector").
    #[tokio::test]
    async fn live_prompt_parts_after_a_merge_carries_each_parent_chats_own_summary() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("warden@example.test", "Warden")
            .await
            .unwrap();
        let installed = store
            .install_scenario(&owner, &test_scenario("merge live segments"))
            .await
            .unwrap();
        let starting_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let location_id: i64 =
            sqlx::query_scalar("SELECT location_id FROM interaction_group WHERE id = ?")
                .bind(starting_interaction_group_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();

        // Two independent interaction group chats, each with one settled message and
        // its own summary covering it - mirroring what a real compaction
        // would leave behind on each side before they ever merge.
        async fn seed_chat(
            store: &Store,
            world_id: i64,
            chat_id: i64,
            text: &str,
            summary_text: &str,
        ) {
            let agent_id = store.chat(chat_id).await.unwrap().agent_id();
            let trigger = store.begin_chat_turn(world_id, "seed").await.unwrap();
            let agent_turn = store
                .start_agent_turn(
                    Some(trigger.id),
                    store.chat(chat_id).await.unwrap(),
                    None,
                    None,
                )
                .await
                .unwrap();
            let inference = store
                .start_inference(InferenceInput {
                    agent_id,
                    chat_turn_id: Some(trigger.id),
                    agent_turn_id: agent_turn,
                    prompt_parts: &[],
                    request: &Request {
                        messages: vec![Message::text(Role::User, "narrate")],
                        tools: Vec::new(),
                        sampling: Sampling::default(),
                    },
                    model: "test-model",
                })
                .await
                .unwrap();
            store
                .finish_chat_inference(
                    inference,
                    agent_id,
                    InferenceOutcome::Response(Response {
                        content: Content::Text(text.to_string()),
                        ..response()
                    }),
                    1,
                    CompactionPolicy {
                        chat_turn_id: Some(trigger.id),
                        compact_before_next_input_tokens: 1,
                        sampling: &Sampling::default(),
                        model: "test-model",
                        ending_tools: &[],
                    },
                )
                .await
                .unwrap();
            let job = store
                .pending_compaction_for_chat(chat_id)
                .await
                .unwrap()
                .expect("the settled reply must have queued compaction on its own chat");
            let summary_agent_turn = store
                .start_agent_turn(job.chat_turn_id, job.chat, None, Some(inference))
                .await
                .unwrap();
            let summary_inference = store
                .start_inference(InferenceInput {
                    agent_id,
                    chat_turn_id: Some(trigger.id),
                    agent_turn_id: summary_agent_turn,
                    prompt_parts: &[],
                    request: &Request {
                        messages: vec![Message::text(Role::User, "summarise")],
                        tools: Vec::new(),
                        sampling: Sampling::default(),
                    },
                    model: "test-model",
                })
                .await
                .unwrap();
            store
                .finish_summary_inference(
                    summary_inference,
                    &job,
                    InferenceOutcome::Response(Response {
                        content: Content::Text(summary_text.to_string()),
                        ..response()
                    }),
                    1,
                    Some(&[PositionRange {
                        chat_id,
                        first_position: 0,
                        last_position: job.position,
                    }]),
                    ("threshold", 2),
                )
                .await
                .unwrap();
        }

        let mut left_setup = store.pool().begin().await.unwrap();
        let (_left_interaction_group_id, left_chat_id) = Store::spawn_interaction_group_chat(
            &mut left_setup,
            installed.world_id,
            location_id,
            "left",
            &[],
        )
        .await
        .unwrap();
        left_setup.commit().await.unwrap();
        let mut right_setup = store.pool().begin().await.unwrap();
        let (_right_interaction_group_id, right_chat_id) = Store::spawn_interaction_group_chat(
            &mut right_setup,
            installed.world_id,
            location_id,
            "right",
            &[],
        )
        .await
        .unwrap();
        right_setup.commit().await.unwrap();

        seed_chat(
            &store,
            installed.world_id,
            left_chat_id,
            "The left group settles in.",
            "Earlier, the left group arrived.",
        )
        .await;
        seed_chat(
            &store,
            installed.world_id,
            right_chat_id,
            "The right group settles in.",
            "Earlier, the right group arrived.",
        )
        .await;

        let mut transaction = store.pool().begin().await.unwrap();
        let left_through: i64 =
            sqlx::query_scalar("SELECT next_position - 1 FROM chat WHERE id = ?")
                .bind(left_chat_id)
                .fetch_one(&mut *transaction)
                .await
                .unwrap();
        let right_through: i64 =
            sqlx::query_scalar("SELECT next_position - 1 FROM chat WHERE id = ?")
                .bind(right_chat_id)
                .fetch_one(&mut *transaction)
                .await
                .unwrap();
        let (merged_interaction_group_id, _merged_chat_id) = Store::spawn_interaction_group_chat(
            &mut transaction,
            installed.world_id,
            location_id,
            "merged",
            &[(left_chat_id, left_through), (right_chat_id, right_through)],
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();

        let prompt_parts = store
            .live_prompt_parts(
                store
                    .interaction_group_chat(merged_interaction_group_id)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        let summary_count = prompt_parts
            .iter()
            .filter(|prompt_part| matches!(prompt_part, PromptPart::Summary { .. }))
            .count();
        assert_eq!(
            summary_count, 2,
            "both parent chats' independent summaries must survive the merge, not just the newest one: {prompt_parts:?}"
        );
        let message_prompt_parts: Vec<&PositionRange> = prompt_parts
            .iter()
            .filter_map(|prompt_part| match prompt_part {
                PromptPart::Messages { messages } => Some(messages),
                _ => None,
            })
            .collect();
        assert!(
            message_prompt_parts.is_empty(),
            "every message on both chats is already covered by its own chat's summary: {prompt_parts:?}"
        );
    }

    /// After a split, each resulting interaction group has a new GM agent whose one chat continues the
    /// closed source chat from its exact cut (an interaction group's chats form its history, one per GM
    /// agent), while the source GM's chat is closed: no current interaction group, no parents.
    #[tokio::test]
    async fn chat_graph_shows_a_split_as_a_closed_source_and_two_new_gms() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let gm_history = store
            .interaction_group_chat(original_interaction_group_id)
            .await
            .unwrap();
        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();

        let trigger = store
            .begin_chat_turn(installed.world_id, "split")
            .await
            .unwrap();
        let agent_turn = store
            .start_agent_turn(
                Some(trigger.id),
                store.chat(gm_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let inference = store
            .start_inference(InferenceInput {
                agent_id: gm_history.agent_id(),
                chat_turn_id: Some(trigger.id),
                agent_turn_id: agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "split")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        let executions = store.create_tool_executions(inference, 1).await.unwrap();
        let changes = store
            .resolve_membership_changes(
                inference,
                vec![(
                    "split-1".to_string(),
                    executions[0],
                    tools::MembershipChange {
                        interaction_group_id: original_interaction_group_id,
                        target_interaction_group_id: None,
                        split: tools::SplitInteractionGroup {
                            character_ids: vec![toma_id],
                            current_name: "player side".into(),
                            target_name: "Toma side".into(),
                            continue_with_character_id: Some(installed.member.character_id),
                        },
                    },
                )],
            )
            .await
            .unwrap();

        store
            .apply_membership_for_test(changes, installed.world_id)
            .await
            .unwrap();

        // The new chats continue the source through the split's own result, so they never
        // inherit a call without its answer.
        let source_through_position: i64 =
            sqlx::query_scalar("SELECT next_position - 1 FROM chat WHERE id = ?")
                .bind(gm_history.chat_id())
                .fetch_one(&store.pool())
                .await
                .unwrap();
        let answered: Option<i64> = sqlx::query_scalar(
            "SELECT message.source_tool_execution_id FROM message \
             JOIN history_entry ON history_entry.id = message.id \
             WHERE history_entry.chat_id = ? AND history_entry.position = ?",
        )
        .bind(gm_history.chat_id())
        .bind(source_through_position)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(answered, Some(executions[0]));

        let graph = store
            .chat_graph_window(
                owner.id,
                installed.world_id,
                crate::inspection::ChatGraphWindowRequest::Latest,
                50,
            )
            .await
            .unwrap();
        let chat = |chat_id: i64| {
            graph
                .chats
                .iter()
                .find(|chat| chat.chat_id == chat_id)
                .unwrap_or_else(|| panic!("chat {chat_id} is in the graph: {graph:?}"))
        };
        let continues = |chat_id: i64, source_chat_id: i64| {
            graph
                .edges
                .iter()
                .any(|edge| edge.chat_id == chat_id && edge.source_chat_id == source_chat_id)
        };
        let source = chat(gm_history.chat_id());
        assert!(
            !source.current
                && graph
                    .edges
                    .iter()
                    .all(|edge| edge.chat_id != source.chat_id),
            "the closed source chat continues nothing and is no group's current chat: {source:?}"
        );

        for character_id in [installed.member.character_id, toma_id] {
            let interaction_group_id = store
                .character_interaction_group_id(character_id)
                .await
                .unwrap();
            let gm = store
                .interaction_group_chat(interaction_group_id)
                .await
                .unwrap();
            assert_ne!(
                gm.agent_id(),
                gm_history.agent_id(),
                "an group whose characters changed has a new GM agent"
            );
            let new_chat = chat(gm.chat_id());
            assert!(
                continues(gm.chat_id(), gm_history.chat_id()),
                "each resulting chat has an edge from the source"
            );
            let cut: i64 = sqlx::query_scalar(
                "SELECT through_position FROM chat_source WHERE chat_id = ? AND source_chat_id = ?",
            )
            .bind(gm.chat_id())
            .bind(gm_history.chat_id())
            .fetch_one(&store.pool())
            .await
            .unwrap();
            assert_eq!(
                cut, source_through_position,
                "each resulting chat continues the exact source cut"
            );
            assert!(
                new_chat.current && new_chat.interaction_group_id == interaction_group_id,
                "the new chat is its group's current chat: {new_chat:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_summary_without_a_role_prompt_is_the_leading_user_turn() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        complete_summary(&store, agent, &prompt_parts, &request, "Earlier events.", 0)
            .await
            .unwrap();
        // A fresh event follows the summary, as one always does in production.
        store
            .append_message(agent, &Message::text(Role::User, "And then?"))
            .await
            .unwrap();
        let request = store
            .request_for_prompt_parts(
                agent,
                &store
                    .live_prompt_parts(store.agent_chat(agent).await.unwrap())
                    .await
                    .unwrap(),
                Sampling {
                    temperature: 0.7,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // The marked summary is the first message, a user turn, and nothing
        // in the request is a system message.
        assert!(matches!(
            &request.messages[0],
            Message { role: Role::User, content: MessageContent::Text(text), .. }
                if text.contains("Earlier events.")
        ));
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.role != Role::System)
        );
    }

    #[tokio::test]
    async fn summary_prompt_parts_reconstructs_and_rejects_cross_agent_summary() {
        let (store, _db, agent, prompt_parts, request) = store_with_history().await;
        let summary =
            complete_summary(&store, agent, &prompt_parts, &request, "Earlier events.", 0)
                .await
                .unwrap();
        let new_message = store
            .append_message(agent, &Message::text(Role::User, "And then?"))
            .await
            .unwrap();
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        let new_position: i64 =
            sqlx::query_scalar("SELECT position FROM history_entry WHERE id = ?")
                .bind(new_message)
                .fetch_one(&store.pool)
                .await
                .unwrap();
        let prompt_parts = vec![
            PromptPart::Summary { summary },
            PromptPart::Messages {
                messages: PositionRange {
                    chat_id,
                    first_position: new_position,
                    last_position: new_position,
                },
            },
        ];
        let summary_request = store
            .request_for_prompt_parts(
                agent,
                &prompt_parts,
                Sampling {
                    temperature: 0.7,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let recorded = record_inference(
            &store,
            agent,
            &prompt_parts,
            &summary_request,
            InferenceOutcome::Response(response()),
            "test-model",
            14,
        )
        .await
        .unwrap();
        assert_eq!(
            store.reconstruct_inference(recorded).await.unwrap().request,
            summary_request
        );

        let world: i64 = sqlx::query_scalar("SELECT world_id FROM agent WHERE id = ?")
            .bind(agent)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let other = store.create_agent(world).await.unwrap();
        // Reference only the other agent's summary, so the rejection is about the summary
        // and not about the message range that also belongs to `agent`.
        let summary_only_prompt_parts = vec![PromptPart::Summary { summary }];
        let error = store
            .request_for_prompt_parts(
                other,
                &summary_only_prompt_parts,
                Sampling {
                    temperature: 0.7,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("references summary"));

        let (summary_entry_id, summary_position): (i64, i64) = sqlx::query_as(
            "SELECT id, position FROM history_entry WHERE chat_id = ? AND kind = 'summary'",
        )
        .bind(chat_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        let summary_entry = history::HistoryEntry {
            id: summary_entry_id,
            chat_id,
            position: summary_position,
            kind: EntryKind::Summary,
        };
        // A missing JSON field is SQL NULL, not an empty conversation summary.
        sqlx::query(
            "UPDATE recorded_content SET body = json_remove(body, '$.content.value') \
             WHERE id = (SELECT inference.output FROM summary JOIN inference \
                         ON inference.id = summary.inference_id WHERE summary.id = ?)",
        )
        .bind(summary)
        .execute(&store.pool)
        .await
        .unwrap();
        let latest_error = store.latest_summary_for_chat(chat_id).await.unwrap_err();
        assert!(format!("{latest_error:#}").contains("has no text content"));
        let request_error = store
            .request_for_prompt_parts(agent, &summary_only_prompt_parts, Sampling::default())
            .await
            .unwrap_err();
        assert!(format!("{request_error:#}").contains("has no text content"));
        store
            .resolve_raw_history_entry(summary_entry)
            .await
            .unwrap_err();

        // JSON has no declared SQL type: retain SQLx's runtime type check too.
        sqlx::query(
            "UPDATE recorded_content SET body = json_set(body, '$.content.value', 42) \
             WHERE id = (SELECT inference.output FROM summary JOIN inference \
                         ON inference.id = summary.inference_id WHERE summary.id = ?)",
        )
        .bind(summary)
        .execute(&store.pool)
        .await
        .unwrap();
        store.latest_summary_for_chat(chat_id).await.unwrap_err();
        store
            .request_for_prompt_parts(agent, &summary_only_prompt_parts, Sampling::default())
            .await
            .unwrap_err();
        store
            .resolve_raw_history_entry(summary_entry)
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn an_assembled_request_must_be_a_well_formed_conversation() {
        let (store, _db, agent, ..) = store_with_history().await;
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        let prompt = store.store_prompt_text("Guide.").await.unwrap();
        let system = PromptPart::Text {
            text: prompt,
            role: Role::System,
        };
        let history = PromptPart::Messages {
            messages: PositionRange {
                chat_id,
                first_position: 0,
                last_position: 1,
            },
        };
        let sampling = Sampling {
            temperature: 0.0,
            ..Default::default()
        };

        // A second system message anywhere but first is rejected.
        let error = store
            .request_for_prompt_parts(
                agent,
                &[system.clone(), history.clone(), system.clone()],
                sampling.clone(),
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not only first"));

        // A leading system message plus history is accepted.
        store
            .request_for_prompt_parts(agent, &[system, history], sampling)
            .await
            .unwrap();
    }

    // --- Developer Mode inspection ------------------------------------------

    /// An installed Bread Thief world with the owner and one other active
    /// member, plus their user records.
    async fn inspectable_world() -> (Store, super::TestDatabase, i64, User, User) {
        let TestWorld {
            db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("store-test", "owner@example.test", "Owner").await;
        let player = store
            .find_or_create_user("player@example.test", "Player")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(owner.id, installed.world_id, None)
            .await
            .unwrap();
        store
            .accept_invitation(&player, &invitation.token)
            .await
            .unwrap();
        (store, db, installed.world_id, owner, player)
    }

    #[tokio::test]
    async fn only_the_owner_toggles_developer_mode_in_either_direction() {
        let (store, _db, world_id, owner, player) = inspectable_world().await;
        assert!(!store.world(world_id).await.unwrap().unwrap().developer_mode);

        store
            .set_developer_mode(player.id, world_id, true)
            .await
            .expect_err("a non-owner cannot toggle developer mode");
        assert!(!store.world(world_id).await.unwrap().unwrap().developer_mode);

        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        assert!(store.world(world_id).await.unwrap().unwrap().developer_mode);
        // Idempotent, and reversible - it is a toggle, not one-way.
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        store
            .set_developer_mode(owner.id, world_id, false)
            .await
            .unwrap();
        assert!(!store.world(world_id).await.unwrap().unwrap().developer_mode);
    }

    #[tokio::test]
    async fn inspection_requires_active_membership_and_enabled_mode() {
        let (store, _db, world_id, owner, player) = inspectable_world().await;
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();

        // Disabled: even an active member cannot inspect.
        store
            .world_chat_turns(player.id, world_id, None, 50)
            .await
            .expect_err("developer mode is off");

        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();

        // Enabled: every active member can, owner and player alike.
        store
            .world_chat_turns(owner.id, world_id, None, 50)
            .await
            .unwrap();
        store
            .world_chat_turns(player.id, world_id, None, 50)
            .await
            .unwrap();

        // A non-member cannot, enabled or not.
        store
            .world_chat_turns(stranger.id, world_id, None, 50)
            .await
            .expect_err("a non-member cannot inspect");

        // An inactive (removed) member cannot, even with developer mode on.
        sqlx::query(
            "UPDATE world_member SET access = 'removed' WHERE user_id = ? AND world_id = ?",
        )
        .bind(player.id)
        .bind(world_id)
        .execute(&store.pool)
        .await
        .unwrap();
        store
            .world_agents(player.id, world_id)
            .await
            .expect_err("a removed member loses inspection access");
    }

    #[tokio::test]
    async fn inspection_rejects_a_record_from_another_world() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        // A second world with its own chat turn and inference.
        let other_world = store.create_world("other").await.unwrap();
        let other_agent = store.create_agent(other_world).await.unwrap();
        let other_chat_turn = store
            .begin_chat_turn(other_world, "player message")
            .await
            .unwrap();
        let other_agent_turn = store
            .start_agent_turn(
                Some(other_chat_turn.id),
                store.agent_chat(other_agent).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let other_inference = store
            .start_inference(InferenceInput {
                agent_id: other_agent,
                chat_turn_id: Some(other_chat_turn.id),
                agent_turn_id: other_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "hi")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test",
            })
            .await
            .unwrap();

        let chat_turn_error = store
            .chat_turn_tree(owner.id, world_id, other_chat_turn.id)
            .await
            .unwrap_err();
        assert!(format!("{chat_turn_error:#}").contains("is not in world"));
        let inference_error = store
            .inference_evidence(owner.id, world_id, other_inference)
            .await
            .unwrap_err();
        assert!(format!("{inference_error:#}").contains("is not in world"));
        let foreign_chat = store.agent_chat(other_agent).await.unwrap().chat_id();
        let chat_error = store
            .open_history(owner.id, world_id, foreign_chat, None, 10)
            .await
            .unwrap_err();
        assert!(
            format!("{chat_error:#}").contains("is not in world"),
            "a browser cannot open a chat of another world: {chat_error:#}"
        );
    }

    #[tokio::test]
    async fn chat_turn_tree_resolves_a_recorded_turn() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let agent = store.create_agent(world_id).await.unwrap();
        store
            .append_message(agent, &Message::text(Role::User, "I search the room."))
            .await
            .unwrap();
        let prompt = store
            .store_prompt_text("You guide the players.")
            .await
            .unwrap();
        let prompt_parts = vec![
            PromptPart::Text {
                text: prompt,
                role: Role::System,
            },
            store
                .live_prompt_parts(store.agent_chat(agent).await.unwrap())
                .await
                .unwrap()
                .pop()
                .unwrap(),
        ];
        let prompt_parts_request = store
            .request_for_prompt_parts(agent, &prompt_parts, Sampling::default())
            .await
            .unwrap();
        let chat_turn = store
            .begin_chat_turn(world_id, "player message")
            .await
            .unwrap();
        let root_agent_turn = store
            .start_agent_turn(
                Some(chat_turn.id),
                store.agent_chat(agent).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let parent = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: Some(chat_turn.id),
                agent_turn_id: root_agent_turn,
                prompt_parts: &prompt_parts,
                request: &prompt_parts_request,
                model: "test",
            })
            .await
            .unwrap();
        // The parent's own output is a tool call; a nested agent turn records
        // the exact tool_execution that spawned it (design.md).
        store
            .finish_inference(
                parent,
                InferenceOutcome::Response(Response {
                    content: Content::ToolCalls(vec![ToolCall {
                        id: "call-1".to_string(),
                        name: "search".to_string(),
                        arguments: "{}".to_string(),
                    }]),
                    ..response()
                }),
                1,
            )
            .await
            .unwrap();
        let parent_tool_execution_id = store.create_tool_executions(parent, 1).await.unwrap()[0];
        let child_agent_turn = store
            .start_agent_turn(
                Some(chat_turn.id),
                store.agent_chat(agent).await.unwrap(),
                Some(parent_tool_execution_id),
                None,
            )
            .await
            .unwrap();
        let child = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: Some(chat_turn.id),
                agent_turn_id: child_agent_turn,
                prompt_parts: &prompt_parts,
                request: &prompt_parts_request,
                model: "test",
            })
            .await
            .unwrap();
        store
            .finish_inference(
                child,
                InferenceOutcome::Response(Response {
                    content: Content::Text("The key is iron.".into()),
                    ..response()
                }),
                1,
            )
            .await
            .unwrap();

        let tree = store
            .chat_turn_tree(owner.id, world_id, chat_turn.id)
            .await
            .unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].inference.id, parent);
        assert_eq!(tree[0].inference.parent_inference_id, None);
        assert_eq!(tree[1].inference.id, child);
        assert_eq!(
            tree[1].inference.parent_inference_id,
            Some(parent),
            "the child inference's parent resolves through its invocation's parent_tool_execution_id"
        );
    }

    #[tokio::test]
    async fn raw_history_interleaves_summaries_and_failures_in_order() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let agent = store.create_agent(world_id).await.unwrap();
        for turn in 0..4 {
            store
                .append_message(agent, &Message::text(Role::User, format!("q{turn}")))
                .await
                .unwrap();
        }
        // A failed inference for this agent.
        let failed_agent_turn = store
            .start_agent_turn(None, store.agent_chat(agent).await.unwrap(), None, None)
            .await
            .unwrap();
        let failed = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: None,
                agent_turn_id: failed_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "q1")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test",
            })
            .await
            .unwrap();
        store
            .finish_inference(failed, InferenceOutcome::Error("model exploded".into()), 1)
            .await
            .unwrap();
        // A compaction covering the first two messages.
        let summary_agent_turn = store
            .start_agent_turn(None, store.agent_chat(agent).await.unwrap(), None, None)
            .await
            .unwrap();
        let summary_inference = store
            .start_inference(InferenceInput {
                agent_id: agent,
                chat_turn_id: None,
                agent_turn_id: summary_agent_turn,
                prompt_parts: &[],
                request: &Request {
                    messages: vec![Message::text(Role::User, "summarise")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test",
            })
            .await
            .unwrap();
        let chat_id = store.agent_chat(agent).await.unwrap().chat_id();
        store
            .enqueue_capacity_compaction(
                store.chat(chat_id).await.unwrap(),
                1,
                None,
                CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: 1,
                    sampling: &Sampling::default(),
                    model: "test",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let job = store
            .pending_compaction_for_chat(chat_id)
            .await
            .unwrap()
            .unwrap();
        store
            .finish_summary_inference(
                summary_inference,
                &job,
                InferenceOutcome::Response(Response {
                    content: Content::Text("q0 and q1 happened.".into()),
                    ..response()
                }),
                1,
                Some(&[PositionRange {
                    chat_id,
                    first_position: 0,
                    last_position: 1,
                }]),
                ("threshold", 2),
            )
            .await
            .unwrap();

        let page = store
            .chat_entries(owner.id, world_id, chat_id, 50)
            .await
            .unwrap();
        // Every raw message is present - compaction does not remove them.
        let messages: Vec<i64> = page
            .iter()
            .filter_map(|entry| match entry {
                RawHistoryEntry::Message { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(messages.len(), 4, "raw history keeps every message");
        // A summary's id names its place in the chat, as a message's does, so a history can open at it.
        let summary_id = page
            .iter()
            .find_map(|entry| match entry {
                RawHistoryEntry::Summary { id, .. } => Some(*id),
                _ => None,
            })
            .expect("the chat has a summary");
        let at_summary = store
            .linear_window(owner.id, world_id, chat_id, Some(summary_id), 50)
            .await
            .unwrap();
        assert!(
            matches!(at_summary.rows[0], RawHistoryEntry::Summary { .. }),
            "a history opened at a summary's id starts at the summary: {:?}",
            at_summary.rows[0]
        );
        assert!(
            page.iter().any(|entry| matches!(
                entry,
                RawHistoryEntry::Summary { covered_ranges, .. }
                    if covered_ranges == &[PositionRange { chat_id, first_position: 0, last_position: 1 }]
            )),
            "the summary marker sits at its compaction point: {page:?}"
        );
        assert!(
            page.iter().any(|entry| matches!(entry, RawHistoryEntry::Inference { error: Some(error), .. } if error == "model exploded")),
            "the failed inference appears inline"
        );
        // Small pages return the same entries in the same order, with nothing skipped or duplicated
        // across a boundary that lands exactly on a failure or summary entry.
        for size in [1, 2] {
            assert_eq!(
                store
                    .chat_entries(owner.id, world_id, chat_id, size)
                    .await
                    .unwrap(),
                page,
                "pages of {size} entries see exactly the entries of one page, in the same order"
            );
        }

        // A window opened at an entry still reaches everything before it.
        let window = store
            .linear_window(owner.id, world_id, chat_id, Some(messages[2]), 2)
            .await
            .unwrap();
        assert!(
            window.later.is_some(),
            "the window has entries after its page"
        );
        let mut scrolled = window.rows;
        assert!(
            matches!(scrolled[0], RawHistoryEntry::Message { id, .. } if id == messages[2]),
            "the page starts at the requested entry"
        );
        let mut earlier = window.earlier;
        while let Some(cursor) = earlier {
            let before = store
                .linear_continue(owner.id, world_id, cursor, 2)
                .await
                .unwrap();
            assert!(
                before.later.is_none(),
                "an earlier page has no later cursor"
            );
            scrolled.splice(0..0, before.rows);
            earlier = before.earlier;
        }
        assert_eq!(
            scrolled,
            page[..scrolled.len()],
            "scrolling up from an entry reaches the start with nothing missing"
        );
    }

    /// Two agents with very different message/inference counts must page
    /// completely independently: pagination for one never leaks into, skips
    /// against, or is bounded by the other's history.
    #[tokio::test]
    async fn diverging_agent_histories_page_independently() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let quiet = store.create_agent(world_id).await.unwrap();
        let busy = store.create_agent(world_id).await.unwrap();
        store
            .append_message(quiet, &Message::text(Role::User, "only message"))
            .await
            .unwrap();
        for turn in 0..9 {
            store
                .append_message(busy, &Message::text(Role::User, format!("q{turn}")))
                .await
                .unwrap();
        }

        let quiet_page = store
            .chat_entries(
                owner.id,
                world_id,
                store.agent_chat(quiet).await.unwrap().chat_id(),
                50,
            )
            .await
            .unwrap();
        assert_eq!(quiet_page.len(), 1, "the quiet agent has exactly one entry");

        let busy_page = store
            .chat_entries(
                owner.id,
                world_id,
                store.agent_chat(busy).await.unwrap().chat_id(),
                4,
            )
            .await
            .unwrap();
        assert_eq!(
            busy_page.len(),
            9,
            "the busy agent's pages must end on its own count, unaffected by the quiet agent"
        );
        assert!(
            busy_page.iter().all(
                |entry| matches!(entry, RawHistoryEntry::Message { content, .. }
                    if matches!(content, MessageContent::Text(text) if text != "only message"))
            ),
            "the busy agent's pages must never contain the quiet agent's entry"
        );
    }

    #[tokio::test]
    async fn world_objects_page_stably_filters_and_links_current_state() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let objects = store
            .world_objects(
                owner.id,
                world_id,
                WorldObjectsQuery {
                    object_type: None,
                    object_id: None,
                    search: None,
                    after: None,
                    limit: 50,
                },
            )
            .await
            .unwrap();
        assert!(
            objects
                .objects
                .iter()
                .any(|object| object.object_type == ObjectType::Character),
            "the scenario has characters"
        );
        assert!(
            objects
                .objects
                .iter()
                .any(|object| object.object_type == ObjectType::Location),
            "the scenario has locations"
        );
        assert!(
            objects
                .objects
                .iter()
                .any(|object| object.object_type == ObjectType::Item),
            "the scenario has items"
        );
        assert!(
            !objects
                .objects
                .iter()
                .any(|object| object.object_type == ObjectType::Connection),
            "the single-location Bread Thief scenario has no connections"
        );
        // GM and Storyteller notes are exposed - the NPCs carry seeded ones.
        assert!(
            objects
                .objects
                .iter()
                .any(|object| object.gm_notes.contains("dialogue")),
            "a seeded NPC's GM notes are exposed for inspection"
        );
        let item = objects
            .objects
            .iter()
            .find(|object| object.object_type == ObjectType::Item)
            .unwrap();
        assert!(
            item.relationships
                .iter()
                .any(|link| link.object_type == ObjectType::ItemType)
                && item.relationships.iter().any(|link| matches!(
                    link.object_type,
                    ObjectType::Location | ObjectType::Character
                )),
            "an item links to its type and current holder"
        );
        let exact_item = store
            .world_objects(
                owner.id,
                world_id,
                WorldObjectsQuery {
                    object_type: Some(ObjectType::Item),
                    object_id: Some(item.id),
                    search: None,
                    after: None,
                    limit: 50,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            exact_item.objects.len(),
            1,
            "a typed object URL selects one object"
        );
        let first = store
            .world_objects(
                owner.id,
                world_id,
                WorldObjectsQuery {
                    object_type: None,
                    object_id: None,
                    search: None,
                    after: None,
                    limit: 1,
                },
            )
            .await
            .unwrap();
        let cursor = first
            .cursor
            .clone()
            .expect("the scenario spans more than one page");
        let second = store
            .world_objects(
                owner.id,
                world_id,
                WorldObjectsQuery {
                    object_type: None,
                    object_id: None,
                    search: None,
                    after: Some(cursor),
                    limit: 1,
                },
            )
            .await
            .unwrap();
        assert_ne!(
            (first.objects[0].object_type, first.objects[0].id),
            (second.objects[0].object_type, second.objects[0].id),
            "the next cursor advances the stable type/id index"
        );
    }

    #[tokio::test]
    async fn world_agents_lists_the_agents_that_are_not_game_masters_with_their_role() {
        let (store, _db, world_id, owner, _player) = inspectable_world().await;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let agents = store.world_agents(owner.id, world_id).await.unwrap();
        assert!(
            agents.iter().any(|agent| agent.role == "player"),
            "the owner's player agent is listed"
        );
        assert!(
            agents.iter().all(|agent| agent.role != "gm"),
            "a game master is shown by the graph, not listed"
        );
        assert!(
            agents.iter().all(|agent| agent.role != "unknown"),
            "every agent resolves to a known game role"
        );
        // The graph's chats have agents that are looked up by chat, and named as game masters.
        let gm_chats: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM chat WHERE interaction_group_id IS NOT NULL ORDER BY id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert!(!gm_chats.is_empty(), "the world has a group's GM chat");
        let named = store.agents_of_chats(world_id, &gm_chats).await.unwrap();
        assert_eq!(named.len(), gm_chats.len());
        assert!(
            named
                .iter()
                .all(|agent| agent.role == "gm" && agent.interaction_group_name.is_some()),
            "a GM chat's agent is named with its group"
        );
    }

    /// A player who joins an interaction group is shown only the chats they were in: what the interaction group's GM
    /// recorded before they arrived is not something they perceived.
    #[tokio::test]
    async fn a_player_who_joins_a_interaction_group_did_not_perceive_what_it_held_before() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let start = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        // With more than one chat in the history, each is labelled with who was in it.
        store
            .split_interaction_group_for_test(
                start,
                None,
                vec![toma],
                ("outside the hut", "inside the hut"),
            )
            .await
            .unwrap();
        let before = store.interaction_group_chat(start).await.unwrap();
        let chat_turn = store
            .begin_chat_turn(installed.world_id, "before the newcomer")
            .await
            .unwrap();
        store
            .append_instruction(
                before,
                &Message::text(Role::User, "Mara whispers a secret."),
                chat_turn.id,
            )
            .await
            .unwrap();

        let newcomer = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        let interaction_group = store
            .character_interaction_group_id(newcomer.character_id)
            .await
            .unwrap();
        assert_eq!(
            interaction_group, start,
            "the newcomer joins the starting group"
        );
        let prompt_parts = store
            .live_prompt_parts_for(
                store
                    .interaction_group_chat(interaction_group)
                    .await
                    .unwrap(),
                Some(newcomer.character_id),
            )
            .await
            .unwrap();
        let shown_before = prompt_parts.iter().any(|prompt_part| {
            matches!(prompt_part, PromptPart::Messages { messages } if messages.chat_id == before.chat_id())
        });
        assert!(
            !shown_before,
            "the newcomer is shown what the group held before they arrived: {prompt_parts:?}"
        );
    }

    /// A character is always somewhere: the database refuses a blank position, so no path that
    /// creates or moves a character can leave it nowhere.
    #[tokio::test]
    async fn a_blank_position_is_refused_by_the_database() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("store-test", "warden@example.test", "Warden").await;
        let blank = sqlx::query(
            "UPDATE character_interaction_group SET description = '  ' WHERE character_id = ?",
        )
        .bind(installed.member.character_id)
        .execute(&store.pool())
        .await;
        assert!(blank.is_err(), "a blank position was accepted");
        let position: String = sqlx::query_scalar(
            "SELECT description FROM character_interaction_group WHERE character_id = ?",
        )
        .bind(installed.member.character_id)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(position, "outside the hut, beside Mara");
    }
}
