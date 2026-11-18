//! The shared raw-history backbone: allocating positions, indexing entries,
//! and traversing bounded source chats. design.md's Chat schema and
//! "Raw history queries traverse bounded source chats, then their own
//! entries in position order" define the contract this module implements
//! once, so context assembly (live prompt parts) and raw inspection paging both
//! walk the same selector instead of duplicating chat logic.

use anyhow::{Context, Result, ensure};
use sqlx::{FromRow, Sqlite, SqliteConnection, Transaction};

use super::Store;

/// A character in a chat, by the ID that identifies them and the name a model reads.
struct Member {
    id: i64,
    name: String,
}

// `PositionRange` and `PromptPart` live in `crate::inspection` (shared with the
// browser); re-export the range since this module builds and consumes it.
pub use crate::inspection::PositionRange;
use crate::inspection::PromptPart;

/// One chat proven to belong to one world and agent. The Store resolves this
/// once at the boundary where a caller selects a history; all later readers
/// receive the proof rather than raw IDs they would need to validate again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentChat {
    pub(super) world_id: i64,
    pub(super) agent_id: i64,
    pub(super) chat_id: i64,
}

impl AgentChat {
    pub fn agent_id(self) -> i64 {
        self.agent_id
    }

    pub fn world_id(self) -> i64 {
        self.world_id
    }

    pub fn chat_id(self) -> i64 {
        self.chat_id
    }
}

/// An immutable snapshot of an [`AgentChat`] for a raw-history page. It is
/// intentionally private: browser data becomes one only after `resume`
/// validates its owner, cut and next key against the selected history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawCursor {
    chat: AgentChat,
    cut: i64,
    next_chat_id: i64,
    next_position: i64,
    /// Pages the entries strictly before `(next_chat_id, next_position)`
    /// instead of the entries from it onwards.
    backward: bool,
}

impl RawCursor {
    pub(super) fn chat(self) -> AgentChat {
        self.chat
    }

    pub(super) fn cut(self) -> i64 {
        self.cut
    }
}

/// One entry kind stored in `history_entry.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Message,
    Inference,
    Summary,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            EntryKind::Message => "message",
            EntryKind::Inference => "inference",
            EntryKind::Summary => "summary",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "message" => EntryKind::Message,
            "inference" => EntryKind::Inference,
            "summary" => EntryKind::Summary,
            other => anyhow::bail!("unknown history_entry kind {other}"),
        })
    }
}

/// One row of the raw history index, resolved to its chat/position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: i64,
    pub chat_id: i64,
    pub position: i64,
    pub kind: EntryKind,
}

#[derive(Debug, FromRow)]
struct HistoryEntryRow {
    id: i64,
    chat_id: i64,
    position: i64,
    kind: String,
}

impl TryFrom<HistoryEntryRow> for HistoryEntry {
    type Error = anyhow::Error;

    fn try_from(row: HistoryEntryRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            chat_id: row.chat_id,
            position: row.position,
            kind: EntryKind::parse(&row.kind)?,
        })
    }
}

