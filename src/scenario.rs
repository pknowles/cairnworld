use std::{fs, path::Path as FilePath};

use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Notes {
    #[serde(default = "empty_object")]
    pub gm: Value,
    #[serde(default = "empty_object")]
    pub storyteller: Value,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: String,
    #[serde(default)]
    pub initial_prompt: String,
    #[serde(default)]
    pub storyteller_summary: String,
    #[serde(default)]
    pub notes: Notes,
    pub starting_location: String,
    #[serde(rename = "starting_group")]
    pub starting_interaction_group: String,
    /// Where within its location the first player's character starts.
    pub starting_position: String,
    pub locations: Vec<Location>,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(rename = "groups")]
    pub interaction_groups: Vec<InteractionGroup>,
    #[serde(default)]
    pub npcs: Vec<Npc>,
    #[serde(default)]
    pub item_types: Vec<ItemType>,
    #[serde(default)]
    pub spell_types: Vec<ItemType>,
    #[serde(default)]
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub name: String,
    pub kind: String,
    pub description: String,
    #[serde(default)]
    #[schemars(skip)]
    pub notes: Notes,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub name: String,
    pub from: String,
    pub to: String,
    pub travel_time: i64,
    pub description: String,
    #[serde(default)]
    #[schemars(skip)]
    pub notes: Notes,
}

