//! Time belongs to each character; there is no world clock (design.md: Unified game time and
//! activities). A character's own time is its activity end while it is busy, and otherwise the
//! earliest of its short-action ready times.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sqlx::{Executor, Sqlite, Transaction};

use super::Store;
use crate::tools::reject;

/// A short turn, the shortest increment of game time, in seconds.
pub const SHORT_TURN_SECONDS: i64 = 10;

/// A character's long activity: what it is doing and the span of its own time it takes.
pub struct Activity {
    pub description: String,
    pub started: i64,
    pub ends: i64,
}

/// What the GM's ReplaceActivity did.
pub enum Replacement {
    /// The character was idle and is busy now, until `ends`.
    Started { ends: i64 },
    /// The character is busy, so the new activity waits for the current one to be resolved.
    Queued,
}

/// What an approved attempt, move or wait is: the character's own words for what it does, which
/// name the activity when the approval makes it last.
#[derive(Deserialize)]
pub(super) struct DescribedArguments {
    pub description: String,
}

/// A time on a character's own clock, whose zero is midnight: `00:01:30`, or `day 2 03:00:00`
/// from the second day on.
pub fn game_clock(seconds: i64) -> String {
    let (day, rest) = (seconds / 86_400, seconds % 86_400);
    let time = format!(
        "{:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if day == 0 {
        time
    } else {
        format!("day {} {time}", day + 1)
    }
}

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

    /// A busy character may only speak or ask the GM, which take no time: any other action would
    /// interrupt its activity, and until it ends, is interrupted or is stopped it cannot do two
    /// things at once.
    pub(super) async fn refuse_while_busy(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
    ) -> Result<()> {
        match Self::current_activity(&mut **transaction, character_id).await? {
            Some(busy) => reject(format!(
                "You are busy until {} ({}). Until then you can only speak or ask the GM.",
                game_clock(busy.ends),
                busy.description
            )),
            None => Ok(()),
        }
    }

    /// What the character is busy with, if anything.
    pub(super) async fn current_activity<'e>(
        executor: impl Executor<'e, Database = Sqlite>,
        character_id: i64,
    ) -> Result<Option<Activity>> {
        sqlx::query_as!(
            Activity,
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
            character_id,
        )
        .fetch_optional(executor)
        .await
        .with_context(|| format!("checking whether character {character_id} is busy"))
    }

    pub async fn is_busy(&self, character_id: i64) -> Result<bool> {
        Ok(Self::current_activity(&self.pool, character_id)
            .await?
            .is_some())
    }

    /// Make an idle character busy for `seconds` from its own time. Its ready times stay where
    /// they were until the activity ends, so they still say when the activity began. Returns when
    /// it ends.
    pub(super) async fn start_activity<'e>(
        executor: impl Executor<'e, Database = Sqlite>,
        character_id: i64,
        description: &str,
        seconds: i64,
    ) -> Result<i64> {
        ensure!(
            seconds > SHORT_TURN_SECONDS,
            "an activity lasts longer than {SHORT_TURN_SECONDS} seconds"
        );
        sqlx::query_scalar!(
            "INSERT INTO character_activity (character_id, description, started, ends) \
             SELECT id, ?2, MIN(move_ready, action_ready), MIN(move_ready, action_ready) + ?3 \
             FROM character WHERE id = ?1 \
             RETURNING ends",
            character_id,
            description,
            seconds,
        )
        .fetch_optional(executor)
        .await
        .with_context(|| format!("starting an activity for character {character_id}"))?
        .with_context(|| format!("character {character_id} does not exist"))
    }

    /// The GM's ReplaceActivity. An idle character starts the activity now. A busy one has it
    /// queued, replacing any activity already queued, until the world worker has resolved the
    /// current activity (`begin_queued_activity`).
    pub async fn replace_activity(
        &self,
        character_id: i64,
        description: &str,
        seconds: i64,
    ) -> Result<Replacement> {
        let mut transaction = self.pool.begin().await.context("replacing an activity")?;
        let replacement = if Self::current_activity(&mut *transaction, character_id)
            .await?
            .is_some()
        {
            ensure!(
                seconds > SHORT_TURN_SECONDS,
                "an activity lasts longer than {SHORT_TURN_SECONDS} seconds"
            );
            sqlx::query!(
                "INSERT INTO character_next_activity (character_id, description, seconds) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT (character_id) DO UPDATE SET description = excluded.description, \
                     seconds = excluded.seconds",
                character_id,
                description,
                seconds,
            )
            .execute(&mut *transaction)
            .await
            .with_context(|| format!("queueing an activity for character {character_id}"))?;
            Replacement::Queued
        } else {
            Replacement::Started {
                ends: Self::start_activity(&mut *transaction, character_id, description, seconds)
                    .await?,
            }
        };
        transaction
            .commit()
            .await
            .context("committing a replaced activity")?;
        Ok(replacement)
    }

    /// The next character in a world, outside the interaction groups where a player has a hand
    /// raised, whose current activity has a replacement waiting. It is due as soon as the turn
    /// that queued it is over.
    pub async fn next_queued_replacement(
        &self,
        world_id: i64,
        held_interaction_groups: &[i64],
    ) -> Result<Option<i64>> {
        let held = serde_json::to_string(held_interaction_groups)
            .context("encoding held interaction groups")?;
        sqlx::query_scalar!(
            "SELECT queued.character_id AS \"character_id!: i64\" \
             FROM character_next_activity AS queued \
             JOIN character ON character.id = queued.character_id \
             JOIN character_interaction_group AS member ON member.character_id = queued.character_id \
             JOIN interaction_group AS grp ON grp.id = member.interaction_group_id \
             WHERE grp.world_id = ?1 AND grp.retired_at IS NULL AND character.deleted = 0 \
               AND grp.id NOT IN (SELECT value FROM json_each(?2)) \
             ORDER BY queued.character_id LIMIT 1",
            world_id,
            held,
        )
        .fetch_optional(&self.pool)
        .await
        .context("looking for a replaced activity")
    }

    /// The character's current activity is interrupted by the one queued behind it: the queued
    /// one becomes current, starting where the interrupted one did, and both are returned
    /// (interrupted, then new). Taken before anything is narrated, so a failure while narrating
    /// cannot do it twice. The interrupted activity grants no completion and its ready times do
    /// not move.
    pub async fn begin_queued_activity(&self, character_id: i64) -> Result<(Activity, Activity)> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting a queued activity")?;
        let queued = sqlx::query!(
            "DELETE FROM character_next_activity WHERE character_id = ? RETURNING description, seconds",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("taking the queued activity of character {character_id}"))?
        .with_context(|| format!("character {character_id} has no queued activity"))?;
        // An interrupted move never gets where it was going.
        sqlx::query!(
            "DELETE FROM activity_destination WHERE character_id = ?",
            character_id
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("dropping the destination of character {character_id}"))?;
        let interrupted = sqlx::query_as!(
            Activity,
            "DELETE FROM character_activity WHERE character_id = ? RETURNING description, started, ends",
            character_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .with_context(|| format!("interrupting the activity of character {character_id}"))?;
        let ends = Self::start_activity(
            &mut *transaction,
            character_id,
            &queued.description,
            queued.seconds,
        )
        .await?;
        transaction
            .commit()
            .await
            .context("committing a queued activity")?;
        let started = Activity {
            description: queued.description,
            started: interrupted.started,
            ends,
        };
        Ok((interrupted, started))
    }

    /// The next activity whose end has come, in a world, outside the interaction groups where a
    /// player has a hand raised. Within an interaction group the earliest time goes first: an
    /// activity end is due when no idle player is earlier and no other activity ends first
    /// (ties go to the activity end, then the lower character id). Idle NPCs do not hold time
    /// back until they take turns of their own.
    pub async fn next_due_activity(
        &self,
        world_id: i64,
        held_interaction_groups: &[i64],
    ) -> Result<Option<i64>> {
        let held = serde_json::to_string(held_interaction_groups)
            .context("encoding held interaction groups")?;
        sqlx::query_scalar!(
            "SELECT activity.character_id AS \"character_id!: i64\" \
             FROM character_activity AS activity \
             JOIN character ON character.id = activity.character_id \
             JOIN character_interaction_group AS member ON member.character_id = activity.character_id \
             JOIN interaction_group AS grp ON grp.id = member.interaction_group_id \
             WHERE grp.world_id = ?1 AND grp.retired_at IS NULL AND character.deleted = 0 \
               AND grp.id NOT IN (SELECT value FROM json_each(?2)) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM character_interaction_group AS other \
                   JOIN character AS other_character ON other_character.id = other.character_id \
                   JOIN player_character ON player_character.character_id = other.character_id \
                   JOIN world_member ON world_member.id = player_character.member_id \
                   WHERE other.interaction_group_id = grp.id AND other_character.deleted = 0 \
                     AND world_member.access = 'active' \
                     AND NOT EXISTS (SELECT 1 FROM character_activity AS busy \
                                     WHERE busy.character_id = other.character_id) \
                     AND MIN(other_character.move_ready, other_character.action_ready) < activity.ends) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM character_activity AS earlier \
                   JOIN character_interaction_group AS other ON other.character_id = earlier.character_id \
                   WHERE other.interaction_group_id = grp.id \
                     AND (earlier.ends < activity.ends \
                          OR (earlier.ends = activity.ends AND earlier.character_id < activity.character_id))) \
             ORDER BY activity.ends, activity.character_id LIMIT 1",
            world_id,
            held,
        )
        .fetch_optional(&self.pool)
        .await
        .context("looking for an activity whose end has come")
    }

    /// The activity's end has come: consume it and let the character act again from its end.
    /// Consumed before anything is narrated, so a failure while narrating cannot resolve it a
    /// second time. Ready times only move forward. Also whether it was a move, which has put
    /// the character where the GM said it would end up.
    pub async fn finish_activity(&self, character_id: i64) -> Result<(Activity, bool)> {
        let mut transaction = self.pool.begin().await.context("finishing an activity")?;
        // A move arrives where the GM said it would when it approved it.
        let destination = sqlx::query_scalar!(
            "DELETE FROM activity_destination WHERE character_id = ? RETURNING position",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("taking the destination of character {character_id}"))?;
        let ended = sqlx::query_as!(
            Activity,
            "DELETE FROM character_activity WHERE character_id = ? RETURNING description, started, ends",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("consuming the activity of character {character_id}"))?
        .with_context(|| format!("character {character_id} has no activity to finish"))?;
        sqlx::query!(
            "UPDATE character SET move_ready = MAX(move_ready, ?1), action_ready = MAX(action_ready, ?1) \
             WHERE id = ?2",
            ended.ends,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("letting character {character_id} act after its activity"))?;
        let moved = destination.is_some();
        if let Some(position) = destination {
            Self::set_position_in(&mut transaction, character_id, &position).await?;
        }
        transaction
            .commit()
            .await
            .context("committing a finished activity")?;
        Ok((ended, moved))
    }
}

#[cfg(test)]
mod tests {
    use super::game_clock;

    #[test]
    fn the_game_clock_reads_midnight_as_zero_and_counts_days() {
        assert_eq!(game_clock(0), "00:00:00");
        assert_eq!(game_clock(90), "00:01:30");
        assert_eq!(game_clock(86_399), "23:59:59");
        assert_eq!(game_clock(86_400 + 3 * 3600), "day 2 03:00:00");
    }
}