impl Store {
    /// Allocate the next position in `chat_id` and return it, using
    /// UPDATE...RETURNING so concurrent writers to the same chat serialize
    /// on the row rather than racing a separate SELECT MAX.
    pub(super) async fn allocate_position(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
    ) -> Result<i64> {
        let position: i64 = sqlx::query_scalar!(
            "UPDATE chat SET next_position = next_position + 1 \
             WHERE id = ? RETURNING next_position - 1",
            chat_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .with_context(|| format!("allocating history position on chat {chat_id}"))?
        .with_context(|| format!("history chat {chat_id} does not exist"))?;
        Ok(position)
    }

    /// Insert one `history_entry` row at an already-allocated position and
    /// return its id, which the caller's typed row (message, inference, or
    /// summary activation)
    /// reuses as its own primary key.
    pub(super) async fn insert_history_entry(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        position: i64,
        kind: EntryKind,
    ) -> Result<i64> {
        let kind = kind.as_str();
        let result = sqlx::query!(
            "INSERT INTO history_entry (chat_id, position, kind) VALUES (?, ?, ?)",
            chat_id,
            position,
            kind,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("inserting history entry on chat {chat_id}"))?;
        Ok(result.last_insert_rowid())
    }

    /// Allocate a position and insert its history_entry in one step, the
    /// common case for every producer (message append, inference start,
    /// summary activation).
    pub(super) async fn append_history_entry(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        kind: EntryKind,
    ) -> Result<(i64, i64)> {
        let position = Self::allocate_position(transaction, chat_id).await?;
        let id = Self::insert_history_entry(transaction, chat_id, position, kind).await?;
        Ok((id, position))
    }

    /// Every chat reachable from `head`, each bounded to the furthest
    /// position any path from `head` reaches it through (several paths to
    /// one chat collapse to its longest prefix - the union of prefixes -
    /// so nothing downstream needs to deduplicate), in ancestor-first order.
    /// One query: `chat_source`'s keys guarantee every source exists,
    /// shares this chat's agent and has a strictly smaller id, so a plain
    /// `ORDER BY chat_id` is already a valid topological (ancestors-first)
    /// order, and the recursion always terminates without a visited-set of
    /// its own.
    async fn reach(&self, chat: AgentChat, cut: i64) -> Result<Vec<(i64, i64)>> {
        // The seed is two Rust integers; source keys/cuts are NOT NULL. Every
        // aggregate interaction group therefore contains at least one non-null cut.
        let rows = sqlx::query!(
            "WITH RECURSIVE reach(chat_id, cut) AS ( \
                 SELECT ?, ? \
                 UNION \
                 SELECT p.source_chat_id, p.through_position \
                 FROM chat_source p JOIN reach r ON p.chat_id = r.chat_id \
             ) \
             SELECT chat_id AS \"chat_id!: i64\", MAX(cut) AS \"cut!: i64\" FROM reach GROUP BY chat_id ORDER BY chat_id",
            chat.chat_id,
            cut,
        )
        .map(|row| (row.chat_id, row.cut))
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("computing reach of chat {}", chat.chat_id))?;
        Ok(rows)
    }

