//! Speech as a completed game event (design.md's NPC speech and response
//! rounds). The approved words are the action's result content, stored once;
//! each actual hearer's history holds a message referencing that content, and
//! every reader derives attribution from the speech record, never from a
//! character's current name.

use anyhow::{Context, Result, bail, ensure};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::{Sqlite, Transaction};

use super::{PendingAction, Store};
use crate::{
    inspection::MessageOrigin,
    llm::{MessageContent, Role, SpeechContent},
};

// What the model supplies to speak.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakAction {
    // Your character's speech as it should read in the chat: who speaks and
    // how it is said when that matters, e.g. `Mara says in a low voice: ...`.
    pub words: String,
    // Everyone who hears a private speech. A public one is heard by everyone
    // present, and who it is for belongs in the words.
    #[serde(default)]
    pub to: Vec<String>,
    // Whether only the characters named in `to` hear it.
    #[serde(default)]
    pub private: bool,
}

/// The most characters of GM prefix a hearer is shown: it is a short phrase in
/// every hearer's history, not a second narration.
pub const MAX_PREFIX_CHARS: usize = 200;

/// The GM's adjustment of how an approved utterance is heard: who hears it, by
/// character name within the speaker's interaction group, and a short phrase every hearer
/// is shown before the words.
#[derive(Clone, Default)]
pub struct Hearing {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub prefix: Option<String>,
}

/// The GM's hearing adjustment cannot be applied, so nothing was resolved and it
/// may try again.
#[derive(Debug)]
pub struct InvalidHearing(pub String);

impl std::fmt::Display for InvalidHearing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidHearing {}

struct Member {
    id: i64,
    name: String,
    chat_id: i64,
    is_npc: bool,
}

/// Everyone in the interaction group hears a public speech; a private one is heard by the
/// characters it names.
fn default_hearers(
    kind: &str,
    members: &[Member],
    targets: &[String],
) -> std::result::Result<Vec<i64>, String> {
    if kind == "say" {
        return Ok(members.iter().map(|member| member.id).collect());
    }
    targets
        .iter()
        .map(|target| find(members, target).map(|member| member.id))
        .collect()
}

/// The characters the GM adds to and removes from the hearers, checked against
/// the interaction group: a mistake is an `InvalidHearing` the GM can correct.
fn hearing_overrides(
    members: &[Member],
    speaker_id: i64,
    hearing: &Hearing,
) -> std::result::Result<(Vec<i64>, Vec<i64>), InvalidHearing> {
    let named = |names: &[String]| -> std::result::Result<Vec<i64>, InvalidHearing> {
        names
            .iter()
            .map(|name| {
                find(members, name)
                    .map(|member| member.id)
                    .map_err(InvalidHearing)
            })
            .collect()
    };
    if let Some(prefix) = &hearing.prefix
        && prefix.trim().chars().count() > MAX_PREFIX_CHARS
    {
        return Err(InvalidHearing(format!(
            "the prefix is longer than {MAX_PREFIX_CHARS} characters; give a short phrase"
        )));
    }
    let included = named(&hearing.include)?;
    let excluded = named(&hearing.exclude)?;
    if let Some(id) = included.iter().find(|id| excluded.contains(id)) {
        let name = &members
            .iter()
            .find(|member| member.id == *id)
            .expect("named")
            .name;
        return Err(InvalidHearing(format!(
            "`{name}` is both included and excluded"
        )));
    }
    if excluded.contains(&speaker_id) {
        return Err(InvalidHearing(
            "the speaker always hears their own words".into(),
        ));
    }
    Ok((included, excluded))
}

/// An approved utterance and its snapshot of hearers, ready to commit.
pub(super) struct SpeechPlan {
    kind: &'static str,
    words: String,
    interaction_group_id: i64,
    speaker_id: i64,
    speaker_name: String,
    prefix: Option<String>,
    npc_speaker_chat: Option<i64>,
    /// Everyone who hears it except the speaker. A player speaker gets no copy:
    /// their call holds the words and the result says who heard them.
    hearers: Vec<Member>,
}

impl SpeechPlan {
    pub(super) fn words(&self) -> &str {
        &self.words
    }

    pub(super) fn hearer_names(&self) -> Vec<String> {
        self.hearers
            .iter()
            .map(|hearer| hearer.name.clone())
            .collect()
    }
}

