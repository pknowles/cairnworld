//! The mechanical part of a character's sheet and the saves rolled against it (design.md: Rules
//! and action execution). The sheet is stored as one JSON object that also holds fiction the
//! rules never read, so single values are changed in place and the rest is left as it is.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, ensure};
use rand::Rng;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, Transaction};

use super::{SaveRequest, Store};

/// A value that damage reduces and recovery restores up to its maximum. It is written
/// `current/max`, such as 5/12, everywhere: in the stored sheet, in what authors write and in
/// what the models read, which is the shortest of the forms.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Stat {
    pub current: i64,
    pub max: i64,
}

impl Stat {
    /// An undamaged value.
    pub fn full(value: i64) -> Self {
        Self {
            current: value,
            max: value,
        }
    }
}

impl fmt::Display for Stat {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}/{}", self.current, self.max)
    }
}

impl From<Stat> for String {
    fn from(stat: Stat) -> Self {
        stat.to_string()
    }
}

impl TryFrom<String> for Stat {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl FromStr for Stat {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let written = || format!("{text:?} is not written current/max, such as 5/12");
        let (current, max) = text.split_once('/').with_context(written)?;
        let stat = Self {
            current: current.parse().with_context(written)?,
            max: max.parse().with_context(written)?,
        };
        ensure!(
            (0..=stat.max).contains(&stat.current),
            "{text:?}: the current value is from 0 to the maximum"
        );
        Ok(stat)
    }
}

// Inline, and without a doc comment, so the GM's tool definition does not carry a definition of
// its own for it.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[schemars(inline)]
pub enum Attribute {
    #[serde(rename = "str")]
    Strength,
    #[serde(rename = "dex")]
    Dexterity,
    #[serde(rename = "wil")]
    Willpower,
}

impl Attribute {
    /// The attribute's key in the sheet and in `save_roll`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Strength => "str",
            Self::Dexterity => "dex",
            Self::Willpower => "wil",
        }
    }
}

/// What a sheet records so far. A player character's values appear as creation rolls them, and
/// a character the scenario gives none has none.
#[derive(Debug, Default, Deserialize)]
pub struct CharacterSheet {
    pub hp: Option<Stat>,
    #[serde(rename = "str")]
    pub strength: Option<Stat>,
    #[serde(rename = "dex")]
    pub dexterity: Option<Stat>,
    #[serde(rename = "wil")]
    pub willpower: Option<Stat>,
    #[serde(default)]
    pub ready: bool,
}

impl CharacterSheet {
    pub fn parse(sheet: &str) -> Result<Self> {
        serde_json::from_str(sheet).context("decoding a character sheet")
    }

    /// Check a sheet an author or the Storyteller wrote before it is stored.
    pub fn check(sheet: &serde_json::Value) -> Result<()> {
        Self::deserialize(sheet)
            .map(|_| ())
            .context("a sheet's hp, str, dex and wil are each written current/max, such as 5/12")
    }

    pub fn attribute(&self, attribute: Attribute) -> Option<Stat> {
        match attribute {
            Attribute::Strength => self.strength,
            Attribute::Dexterity => self.dexterity,
            Attribute::Willpower => self.willpower,
        }
    }

    /// Whether character creation has rolled everything a character needs to begin.
    pub fn is_rolled(&self) -> bool {
        self.hp.is_some()
            && self.strength.is_some()
            && self.dexterity.is_some()
            && self.willpower.is_some()
    }
}

/// A save as rolled: Cairn's d20 at or under the target succeeds, with 1 always succeeding and
/// 20 always failing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Save {
    pub roll: i64,
    pub target: i64,
    pub passed: bool,
}

impl Save {
    pub fn new(roll: i64, target: i64) -> Self {
        Self {
            roll,
            target,
            passed: roll == 1 || (roll != 20 && roll <= target),
        }
    }
}

impl Store {
    /// A character's sheet, decoded.
    pub(super) async fn sheet_in(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
    ) -> Result<CharacterSheet> {
        let sheet = sqlx::query_scalar!("SELECT sheet FROM character WHERE id = ?", character_id)
            .fetch_one(&mut **transaction)
            .await
            .with_context(|| format!("reading the sheet of character {character_id}"))?;
        CharacterSheet::parse(&sheet)
    }

    /// Set one top-level value of a character's sheet, leaving the rest of it as it is.
    pub(super) async fn set_sheet_value(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let path = format!("$.{key}");
        let value = value.to_string();
        sqlx::query!(
            "UPDATE character SET sheet = json_set(sheet, ?, json(?)) WHERE id = ?",
            path,
            value,
            character_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("setting {key} on the sheet of character {character_id}"))?;
        Ok(())
    }

    /// The GM's Save: roll a d20 against the character's attribute plus the modifier and record
    /// it once, with `source` the GM's tool call. None when the character has no such attribute.
    pub async fn save(
        &self,
        character_id: i64,
        request: &SaveRequest,
        source: i64,
    ) -> Result<Option<Save>> {
        let mut transaction = self.pool.begin().await.context("starting a save")?;
        let save = Self::save_in(&mut transaction, character_id, request, source).await?;
        transaction.commit().await.context("committing a save")?;
        Ok(save)
    }

    /// [`Self::save`] within a transaction.
    pub(super) async fn save_in(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        request: &SaveRequest,
        source: i64,
    ) -> Result<Option<Save>> {
        let &SaveRequest {
            attribute,
            modifier,
            ref reason,
        } = request;
        let Some(stat) = Self::sheet_in(transaction, character_id)
            .await?
            .attribute(attribute)
        else {
            return Ok(None);
        };
        let save = Save::new(
            rand::rng().random_range(1..=20),
            stat.current.saturating_add(modifier),
        );
        let key = attribute.key();
        sqlx::query!(
            "INSERT INTO save_roll (character_id, attribute, reason, modifier, target, roll, passed, source_tool_execution_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            character_id,
            key,
            reason,
            modifier,
            save.target,
            save.roll,
            save.passed,
            source,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording a {key} save of character {character_id}"))?;
        Ok(Some(save))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sheet_keeps_its_fiction_but_its_attributes_must_be_written_current_over_max() {
        for ok in [
            serde_json::json!({}),
            serde_json::json!({"hp": "6/6", "str": "8/12", "weapon": {"name": "axe"}}),
            serde_json::json!({"dex": "0/10"}),
        ] {
            CharacterSheet::check(&ok).unwrap();
        }
        for wrong in [
            serde_json::json!({"hp": 6}),
            serde_json::json!({"hp": "6"}),
            serde_json::json!({"dex": "13/12"}),
            serde_json::json!({"dex": "-1/12"}),
            serde_json::json!({"wil": "strong"}),
            serde_json::json!({"wil": {"current": 8, "max": 8}}),
        ] {
            assert!(CharacterSheet::check(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_save_passes_at_or_under_its_target_but_a_one_always_passes_and_a_twenty_always_fails() {
        for (roll, target, passed) in [
            (10, 10, true),
            (11, 10, false),
            (1, 0, true),
            (1, -5, true),
            (20, 25, false),
            (20, 20, false),
            (19, 19, true),
            (2, 1, false),
        ] {
            assert_eq!(
                Save::new(roll, target).passed,
                passed,
                "rolled {roll} against {target}"
            );
        }
    }
}