    /// One page of raw history entries reachable from the cursor's fixed
    /// head, ancestor-first
    /// then by position (`reach`'s order), selected and paged entirely in
    /// SQL: `after` resumes a keyset scan at `(chat_id, position)` rather
    /// than loading and re-slicing every entry on every page. Inference
    /// entries remain present so the raw history can link to every recorded
    /// model call, including tool-only calls. Returns up to `limit` entries plus, when there are
    /// more, the `(chat_id, position)` to resume after.
    ///
    /// The cursor's next position must be within its head's reach; a stale or
    /// foreign cursor is rejected rather than silently treated as end-of-history.
    pub async fn raw_page(
        &self,
        cursor: RawCursor,
        limit: i64,
    ) -> Result<(Vec<HistoryEntry>, Option<(i64, i64)>)> {
        let limit_plus_one = limit + 1;
        let reach = serde_json::to_string(&self.reach(cursor.chat, cursor.cut).await?)
            .context("serializing raw history reach")?;
        if cursor.backward {
            // The `limit` entries just before the cursor, still oldest first.
            let mut rows = sqlx::query_as::<_, HistoryEntryRow>(
                "WITH bounded AS ( \
                     SELECT json_extract(value, '$[0]') AS chat_id, \
                            json_extract(value, '$[1]') AS cut \
                     FROM json_each(?) \
                 ) \
                 SELECT history_entry.id, history_entry.chat_id, history_entry.position, history_entry.kind \
                 FROM history_entry \
                 JOIN bounded ON bounded.chat_id = history_entry.chat_id \
                     AND history_entry.position <= bounded.cut \
                 WHERE (history_entry.chat_id < ? \
                          OR (history_entry.chat_id = ? AND history_entry.position < ?)) \
                 ORDER BY history_entry.chat_id DESC, history_entry.position DESC \
                 LIMIT ?",
            )
            .bind(&reach)
            .bind(cursor.next_chat_id)
            .bind(cursor.next_chat_id)
            .bind(cursor.next_position)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .with_context(|| {
                format!("loading earlier raw history from chat {}", cursor.chat.chat_id)
            })?;
            rows.reverse();
            let entries = rows
                .into_iter()
                .map(HistoryEntry::try_from)
                .collect::<Result<_>>()?;
            return Ok((entries, None));
        }
        let rows = sqlx::query_as!(
            HistoryEntryRow,
            "WITH bounded AS ( \
                 SELECT json_extract(value, '$[0]') AS chat_id, \
                        json_extract(value, '$[1]') AS cut \
                 FROM json_each(?) \
             ) \
             SELECT history_entry.id, history_entry.chat_id, history_entry.position, history_entry.kind \
             FROM history_entry \
             JOIN bounded ON bounded.chat_id = history_entry.chat_id \
                 AND history_entry.position <= bounded.cut \
             WHERE (history_entry.chat_id > ? \
                      OR (history_entry.chat_id = ? AND history_entry.position >= ?)) \
             ORDER BY history_entry.chat_id, history_entry.position \
             LIMIT ?",
            reach,
            cursor.next_chat_id,
            cursor.next_chat_id,
            cursor.next_position,
            limit_plus_one,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading raw history page from chat {}", cursor.chat.chat_id))?;
        let mut entries: Vec<HistoryEntry> = rows
            .into_iter()
            .map(HistoryEntry::try_from)
            .collect::<Result<_>>()?;
        let next = if entries.len()
            > usize::try_from(limit).context("raw history page limit must not be negative")?
        {
            let next_entry = entries.pop().expect("checked len above");
            Some((next_entry.chat_id, next_entry.position))
        } else {
            None
        };
        Ok((entries, next))
    }

    /// Whether `entry` is the very first entry of the cursor's history, so
    /// nothing earlier remains to page back to.
    pub(super) async fn starts_history(
        &self,
        cursor: RawCursor,
        entry: HistoryEntry,
    ) -> Result<bool> {
        let first_chat = self
            .reach(cursor.chat, cursor.cut)
            .await?
            .first()
            .map(|(chat_id, _)| *chat_id);
        Ok(first_chat == Some(entry.chat_id) && entry.position == 0)
    }

    /// The characters a chat belongs to: as recorded when it stopped being its interaction group's current
    /// chat, or read from the interaction group while it still is. The interaction group's own name is for Developer
    /// Mode; a model is told who was there.
    async fn chat_members(&self, chat_id: i64) -> Result<Vec<Member>> {
        let closed = sqlx::query_scalar!(
            "SELECT interaction_group_name IS NOT NULL AS \"closed!: bool\" FROM chat WHERE id = ?",
            chat_id,
        )
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("checking whether chat {chat_id} is closed"))?;
        if closed {
            return sqlx::query_as!(
                Member,
                "SELECT character.id, character.name FROM chat_participant                  JOIN character ON character.id = chat_participant.character_id                  WHERE chat_participant.chat_id = ? ORDER BY character.id",
                chat_id,
            )
            .fetch_all(&self.pool)
            .await
            .with_context(|| format!("loading the characters of chat {chat_id}"));
        }
        sqlx::query_as!(
            Member,
            "SELECT character.id, character.name FROM interaction_group              JOIN character_interaction_group ON character_interaction_group.interaction_group_id = interaction_group.id              JOIN character ON character.id = character_interaction_group.character_id              WHERE interaction_group.chat_id = ? ORDER BY character.id",
            chat_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the characters of the interaction interaction group using chat {chat_id}"))
    }

    /// The live history is, per chat touched by the bounded-source
    /// traversal, that chat's own newest disjoint summary (if any)
    /// followed by every one of its raw messages not covered by any selected
    /// summary. A merge can bring in several chats, each with its own
    /// independent summary covering its own disjoint range - unlike a plain
    /// linear chat, "the newest summary in the whole traversal" is not
    /// enough, since an older source chat's summary is never superseded by
    /// a sibling chat's newer one. Older messages remain stored for replay
    /// and debugging.
    ///
    /// Unlike raw inspection, this never loads a covered or non-message
    /// entry: one query finds each reached chat's newest summary (if any)
    /// within its bounded cut, `covered_ranges` decoding (bounded by chat
    /// count, not entry count) finds how far it covers *this* chat, and a
    /// second query per chat selects only the uncovered message positions.
    pub async fn history_live_prompt_parts(
        &self,
        chat: AgentChat,
        perceiver: Option<i64>,
    ) -> Result<Vec<PromptPart>> {
        let mut prompt_parts = Vec::new();
        let cut = self.current_cut(chat.chat_id).await?;
        let reached = self.reach(chat, cut).await?;
        let spans_several_chats = reached.len() > 1;
        for (chat_id, cut) in reached {
            if spans_several_chats {
                let members = self.chat_members(chat_id).await?;
                // A character is shown only the interaction groups it was in: what happened elsewhere it
                // did not perceive, and deciding that is not left to the model.
                if perceiver.is_some_and(|id| !members.iter().any(|member| member.id == id)) {
                    continue;
                }
                let names: Vec<&str> = members.iter().map(|member| member.name.as_str()).collect();
                let text = self
                    .store_prompt_text(&format!("GM history for {}:", names.join(", ")))
                    .await?;
                prompt_parts.push(PromptPart::Provenance { provenance: text });
            }
            let summary: Option<(i64, String)> = sqlx::query!(
                "SELECT summary.id, summary.covered_ranges \
                 FROM history_entry \
                 JOIN summary ON summary.history_entry_id = history_entry.id \
                 WHERE history_entry.chat_id = ? AND history_entry.position = ( \
                     SELECT MAX(he.position) FROM history_entry he \
                     JOIN summary s ON s.history_entry_id = he.id \
                     WHERE he.chat_id = ? AND he.position <= ? \
                 )",
                chat_id,
                chat_id,
                cut,
            )
            .map(|row| (row.id, row.covered_ranges))
            .fetch_optional(&self.pool)
            .await
            .with_context(|| format!("loading latest summary for chat {chat_id}"))?;
            // Not covered by the selected summary, not merely positioned
            // after it: a summary activation's own position in the unified
            // index can land after messages it does not cover, since it is
            // produced by a separate compaction inference recorded later.
            let covered_through = match summary {
                Some((summary_id, covered_ranges)) => {
                    let covered_ranges: Vec<PositionRange> = serde_json::from_str(&covered_ranges)
                        .context("decoding summary covered ranges")?;
                    prompt_parts.push(PromptPart::Summary {
                        summary: summary_id,
                    });
                    covered_ranges
                        .iter()
                        .filter(|range| range.chat_id == chat_id)
                        .map(|range| range.last_position)
                        .max()
                }
                None => None,
            };
            let covered_through = covered_through.unwrap_or(-1);
            let range: (Option<i64>, Option<i64>) = sqlx::query!(
                "SELECT MIN(position) AS \"first_position?: i64\", MAX(position) AS \"last_position?: i64\" FROM history_entry \
                 WHERE chat_id = ? AND kind = 'message' AND position <= ? \
                 AND position > ?",
                chat_id,
                cut,
                covered_through,
            )
            .map(|row| (row.first_position, row.last_position))
            .fetch_one(&self.pool)
            .await
            .with_context(|| format!("finding uncovered message range for chat {chat_id}"))?;
            if let (Some(first_position), Some(last_position)) = range {
                prompt_parts.push(PromptPart::Messages {
                    messages: PositionRange {
                        chat_id,
                        first_position,
                        last_position,
                    },
                });
            }
        }
        Ok(prompt_parts)
    }

    async fn current_cut(&self, chat_id: i64) -> Result<i64> {
        let next_position: i64 =
            sqlx::query_scalar!("SELECT next_position FROM chat WHERE id = ?", chat_id,)
                .fetch_optional(&self.pool)
                .await
                .with_context(|| format!("loading history chat {chat_id}"))?
                .with_context(|| format!("history chat {chat_id} does not exist"))?;
        Ok(next_position - 1)
    }

    /// Resolve an ordinary agent's one writable chat. This is not a browser
    /// boundary: both its world and chat come from durable relationships.
    pub async fn agent_chat(&self, agent_id: i64) -> Result<AgentChat> {
        let row: Option<(i64, i64)> = sqlx::query!(
            "SELECT agent.world_id, agent_history.chat_id FROM agent \
             JOIN agent_history ON agent_history.agent_id = agent.id WHERE agent.id = ?",
            agent_id,
        )
        .map(|row| (row.world_id, row.chat_id))
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading history chat for agent {agent_id}"))?;
        let (world_id, chat_id) =
            row.with_context(|| format!("agent {agent_id} has no history chat"))?;
        Ok(AgentChat {
            world_id,
            agent_id,
            chat_id,
        })
    }

    /// Resolve an interaction group's current GM and its chat.
    pub async fn interaction_group_chat(&self, interaction_group_id: i64) -> Result<AgentChat> {
        let row: Option<(i64, i64, i64)> = sqlx::query!(
            "SELECT interaction_group.world_id, chat.agent_id, interaction_group.chat_id \
             FROM interaction_group JOIN chat ON chat.id = interaction_group.chat_id \
             WHERE interaction_group.id = ?",
            interaction_group_id,
        )
        .map(|row| (row.world_id, row.agent_id, row.chat_id))
        .fetch_optional(&self.pool)
        .await
        .with_context(|| {
            format!("loading GM history for interaction group {interaction_group_id}")
        })?;
        let (world_id, agent_id, chat_id) = row.with_context(|| {
            format!("interaction interaction group {interaction_group_id} does not exist")
        })?;
        Ok(AgentChat {
            world_id,
            agent_id,
            chat_id,
        })
    }

    /// Resolve an exact stored chat, including a retired interaction group's history.
    /// Browser-selected identifiers must use `chat_for_viewer` instead.
    pub async fn chat(&self, chat_id: i64) -> Result<AgentChat> {
        let (world_id, agent_id, chat_id) = sqlx::query!(
            "SELECT agent.world_id, chat.agent_id, chat.id AS chat_id \
             FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE chat.id = ?",
            chat_id,
        )
        .map(|row| (row.world_id, row.agent_id, row.chat_id))
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("loading history chat {chat_id}"))?
        .with_context(|| format!("history chat {chat_id} does not exist"))?;
        Ok(AgentChat {
            world_id,
            agent_id,
            chat_id,
        })
    }

