//! Time belongs to each character; there is no world clock (design.md: Unified game time and
//! activities). A character's own time is its activity end while it is busy, and otherwise the
//! earliest of its short-action ready times.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sqlx::{Executor, Sqlite, SqliteConnection};

use super::Store;

/// A short turn, the shortest increment of game time, in seconds.
pub const SHORT_TURN_SECONDS: i64 = 10;

/// A character's long activity: what it is doing and the span of its own time it takes.
pub struct Activity {
    pub description: String,
    pub started: i64,
    pub ends: i64,
}

/// Everything that says when a character next needs the world: its two short-action ready
/// times and, while it is busy, the end of its activity and the next check on it, and when its
/// first effect ends. No other time is stored; every time a character has is computed here.
#[derive(Clone, Copy)]
pub struct CharacterClock {
    pub move_ready: i64,
    pub action_ready: i64,
    pub activity: Option<ActivityClock>,
    /// When its earliest effect that ends does. An effect does not change the character's own
    /// time; the world resolves it when the group's time reaches it.
    pub effect_ends: Option<i64>,
}

/// The times of a character's current activity that decide when the world looks at it.
#[derive(Clone, Copy)]
pub struct ActivityClock {
    pub ends: i64,
    pub check: Option<i64>,
    /// When something the character did cut the activity short, while it waits to be resolved.
    pub interrupted_at: Option<i64>,
}

impl CharacterClock {
    /// The earlier of the short-action ready times: when the character can next act, and when an
    /// activity it starts now begins.
    pub fn earliest_ready(&self) -> i64 {
        self.move_ready.min(self.action_ready)
    }

    /// The character's own time: its activity's end while busy (the time it was cut short, if
    /// it was), otherwise when it can next act.
    pub fn own_time(&self) -> i64 {
        self.activity.map_or(self.earliest_ready(), |activity| {
            activity.interrupted_at.unwrap_or(activity.ends)
        })
    }

    /// When the world next has something to do for the character: a busy character's next check
    /// or its end, otherwise its own time.
    pub fn wake_time(&self) -> i64 {
        self.activity.map_or(self.earliest_ready(), |activity| {
            activity
                .interrupted_at
                .or(activity.check)
                .unwrap_or(activity.ends)
        })
    }

    /// The ready times after EndTurn: each at least a short turn after the earliest, and a later
    /// one is kept.
    /// Use the character's move or its action for the next short turn. Each can be used once
    /// in a short turn, and only once the character's own time has reached its ready time.
    /// Returns the new ready times, or why it cannot be used yet.
    fn ready_after_using(&self, slot: Slot) -> std::result::Result<(i64, i64), String> {
        let now = self.own_time();
        let (name, ready) = match slot {
            Slot::Move => ("move", self.move_ready),
            Slot::Action => ("action", self.action_ready),
        };
        if ready > now {
            return Err(format!(
                "the character has already used its {name} and can use it again at {}",
                game_clock(ready)
            ));
        }
        Ok(match slot {
            Slot::Move => (now + SHORT_TURN_SECONDS, self.action_ready),
            Slot::Action => (self.move_ready, now + SHORT_TURN_SECONDS),
        })
    }

    fn ready_after_end_turn(&self) -> (i64, i64) {
        let earliest = self.earliest_ready() + SHORT_TURN_SECONDS;
        (
            self.move_ready.max(earliest),
            self.action_ready.max(earliest),
        )
    }
}

/// What has come due for a character in its interaction group's time order.
#[derive(Clone, Copy)]
pub enum DueWork {
    /// Its activity has ended or reached a check.
    Activity(i64),
    /// One of its effects has ended.
    Effect(i64),
    /// It is an idle NPC whose time is the earliest, so it takes a turn of its own.
    NpcTurn(i64),
}

impl DueWork {
    fn character_id(self) -> i64 {
        match self {
            Self::Activity(id) | Self::Effect(id) | Self::NpcTurn(id) => id,
        }
    }
}

/// What a short action uses: a character may move and act once each in a short turn.
#[derive(Clone, Copy)]
pub(super) enum Slot {
    Move,
    Action,
}

