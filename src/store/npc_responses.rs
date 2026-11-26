//! NPC response collections (design.md's NPC speech and responses). Speech an
//! NPC hears opens a collection in which each hearing NPC may answer; progress is
//! derived from the agent turn, tool-execution and chat turn records the steps
//! produce, never copied into a parallel state machine.

use anyhow::{Context, Result, bail, ensure};
use rand::seq::IndexedRandom;
use sqlx::{Sqlite, Transaction};

use super::{
    AgentChat, CharacterActor, PendingAction, SceneItem, Store, interruption::CallClosure,
};
use crate::llm::{Content, Message, MessageContent, ToolCall};

/// An action an NPC would take, with how strongly it wants to. Proposals
/// never act; the GM decides whether the action happens (for speech, whether
/// the words are said and who hears them).
pub struct ActionProposal {
    /// The action tool the NPC called, such as `speak`.
    pub tool: String,
    /// The action's own arguments, exactly as that tool takes them.
    pub arguments: String,
    pub eagerness: u8,
}

/// The one terminal decision an NPC returns.
pub enum Decision {
    Nothing,
    /// The NPC is done with its ten-second turn (`Store::end_turn`).
    EndTurn,
    Propose(ActionProposal),
}

/// The action's own tool schema plus the NPC-only `eagerness` argument.
pub fn with_eagerness(mut schema: serde_json::Value, description: &str) -> serde_json::Value {
    schema["properties"]["eagerness"] = serde_json::json!({
        "description": description,
        "type": "integer",
        "minimum": 1,
        "maximum": 3,
    });
    match schema["required"].as_array_mut() {
        Some(required) => required.push("eagerness".into()),
        None => schema["required"] = serde_json::json!(["eagerness"]),
    }
    schema
}

impl Decision {
    /// The decision a model's whole response makes, or why it breaks the
    /// protocol: exactly one call, `do_nothing`, `end_turn` or an action. Whether
    /// the action is one the NPC was offered is checked where the tools are known.
    pub fn parse(content: &Content) -> Result<(ToolCall, Self)> {
        let Content::ToolCalls(calls) = content else {
            bail!("the NPC replied with text instead of calling do_nothing, end_turn or an action");
        };
        let [call] = calls.as_slice() else {
            bail!(
                "the NPC made {} tool calls; exactly one, do_nothing, end_turn or an action, is required",
                calls.len()
            );
        };
        let decision = match call.name.as_str() {
            name @ ("do_nothing" | "end_turn") => {
                let arguments: serde_json::Value = serde_json::from_str(&call.arguments)
                    .with_context(|| format!("parsing {name} arguments"))?;
                ensure!(
                    arguments.as_object().is_some_and(serde_json::Map::is_empty),
                    "{name} takes no arguments"
                );
                if name == "end_turn" {
                    Self::EndTurn
                } else {
                    Self::Nothing
                }
            }
            action => {
                let mut arguments: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&call.arguments)
                        .with_context(|| format!("parsing {action} arguments"))?;
                let eagerness = arguments
                    .remove("eagerness")
                    .context("an eagerness from 1 to 3 is required")?;
                let eagerness = eagerness
                    .as_u64()
                    .filter(|value| (1..=3).contains(value))
                    .with_context(|| {
                        format!("eagerness {eagerness} is not an integer from 1 to 3")
                    })?;
                Self::Propose(ActionProposal {
                    tool: action.to_string(),
                    arguments: serde_json::Value::Object(arguments).to_string(),
                    eagerness: u8::try_from(eagerness).context("eagerness out of range")?,
                })
            }
        };
        Ok((call.clone(), decision))
    }
}

/// What an NPC knows of itself and its surroundings: nothing the GM or
/// Storyteller keeps private.
#[derive(serde::Serialize)]
pub struct NpcScene {
    pub you: Person,
    pub background: String,
    pub motive: String,
    pub ambition: String,
    pub location: String,
    pub location_description: String,
    pub items: Vec<SceneItem>,
    /// What this character carries.
    pub inventory: Vec<SceneItem>,
    pub present: Vec<Person>,
}

#[derive(serde::Serialize)]
pub struct Person {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Copy)]
pub struct ResponseCollection {
    pub id: i64,
    pub root_chat_turn_id: i64,
    pub interaction_group_id: i64,
    pub world_id: i64,
}

/// The next finite piece of NPC work in a world.
pub enum NpcResponseStep {
    /// The scene changed since the collection was gathered; answer afresh.
    Refresh(ResponseCollection),
    /// Collect one NPC's decision.
    Decide {
        collection: ResponseCollection,
        character_id: i64,
    },
    /// Every NPC has decided: pick the winners.
    Select(ResponseCollection),
    /// Take the next selected utterance to the GM.
    Execute(ResponseCollection),
}

impl NpcResponseStep {
    pub fn collection(&self) -> &ResponseCollection {
        match self {
            Self::Decide { collection, .. }
            | Self::Refresh(collection)
            | Self::Select(collection)
            | Self::Execute(collection) => collection,
        }
    }
}

/// A started decision: its own chat turn and agent turn, claimed before inference.
pub struct DecisionClaim {
    /// The NPC is asked what to do with no event to answer.
    pub unprompted: bool,
    pub root_chat_turn_id: i64,
    pub chat_turn_id: i64,
    pub agent_turn_id: i64,
    pub chat: AgentChat,
}

/// One selected utterance, now a pending action for the GM.
pub struct ExecutionClaim {
    pub collection_id: i64,
    pub root_chat_turn_id: i64,
    pub chat_turn_id: i64,
    pub pending: PendingAction,
    /// Other responses were chosen alongside this one, composed without hearing it.
    pub tied: bool,
}