    /// Validate a browser-selected chat against its authorized world and
    /// requested agent before any reader receives it.
    pub async fn chat_for_viewer(
        &self,
        viewer_id: i64,
        world_id: i64,
        agent_id: i64,
        chat_id: i64,
    ) -> Result<AgentChat> {
        self.inspecting(viewer_id, world_id).await?;
        let exists: Option<i64> = sqlx::query_scalar!(
            "SELECT chat.id FROM chat \
             JOIN agent ON agent.id = chat.agent_id \
             WHERE chat.id = ? AND chat.agent_id = ? AND agent.world_id = ?",
            chat_id,
            agent_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("validating history chat {chat_id}"))?;
        ensure!(
            exists.is_some(),
            "history chat {chat_id} does not belong to agent {agent_id} in world {world_id}"
        );
        Ok(AgentChat {
            world_id,
            agent_id,
            chat_id,
        })
    }

    pub(super) async fn first_raw_cursor(&self, chat: AgentChat) -> Result<RawCursor> {
        let cut = self.current_cut(chat.chat_id).await?;
        let (next_chat_id, _) = self
            .reach(chat, cut)
            .await?
            .into_iter()
            .next()
            .expect("a chat always reaches itself");
        Ok(RawCursor {
            chat,
            cut,
            next_chat_id,
            next_position: 0,
            backward: false,
        })
    }

