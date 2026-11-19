//! Time belongs to each character; there is no world clock (design.md: Unified game time and
//! activities). A character's own time is the earliest of its short-action ready times.

use anyhow::{Context, Result, ensure};

use super::Store;

/// A short turn, the shortest increment of game time, in seconds.
const SHORT_TURN_SECONDS: i64 = 10;

impl Store {
    /// EndTurn: every short-action ready time becomes at least ten seconds after the character's
    /// own time. A later ready time is kept, so a ready time never decreases. Done in one
    /// statement, so both columns are computed from the same starting time.
    pub async fn end_turn(&self, character_id: i64) -> Result<()> {
        let updated = sqlx::query!(
            "UPDATE character \
             SET move_ready = MAX(move_ready, MIN(move_ready, action_ready) + ?1), \
                 action_ready = MAX(action_ready, MIN(move_ready, action_ready) + ?1) \
             WHERE id = ?2",
            SHORT_TURN_SECONDS,
            character_id,
        )
        .execute(&self.pool)
        .await
        .with_context(|| format!("ending the turn of character {character_id}"))?
        .rows_affected();
        ensure!(updated == 1, "character {character_id} does not exist");
        Ok(())
    }
}