/// What a character does once the activity it was in is cut short: a long activity, and for a
/// move where it ends and when, if at all, it is checked on the way.
pub(super) struct Successor<'a> {
    pub description: &'a str,
    pub seconds: i64,
    pub destination: Option<Destination<'a>>,
}

/// Where a move ends, and the check the GM asked for before then: seconds after its start, and
/// what to look at (no check when it is not within the move).
#[derive(Clone, Copy)]
pub(super) struct Destination<'a> {
    pub position: &'a str,
    pub check_after: i64,
    pub check_for: &'a str,
}

/// A cut-short activity, when it was cut, and what began in its place if anything did.
pub struct Interruption {
    pub interrupted: Activity,
    pub at: i64,
    pub replacement: Option<Activity>,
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
    /// The character's clock, read from the stored ready times, activity and check.
    pub(super) async fn character_clock(
        connection: &mut SqliteConnection,
        character_id: i64,
    ) -> Result<CharacterClock> {
        let row = sqlx::query!(
            "SELECT character.move_ready, character.action_ready,                     activity.ends AS \"activity_ends?: i64\", wake.at AS \"check_at?: i64\",                     queued.at AS \"interrupted_at?: i64\",                     (SELECT MIN(ends) FROM character_effect WHERE character_id = character.id AND asked = 0) AS \"effect_ends?: i64\"              FROM character              LEFT JOIN character_activity AS activity ON activity.character_id = character.id              LEFT JOIN activity_check AS wake ON wake.character_id = character.id              LEFT JOIN character_next_activity AS queued ON queued.character_id = character.id              WHERE character.id = ?",
            character_id,
        )
        .fetch_optional(connection)
        .await
        .with_context(|| format!("reading the clock of character {character_id}"))?
        .with_context(|| format!("character {character_id} does not exist"))?;
        Ok(CharacterClock {
            move_ready: row.move_ready,
            action_ready: row.action_ready,
            activity: row.activity_ends.map(|ends| ActivityClock {
                ends,
                check: row.check_at,
                interrupted_at: row.interrupted_at,
            }),
            effect_ends: row.effect_ends,
        })
    }

    /// EndTurn: every short-action ready time becomes at least ten seconds after the character's
    /// own time. A later ready time is kept, so a ready time never decreases.
    pub async fn end_turn(&self, character_id: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await.context("ending a turn")?;
        let (move_ready, action_ready) = Self::character_clock(&mut transaction, character_id)
            .await?
            .ready_after_end_turn();
        Self::set_ready_times(&mut transaction, character_id, (move_ready, action_ready)).await?;
        transaction
            .commit()
            .await
            .context("committing the end of a turn")?;
        Ok(())
    }

    /// The ready times after the character uses its move or its action, or why it cannot yet.
    /// `interrupting` is the time a busy character's activity is being cut short at, which is
    /// then its own time.
    pub(super) async fn ready_times_after_using(
        connection: &mut SqliteConnection,
        character_id: i64,
        (slot, interrupting): (Slot, Option<i64>),
    ) -> Result<std::result::Result<(i64, i64), String>> {
        let mut clock = Self::character_clock(connection, character_id).await?;
        if let Some(activity) = clock.activity.as_mut() {
            activity.interrupted_at = interrupting.or(activity.interrupted_at);
        }
        Ok(clock.ready_after_using(slot))
    }

    pub(super) async fn set_ready_times(
        connection: &mut SqliteConnection,
        character_id: i64,
        (move_ready, action_ready): (i64, i64),
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE character SET move_ready = ?, action_ready = ? WHERE id = ?",
            move_ready,
            action_ready,
            character_id,
        )
        .execute(connection)
        .await
        .with_context(|| format!("setting the ready times of character {character_id}"))?;
        Ok(())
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

    /// Make an idle character busy for `seconds` from its own time. Its ready times stay where
    /// they were until the activity ends, so they still say when the activity began. Returns when
    /// it ends.
    pub(super) async fn start_activity(
        connection: &mut SqliteConnection,
        character_id: i64,
        description: &str,
        seconds: i64,
    ) -> Result<i64> {
        ensure!(
            seconds > SHORT_TURN_SECONDS,
            "an activity lasts longer than {SHORT_TURN_SECONDS} seconds"
        );
        let started = Self::character_clock(&mut *connection, character_id)
            .await?
            .earliest_ready();
        let ends = started + seconds;
        sqlx::query!(
            "INSERT INTO character_activity (character_id, description, started, ends, checked)              VALUES (?1, ?2, ?3, ?4, ?3)",
            character_id,
            description,
            started,
            ends,
        )
        .execute(connection)
        .await
        .with_context(|| format!("starting an activity for character {character_id}"))?;
        Ok(ends)
    }

