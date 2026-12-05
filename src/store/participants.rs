//! Who was in each chat, counted for the labels of the chat graph and of a history path.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sqlx::SqliteConnection;

use super::Store;
use crate::inspection::Participants;

impl Store {
    /// Who was in each of `chat_ids`: the characters recorded when a chat closed, or, for a chat its group
    /// still uses, the group's own. A chat with none is empty, not unknown.
    pub(super) async fn participants_by_chat(
        connection: &mut SqliteConnection,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let mut counts = Self::current_chat_participants(&mut *connection, chat_ids).await?;
        counts.extend(Self::closed_chat_participants(connection, chat_ids).await?);
        Ok(counts)
    }

    /// The characters recorded on chats that have closed.
    async fn closed_chat_participants(
        connection: &mut SqliteConnection,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        Ok(sqlx::query!(
            "SELECT chat_participant.chat_id, COUNT(*) AS \"total!: i64\", \
                    COALESCE(SUM(character.role = 'pc'), 0) AS \"players!: i64\" \
             FROM chat_participant \
             JOIN character ON character.id = chat_participant.character_id \
             JOIN json_each(?) AS page ON page.value = chat_participant.chat_id \
             GROUP BY chat_participant.chat_id",
            ids,
        )
        .fetch_all(connection)
        .await
        .context("counting the characters of closed chats")?
        .into_iter()
        .map(|row| {
            (
                row.chat_id,
                Participants {
                    players: row.players,
                    total: row.total,
                },
            )
        })
        .collect())
    }

    /// The characters of the groups whose current chat is one of `chat_ids`.
    async fn current_chat_participants(
        connection: &mut SqliteConnection,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        Ok(sqlx::query!(
            "SELECT interaction_group.chat_id, COUNT(*) AS \"total!: i64\", \
                    COALESCE(SUM(character.role = 'pc'), 0) AS \"players!: i64\" \
             FROM interaction_group \
             JOIN character_interaction_group \
               ON character_interaction_group.interaction_group_id = interaction_group.id \
             JOIN character ON character.id = character_interaction_group.character_id \
             JOIN json_each(?) AS page ON page.value = interaction_group.chat_id \
             GROUP BY interaction_group.chat_id",
            ids,
        )
        .fetch_all(connection)
        .await
        .context("counting the characters of current chats")?
        .into_iter()
        .map(|row| {
            (
                row.chat_id,
                Participants {
                    players: row.players,
                    total: row.total,
                },
            )
        })
        .collect())
    }
}
