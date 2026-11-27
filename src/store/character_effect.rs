//! Effects on a character: GM-written conditions that last a stretch of the character's own time
//! or, with no end, until the GM removes them (design.md: Unified game time and activities).

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::SqliteExecutor;

use super::{Store, character_time::game_clock};

/// A condition on a character, as the GM sees it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Effect {
    pub id: i64,
    pub description: String,
    #[serde(skip)]
    pub started: i64,
    /// When it ends on the character's own clock; none for a lasting effect.
    #[serde(serialize_with = "serialize_end", rename = "ends")]
    pub ends_at: Option<i64>,
}

fn serialize_end<S: serde::Serializer>(ends: &Option<i64>, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_some(&ends.map(game_clock))
}

impl Store {
    /// The GM's AddEffect: the character has the effect from its own time now, for `seconds` or
    /// until the GM removes it. `source` is the GM's tool call.
    pub async fn add_effect(
        &self,
        character_id: i64,
        description: &str,
        seconds: Option<i64>,
        source: i64,
    ) -> Result<Effect> {
        let mut transaction = self.pool.begin().await.context("adding an effect")?;
        let started = Self::character_clock(&mut transaction, character_id)
            .await?
            .own_time();
        let ends_at = seconds.map(|seconds| started.saturating_add(seconds));
        let id = sqlx::query_scalar!(
            "INSERT INTO character_effect (character_id, description, started, ends, source_tool_execution_id) \
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            character_id,
            description,
            started,
            ends_at,
            source,
        )
        .fetch_one(&mut *transaction)
        .await
        .with_context(|| format!("adding an effect to character {character_id}"))?;
        transaction.commit().await.context("committing an effect")?;
        Ok(Effect {
            id,
            description: description.to_string(),
            started,
            ends_at,
        })
    }

    /// The GM's RemoveEffect. None when the character has no such effect.
    pub async fn remove_effect(&self, character_id: i64, effect_id: i64) -> Result<Option<Effect>> {
        sqlx::query_as!(
            Effect,
            "DELETE FROM character_effect WHERE id = ? AND character_id = ? \
             RETURNING id, description, started, ends AS ends_at",
            effect_id,
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("removing effect {effect_id} of character {character_id}"))
    }

    /// The character's earliest effect to end has ended: mark it asked, before anything is
    /// narrated, so a failure while the GM resolves it cannot ask a second time. It stays until
    /// the GM's turn has succeeded and `remove_effect` takes it, so a failure does not lose it.
    pub async fn begin_effect_resolution(&self, character_id: i64) -> Result<Effect> {
        sqlx::query_as!(
            Effect,
            "UPDATE character_effect SET asked = 1 WHERE id = (SELECT id FROM character_effect \
                 WHERE character_id = ? AND ends IS NOT NULL AND asked = 0 ORDER BY ends, id LIMIT 1) \
             RETURNING id, description, started, ends AS ends_at",
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("beginning the resolution of an effect of character {character_id}"))?
        .with_context(|| format!("character {character_id} has no effect that ends"))
    }

    /// What the character has now, oldest first.
    pub(super) async fn character_effects(
        connection: impl SqliteExecutor<'_>,
        character_id: i64,
    ) -> Result<Vec<Effect>> {
        sqlx::query_as!(
            Effect,
            "SELECT id, description, started, ends AS ends_at FROM character_effect \
             WHERE character_id = ? ORDER BY id",
            character_id,
        )
        .fetch_all(connection)
        .await
        .with_context(|| format!("reading the effects of character {character_id}"))
    }
}