/// The text every reader shows for a speech message. New speech has no
/// addressee; older records keep theirs so recorded requests rebuild unchanged.
pub(super) fn attributed(
    kind: &str,
    speaker: &str,
    addressed: Option<&str>,
    prefix: Option<&str>,
    words: &str,
) -> String {
    let line = match (kind, addressed) {
        ("whisper", _) => format!("{speaker} whispers: {words}"),
        (_, Some(addressed)) => format!("{speaker} says to {addressed}: {words}"),
        (_, None) => format!("{speaker} says: {words}"),
    };
    match prefix {
        Some(prefix) => format!("{prefix} {line}"),
        None => line,
    }
}

fn find<'a>(members: &'a [Member], name: &str) -> std::result::Result<&'a Member, String> {
    let name = name.trim();
    let mut matching = members
        .iter()
        .filter(|member| member.name.eq_ignore_ascii_case(name));
    match (matching.next(), matching.next()) {
        (Some(member), None) => Ok(member),
        (None, _) => Err(format!("`{name}` is not in this group")),
        (Some(_), Some(_)) => Err(format!("more than one character here is named `{name}`")),
    }
}

impl Store {
    async fn interaction_group_members(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<Vec<Member>> {
        let rows = sqlx::query!(
            "SELECT character.id AS \"id!: i64\", character.name AS \"name!\", \
                    agent_history.chat_id AS \"chat_id!: i64\", \
                    npc_agent.agent_id IS NOT NULL AS \"is_npc!: bool\" \
             FROM character_interaction_group \
             JOIN character ON character.id = character_interaction_group.character_id \
             LEFT JOIN player_character ON player_character.character_id = character.id \
             LEFT JOIN world_member ON world_member.id = player_character.member_id \
             LEFT JOIN npc_agent ON npc_agent.character_id = character.id \
             JOIN agent_history ON agent_history.agent_id = COALESCE(player_character.agent_id, npc_agent.agent_id) \
             WHERE character_interaction_group.interaction_group_id = ? AND character.deleted = 0 \
               AND (npc_agent.agent_id IS NOT NULL OR world_member.access = 'active') \
             ORDER BY character.id",
            interaction_group_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("loading the speaker's interaction interaction group")?;
        Ok(rows
            .into_iter()
            .map(|row| Member {
                id: row.id,
                name: row.name,
                chat_id: row.chat_id,
                is_npc: row.is_npc,
            })
            .collect())
    }

    /// The characters who heard the speech a tool call requested: its speaker
    /// and every character with its message in their history. `None` when the
    /// call produced no speech.
    pub async fn speech_audience(
        &self,
        requesting_tool_execution_id: i64,
    ) -> Result<Option<Vec<i64>>> {
        let speaker = sqlx::query_scalar!(
            "SELECT speech.speaker_character_id FROM action \
             JOIN speech ON speech.action_id = action.id \
             WHERE action.requesting_tool_execution_id = ?",
            requesting_tool_execution_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("finding the utterance a call requested")?;
        let Some(speaker) = speaker else {
            return Ok(None);
        };
        let mut audience = sqlx::query_scalar!(
            "SELECT COALESCE(player_character.character_id, npc_agent.character_id) AS \"character_id!: i64\" \
             FROM action \
             JOIN message ON message.action_id = action.id \
             JOIN history_entry ON history_entry.id = message.id \
             JOIN agent_history ON agent_history.chat_id = history_entry.chat_id \
             LEFT JOIN player_character ON player_character.agent_id = agent_history.agent_id \
             LEFT JOIN npc_agent ON npc_agent.agent_id = agent_history.agent_id \
             WHERE action.requesting_tool_execution_id = ?",
            requesting_tool_execution_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("finding who heard an utterance")?;
        audience.push(speaker);
        Ok(Some(audience))
    }

    /// What a speech message is to every reader (the model's context, player
    /// chat and inspection). An utterance recorded in the legacy text format
    /// keeps its fixed attributed sentence, so recorded requests reconstruct
    /// exactly; newer ones are the authored text with its attribution.
    pub(super) async fn speech_content(&self, message_id: i64) -> Result<MessageContent> {
        let row = sqlx::query!(
            "SELECT speech.speaker_character_id, speech.kind, speech.speaker_name,                     speech.addressed_character_id, speech.addressed_name, speech.prefix,                     speech.text_format, action.result_content_id AS content              FROM message              JOIN speech ON speech.action_id = message.action_id              JOIN action ON action.id = speech.action_id              WHERE message.id = ?",
            message_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading speech for message {message_id}"))?
        .with_context(|| format!("speech message {message_id} has no speech record"))?;
        let (MessageContent::Text(text), _) = self.recorded_content(row.content).await? else {
            bail!("speech message {message_id} does not hold text");
        };
        Ok(if row.text_format == "legacy" {
            MessageContent::Text(attributed(
                &row.kind,
                &row.speaker_name,
                row.addressed_name.as_deref(),
                row.prefix.as_deref(),
                &text,
            ))
        } else {
            MessageContent::Speech(SpeechContent {
                speaker_id: row.speaker_character_id,
                speaker: row.speaker_name,
                addressee_id: row.addressed_character_id,
                addressee: row.addressed_name,
                kind: row.kind,
                prefix: row.prefix,
                text,
            })
        })
    }

    /// What a player reads for a speech message, and who said it when the
    /// text itself does not say.
    pub(super) async fn speech_chat(
        &self,
        message_id: i64,
    ) -> Result<(String, Option<SpeechContent>)> {
        Ok(match self.speech_content(message_id).await? {
            MessageContent::Speech(speech) => (speech.display(), Some(speech)),
            MessageContent::Text(text) => (text, None),
            _ => bail!("speech message {message_id} has unexpected content"),
        })
    }

    /// Check the names a speaker supplied against their current interaction group, so a
    /// mistake is returned to the model before anything is submitted.
    pub async fn check_speech_targets(
        &self,
        character_id: i64,
        targets: &[&str],
    ) -> Result<std::result::Result<(), String>> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting speech target check")?;
        let interaction_group_id =
            Self::character_interaction_group_in(&mut transaction, character_id).await?;
        let members =
            Self::interaction_group_members(&mut transaction, interaction_group_id).await?;
        for target in targets {
            if let Err(reason) = find(&members, target) {
                return Ok(Err(reason));
            }
        }
        Ok(Ok(()))
    }

    pub(super) async fn character_interaction_group_in(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT interaction_group_id FROM character_interaction_group WHERE character_id = ?",
            character_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("loading speaker's interaction interaction group")?
        .with_context(|| format!("character {character_id} has no interaction interaction group"))
    }

    /// Decide the hearers of an approved speak action. `Err` is a typed
    /// `InvalidHearing` for a GM override that cannot be applied; the inner
    /// `Err` is an utterance that cannot happen in the current scene.
    pub(super) async fn plan_speech(
        transaction: &mut Transaction<'_, Sqlite>,
        action: &PendingAction,
        hearing: &Hearing,
    ) -> Result<std::result::Result<SpeechPlan, String>> {
        ensure!(
            action.tool == "speak",
            "`{}` is not a speech action",
            action.tool
        );
        let speak: SpeakAction =
            serde_json::from_str(&action.args).context("parsing stored speak action arguments")?;
        let (kind, words) = (if speak.private { "whisper" } else { "say" }, speak.words);
        // Who a public speech is for is in its words; `to` only chooses the
        // hearers of a private one.
        let targets = if speak.private { speak.to } else { Vec::new() };
        let interaction_group_id =
            Self::character_interaction_group_in(transaction, action.character_id).await?;
        let members = Self::interaction_group_members(transaction, interaction_group_id).await?;
        let Some(speaker) = members
            .iter()
            .find(|member| member.id == action.character_id)
        else {
            return Ok(Err("the speaker is no longer here".to_string()));
        };
        let mut hearer_ids = match default_hearers(kind, &members, &targets) {
            Ok(ids) => ids,
            Err(reason) => return Ok(Err(reason)),
        };
        let (included, excluded) = hearing_overrides(&members, speaker.id, hearing)?;
        hearer_ids.extend(included);
        hearer_ids.retain(|id| *id != speaker.id && !excluded.contains(id));
        hearer_ids.sort_unstable();
        hearer_ids.dedup();
        let speaker_id = speaker.id;
        let speaker_name = speaker.name.clone();
        // An NPC speaker is not inside a call that could report the outcome, so
        // it still gets a copy written with everyone else's.
        let npc_speaker_chat = speaker.is_npc.then_some(speaker.chat_id);
        let hearers = members
            .into_iter()
            .filter(|member| hearer_ids.contains(&member.id))
            .collect();
        Ok(Ok(SpeechPlan {
            kind,
            words,
            interaction_group_id,
            speaker_id,
            speaker_name,
            npc_speaker_chat,
            prefix: hearing
                .prefix
                .as_deref()
                .map(str::trim)
                .filter(|prefix| !prefix.is_empty())
                .map(str::to_string),
            hearers,
        }))
    }

    /// Record the utterance and give each hearer's history a message that
    /// shares the action's result content.
    pub(super) async fn commit_speech(
        transaction: &mut Transaction<'_, Sqlite>,
        plan: &SpeechPlan,
        chat_turn_id: i64,
        action_id: i64,
        words_content_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "INSERT INTO speech (action_id, speaker_character_id, speaker_name, kind, prefix, text_format) \
             VALUES (?, ?, ?, ?, ?, 'authored')",
            action_id,
            plan.speaker_id,
            plan.speaker_name,
            plan.kind,
            plan.prefix,
        )
        .execute(&mut **transaction)
        .await
        .context("recording utterance")?;
        // An NPC who hears the words may respond to them; the speaker's own
        // copy does not invite its own response.
        let mut heard_by_npcs = Vec::new();
        for hearer in &plan.hearers {
            let message_id = Self::append_speech_message(
                transaction,
                hearer.chat_id,
                action_id,
                words_content_id,
                chat_turn_id,
            )
            .await?;
            if hearer.is_npc {
                heard_by_npcs.push(message_id);
            }
        }
        if let Some(chat_id) = plan.npc_speaker_chat {
            Self::append_speech_message(
                transaction,
                chat_id,
                action_id,
                words_content_id,
                chat_turn_id,
            )
            .await?;
        }
        Self::offer_npc_responses(
            transaction,
            plan.interaction_group_id,
            chat_turn_id,
            &heard_by_npcs,
        )
        .await
    }

    async fn append_speech_message(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        action_id: i64,
        words_content_id: i64,
        chat_turn_id: i64,
    ) -> Result<i64> {
        let message_id = Self::insert_message_with_content(
            transaction,
            chat_id,
            (Role::Speech, MessageOrigin::Conversation),
            words_content_id,
            None,
            None,
            Some(chat_turn_id),
        )
        .await?;
        sqlx::query!(
            "UPDATE message SET action_id = ? WHERE id = ?",
            action_id,
            message_id,
        )
        .execute(&mut **transaction)
        .await
        .context("recording which action a hearer's message shows")?;
        Ok(message_id)
    }

    /// What the speaker's own tool result says of their approved speech: who
    /// heard it. The words are already in the call, so the result does not
    /// repeat them. `None` for a call that requested no speech or whose speech
    /// was not approved.
    pub async fn speech_outcome(
        &self,
        requesting_tool_execution_id: i64,
    ) -> Result<Option<String>> {
        let Some(speech) = sqlx::query!(
            "SELECT action.id AS \"action_id!: i64\", speech.kind, speech.speaker_character_id              FROM action JOIN speech ON speech.action_id = action.id              WHERE action.requesting_tool_execution_id = ?",
            requesting_tool_execution_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("finding the speaker's utterance")?
        else {
            return Ok(None);
        };
        let heard_by = sqlx::query_scalar!(
            "SELECT DISTINCT character.name AS \"name!: String\" FROM message              JOIN history_entry ON history_entry.id = message.id              JOIN agent_history ON agent_history.chat_id = history_entry.chat_id              LEFT JOIN player_character ON player_character.agent_id = agent_history.agent_id              LEFT JOIN npc_agent ON npc_agent.agent_id = agent_history.agent_id              JOIN character ON character.id = COALESCE(player_character.character_id, npc_agent.character_id)              WHERE message.action_id = ? AND character.id <> ? ORDER BY character.name",
            speech.action_id,
            speech.speaker_character_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("finding who heard the utterance")?;
        let what = if speech.kind == "whisper" {
            "Your whisper"
        } else {
            "Your words"
        };
        Ok(Some(if heard_by.is_empty() {
            format!("{what} were said, but nobody else was here to hear them.")
        } else {
            format!("{what} were heard by {}.", heard_by.join(", "))
        }))
    }

    /// Tie the speaker's tool result to the speech it reports, so the player's
    /// chat shows the words once, from the speech, while the result itself
    /// stays short. Does nothing for a call that requested no speech.
    pub async fn show_speech_with_result(&self, requesting_tool_execution_id: i64) -> Result<()> {
        sqlx::query!(
            "UPDATE message SET action_id = (                  SELECT action.id FROM action JOIN speech ON speech.action_id = action.id                  WHERE action.requesting_tool_execution_id = ?1)              WHERE source_tool_execution_id = ?1                AND EXISTS (SELECT 1 FROM action JOIN speech ON speech.action_id = action.id                            WHERE action.requesting_tool_execution_id = ?1)",
            requesting_tool_execution_id,
        )
        .execute(&self.pool)
        .await
        .context("linking the speaker's tool result to its speech")?;
        Ok(())
    }
}