/// The characters who can currently interact with one another, the chat they share and the coarse
/// location that bounds them. It is named for what they can do, not for what they are: models read
/// "group" as a faction. (The scenario file still calls it `groups` until the model-facing wording
/// is chosen.)
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionGroup {
    pub name: String,
    pub location: String,
    #[serde(default)]
    #[schemars(skip)]
    pub notes: Notes,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Npc {
    pub name: String,
    #[serde(rename = "group")]
    pub interaction_group: String,
    /// Where within its location the NPC is.
    pub position: String,
    pub description: String,
    #[serde(default)]
    pub background: String,
    #[serde(default)]
    pub motive: String,
    #[serde(default)]
    pub ambition: String,
    #[serde(default = "empty_object")]
    #[schemars(with = "std::collections::BTreeMap<String, Value>")]
    pub sheet: Value,
    #[serde(default)]
    #[schemars(skip)]
    pub notes: Notes,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ItemType {
    pub name: String,
    pub description: String,
    #[serde(default = "empty_object")]
    #[schemars(with = "std::collections::BTreeMap<String, Value>")]
    pub stats: Value,
    #[serde(default)]
    #[schemars(skip)]
    pub notes: Notes,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub name: String,
    pub item_type: String,
    pub location: String,
    pub description: String,
    #[serde(default)]
    pub notes: Notes,
}

impl Scenario {
    /// The checked-in hut scenario (`testdata/hut_scenario.json`) most tests install.
    #[cfg(test)]
    pub(crate) fn hut() -> Self {
        Self::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/hut_scenario.json"
        ))
        .unwrap()
    }

    pub fn read(path: impl AsRef<FilePath>) -> Result<Self> {
        let path = path.as_ref();
        let source = fs::read_to_string(path)
            .with_context(|| format!("reading scenario {}", path.display()))?;
        let scenario: Self = serde_json::from_str(&source)
            .with_context(|| format!("parsing scenario {}", path.display()))?;
        scenario.validate()?;
        Ok(scenario)
    }

    pub fn validate(&self) -> Result<()> {
        let location_names = self
            .locations
            .iter()
            .map(|location| location.name.as_str())
            .collect::<std::collections::HashSet<_>>();
        ensure!(
            location_names.len() == self.locations.len(),
            "scenario has duplicate location names"
        );
        ensure!(
            location_names.contains(self.starting_location.as_str()),
            "scenario start location {} does not exist",
            self.starting_location
        );
        for connection in &self.connections {
            ensure!(
                location_names.contains(connection.from.as_str())
                    && location_names.contains(connection.to.as_str()),
                "connection references an unknown location"
            );
            ensure!(
                connection.from != connection.to,
                "connection cannot connect a location to itself"
            );
            ensure!(
                connection.travel_time >= 0,
                "connection travel time cannot be negative"
            );
        }
        let interaction_group_names = self
            .interaction_groups
            .iter()
            .map(|interaction_group| interaction_group.name.as_str())
            .collect::<std::collections::HashSet<_>>();
        ensure!(
            interaction_group_names.len() == self.interaction_groups.len(),
            "scenario has duplicate group names"
        );
        ensure!(
            interaction_group_names.contains(self.starting_interaction_group.as_str()),
            "scenario starting group {} does not exist",
            self.starting_interaction_group
        );
        for interaction_group in &self.interaction_groups {
            ensure!(
                location_names.contains(interaction_group.location.as_str()),
                "group {} references an unknown location",
                interaction_group.name
            );
        }
        ensure!(
            !self.starting_position.trim().is_empty(),
            "scenario starting position is empty"
        );
        for npc in &self.npcs {
            ensure!(
                interaction_group_names.contains(npc.interaction_group.as_str()),
                "NPC {} references an unknown group",
                npc.name
            );
            ensure!(
                !npc.position.trim().is_empty(),
                "NPC {} has no position",
                npc.name
            );
        }
        let item_type_names = self
            .item_types
            .iter()
            .map(|item_type| item_type.name.as_str())
            .collect::<std::collections::HashSet<_>>();
        ensure!(
            item_type_names.len() == self.item_types.len(),
            "scenario has duplicate item type names"
        );
        for item in &self.items {
            ensure!(
                item_type_names.contains(item.item_type.as_str()),
                "item {} references an unknown item type",
                item.name
            );
            ensure!(
                location_names.contains(item.location.as_str()),
                "item {} references an unknown location",
                item.name
            );
        }
        let spell_type_names = self
            .spell_types
            .iter()
            .map(|spell_type| spell_type.name.as_str())
            .collect::<std::collections::HashSet<_>>();
        ensure!(
            spell_type_names.len() == self.spell_types.len(),
            "scenario has duplicate spell type names"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bread_thief_npc_fields_survive_import_into_npc_context() {
        use crate::store::{Store, TestDatabase};

        let scenario = Scenario::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scenarios/bread_thief.json"
        ))
        .unwrap();
        let db = TestDatabase::new("bread-thief-context");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("scenario@example.test", "Scenario")
            .await
            .unwrap();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        let interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let ids = store
            .interaction_group_npc_ids(interaction_group)
            .await
            .unwrap();
        assert_eq!(ids.len(), scenario.npcs.len());
        for id in ids {
            let scene = store.npc_scene(id).await.unwrap();
            let authored = scenario
                .npcs
                .iter()
                .find(|npc| npc.name == scene.you.name)
                .unwrap();
            assert_eq!(scene.background, authored.background);
            assert_eq!(scene.motive, authored.motive);
            assert_eq!(scene.ambition, authored.ambition);
            println!("NPC_PACKET {}", serde_json::to_string(&scene).unwrap());
        }
    }

    #[test]
    fn a_character_without_a_position_is_refused() {
        let mut scenario = Scenario::hut();
        scenario.starting_position = "  ".into();
        assert!(
            scenario
                .validate()
                .unwrap_err()
                .to_string()
                .contains("starting position")
        );
        let mut scenario = Scenario::hut();
        scenario.npcs[0].position = String::new();
        assert!(
            scenario
                .validate()
                .unwrap_err()
                .to_string()
                .contains("has no position")
        );
    }

    #[test]
    fn rejects_a_reference_to_a_missing_location() {
        let scenario = Scenario {
            name: "test".into(),
            initial_prompt: String::new(),
            storyteller_summary: String::new(),
            notes: Notes::default(),
            starting_location: "hut".into(),
            starting_interaction_group: "hut".into(),
            starting_position: "at the door".into(),
            locations: vec![Location {
                name: "hut".into(),
                kind: "hut".into(),
                description: String::new(),
                notes: Notes::default(),
            }],
            connections: vec![],
            interaction_groups: vec![InteractionGroup {
                name: "hut".into(),
                location: "hut".into(),
                notes: Notes::default(),
            }],
            npcs: vec![Npc {
                name: "Toma".into(),
                interaction_group: "missing".into(),
                position: "by the fire".into(),
                description: String::new(),
                background: String::new(),
                motive: String::new(),
                ambition: String::new(),
                sheet: empty_object(),
                notes: Notes::default(),
            }],
            item_types: vec![],
            spell_types: vec![],
            items: vec![],
        };

        assert!(scenario.validate().is_err());
    }
}