    /// When a busy character's activity is cut short by something it does now (design.md: Unified
    /// game time, "the current time is loosely the character with the oldest ready time"): the
    /// earliest time another character of its group next needs the world, within the activity's
    /// span since it was last looked at; the activity's end when no other does.
    pub(super) async fn interruption_time(
        connection: &mut SqliteConnection,
        character_id: i64,
    ) -> Result<i64> {
        let activity = sqlx::query!(
            "SELECT checked, ends FROM character_activity WHERE character_id = ?",
            character_id,
        )
        .fetch_one(&mut *connection)
        .await
        .with_context(|| format!("reading the activity of character {character_id}"))?;
        let others = sqlx::query_scalar!(
            "SELECT other.character_id AS \"character_id!: i64\" \
             FROM character_interaction_group AS me \
             JOIN character_interaction_group AS other \
               ON other.interaction_group_id = me.interaction_group_id \
              AND other.character_id <> me.character_id \
             JOIN character ON character.id = other.character_id AND character.deleted = 0 \
             WHERE me.character_id = ?",
            character_id,
        )
        .fetch_all(&mut *connection)
        .await
        .with_context(|| format!("listing the group of character {character_id}"))?;
        let mut earliest = activity.ends;
        for other in others {
            earliest = earliest.min(
                Self::character_clock(&mut *connection, other)
                    .await?
                    .wake_time(),
            );
        }
        Ok(earliest.max(activity.checked))
    }

    /// Cut the busy character's activity short at `at` (`interruption_time`), to be resolved by
    /// the world worker and followed by `successor` if there is one. One slot: a later successor
    /// replaces an earlier one, and the first cut time stays. An interruption with no successor
    /// leaves a successor already waiting.
    pub(super) async fn queue_interruption(
        connection: &mut SqliteConnection,
        character_id: i64,
        at: i64,
        successor: Option<Successor<'_>>,
    ) -> Result<()> {
        let Some(successor) = successor else {
            sqlx::query!(
                "INSERT INTO character_next_activity (character_id, at) VALUES (?, ?) \
                 ON CONFLICT (character_id) DO NOTHING",
                character_id,
                at,
            )
            .execute(connection)
            .await
            .with_context(|| format!("interrupting the activity of character {character_id}"))?;
            return Ok(());
        };
        ensure!(
            successor.seconds > SHORT_TURN_SECONDS,
            "an activity lasts longer than {SHORT_TURN_SECONDS} seconds"
        );
        let destination = successor.destination;
        let position = destination.map(|moving| moving.position);
        let check_after = destination.map_or(0, |moving| moving.check_after);
        let check_for = destination.map_or("", |moving| moving.check_for);
        sqlx::query!(
            "INSERT INTO character_next_activity \
                 (character_id, at, description, seconds, destination, check_after, check_for) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT (character_id) DO UPDATE SET description = excluded.description, \
                 seconds = excluded.seconds, destination = excluded.destination, \
                 check_after = excluded.check_after, check_for = excluded.check_for",
            character_id,
            at,
            successor.description,
            successor.seconds,
            position,
            check_after,
            check_for,
        )
        .execute(connection)
        .await
        .with_context(|| format!("queueing an activity for character {character_id}"))?;
        Ok(())
    }