    pub(super) async fn raw_cursor_at(&self, chat: AgentChat, entry_id: i64) -> Result<RawCursor> {
        let cut = self.current_cut(chat.chat_id).await?;
        let position: i64 = sqlx::query_scalar!(
            "SELECT position FROM history_entry WHERE id = ? AND chat_id = ? AND position <= ?",
            entry_id,
            chat.chat_id,
            cut,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("locating history entry {entry_id}"))?
        .with_context(|| {
            format!(
                "history entry {entry_id} is not visible on chat {}",
                chat.chat_id
            )
        })?;
        Ok(RawCursor {
            chat,
            cut,
            next_chat_id: chat.chat_id,
            next_position: position,
            backward: false,
        })
    }

    pub(super) async fn resume_raw_cursor(
        &self,
        chat: AgentChat,
        cut: i64,
        next_chat_id: i64,
        next_position: i64,
        backward: bool,
    ) -> Result<RawCursor> {
        ensure!(
            cut <= self.current_cut(chat.chat_id).await?,
            "raw history cursor cut {cut} is beyond chat {}'s current head",
            chat.chat_id
        );
        let reach = self.reach(chat, cut).await?;
        ensure!(
            reach.into_iter().any(|(reached_chat, reached_cut)| {
                reached_chat == next_chat_id && next_position <= reached_cut
            }),
            "raw history cursor position {next_position} on chat {next_chat_id} is outside this history"
        );
        Ok(RawCursor {
            chat,
            cut,
            next_chat_id,
            next_position,
            backward,
        })
    }
}

