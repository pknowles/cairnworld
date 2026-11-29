//! The GM's tools that apply Cairn's rules, which Rust rolls and records (design.md: Rules and
//! action execution). The GM decides what is at risk and how hard it is; the dice are not its.

use std::sync::Arc;

use anyhow::Result;
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use super::Game;
use crate::{
    llm::Backend,
    prompts,
    store::Attribute,
    tools::{Tool, ToolOutcome, reject},
};

/// The most a modifier may move a save's target.
const MAX_MODIFIER: i64 = 10;

pub(super) fn tools<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Vec<Tool>>
where
    B: Backend + Send + Sync + 'static,
{
    Ok(vec![save_tool(game, members)?])
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Save {
    // The character in this group who rolls.
    character_id: i64,
    // The attribute rolled against.
    attribute: Attribute,
    // Added to the attribute for this save, from -10 to 10.
    modifier: i64,
    // What the save is for, in a few words.
    reason: String,
}

/// The GM's tool for rolling a save for a character of `members`.
fn save_tool<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(Save))?;
    let definition = prompts::current()?.gm.tools.tool("save", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(definition, move |save: Save, source| {
        let game = Arc::clone(&game);
        let members = members.clone();
        async move {
            let id = save.character_id;
            if !members.contains(&id) {
                return reject(format!("character {id} is not in this group"));
            }
            if save.modifier.abs() > MAX_MODIFIER {
                return reject(format!(
                    "the modifier is from -{MAX_MODIFIER} to {MAX_MODIFIER}"
                ));
            }
            if save.reason.trim().is_empty() {
                return reject("say what the save is for");
            }
            let name = game.store.character_name(id).await?;
            let key = save.attribute.key().to_uppercase();
            let Some(rolled) = game
                .store
                .save(id, save.attribute, save.modifier, &save.reason, source)
                .await?
            else {
                return reject(format!("{name} has no {key}"));
            };
            let outcome = if rolled.passed { "passed" } else { "failed" };
            Ok(ToolOutcome::Completed(format!(
                "Rolled: {name} {outcome} the {key} save ({})",
                save.reason
            )))
        }
    }))
}