    /// The GM's ReplaceActivity. An idle character starts the activity now. A busy one has its
    /// activity cut short and the new one queued behind it, until the world worker has resolved
    /// the current activity (`begin_queued_activity`).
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
            let at = Self::interruption_time(&mut transaction, character_id).await?;
            let successor = Successor {
                description,
                seconds,
                destination: None,
            };
            Self::queue_interruption(&mut transaction, character_id, at, Some(successor)).await?;
            Replacement::Queued
        } else {
            Replacement::Started {
                ends: Self::start_activity(&mut transaction, character_id, description, seconds)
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

    /// The character's current activity was cut short (`queue_interruption`): it ends where it was
    /// cut, and the activity queued behind it, if any, becomes current from that time. Both are
    /// returned with the time. Taken before anything is narrated, so a failure while narrating
    /// cannot do it twice. The interrupted activity grants no completion.
    pub async fn begin_queued_activity(&self, character_id: i64) -> Result<Interruption> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting a queued activity")?;
        let queued = sqlx::query!(
            "DELETE FROM character_next_activity WHERE character_id = ? \
             RETURNING at, description, seconds, destination, check_after, check_for",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("taking the queued activity of character {character_id}"))?
        .with_context(|| format!("character {character_id} has no queued activity"))?;
        // An interrupted move never gets where it was going, and is not checked again.
        sqlx::query!(
            "DELETE FROM activity_destination WHERE character_id = ?",
            character_id
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("dropping the destination of character {character_id}"))?;
        sqlx::query!(
            "DELETE FROM activity_check WHERE character_id = ?",
            character_id
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("dropping the check of character {character_id}"))?;
        let interrupted = sqlx::query_as!(
            Activity,
            "DELETE FROM character_activity WHERE character_id = ? RETURNING description, started, ends",
            character_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .with_context(|| format!("interrupting the activity of character {character_id}"))?;
        // The character can act from the time it was cut short, as after any activity's end.
        sqlx::query!(
            "UPDATE character SET move_ready = MAX(move_ready, ?1), action_ready = MAX(action_ready, ?1) \
             WHERE id = ?2",
            queued.at,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("letting character {character_id} act after its activity"))?;
        let replacement = match (queued.description, queued.seconds) {
            (Some(description), Some(seconds)) => {
                let destination = queued.destination.as_deref().map(|position| Destination {
                    position,
                    check_after: queued.check_after,
                    check_for: &queued.check_for,
                });
                let successor = Successor {
                    description: &description,
                    seconds,
                    destination,
                };
                Some(
                    Self::begin_activity(&mut transaction, character_id, &successor)
                        .await?
                        .0,
                )
            }
            _ => None,
        };
        transaction
            .commit()
            .await
            .context("committing a queued activity")?;
        Ok(Interruption {
            interrupted,
            at: queued.at,
            replacement,
        })
    }

    /// The next work that has come due in a world, outside the interaction groups where a player
    /// has a hand raised. Within an interaction group the earliest wake-up goes first, whether a
    /// busy character's check or end or an idle character's own time: an activity's is resolved
    /// and an idle NPC's takes its turn, while an idle player earlier than everything else is
    /// waited for. An effect's end counts the same way, whether or not the character is busy. Ties
    /// go to activities, then effects, then players, then NPCs, then the lower character id.
    /// Idle NPCs hold time back, and take turns, only where a player is, and not while a
    /// response to something they perceived is still open.
    pub async fn next_due_work(
        &self,
        world_id: i64,
        held_interaction_groups: &[i64],
    ) -> Result<Option<DueWork>> {
        const ACTIVITY: u8 = 0;
        const EFFECT: u8 = 1;
        const IDLE_PLAYER: u8 = 2;
        const IDLE_NPC: u8 = 3;
        let held = serde_json::to_string(held_interaction_groups)
            .context("encoding held interaction groups")?;
        let members = sqlx::query!(
            "SELECT member.interaction_group_id AS \"interaction_group_id!: i64\",                     character.id AS \"character_id!: i64\",                     character.move_ready, character.action_ready,                     activity.ends AS \"activity_ends?: i64\", wake.at AS \"check_at?: i64\",                     queued.at AS \"interrupted_at?: i64\",                     (SELECT MIN(ends) FROM character_effect WHERE character_id = character.id AND asked = 0) AS \"effect_ends?: i64\",                     character.role = 'npc' AS \"npc!: bool\",                     EXISTS (SELECT 1 FROM npc_response_collection                             WHERE npc_response_collection.interaction_group_id = grp.id                               AND npc_response_collection.state IN ('collecting', 'selected', 'executing')) AS \"open_response!: bool\",                     EXISTS (SELECT 1 FROM player_character                             JOIN world_member ON world_member.id = player_character.member_id                             WHERE player_character.character_id = character.id                               AND world_member.access = 'active') AS \"active_player!: bool\"              FROM character_interaction_group AS member              JOIN interaction_group AS grp ON grp.id = member.interaction_group_id              JOIN character ON character.id = member.character_id              LEFT JOIN character_activity AS activity ON activity.character_id = character.id              LEFT JOIN activity_check AS wake ON wake.character_id = character.id              LEFT JOIN character_next_activity AS queued ON queued.character_id = character.id              WHERE grp.world_id = ?1 AND grp.retired_at IS NULL AND character.deleted = 0                AND grp.id NOT IN (SELECT value FROM json_each(?2))",
            world_id,
            held,
        )
        .fetch_all(&self.pool)
        .await
        .context("looking for work that has come due")?;
        let with_player: HashSet<i64> = members
            .iter()
            .filter(|member| member.active_player)
            .map(|member| member.interaction_group_id)
            .collect();
        // Per interaction group: its first wake-up, and whether a response is still open there.
        let mut first_in_group: HashMap<i64, ((i64, u8, i64), bool)> = HashMap::new();
        for member in members {
            let clock = CharacterClock {
                move_ready: member.move_ready,
                action_ready: member.action_ready,
                activity: member.activity_ends.map(|ends| ActivityClock {
                    ends,
                    check: member.check_at,
                    interrupted_at: member.interrupted_at,
                }),
                effect_ends: member.effect_ends,
            };
            let own = if clock.activity.is_some() {
                Some((clock.wake_time(), ACTIVITY, member.character_id))
            } else if member.active_player {
                Some((clock.own_time(), IDLE_PLAYER, member.character_id))
            } else if member.npc && with_player.contains(&member.interaction_group_id) {
                Some((clock.own_time(), IDLE_NPC, member.character_id))
            } else {
                None
            };
            let effect = clock
                .effect_ends
                .map(|ends| (ends, EFFECT, member.character_id));
            for wake in own.into_iter().chain(effect) {
                first_in_group
                    .entry(member.interaction_group_id)
                    .and_modify(|(first, _)| *first = (*first).min(wake))
                    .or_insert((wake, member.open_response));
            }
        }
        Ok(first_in_group
            .into_values()
            .filter_map(|((time, kind, character_id), open_response)| match kind {
                ACTIVITY => Some((time, kind, DueWork::Activity(character_id))),
                EFFECT => Some((time, kind, DueWork::Effect(character_id))),
                IDLE_NPC if !open_response => Some((time, kind, DueWork::NpcTurn(character_id))),
                _ => None,
            })
            .min_by_key(|(time, kind, work)| (*time, *kind, work.character_id()))
            .map(|(_, _, work)| work))
    }

    /// Whether the character's activity is waiting for a check before its end.
    pub async fn has_activity_check(&self, character_id: i64) -> Result<bool> {
        let waiting: Option<i64> = sqlx::query_scalar!(
            "SELECT at FROM activity_check WHERE character_id = ?",
            character_id,
        )
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("looking for a check of character {character_id}"))?;
        Ok(waiting.is_some())
    }

    /// The check of the character's activity has come: take it, and note the activity as looked
    /// at up to its time, before anything is narrated, so a failure while narrating cannot check
    /// it a second time. Returns the activity and the time of the check.
    pub async fn take_activity_check(&self, character_id: i64) -> Result<(Activity, i64, String)> {
        let mut transaction = self.pool.begin().await.context("taking a check")?;
        let check = sqlx::query!(
            "DELETE FROM activity_check WHERE character_id = ? RETURNING at, note",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("taking the check of character {character_id}"))?
        .with_context(|| format!("character {character_id} has no check waiting"))?;
        sqlx::query!(
            "UPDATE character_activity SET checked = ? WHERE character_id = ?",
            check.at,
            character_id,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("noting the check of character {character_id}"))?;
        let activity = Self::current_activity(&mut *transaction, character_id)
            .await?
            .with_context(|| format!("character {character_id} has no activity to check"))?;
        transaction
            .commit()
            .await
            .context("committing a taken check")?;
        Ok((activity, check.at, check.note))
    }

    /// The GM's UpdateActivityCheckTime: the next check of the character's activity is
    /// `seconds` after it began. Returns that time, or why it cannot be: the activity must be
    /// running, and the check comes after the last one and before the end.
    pub async fn set_activity_check(
        &self,
        character_id: i64,
        (seconds, check_for): (i64, &str),
    ) -> Result<std::result::Result<i64, String>> {
        let mut transaction = self.pool.begin().await.context("setting a check")?;
        let Some(window) = sqlx::query!(
            "SELECT started, ends, checked FROM character_activity WHERE character_id = ?",
            character_id,
        )
        .fetch_optional(&mut *transaction)
        .await
        .with_context(|| format!("reading the activity of character {character_id}"))?
        else {
            return Ok(Err("the character is not busy with an activity".to_string()));
        };
        let at = window.started + seconds;
        if at <= window.checked || at >= window.ends {
            return Ok(Err(format!(
                "the activity began at {}, was last looked at {} and ends at {}: choose a time after the one and before the other",
                game_clock(window.started),
                game_clock(window.checked),
                game_clock(window.ends)
            )));
        }
        sqlx::query!(
            "INSERT INTO activity_check (character_id, at, note) VALUES (?1, ?2, ?3) \
             ON CONFLICT (character_id) DO UPDATE SET at = excluded.at, note = excluded.note",
            character_id,
            at,
            check_for,
        )
        .execute(&mut *transaction)
        .await
        .with_context(|| format!("setting the check of character {character_id}"))?;
        transaction
            .commit()
            .await
            .context("committing a check time")?;
        Ok(Ok(at))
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
    use super::{ActivityClock, CharacterClock, Slot, game_clock};

    #[test]
    fn a_character_moves_and_acts_once_each_in_a_short_turn() {
        let mut clock = CharacterClock {
            move_ready: 0,
            action_ready: 0,
            activity: None,
            effect_ends: None,
        };
        // Acting leaves the move free, so the character is still at time zero.
        let (move_ready, action_ready) = clock.ready_after_using(Slot::Action).unwrap();
        assert_eq!((move_ready, action_ready), (0, 10));
        clock.move_ready = move_ready;
        clock.action_ready = action_ready;
        assert!(clock.ready_after_using(Slot::Action).is_err());
        // Moving as well uses the short turn up.
        assert_eq!(clock.ready_after_using(Slot::Move).unwrap(), (10, 10));
    }

    #[test]
    fn a_characters_times_come_from_its_ready_times_activity_and_check() {
        let idle = CharacterClock {
            move_ready: 30,
            action_ready: 20,
            activity: None,
            effect_ends: None,
        };
        assert_eq!((idle.own_time(), idle.wake_time()), (20, 20));
        // A later ready time is kept, the earlier one moves a short turn past the earliest.
        assert_eq!(idle.ready_after_end_turn(), (30, 30));

        let busy = CharacterClock {
            activity: Some(ActivityClock {
                ends: 600,
                check: None,
                interrupted_at: None,
            }),
            ..idle
        };
        assert_eq!((busy.own_time(), busy.wake_time()), (600, 600));
        let checked = CharacterClock {
            activity: Some(ActivityClock {
                ends: 600,
                check: Some(90),
                interrupted_at: None,
            }),
            ..idle
        };
        assert_eq!((checked.own_time(), checked.wake_time()), (600, 90));
        // Cut short at 120, its time is that, whatever was planned.
        let interrupted = CharacterClock {
            activity: Some(ActivityClock {
                ends: 600,
                check: Some(90),
                interrupted_at: Some(120),
            }),
            ..idle
        };
        assert_eq!(
            (interrupted.own_time(), interrupted.wake_time()),
            (120, 120)
        );
    }

    #[test]
    fn the_game_clock_reads_midnight_as_zero_and_counts_days() {
        assert_eq!(game_clock(0), "00:00:00");
        assert_eq!(game_clock(90), "00:01:30");
        assert_eq!(game_clock(86_399), "23:59:59");
        assert_eq!(game_clock(86_400 + 3 * 3600), "day 2 03:00:00");
    }
}