struct Decided {
    character_id: i64,
    decision: Decision,
}

/// What a new NPC-work chat turn answers.
enum Cause<'a> {
    /// The messages a collection received, all of them or one NPC's own.
    Received { collection_id: i64, by: Option<i64> },
    /// The tool calls in which NPCs proposed what is now being executed.
    Proposals(&'a [i64]),
}

impl Store {
    /// Called in the transaction that delivers something the interaction group's
    /// characters perceive. Advances the interaction group's scene revision and offers every
    /// NPC that received one of `messages` (each NPC's own message, never the
    /// actor's copy) a chance to respond at the new revision; see
    /// `replace_pending_npc_responses`.
    pub(super) async fn offer_npc_responses(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        chat_turn_id: i64,
        messages: &[i64],
    ) -> Result<()> {
        let revision = Self::advance_scene_revision(transaction, interaction_group_id).await?;
        // A follow-up belongs to the discussion whose step produced it;
        // anything else is a human turn starting its own.
        let own = sqlx::query!(
            "SELECT npc_response_collection.id, npc_response_collection.root_chat_turn_id FROM npc_candidate \
             JOIN npc_response_collection ON npc_response_collection.id = npc_candidate.collection_id \
             WHERE npc_candidate.execution_chat_turn_id = ?",
            chat_turn_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("finding the discussion this speech continues")?;
        let root = own
            .as_ref()
            .map_or(chat_turn_id, |own| own.root_chat_turn_id);
        let own_collection = own.map(|own| own.id);
        // The selected set's own utterances are its progress, not an outside
        // change, unless something else changed the scene since it was chosen.
        if let Some(own_collection) = own_collection {
            sqlx::query!(
                "UPDATE npc_response_collection SET scene_revision = ?1 WHERE id = ?2 AND scene_revision = ?1 - 1",
                revision,
                own_collection,
            )
            .execute(&mut **transaction)
            .await
            .context("recording the selected set's progress")?;
        }
        Self::replace_pending_npc_responses(
            transaction,
            interaction_group_id,
            root,
            revision,
            own_collection,
            messages,
        )
        .await
    }

    /// Committed fiction or state in the interaction group changed, so work collected
    /// against the old revision is stale.
    pub(super) async fn advance_scene_revision(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "UPDATE interaction_group SET scene_revision = scene_revision + 1 WHERE id = ? \
             RETURNING scene_revision",
            interaction_group_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("advancing the interaction interaction group's scene revision")
    }

    /// Supersede the interaction group's open collections (carrying the messages they had not
    /// yet answered), then open a collection at `revision` answering those messages
    /// plus `new_sources`, for the NPCs who received any of them and are still
    /// present. It stays ineligible until the chat turn that produced each source
    /// message has finished successfully.
    async fn replace_pending_npc_responses(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        root: i64,
        revision: i64,
        keep_collection: Option<i64>,
        new_sources: &[i64],
    ) -> Result<()> {
        let mut sources = Vec::new();
        // `keep_collection` is the selected set executing this very speech.
        let open_collections = sqlx::query!(
            "SELECT id, root_chat_turn_id FROM npc_response_collection              WHERE interaction_group_id = ?1 AND state IN ('collecting', 'selected') AND id IS NOT ?2",
            interaction_group_id,
            keep_collection,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding the interaction interaction group's open collections")?;
        for open in open_collections {
            sources.extend(
                sqlx::query_scalar!(
                    "SELECT message_id FROM npc_response_source WHERE collection_id = ?",
                    open.id,
                )
                .fetch_all(&mut **transaction)
                .await
                .context("carrying an open collection's unanswered messages")?,
            );
            sqlx::query!(
                "UPDATE npc_response_collection SET state = 'superseded' WHERE id = ?",
                open.id
            )
            .execute(&mut **transaction)
            .await
            .context("superseding an open collection")?;
            Self::settle_idle_discussion(transaction, open.root_chat_turn_id).await?;
        }
        sources.extend_from_slice(new_sources);
        sources.sort_unstable();
        sources.dedup();
        let mut roster = Vec::new();
        for source in &sources {
            roster.extend(
                sqlx::query_scalar!(
                    "SELECT npc_agent.character_id AS \"character_id!: i64\" \
                     FROM message \
                     JOIN history_entry ON history_entry.id = message.id \
                     JOIN agent_history ON agent_history.chat_id = history_entry.chat_id \
                     JOIN npc_agent ON npc_agent.agent_id = agent_history.agent_id \
                     JOIN character_interaction_group ON character_interaction_group.character_id = npc_agent.character_id \
                     WHERE message.id = ? AND character_interaction_group.interaction_group_id = ?",
                    source,
                    interaction_group_id,
                )
                .fetch_all(&mut **transaction)
                .await
                .context("finding the NPCs who received the message")?,
            );
        }
        roster.sort_unstable();
        roster.dedup();
        if roster.is_empty() {
            return Ok(());
        }
        let collection_id = sqlx::query_scalar!(
            "INSERT INTO npc_response_collection (root_chat_turn_id, interaction_group_id, scene_revision, state) \
             VALUES (?, ?, ?, 'collecting') RETURNING id",
            root,
            interaction_group_id,
            revision,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("opening a response collection")?;
        for source in sources {
            sqlx::query!(
                "INSERT INTO npc_response_source (collection_id, message_id) VALUES (?, ?)",
                collection_id,
                source,
            )
            .execute(&mut **transaction)
            .await
            .context("recording the messages a collection answers")?;
        }
        for character_id in roster {
            sqlx::query!(
                "INSERT INTO npc_candidate (collection_id, character_id) VALUES (?, ?)",
                collection_id,
                character_id,
            )
            .execute(&mut **transaction)
            .await
            .context("inviting an NPC to answer")?;
        }
        Ok(())
    }

    /// An interaction group's characters moved on, so its unanswered collection no longer applies.
    pub(super) async fn supersede_interaction_group_collections(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE npc_response_collection SET state = 'superseded' \
             WHERE interaction_group_id = ? AND state IN ('collecting', 'selected')",
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .context("superseding a retired interaction interaction group's collection")?;
        Ok(())
    }

    /// A discussion with no open collection has run its course.
    async fn settle_idle_discussion(
        transaction: &mut Transaction<'_, Sqlite>,
        root: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE npc_discussion SET state = 'settled' \
             WHERE root_chat_turn_id = ?1 AND state = 'ready' \
               AND NOT EXISTS (SELECT 1 FROM npc_response_collection WHERE root_chat_turn_id = ?1 \
                               AND state IN ('collecting', 'selected', 'executing'))",
            root,
        )
        .execute(&mut **transaction)
        .await
        .context("settling an idle discussion")?;
        Ok(())
    }

    /// Finish a human turn, making the collections its speech opened eligible with
    /// the budget it spent, or failing them if the turn failed.
    pub async fn finish_chat_turn_with_npc_responses(
        &self,
        chat_turn_id: i64,
        error: Option<&str>,
        spent: u32,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await.context("finishing a human turn")?;
        Self::finish_turn_and_open_discussion(&mut transaction, chat_turn_id, error, spent).await?;
        transaction
            .commit()
            .await
            .context("committing a human turn's end")
    }

    async fn finish_turn_and_open_discussion(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_turn_id: i64,
        error: Option<&str>,
        spent: u32,
    ) -> Result<()> {
        Self::finish_chat_turn_in(transaction, chat_turn_id, error).await?;
        if error.is_some() {
            sqlx::query!(
                "UPDATE npc_response_collection SET state = 'failed'                  WHERE root_chat_turn_id = ? AND state IN ('collecting', 'selected', 'executing')",
                chat_turn_id,
            )
            .execute(&mut **transaction)
            .await
            .context("failing the collections of a failed turn")?;
        } else {
            let spent = i64::from(spent);
            sqlx::query!(
                "INSERT INTO npc_discussion (root_chat_turn_id, spent_total, state)                  SELECT ?1, ?2, 'ready' WHERE EXISTS (SELECT 1 FROM npc_response_collection WHERE root_chat_turn_id = ?1)                  ON CONFLICT(root_chat_turn_id) DO UPDATE SET spent_total = excluded.spent_total",
                chat_turn_id,
                spent,
            )
            .execute(&mut **transaction)
            .await
            .context("saving the discussion budget")?;
        }
        Ok(())
    }

    /// An idle NPC whose time is the earliest takes a turn of its own: a discussion with no
    /// message to answer, whose one candidate is this NPC, decided and executed by the same
    /// steps as a response.
    pub async fn begin_npc_turn(&self, world_id: i64, character_id: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await.context("beginning an NPC turn")?;
        let group = sqlx::query!(
            "SELECT interaction_group.id, interaction_group.scene_revision FROM interaction_group              JOIN character_interaction_group ON character_interaction_group.interaction_group_id = interaction_group.id              WHERE character_interaction_group.character_id = ?",
            character_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .with_context(|| format!("finding the interaction group of NPC {character_id}"))?;
        let root = sqlx::query_scalar!(
            "INSERT INTO chat_turn (world_id, trigger) VALUES (?, 'npc turn') RETURNING id",
            world_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("starting an NPC's own chat turn")?;
        let collection = sqlx::query_scalar!(
            "INSERT INTO npc_response_collection (root_chat_turn_id, interaction_group_id, scene_revision, state)              VALUES (?, ?, ?, 'collecting') RETURNING id",
            root,
            group.id,
            group.scene_revision,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("opening the collection of an NPC asked what to do")?;
        sqlx::query!(
            "INSERT INTO npc_candidate (collection_id, character_id) VALUES (?, ?)",
            collection,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .context("inviting the NPC to take its turn")?;
        Self::finish_turn_and_open_discussion(&mut transaction, root, None, 0).await?;
        transaction
            .commit()
            .await
            .context("committing the start of an NPC turn")
    }

    /// The NPC's own facts and what it can see where it stands.
    pub async fn npc_scene(&self, character_id: i64) -> Result<NpcScene> {
        let you = sqlx::query!(
            "SELECT character.name, character.description, character.background, character.motive,                     character.ambition, location.id AS location_id, location.name AS location,                     location.description AS location_description, character_interaction_group.interaction_group_id              FROM character              JOIN character_interaction_group ON character_interaction_group.character_id = character.id              JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id              JOIN location ON location.id = interaction_group.location_id              WHERE character.id = ? AND character.role = 'npc'",
            character_id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("loading NPC {character_id}'s surroundings"))?;
        let present = sqlx::query_as!(
            PersonRow,
            "SELECT character.name, character.description FROM character_interaction_group              JOIN character ON character.id = character_interaction_group.character_id              WHERE character_interaction_group.interaction_group_id = ? AND character.id <> ? AND character.deleted = 0 ORDER BY character.id",
            you.interaction_group_id,
            character_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading who is present")?
        .into_iter()
        .map(|row| Person {
            name: row.name,
            description: row.description,
        })
        .collect();
        Ok(NpcScene {
            you: Person {
                name: you.name,
                description: you.description,
            },
            background: you.background,
            motive: you.motive,
            ambition: you.ambition,
            location: you.location,
            location_description: you.location_description,
            items: Self::location_items(&self.pool, you.location_id).await?,
            inventory: Self::character_items(&self.pool, character_id).await?,
            present,
        })
    }

    /// How many inferences the discussion has already spent.
    pub async fn discussion_spent(&self, root_chat_turn_id: i64) -> Result<u32> {
        let spent = sqlx::query_scalar!(
            "SELECT spent_total FROM npc_discussion WHERE root_chat_turn_id = ?",
            root_chat_turn_id,
        )
        .fetch_one(&self.pool)
        .await
        .context("loading the discussion budget")?;
        u32::try_from(spent).context("discussion budget exceeds u32")
    }

    /// The next finite NPC step for this world, if any work is eligible.
    /// The next step of NPC work, leaving out interaction groups where a player has a hand
    /// raised, so one held interaction group never blocks another interaction group's turn.
    pub async fn next_npc_step(
        &self,
        world_id: i64,
        held_interaction_groups: &[i64],
    ) -> Result<Option<NpcResponseStep>> {
        let held_interaction_groups = serde_json::to_string(held_interaction_groups)
            .context("encoding held interaction interaction groups")?;
        let Some(row) = sqlx::query!(
            "SELECT npc_response_collection.id, npc_response_collection.root_chat_turn_id, npc_response_collection.interaction_group_id, \
                    npc_response_collection.state, npc_response_collection.scene_revision, \
                    interaction_group.scene_revision AS current_revision \
             FROM npc_response_collection \
             JOIN interaction_group ON interaction_group.id = npc_response_collection.interaction_group_id \
             JOIN npc_discussion ON npc_discussion.root_chat_turn_id = npc_response_collection.root_chat_turn_id \
             WHERE interaction_group.world_id = ? AND interaction_group.retired_at IS NULL \
               AND npc_response_collection.interaction_group_id NOT IN (SELECT value FROM json_each(?)) \
               AND npc_response_collection.state IN ('collecting', 'selected') \
               AND npc_discussion.state = 'ready'                AND (npc_response_collection.state = 'selected' OR NOT EXISTS (                    SELECT 1 FROM npc_response_collection AS earlier                    WHERE earlier.interaction_group_id = npc_response_collection.interaction_group_id                      AND earlier.state IN ('selected', 'executing'))) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM npc_response_source \
                   JOIN message ON message.id = npc_response_source.message_id \
                   LEFT JOIN inference ON inference.id = message.source_inference_id \
                   JOIN chat_turn ON chat_turn.id = COALESCE(message.trigger_chat_turn_id, inference.chat_turn_id) \
                   WHERE npc_response_source.collection_id = npc_response_collection.id \
                     AND (chat_turn.finished_at IS NULL OR chat_turn.error IS NOT NULL)) \
             ORDER BY npc_response_collection.id LIMIT 1",
            world_id,
            held_interaction_groups,
        )
        .fetch_optional(&self.pool)
        .await
        .context("looking for eligible NPC work")?
        else {
            return Ok(None);
        };
        let collection = ResponseCollection {
            id: row.id,
            root_chat_turn_id: row.root_chat_turn_id,
            interaction_group_id: row.interaction_group_id,
            world_id,
        };
        if row.scene_revision != row.current_revision {
            return Ok(Some(NpcResponseStep::Refresh(collection)));
        }
        if row.state == "selected" {
            return Ok(Some(NpcResponseStep::Execute(collection)));
        }
        let waiting = sqlx::query_scalar!(
            "SELECT character_id FROM npc_candidate \
             WHERE collection_id = ? AND decision_agent_turn_id IS NULL \
             ORDER BY character_id LIMIT 1",
            collection.id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("looking for a waiting NPC")?;
        Ok(Some(match waiting {
            Some(character_id) => NpcResponseStep::Decide {
                collection,
                character_id,
            },
            None => NpcResponseStep::Select(collection),
        }))
    }

    /// A step of an NPC asked what to do failed: the NPC ends its turn, so the failure does not recur at
    /// the same time. A response to speech has no such turn to end.
    pub async fn end_failed_npc_turns(&self, collection: &ResponseCollection) -> Result<()> {
        let candidates = sqlx::query_scalar!(
            "SELECT character_id FROM npc_candidate WHERE collection_id = ?1 \
               AND NOT EXISTS (SELECT 1 FROM npc_response_source WHERE collection_id = ?1)",
            collection.id,
        )
        .fetch_all(&self.pool)
        .await
        .context("finding the NPCs whose question failed")?;
        for character_id in candidates {
            self.end_turn(character_id).await?;
        }
        Ok(())
    }

    /// The scene changed under an open collection: answer the same speech afresh,
    /// for whoever is still present.
    pub async fn recollect_responses(&self, collection: &ResponseCollection) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("refreshing a stale collection")?;
        let revision = sqlx::query_scalar!(
            "SELECT scene_revision FROM interaction_group WHERE id = ?",
            collection.interaction_group_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading the interaction interaction group's scene revision")?;
        Self::replace_pending_npc_responses(
            &mut transaction,
            collection.interaction_group_id,
            collection.root_chat_turn_id,
            revision,
            None,
            &[],
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing a refreshed collection")
    }

    /// Begin one NPC's decision: its own chat turn, caused by the speech it
    /// answers, and its decision agent turn, attached to the candidate.
    pub async fn claim_npc_decision(
        &self,
        collection: &ResponseCollection,
        character_id: i64,
    ) -> Result<DecisionClaim> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("claiming an NPC decision")?;
        let chat_turn_id = Self::begin_caused_chat_turn(
            &mut transaction,
            collection.world_id,
            "npc response",
            Cause::Received {
                collection_id: collection.id,
                by: Some(character_id),
            },
        )
        .await?;
        let agent_id = sqlx::query_scalar!(
            "SELECT agent_id FROM npc_agent WHERE character_id = ?",
            character_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("finding the NPC's agent")?;
        let chat_id = super::history::chat_for_agent(&mut transaction, agent_id).await?;
        let agent_turn_id = sqlx::query_scalar!(
            "INSERT INTO agent_turn (chat_turn_id, agent_id, chat_id) VALUES (?, ?, ?) RETURNING id",
            chat_turn_id,
            agent_id,
            chat_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("starting the decision agent turn")?;
        let claimed = sqlx::query!(
            "UPDATE npc_candidate SET decision_agent_turn_id = ? \
             WHERE collection_id = ? AND character_id = ? AND decision_agent_turn_id IS NULL",
            agent_turn_id,
            collection.id,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .context("attaching the decision to its candidate")?;
        ensure!(
            claimed.rows_affected() == 1,
            "NPC {character_id} was already claimed in collection {}",
            collection.id
        );
        let unprompted = sqlx::query_scalar!(
            "SELECT NOT EXISTS (SELECT 1 FROM npc_response_source WHERE collection_id = ?) AS \"unprompted!: bool\"",
            collection.id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("telling an NPC asked what to do from a response")?;
        transaction
            .commit()
            .await
            .context("committing a decision claim")?;
        Ok(DecisionClaim {
            unprompted,
            root_chat_turn_id: collection.root_chat_turn_id,
            chat_turn_id,
            agent_turn_id,
            chat: AgentChat {
                world_id: collection.world_id,
                agent_id,
                chat_id,
            },
        })
    }

    /// A chat turn caused by what a collection answers: the messages it received
    /// (only the one NPC's own, for that NPC's decision), or the winners'
    /// proposals.
    async fn begin_caused_chat_turn(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        trigger: &str,
        cause: Cause<'_>,
    ) -> Result<i64> {
        let chat_turn_id = sqlx::query_scalar!(
            "INSERT INTO chat_turn (world_id, trigger) VALUES (?, ?) RETURNING id",
            world_id,
            trigger,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("starting {trigger} chat turn in world {world_id}"))?;
        match cause {
            Cause::Proposals(proposals) => {
                for proposal in proposals {
                    sqlx::query!(
                        "INSERT INTO chat_turn_cause (child_chat_turn_id, source_tool_execution_id) VALUES (?, ?)",
                        chat_turn_id,
                        proposal,
                    )
                    .execute(&mut **transaction)
                    .await
                    .context("linking a chat turn to the proposal it executes")?;
                }
            }
            Cause::Received { collection_id, by } => {
                let messages = sqlx::query_scalar!(
                    "SELECT npc_response_source.message_id FROM npc_response_source \
                     JOIN history_entry ON history_entry.id = npc_response_source.message_id \
                     JOIN agent_history ON agent_history.chat_id = history_entry.chat_id \
                     JOIN npc_agent ON npc_agent.agent_id = agent_history.agent_id \
                     WHERE npc_response_source.collection_id = ?1 \
                       AND (?2 IS NULL OR npc_agent.character_id = ?2)",
                    collection_id,
                    by,
                )
                .fetch_all(&mut **transaction)
                .await
                .context("loading the messages the collection answers")?;
                for message in messages {
                    sqlx::query!(
                        "INSERT INTO chat_turn_cause (child_chat_turn_id, source_message_id) VALUES (?, ?)",
                        chat_turn_id,
                        message,
                    )
                    .execute(&mut **transaction)
                    .await
                    .context("linking a chat turn to the message that caused it")?;
                }
            }
        }
        Ok(chat_turn_id)
    }

    /// Record a valid decision's result in the NPC's history and finish its
    /// agent turn and chat turn, with the discussion's budget checkpoint, in one
    /// transaction.
    pub async fn finish_npc_decision(
        &self,
        claim: &DecisionClaim,
        inference_id: i64,
        call: &ToolCall,
        result: &str,
        spent: u32,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("finishing an NPC decision")?;
        Self::record_decision_call(
            &mut transaction,
            claim.chat.chat_id,
            claim.agent_turn_id,
            inference_id,
            call,
            result,
        )
        .await?;
        Self::finish_chat_turn_in(&mut transaction, claim.chat_turn_id, None).await?;
        Self::save_discussion_budget(&mut transaction, claim.root_chat_turn_id, spent).await?;
        transaction
            .commit()
            .await
            .context("committing an NPC decision")
    }

    /// Give an NPC's decision call its result in the NPC's history and end the
    /// agent turn that asked for it. Returns the call's tool execution.
    async fn record_decision_call(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        agent_turn_id: i64,
        inference_id: i64,
        call: &ToolCall,
        result: &str,
    ) -> Result<i64> {
        let execution_id = Self::record_call_result(
            transaction,
            chat_id,
            inference_id,
            call,
            result,
            "completed",
        )
        .await?;
        sqlx::query!(
            "UPDATE agent_turn SET finished_at = CURRENT_TIMESTAMP, outcome = 'settled' WHERE id = ?",
            agent_turn_id,
        )
        .execute(&mut **transaction)
        .await
        .context("finishing the decision agent turn")?;
        Ok(execution_id)
    }

    /// Give a decision call its result in the NPC's history, with the execution's `status`.
    async fn record_call_result(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        inference_id: i64,
        call: &ToolCall,
        result: &str,
        status: &str,
    ) -> Result<i64> {
        let execution_id = sqlx::query_scalar!(
            "INSERT INTO tool_execution (inference_id, ordinal, status) VALUES (?, 0, 'running') RETURNING id",
            inference_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("recording the decision call")?;
        let (_, content_id) = Self::insert_message(
            transaction,
            chat_id,
            &Message::tool_result(call.id.clone(), result.to_string()),
            Some(inference_id),
            Some(execution_id),
            None,
            crate::inspection::MessageOrigin::Conversation,
        )
        .await?;
        sqlx::query!(
            "UPDATE tool_execution SET status = ?, result_content_id = ?, \
             finished_at = CURRENT_TIMESTAMP WHERE id = ?",
            status,
            content_id,
            execution_id,
        )
        .execute(&mut **transaction)
        .await
        .context("completing the decision call")?;
        Ok(execution_id)
    }

    /// An NPC's decision was refused: the call gets the error as its result and the agent turn
    /// stays open, so the NPC is asked again from the same history.
    pub async fn reject_npc_decision(
        &self,
        claim: &DecisionClaim,
        inference_id: i64,
        call: &ToolCall,
        error: &str,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("rejecting an NPC decision")?;
        Self::record_call_result(
            &mut transaction,
            claim.chat.chat_id,
            inference_id,
            call,
            error,
            "rejected",
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing a rejected NPC decision")
    }

    /// Test setup: something an NPC was told before its first decision, stored as the GM's
    /// narration to it is.
    #[cfg(test)]
    pub(crate) async fn seed_npc_narration(&self, character_id: i64, text: &str) -> Result<()> {
        let chat = self.npc_chat(character_id).await?;
        let mut transaction = self.pool.begin().await?;
        Self::insert_message(
            &mut transaction,
            chat.chat_id,
            &Message::text(crate::llm::Role::Narration, text),
            None,
            None,
            None,
            crate::inspection::MessageOrigin::Conversation,
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// The history an NPC reads and writes.
    pub async fn npc_chat(&self, character_id: i64) -> Result<AgentChat> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("finding an NPC's history")?;
        let row = sqlx::query!(
            "SELECT npc_agent.agent_id, agent.world_id FROM npc_agent \
             JOIN agent ON agent.id = npc_agent.agent_id WHERE npc_agent.character_id = ?",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("finding the NPC's agent")?
        .with_context(|| format!("character {character_id} is not an NPC"))?;
        let chat_id = super::history::chat_for_agent(&mut transaction, row.agent_id).await?;
        Ok(AgentChat {
            world_id: row.world_id,
            agent_id: row.agent_id,
            chat_id,
        })
    }

    /// Record an NPC's answer to an InterventionCheck: the decision call and
    /// its result, ending the agent turn that asked. Returns the call's tool
    /// execution, which a proposed reaction is requested by.
    pub async fn record_reaction(
        &self,
        chat: AgentChat,
        agent_turn_id: i64,
        inference_id: i64,
        call: &ToolCall,
        result: &str,
    ) -> Result<i64> {
        let mut transaction = self.pool.begin().await.context("recording a reaction")?;
        let execution_id = Self::record_decision_call(
            &mut transaction,
            chat.chat_id,
            agent_turn_id,
            inference_id,
            call,
            result,
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing a reaction")?;
        Ok(execution_id)
    }

    /// An NPC's answer to an InterventionCheck failed: close any call of its
    /// inference that got no result and end the agent turn with the real error.
    pub async fn fail_reaction(
        &self,
        agent_turn_id: i64,
        inference_id: Option<i64>,
        error: &str,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await.context("failing a reaction")?;
        if let Some(inference_id) = inference_id {
            Self::close_tool_calls(
                &mut transaction,
                inference_id,
                &CallClosure::Failed {
                    failing_execution_id: None,
                    error,
                },
            )
            .await?;
        }
        sqlx::query!(
            "UPDATE agent_turn SET finished_at = CURRENT_TIMESTAMP, outcome = 'error' \
             WHERE id = ? AND finished_at IS NULL",
            agent_turn_id,
        )
        .execute(&mut *transaction)
        .await
        .context("ending the failed reaction")?;
        transaction
            .commit()
            .await
            .context("committing a failed reaction")
    }

    /// Submit a selected NPC reaction to the GM as a pending action of its own.
    pub async fn create_reaction_action(
        &self,
        world_id: i64,
        character_id: i64,
        chat_turn_id: i64,
        requesting_tool_execution_id: i64,
        (tool, arguments): (&str, &str),
        reacts_to: Option<i64>,
    ) -> Result<PendingAction> {
        let pending = self
            .create_pending_action(
                &CharacterActor {
                    world_id,
                    character_id,
                },
                chat_turn_id,
                requesting_tool_execution_id,
                tool,
                arguments,
            )
            .await?;
        if let Some(action_id) = reacts_to {
            sqlx::query!(
                "UPDATE pending_action SET reacts_to = ? WHERE world_id = ? AND id = ?",
                action_id,
                world_id,
                pending.id,
            )
            .execute(&self.pool)
            .await
            .context("linking a reaction to its action")?;
        }
        Ok(pending)
    }

    async fn save_discussion_budget(
        transaction: &mut Transaction<'_, Sqlite>,
        root: i64,
        spent: u32,
    ) -> Result<()> {
        let spent = i64::from(spent);
        sqlx::query!(
            "UPDATE npc_discussion SET spent_total = ? WHERE root_chat_turn_id = ?",
            spent,
            root,
        )
        .execute(&mut **transaction)
        .await
        .context("saving the discussion budget")?;
        Ok(())
    }

    /// A step failed: preserve what committed, end the step's records with the
    /// real error, and fail the discussion and its remaining collections. `calls`
    /// names a decision inference whose tool call got no result.
    pub async fn fail_npc_discussion(
        &self,
        root_chat_turn_id: i64,
        failing_chat_turn_id: i64,
        unfinished: Option<(i64, Option<i64>)>,
        error: &str,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("failing an NPC discussion")?;
        if let Some((agent_turn_id, inference_id)) = unfinished {
            if let Some(inference_id) = inference_id {
                Self::close_tool_calls(
                    &mut transaction,
                    inference_id,
                    &CallClosure::Failed {
                        failing_execution_id: None,
                        error,
                    },
                )
                .await?;
            }
            sqlx::query!(
                "UPDATE agent_turn SET finished_at = CURRENT_TIMESTAMP, outcome = 'error' \
                 WHERE id = ? AND finished_at IS NULL",
                agent_turn_id,
            )
            .execute(&mut *transaction)
            .await
            .context("ending the failed agent turn")?;
        }
        Self::finish_chat_turn_in(&mut transaction, failing_chat_turn_id, Some(error)).await?;
        sqlx::query!(
            "UPDATE npc_discussion SET state = 'failed', failure_chat_turn_id = ? \
             WHERE root_chat_turn_id = ? AND state <> 'failed'",
            failing_chat_turn_id,
            root_chat_turn_id,
        )
        .execute(&mut *transaction)
        .await
        .context("failing the discussion")?;
        sqlx::query!(
            "UPDATE npc_response_collection SET state = 'failed' \
             WHERE root_chat_turn_id = ? AND state IN ('collecting', 'selected', 'executing')",
            root_chat_turn_id,
        )
        .execute(&mut *transaction)
        .await
        .context("failing the discussion's collections")?;
        transaction
            .commit()
            .await
            .context("committing a failed discussion")
    }

    /// Stop a discussion whose step failed before it had a chat turn of its
    /// own to carry the error. The failure becomes a finished, failed chat turn
    /// caused by the speech the collection answers, so players see it where that
    /// speech was said. Returns that chat turn, or `None` if the discussion had
    /// already failed.
    pub async fn ensure_discussion_failed(
        &self,
        collection: &ResponseCollection,
        error: &str,
    ) -> Result<Option<i64>> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("failing an NPC discussion")?;
        let state = sqlx::query_scalar!(
            "SELECT state FROM npc_discussion WHERE root_chat_turn_id = ?",
            collection.root_chat_turn_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading the discussion")?;
        let failure = if state == "failed" {
            None
        } else {
            let chat_turn_id = Self::begin_caused_chat_turn(
                &mut transaction,
                collection.world_id,
                "npc discussion failed",
                Cause::Received {
                    collection_id: collection.id,
                    by: None,
                },
            )
            .await?;
            Self::finish_chat_turn_in(&mut transaction, chat_turn_id, Some(error)).await?;
            sqlx::query!(
                "UPDATE npc_discussion SET state = 'failed', failure_chat_turn_id = ? WHERE root_chat_turn_id = ?",
                chat_turn_id,
                collection.root_chat_turn_id,
            )
            .execute(&mut *transaction)
            .await
            .context("failing the discussion")?;
            Some(chat_turn_id)
        };
        sqlx::query!(
            "UPDATE npc_response_collection SET state = 'failed' WHERE root_chat_turn_id = ? AND state IN ('collecting', 'selected', 'executing')",
            collection.root_chat_turn_id,
        )
        .execute(&mut *transaction)
        .await
        .context("failing the discussion's collections")?;
        transaction
            .commit()
            .await
            .context("committing a failed discussion")?;
        Ok(failure)
    }

    async fn collected_decisions(&self, collection_id: i64) -> Result<Vec<Decided>> {
        let rows = sqlx::query!(
            "SELECT npc_candidate.character_id, inference.output AS \"output!: i64\" \
             FROM npc_candidate \
             JOIN inference ON inference.id = (SELECT latest.id FROM inference AS latest \
                           WHERE latest.agent_turn_id = npc_candidate.decision_agent_turn_id \
                             AND latest.output IS NOT NULL ORDER BY latest.ordinal DESC LIMIT 1) \
             WHERE npc_candidate.collection_id = ? \
             ORDER BY npc_candidate.character_id",
            collection_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading the collection's decisions")?;
        let mut decided = Vec::with_capacity(rows.len());
        for row in rows {
            let (MessageContent::ToolCalls(calls), _) = self.recorded_content(row.output).await?
            else {
                bail!(
                    "NPC {}'s recorded decision is not a tool call",
                    row.character_id
                );
            };
            let (_, decision) = Decision::parse(&Content::ToolCalls(calls))
                .with_context(|| format!("decoding NPC {}'s decision", row.character_id))?;
            decided.push(Decided {
                character_id: row.character_id,
                decision,
            });
        }
        Ok(decided)
    }

    /// Choose the winners of a fully gathered collection: the highest eagerness.
    /// Proposals tied at that level that are all speech win together; any other
    /// tie is broken at random (user_declarations.md, "Example actions and
    /// reactions"). A collection where nobody proposed ends without further work.
    pub async fn select_winning_responses(&self, collection: &ResponseCollection) -> Result<()> {
        let decided = self.collected_decisions(collection.id).await?;
        let top = decided
            .iter()
            .filter_map(|candidate| match &candidate.decision {
                Decision::Propose(proposal) => Some(proposal.eagerness),
                Decision::Nothing | Decision::EndTurn => None,
            })
            .max();
        let tied: Vec<(i64, bool)> = decided
            .iter()
            .filter_map(|candidate| match &candidate.decision {
                Decision::Propose(proposal) if Some(proposal.eagerness) == top => {
                    Some((candidate.character_id, proposal.tool == "speak"))
                }
                _ => None,
            })
            .collect();
        let winners: Vec<i64> = if tied.iter().all(|(_, speech)| *speech) {
            tied.iter().map(|(character_id, _)| *character_id).collect()
        } else {
            tied.choose(&mut rand::rng())
                .map(|(character_id, _)| *character_id)
                .into_iter()
                .collect()
        };
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("selecting a collection's winners")?;
        for character_id in &winners {
            sqlx::query!(
                "UPDATE npc_candidate SET selected = 1 WHERE collection_id = ? AND character_id = ?",
                collection.id,
                character_id,
            )
            .execute(&mut *transaction)
            .await
            .context("marking a winner")?;
        }
        let state = if winners.is_empty() {
            "settled"
        } else {
            "selected"
        };
        let moved = sqlx::query!(
            "UPDATE npc_response_collection SET state = ? WHERE id = ? AND state = 'collecting'",
            state,
            collection.id,
        )
        .execute(&mut *transaction)
        .await
        .context("advancing the collection")?;
        ensure!(
            moved.rows_affected() == 1,
            "collection {} changed while selecting",
            collection.id
        );
        if winners.is_empty() {
            Self::settle_idle_discussion(&mut transaction, collection.root_chat_turn_id).await?;
        }
        transaction
            .commit()
            .await
            .context("committing a collection's selection")
    }

    /// Start taking the next selected utterance to the GM: its own chat turn,
    /// caused by the NPC's proposal, with the proposal submitted as a pending
    /// action for that NPC.
    pub async fn claim_npc_execution(
        &self,
        collection: &ResponseCollection,
    ) -> Result<ExecutionClaim> {
        let decided = self.collected_decisions(collection.id).await?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("claiming a collection's execution")?;
        let moved = sqlx::query!(
            "UPDATE npc_response_collection SET state = 'executing' WHERE id = ? AND state = 'selected'",
            collection.id,
        )
        .execute(&mut *transaction)
        .await
        .context("starting the collection's execution")?;
        ensure!(
            moved.rows_affected() == 1,
            "collection {} is not selected",
            collection.id
        );
        let selected = sqlx::query_scalar!(
            "SELECT character_id FROM npc_candidate WHERE collection_id = ? AND selected = 1              ORDER BY character_id",
            collection.id,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("listing the selected responses")?;
        let character_id = sqlx::query_scalar!(
            "SELECT character_id FROM npc_candidate              WHERE collection_id = ? AND selected = 1 AND execution_chat_turn_id IS NULL              ORDER BY character_id LIMIT 1",
            collection.id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .context("finding the next selected response")?
        .with_context(|| format!("collection {} has no selected response left", collection.id))?;
        let Some(Decision::Propose(proposal)) = decided
            .into_iter()
            .find(|candidate| candidate.character_id == character_id)
            .map(|candidate| candidate.decision)
        else {
            bail!("selected NPC {character_id} has no proposal");
        };
        let execution_id = sqlx::query_scalar!(
            "SELECT tool_execution.id FROM npc_candidate              JOIN inference ON inference.id = (SELECT latest.id FROM inference AS latest WHERE latest.agent_turn_id = npc_candidate.decision_agent_turn_id AND latest.output IS NOT NULL ORDER BY latest.ordinal DESC LIMIT 1)              JOIN tool_execution ON tool_execution.inference_id = inference.id AND tool_execution.ordinal = 0              WHERE npc_candidate.collection_id = ? AND npc_candidate.character_id = ?",
            collection.id,
            character_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("finding the proposal's call")?;
        let chat_turn_id = Self::begin_caused_chat_turn(
            &mut transaction,
            collection.world_id,
            "npc speech",
            Cause::Proposals(&[execution_id]),
        )
        .await?;
        sqlx::query!(
            "UPDATE npc_candidate SET execution_chat_turn_id = ? WHERE collection_id = ? AND character_id = ?",
            chat_turn_id,
            collection.id,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .context("recording the execution chat turn")?;
        let pending = Self::create_pending_action_in(
            &mut transaction,
            &CharacterActor {
                world_id: collection.world_id,
                character_id,
            },
            chat_turn_id,
            execution_id,
            (proposal.tool.as_str(), &proposal.arguments),
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing a collection's execution claim")?;
        Ok(ExecutionClaim {
            collection_id: collection.id,
            root_chat_turn_id: collection.root_chat_turn_id,
            chat_turn_id,
            pending,
            tied: selected.len() > 1,
        })
    }

    /// The GM has dealt with this utterance: end the step with the
    /// discussion's budget checkpoint. The collection stays selected while chosen
    /// responses remain.
    pub async fn finish_npc_execution(&self, claim: &ExecutionClaim, spent: u32) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("finishing a collection's execution")?;
        Self::finish_chat_turn_in(&mut transaction, claim.chat_turn_id, None).await?;
        sqlx::query!(
            "UPDATE npc_response_collection SET state = CASE WHEN EXISTS (                  SELECT 1 FROM npc_candidate WHERE collection_id = ?1 AND selected = 1                    AND execution_chat_turn_id IS NULL) THEN 'selected' ELSE 'settled' END              WHERE id = ?1 AND state = 'executing'",
            claim.collection_id,
        )
        .execute(&mut *transaction)
        .await
        .context("returning the collection to the worker")?;
        Self::save_discussion_budget(&mut transaction, claim.root_chat_turn_id, spent).await?;
        Self::settle_idle_discussion(&mut transaction, claim.root_chat_turn_id).await?;
        transaction
            .commit()
            .await
            .context("committing a collection's execution")
    }
}

#[derive(sqlx::FromRow)]
struct PersonRow {
    name: String,
    description: String,
}