/// Reuse the caller's connection so reads observe its uncommitted writes too.
pub(super) async fn chat_for_agent(
    connection: &mut SqliteConnection,
    agent_id: i64,
) -> Result<i64> {
    sqlx::query_scalar!(
        "SELECT chat_id FROM agent_history WHERE agent_id = ?",
        agent_id,
    )
    .fetch_optional(connection)
    .await
    .with_context(|| format!("loading history chat for agent {agent_id}"))?
    .with_context(|| format!("agent {agent_id} has no history chat"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TestDatabase;

    /// A chat of its own agent, as every chat has.
    async fn new_chat(store: &Store, world: i64) -> AgentChat {
        let agent = store.create_agent(world).await.unwrap();
        store.agent_chat(agent).await.unwrap()
    }

    async fn add_entries(store: &Store, chat_id: i64, count: i64) {
        let mut transaction = store.pool.begin().await.unwrap();
        for _ in 0..count {
            Store::append_history_entry(&mut transaction, chat_id, EntryKind::Inference)
                .await
                .unwrap();
        }
        transaction.commit().await.unwrap();
    }

    async fn link_parent(
        store: &Store,
        chat_id: i64,
        ordinal: i64,
        source_chat_id: i64,
        through_position: i64,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO chat_source (chat_id, ordinal, source_chat_id, through_position) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(chat_id)
        .bind(ordinal)
        .bind(source_chat_id)
        .bind(through_position)
        .execute(&store.pool)
        .await
        .map(|_| ())
    }

    #[tokio::test]
    async fn traversal_walks_bounded_parents_before_its_own_entries() {
        let db = TestDatabase::new("history-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();

        let root = new_chat(&store, world).await;
        add_entries(&store, root.chat_id, 3).await; // positions 0,1,2

        let child = new_chat(&store, world).await;
        link_parent(&store, child.chat_id, 0, root.chat_id, 1)
            .await
            .unwrap(); // bounded through position 1 (2 entries)
        add_entries(&store, child.chat_id, 2).await; // positions 0,1

        let reach = store.reach(child, 1).await.unwrap();
        assert_eq!(
            reach,
            vec![(root.chat_id, 1), (child.chat_id, 1)],
            "the parent contributes only its bounded prefix before the child"
        );
    }

    #[tokio::test]
    async fn traversal_subtracts_ranges_already_covered_by_a_shared_ancestor() {
        let db = TestDatabase::new("history-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();

        // root -> mid -> leaf, and leaf also references root directly. The
        // direct root reference must not re-emit what mid already carried.
        let root = new_chat(&store, world).await;
        add_entries(&store, root.chat_id, 2).await; // 0,1

        let mid = new_chat(&store, world).await;
        link_parent(&store, mid.chat_id, 0, root.chat_id, 1)
            .await
            .unwrap();
        add_entries(&store, mid.chat_id, 1).await; // mid position 0

        let leaf = new_chat(&store, world).await;
        link_parent(&store, leaf.chat_id, 0, mid.chat_id, 0)
            .await
            .unwrap();
        link_parent(&store, leaf.chat_id, 1, root.chat_id, 1)
            .await
            .unwrap(); // same range mid already covered
        add_entries(&store, leaf.chat_id, 1).await; // leaf position 0

        assert_eq!(
            store.reach(leaf, 0).await.unwrap(),
            vec![(root.chat_id, 1), (mid.chat_id, 0), (leaf.chat_id, 0)],
            "shared parents appear once at their longest reached cut"
        );
    }

    /// A chat continues chats of other agents in its world, and only older ones. The schema
    /// rejects any other link, so no traversal can reach a foreign world's history or loop.
    #[tokio::test]
    async fn parent_links_stay_in_one_world_and_predate_the_child() {
        let db = TestDatabase::new("history-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();
        let other_world = store.create_world("other").await.unwrap();
        let parent = new_chat(&store, world).await.chat_id;
        let foreign = new_chat(&store, other_world).await.chat_id;
        let child = new_chat(&store, world).await.chat_id;

        link_parent(&store, child, 0, foreign, 0)
            .await
            .expect_err("a parent in another world must be rejected");
        link_parent(&store, parent, 0, child, 0)
            .await
            .expect_err("a parent newer than its child (a possible cycle) must be rejected");
        link_parent(&store, child, 0, parent, 0)
            .await
            .expect("an older chat of another agent in the same world is the valid link");
    }

    /// Ownership is carried by AgentChat; an ordinary agent's constructor
    /// obtains both its world and writable chat from durable relationships.
    #[tokio::test]
    async fn agent_chat_resolves_an_agents_owned_history() {
        let db = TestDatabase::new("history-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        let chat = store.agent_chat(agent).await.unwrap();
        assert_eq!(chat.world_id(), world);
        assert_eq!(store.chat(chat.chat_id()).await.unwrap(), chat);
        assert!(store.chat(i64::MAX).await.is_err());
    }

    #[tokio::test]
    async fn chat_lookup_observes_the_callers_uncommitted_history() {
        let db = TestDatabase::new("history-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();
        let mut transaction = store.pool.begin().await.unwrap();
        let agent = sqlx::query("INSERT INTO agent (world_id) VALUES (?)")
            .bind(world)
            .execute(&mut *transaction)
            .await
            .unwrap()
            .last_insert_rowid();
        let chat = Store::create_agent_history(&mut transaction, agent)
            .await
            .unwrap();
        assert_eq!(chat_for_agent(&mut transaction, agent).await.unwrap(), chat);
        transaction.rollback().await.unwrap();
        {
            let mut connection = store.pool.acquire().await.unwrap();
            let error = chat_for_agent(&mut connection, agent).await.unwrap_err();
            assert!(format!("{error:#}").contains(&format!("agent {agent} has no history chat")));
        }
        let committed_agent = store.create_agent(world).await.unwrap();
        let committed_chat = store.agent_chat(committed_agent).await.unwrap();
        let mut connection = store.pool.acquire().await.unwrap();
        assert_eq!(
            chat_for_agent(&mut connection, committed_agent)
                .await
                .unwrap(),
            committed_chat.chat_id(),
        );
    }
}
