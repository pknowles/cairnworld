//! Creating a world's objects, for scenario installation and for the
//! Storyteller's world-creation tools alike: one insert per kind of object, so both
//! build identical records. The Storyteller refers to objects by the IDs the
//! tools return; names stay distinct within a kind so people and the other
//! agents can still refer to them.

use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, Transaction, types::Json};

use super::{CharacterSeed, Store};
use crate::scenario::{Connection, InteractionGroup, ItemType, Location, Notes, Npc};
use crate::tools::reject;

// The kinds of top-level object the Questioner reviews, and the allowed values
// of the Storyteller and Questioner tools' `object` argument. These names are what the models
// read, so `Group` keeps its word until the model-facing names are chosen separately from the
// code's `InteractionGroup` (plans/agent-tuning.md, "Model-facing interaction group wording").
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum ObjectKind {
    Location,
    Connection,
    Group,
    Npc,
    ItemType,
    Item,
}

impl ObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Location => "location",
            Self::Connection => "connection",
            Self::Group => "group",
            Self::Npc => "npc",
            Self::ItemType => "item_type",
            Self::Item => "item",
        }
    }

    /// The fields creating or changing an object of this kind takes, and whether
    /// creating one needs it. They never overlap or contradict, so a call with
    /// valid fields is valid. An item is created lying at a location; it is
    /// picked up with `give_item`.
    pub fn fields(self, creating: bool) -> &'static [(&'static str, bool)] {
        match (self, creating) {
            (Self::Location, _) => &[
                ("name", true),
                ("location_kind", true),
                ("description", true),
            ],
            (Self::Connection, true) => &[
                ("name", true),
                ("from_id", true),
                ("to_id", true),
                ("travel_time", true),
                ("description", true),
            ],
            (Self::Connection, false) => &[
                ("name", false),
                ("from_id", false),
                ("to_id", false),
                ("travel_time", false),
                ("description", false),
            ],
            // An interaction group is never created or changed by itself: every NPC starts in
            // an interaction group of its own, `group_npcs` puts NPCs together, and an interaction group
            // goes with its last NPC.
            (Self::Group, _) => &[],
            (Self::Npc, true) => &[
                ("name", true),
                ("location_id", true),
                ("position", true),
                ("description", true),
                ("background", true),
                ("motive", true),
                ("ambition", false),
                ("sheet", false),
            ],
            (Self::Npc, false) => &[
                ("name", false),
                ("description", false),
                ("background", false),
                ("motive", false),
                ("ambition", false),
                ("sheet", false),
            ],
            (Self::ItemType, _) => &[("name", true), ("description", true), ("stats", false)],
            (Self::Item, true) => &[
                ("name", true),
                ("item_type_id", true),
                ("description", true),
                ("location_id", true),
            ],
            (Self::Item, false) => &[
                ("name", false),
                ("item_type_id", false),
                ("description", false),
                ("location_id", false),
            ],
        }
    }
}

// The fields of any object; which of them an object has depends on its kind.
// Objects are referred to by the IDs the tools return.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize)]
pub struct Fields {
    pub name: Option<String>,
    pub location_kind: Option<String>,
    pub description: Option<String>,
    pub position: Option<String>,
    pub from_id: Option<i64>,
    pub to_id: Option<i64>,
    pub travel_time: Option<i64>,
    pub location_id: Option<i64>,
    pub item_type_id: Option<i64>,
    pub background: Option<String>,
    pub motive: Option<String>,
    pub ambition: Option<String>,
    #[schemars(with = "Option<std::collections::BTreeMap<String, serde_json::Value>>")]
    pub sheet: Option<serde_json::Value>,
    #[schemars(with = "Option<std::collections::BTreeMap<String, serde_json::Value>>")]
    pub stats: Option<serde_json::Value>,
}

impl Fields {
    /// All fields the generic creation and update tools accept.
    pub fn names() -> Vec<String> {
        serde_json::to_value(Self::default())
            .expect("default fields should serialize")
            .as_object()
            .expect("fields should serialize as an object")
            .keys()
            .cloned()
            .collect()
    }

    /// The names of the fields that have a value.
    fn given(&self) -> Vec<String> {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(map)) => map
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(name, _)| name)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Refuse a field the kind does not have and, when creating, a missing one.
    pub(super) fn check(&self, kind: ObjectKind, creating: bool) -> Result<()> {
        let given = self.given();
        let has: Vec<&str> = kind
            .fields(creating)
            .iter()
            .map(|(name, _)| *name)
            .collect();
        if let Some(extra) = given.iter().find(|field| !has.contains(&field.as_str())) {
            if !creating && kind.fields(true).iter().any(|(name, _)| name == extra) {
                return reject(format!(
                    "A {}'s `{extra}` cannot be changed after it is created.",
                    kind.as_str()
                ));
            }
            return reject(format!(
                "A {} has the fields {}, not `{extra}`.",
                kind.as_str(),
                has.join(", ")
            ));
        }
        if creating {
            let missing: Vec<&str> = kind
                .fields(true)
                .iter()
                .filter(|(name, needed)| *needed && !given.iter().any(|field| field == name))
                .map(|(name, _)| *name)
                .collect();
            if !missing.is_empty() {
                return reject(format!("A {} needs {}.", kind.as_str(), missing.join(", ")));
            }
        }
        Ok(())
    }
}

/// The object a change created or acted on.
#[derive(Debug, Serialize)]
pub struct ChangedObject {
    pub kind: &'static str,
    pub id: i64,
    /// The interaction group made for an NPC that started a new one.
    #[serde(rename = "group")]
    pub interaction_group: Option<i64>,
}

/// The ID of a created object and the interaction group made for it, if it made one.
type Created = (i64, Option<i64>);

/// Where an item is: exactly one of these.
#[derive(Clone, Copy)]
pub(super) enum Holder {
    Location(i64),
    Character(i64),
}

/// A text that must be present and not blank.
fn need_text(field: &Option<String>, name: &str) -> Result<String> {
    match field.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => Ok(text.to_string()),
        _ => reject(format!("`{name}` is needed.")),
    }
}

/// A field `Fields::check` has already required.
fn need<T: Clone>(field: &Option<T>, name: &str) -> Result<T> {
    match field {
        Some(value) => Ok(value.clone()),
        None => reject(format!("`{name}` is needed.")),
    }
}

impl Store {
    pub(super) async fn insert_location(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        location: &Location,
    ) -> Result<i64> {
        let gm_notes = Json(&location.notes.gm);
        let storyteller_notes = Json(&location.notes.storyteller);
        Ok(sqlx::query!(
            "INSERT INTO location (world_id, name, kind, description, gm_notes, storyteller_notes) \
             VALUES (?, ?, ?, ?, ?, ?)",
            world_id,
            location.name,
            location.kind,
            location.description,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("creating location {}", location.name))?
        .last_insert_rowid())
    }

    /// Refuse ends that are not two different locations of the world, or that
    /// another connection (not `except`) already joins in that direction.
    pub(super) async fn ensure_ends(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        from: i64,
        to: i64,
        except: Option<i64>,
    ) -> Result<()> {
        if from == to {
            return reject("A connection cannot join a location to itself.");
        }
        Self::ensure_exists(transaction, world_id, ObjectKind::Location, from).await?;
        Self::ensure_exists(transaction, world_id, ObjectKind::Location, to).await?;
        let except = except.unwrap_or(0);
        if let Some(existing) = sqlx::query_scalar!(
            "SELECT id FROM connection WHERE world_id = ? AND from_location_id = ? \
             AND to_location_id = ? AND deleted = 0 AND id <> ?",
            world_id,
            from,
            to,
            except,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("looking for an existing connection")?
        {
            return reject(format!(
                "Connection {existing} already leads from location {from} to location {to}."
            ));
        }
        Ok(())
    }

    pub(super) async fn insert_connection(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        from_location_id: i64,
        to_location_id: i64,
        connection: &Connection,
    ) -> Result<i64> {
        let gm_notes = Json(&connection.notes.gm);
        let storyteller_notes = Json(&connection.notes.storyteller);
        Ok(sqlx::query!(
            "INSERT INTO connection (world_id, name, from_location_id, to_location_id, travel_time, description, gm_notes, storyteller_notes) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            world_id,
            connection.name,
            from_location_id,
            to_location_id,
            connection.travel_time,
            connection.description,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .context("creating connection")?
        .last_insert_rowid())
    }

    pub(super) async fn insert_interaction_group(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        location_id: i64,
        interaction_group: &InteractionGroup,
    ) -> Result<i64> {
        let chat_id = Self::new_interaction_group_chat(transaction, world_id, &[]).await?;
        let gm_notes = Json(&interaction_group.notes.gm);
        let storyteller_notes = Json(&interaction_group.notes.storyteller);
        let interaction_group_id = sqlx::query!(
            "INSERT INTO interaction_group (world_id, name, location_id, chat_id, gm_notes, storyteller_notes, scene_narrated) \
             VALUES (?, ?, ?, ?, ?, ?, 0)",
            world_id,
            interaction_group.name,
            location_id,
            chat_id,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("creating interaction interaction group {}", interaction_group.name))?
        .last_insert_rowid();
        Self::attach_chat(transaction, chat_id, interaction_group_id).await?;
        Ok(interaction_group_id)
    }

    pub(super) async fn insert_item_type(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        item_type: &ItemType,
    ) -> Result<i64> {
        let stats = Json(&item_type.stats);
        let gm_notes = Json(&item_type.notes.gm);
        let storyteller_notes = Json(&item_type.notes.storyteller);
        Ok(sqlx::query!(
            "INSERT INTO item_type (world_id, name, description, stats, gm_notes, storyteller_notes) VALUES (?, ?, ?, ?, ?, ?)",
            world_id,
            item_type.name,
            item_type.description,
            stats,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("creating item type {}", item_type.name))?
        .last_insert_rowid())
    }

    pub(super) async fn insert_item(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        item_type_id: i64,
        holder: Holder,
        name: &str,
        description: &str,
        notes: &Notes,
    ) -> Result<i64> {
        let gm_notes = Json(&notes.gm);
        let storyteller_notes = Json(&notes.storyteller);
        let item_id = sqlx::query!(
            "INSERT INTO item (world_id, item_type_id, name, description, gm_notes, storyteller_notes) \
             VALUES (?, ?, ?, ?, ?, ?)",
            world_id,
            item_type_id,
            name,
            description,
            gm_notes,
            storyteller_notes,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("creating item {name}"))?
        .last_insert_rowid();
        Self::move_item(transaction, item_id, holder)
            .await
            .with_context(|| format!("placing item {name}"))?;
        Ok(item_id)
    }

    pub(super) async fn insert_npc(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        interaction_group_id: i64,
        npc: &Npc,
    ) -> Result<i64> {
        let character_id = Self::insert_character(
            transaction,
            world_id,
            CharacterSeed {
                role: "npc",
                name: &npc.name,
                description: &npc.description,
                background: &npc.background,
                motive: &npc.motive,
                ambition: &npc.ambition,
                sheet: &npc.sheet,
                notes: &npc.notes,
            },
        )
        .await?;
        sqlx::query!(
            "INSERT INTO character_interaction_group (character_id, interaction_group_id, description) VALUES (?, ?, ?)",
            character_id,
            interaction_group_id,
            npc.position,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("placing NPC {}", npc.name))?;
        let agent_id = sqlx::query!("INSERT INTO agent (world_id) VALUES (?)", world_id)
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("creating NPC agent for {}", npc.name))?
            .last_insert_rowid();
        Self::create_agent_history(transaction, agent_id).await?;
        sqlx::query!(
            "INSERT INTO npc_agent (character_id, agent_id) VALUES (?, ?)",
            character_id,
            agent_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("linking NPC agent for {}", npc.name))?;
        Ok(character_id)
    }

    /// Add one object to a world whose Storyteller is creating its objects. The fields
    /// are checked against the kind, every reference must be an object of the
    /// world, and a name already taken changes nothing.
    pub async fn create_object(
        &self,
        world_id: i64,
        kind: ObjectKind,
        fields: &Fields,
    ) -> Result<ChangedObject> {
        if kind == ObjectKind::Group {
            return reject(
                "A group is made with an NPC: create the NPC at a location, and put NPCs together with group_npcs.",
            );
        }
        fields.check(kind, true)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("creating an object in world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["create_objects", "review"]).await?;
        let created = match kind {
            ObjectKind::Location => Self::create_location(&mut transaction, world_id, fields).await,
            ObjectKind::Connection => {
                Self::create_connection(&mut transaction, world_id, fields).await
            }
            ObjectKind::Group => unreachable!("a group is refused before it is made"),
            ObjectKind::Npc => Self::create_npc(&mut transaction, world_id, fields).await,
            ObjectKind::ItemType => {
                Self::create_item_type(&mut transaction, world_id, fields).await
            }
            ObjectKind::Item => Self::create_item(&mut transaction, world_id, fields).await,
        };
        let (id, interaction_group) = created?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing an object of world {world_id}"))?;
        Ok(ChangedObject {
            kind: kind.as_str(),
            id,
            interaction_group,
        })
    }

    async fn create_location(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        fields: &Fields,
    ) -> Result<Created> {
        let name = need(&fields.name, "name")?;
        Self::ensure_unused(transaction, world_id, ObjectKind::Location, &name).await?;
        let location = Location {
            name,
            kind: need(&fields.location_kind, "location_kind")?,
            description: need(&fields.description, "description")?,
            notes: Notes::default(),
        };
        let id = Self::insert_location(transaction, world_id, &location).await?;
        Ok((id, None))
    }

    async fn create_connection(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        fields: &Fields,
    ) -> Result<Created> {
        let name = need(&fields.name, "name")?;
        let from = need(&fields.from_id, "from_id")?;
        let to = need(&fields.to_id, "to_id")?;
        let travel_time = need(&fields.travel_time, "travel_time")?;
        if travel_time < 0 {
            return reject("A connection's travel time cannot be negative.");
        }
        Self::ensure_ends(transaction, world_id, from, to, None).await?;
        Self::ensure_unused(transaction, world_id, ObjectKind::Connection, &name).await?;
        // The ends are given as IDs, so the names in the record stay empty.
        let connection = Connection {
            name,
            from: String::new(),
            to: String::new(),
            travel_time,
            description: need(&fields.description, "description")?,
            notes: Notes::default(),
        };
        let id = Self::insert_connection(transaction, world_id, from, to, &connection).await?;
        Ok((id, None))
    }

    /// An NPC starts in an interaction group of its own, which is made with it.
    async fn create_npc(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        fields: &Fields,
    ) -> Result<Created> {
        let name = need(&fields.name, "name")?;
        Self::ensure_unused(transaction, world_id, ObjectKind::Npc, &name).await?;
        let location_id = need(&fields.location_id, "location_id")?;
        let interaction_group_id =
            Self::start_interaction_group(transaction, world_id, &name, location_id).await?;
        let npc = Npc {
            name,
            interaction_group: String::new(),
            position: need_text(&fields.position, "position")?,
            description: need(&fields.description, "description")?,
            background: need(&fields.background, "background")?,
            motive: need(&fields.motive, "motive")?,
            ambition: fields.ambition.clone().unwrap_or_default(),
            sheet: fields
                .sheet
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
            notes: Notes::default(),
        };
        let id = Self::insert_npc(transaction, world_id, interaction_group_id, &npc).await?;
        Ok((id, Some(interaction_group_id)))
    }

    async fn create_item_type(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        fields: &Fields,
    ) -> Result<Created> {
        let name = need(&fields.name, "name")?;
        Self::ensure_unused(transaction, world_id, ObjectKind::ItemType, &name).await?;
        let item_type = ItemType {
            name,
            description: need(&fields.description, "description")?,
            stats: fields
                .stats
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
            notes: Notes::default(),
        };
        let id = Self::insert_item_type(transaction, world_id, &item_type).await?;
        Ok((id, None))
    }

    /// An item is made lying at a location; `give_item` picks it up.
    async fn create_item(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        fields: &Fields,
    ) -> Result<Created> {
        let name = need(&fields.name, "name")?;
        Self::ensure_unused(transaction, world_id, ObjectKind::Item, &name).await?;
        let item_type_id = need(&fields.item_type_id, "item_type_id")?;
        Self::ensure_exists(transaction, world_id, ObjectKind::ItemType, item_type_id).await?;
        let location = need(&fields.location_id, "location_id")?;
        Self::ensure_exists(transaction, world_id, ObjectKind::Location, location).await?;
        let id = Self::insert_item(
            transaction,
            world_id,
            item_type_id,
            Holder::Location(location),
            &name,
            &need(&fields.description, "description")?,
            &Notes::default(),
        )
        .await?;
        Ok((id, None))
    }

    /// The interaction group a new NPC starts in on its own, so an interaction group never exists
    /// without a character. It is named after the NPC until it is renamed.
    async fn start_interaction_group(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        npc: &str,
        location_id: i64,
    ) -> Result<i64> {
        let name = format!("{npc}'s group");
        if let Some(existing) =
            Self::find_by_name(transaction, world_id, ObjectKind::Group, &name, true).await?
        {
            return reject(format!(
                "Group {existing} is already called `{name}`; rename it with group_npcs first."
            ));
        }
        Self::ensure_exists(transaction, world_id, ObjectKind::Location, location_id).await?;
        let interaction_group = InteractionGroup {
            name,
            location: String::new(),
            notes: Notes::default(),
        };
        Self::insert_interaction_group(transaction, world_id, location_id, &interaction_group).await
    }

    /// The object of `kind` called `name` in the world, if there is one.
    pub(super) async fn find_by_name(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        name: &str,
        include_deleted: bool,
    ) -> Result<Option<i64>> {
        match kind {
            ObjectKind::Location => {
                sqlx::query_scalar!(
                    "SELECT id FROM location WHERE world_id = ? AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Group => {
                sqlx::query_scalar!(
                    "SELECT id FROM interaction_group WHERE world_id = ? AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Connection => {
                sqlx::query_scalar!(
                    "SELECT id FROM connection WHERE world_id = ? AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::ItemType => {
                sqlx::query_scalar!(
                    "SELECT id FROM item_type WHERE world_id = ? AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Npc => {
                sqlx::query_scalar!(
                    "SELECT id FROM character WHERE world_id = ? AND role = 'npc' AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Item => {
                sqlx::query_scalar!(
                    "SELECT id FROM item WHERE world_id = ? AND name = ? AND (deleted = 0 OR ?)",
                    world_id,
                    name,
                    include_deleted,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
        }
        .with_context(|| format!("looking up {} {name}", kind.as_str()))
    }

    /// Refuse an ID that is not an object of the kind in this world.
    pub(super) async fn ensure_exists(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
    ) -> Result<()> {
        let found = match kind {
            ObjectKind::Location => {
                sqlx::query_scalar!(
                    "SELECT id FROM location WHERE id = ? AND world_id = ? AND deleted = 0",
                    id,
                    world_id,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Connection => {
                sqlx::query_scalar!(
                    "SELECT id FROM connection WHERE id = ? AND world_id = ? AND deleted = 0",
                    id,
                    world_id,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Group => sqlx::query_scalar!(
                "SELECT id FROM interaction_group WHERE id = ? AND world_id = ? AND deleted = 0",
                id,
                world_id,
            )
            .fetch_optional(&mut **transaction)
            .await,
            ObjectKind::Npc => {
                sqlx::query_scalar!(
                    "SELECT id FROM character WHERE id = ? AND world_id = ? AND role = 'npc' \
                     AND deleted = 0",
                    id,
                    world_id,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::ItemType => {
                sqlx::query_scalar!(
                    "SELECT id FROM item_type WHERE id = ? AND world_id = ? AND deleted = 0",
                    id,
                    world_id,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
            ObjectKind::Item => {
                sqlx::query_scalar!(
                    "SELECT id FROM item WHERE id = ? AND world_id = ? AND deleted = 0",
                    id,
                    world_id,
                )
                .fetch_optional(&mut **transaction)
                .await
            }
        }
        .with_context(|| format!("looking up {} {id}", kind.as_str()))?;
        match found {
            Some(_) => Ok(()),
            None => {
                // Say which ids do exist, so the next attempt can use one.
                let existing: Vec<String> = Self::review_entries(transaction, world_id)
                    .await?
                    .into_iter()
                    .filter(|entry| entry.kind == kind.as_str())
                    .map(|entry| entry.id.to_string())
                    .collect();
                reject(format!(
                    "There is no {} with id {id} in the world. Existing {} ids: {}.",
                    kind.as_str(),
                    kind.as_str(),
                    if existing.is_empty() {
                        "none".to_string()
                    } else {
                        existing.join(", ")
                    }
                ))
            }
        }
    }

    pub(super) async fn ensure_unused(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        name: &str,
    ) -> Result<()> {
        // A deleted object keeps its name, since it still exists.
        match Self::find_by_name(transaction, world_id, kind, name, true).await? {
            Some(id) => reject(format!(
                "The world already has {} {id} called `{name}`; give id {id} to change it.",
                kind.as_str()
            )),
            None => Ok(()),
        }
    }

    /// The Questioner's review no longer holds for an object that changed.
    pub(super) async fn clear_review(
        transaction: &mut Transaction<'_, Sqlite>,
        kind: ObjectKind,
        object_id: i64,
    ) -> Result<()> {
        let kind = kind.as_str();
        sqlx::query!(
            "DELETE FROM object_reviewed WHERE kind = ? AND object_id = ?",
            kind,
            object_id,
        )
        .execute(&mut **transaction)
        .await
        .context("clearing a review")?;
        Ok(())
    }

    pub(super) async fn ensure_stage(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        wanted: &[&str],
    ) -> Result<()> {
        let stage =
            sqlx::query_scalar!("SELECT generation_stage FROM world WHERE id = ?", world_id)
                .fetch_one(&mut **transaction)
                .await
                .with_context(|| format!("loading world {world_id}"))?;
        if !wanted.contains(&stage.as_str()) {
            let wanted = wanted.join("` or `");
            return reject(format!(
                "That does not apply now: the world is at the `{stage}` stage, not `{wanted}`."
            ));
        }
        Ok(())
    }

    pub(super) async fn move_item(
        transaction: &mut Transaction<'_, Sqlite>,
        item_id: i64,
        holder: Holder,
    ) -> Result<()> {
        sqlx::query!("DELETE FROM item_location WHERE item_id = ?", item_id)
            .execute(&mut **transaction)
            .await
            .context("taking an item from its location")?;
        sqlx::query!("DELETE FROM item_character WHERE item_id = ?", item_id)
            .execute(&mut **transaction)
            .await
            .context("taking an item from its holder")?;
        match holder {
            Holder::Location(location_id) => {
                sqlx::query!(
                    "INSERT INTO item_location (item_id, location_id) VALUES (?, ?)",
                    item_id,
                    location_id,
                )
                .execute(&mut **transaction)
                .await
            }
            Holder::Character(character_id) => {
                sqlx::query!(
                    "INSERT INTO item_character (item_id, character_id) VALUES (?, ?)",
                    item_id,
                    character_id,
                )
                .execute(&mut **transaction)
                .await
            }
        }
        .with_context(|| format!("placing item {item_id}"))?;
        Ok(())
    }
}

/// Fixtures the tests of the three world-creation modules share.
#[cfg(test)]
pub(in crate::store) mod fixtures {
    use crate::store::{Fields, ObjectKind, Store, TestDatabase};

    pub(in crate::store) async fn world_creating_objects() -> (Store, TestDatabase, i64) {
        let db = TestDatabase::new("authoring");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let world_id = store
            .create_world_to_generate(&owner, "a seed")
            .await
            .unwrap()
            .world_id;
        sqlx::query!(
            "UPDATE world SET generation_stage = 'create_objects' WHERE id = ?",
            world_id
        )
        .execute(&store.pool)
        .await
        .unwrap();
        (store, db, world_id)
    }

    pub(in crate::store) async fn set_stage(store: &Store, world: i64, stage: &str) {
        sqlx::query("UPDATE world SET generation_stage = ? WHERE id = ?")
            .bind(stage)
            .bind(world)
            .execute(&store.pool)
            .await
            .unwrap();
    }

    pub(in crate::store) async fn create(
        store: &Store,
        world: i64,
        kind: ObjectKind,
        fields: Fields,
    ) -> i64 {
        store.create_object(world, kind, &fields).await.unwrap().id
    }

    pub(in crate::store) fn location_fields(name: &str) -> Fields {
        Fields {
            name: Some(name.into()),
            location_kind: Some("room".into()),
            description: Some(format!("The {name}.")),
            ..Fields::default()
        }
    }

    /// An NPC that starts a new interaction group: the interaction group's and the NPC's IDs.
    pub(in crate::store) async fn interaction_group_with_npc(
        store: &Store,
        world: i64,
        interaction_group: &str,
        location_id: i64,
        npc: &str,
    ) -> (i64, i64) {
        let changed = store
            .create_object(world, ObjectKind::Npc, &npc_at(npc, location_id))
            .await
            .unwrap();
        let interaction_group_id = store
            .interaction_group_npcs(
                world,
                &[changed.id],
                interaction_group,
                location_id,
                "by the door",
            )
            .await
            .unwrap();
        (interaction_group_id, changed.id)
    }

    /// An NPC that starts in an interaction group of its own at a location.
    pub(in crate::store) fn npc_at(name: &str, location: i64) -> Fields {
        Fields {
            location_id: Some(location),
            ..npc_fields(name)
        }
    }

    pub(in crate::store) fn npc_fields(name: &str) -> Fields {
        Fields {
            name: Some(name.into()),
            position: Some("by the door".into()),
            description: Some(String::new()),
            background: Some("Has a past.".into()),
            motive: Some("Has a goal.".into()),
            ..Fields::default()
        }
    }
}

#[cfg(test)]
mod id_tests {
    use super::fixtures::*;
    use super::*;

    #[tokio::test]
    async fn the_storyteller_creates_a_world_one_object_at_a_time() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        create(
            &store,
            world,
            ObjectKind::Connection,
            Fields {
                name: Some("Hut path".into()),
                from_id: Some(hut),
                to_id: Some(yard),
                travel_time: Some(1),
                description: Some("A short path.".into()),
                ..Fields::default()
            },
        )
        .await;
        let (_, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        let loaf = create(
            &store,
            world,
            ObjectKind::ItemType,
            Fields {
                name: Some("loaf".into()),
                description: Some("Bread.".into()),
                ..Fields::default()
            },
        )
        .await;
        let changed = store
            .create_object(
                world,
                ObjectKind::Item,
                &Fields {
                    name: Some("stale loaf".into()),
                    item_type_id: Some(loaf),
                    location_id: Some(hut),
                    description: Some("Hard.".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(changed.id, 1);
        assert!(
            store
                .read_object(world, ObjectKind::Npc, toma)
                .await
                .unwrap()
                .contains("Toma")
        );
    }

    #[tokio::test]
    async fn rejected_creation_changes_nothing_and_creation_requires_the_creating_stage() {
        let (store, _db, world) = world_creating_objects().await;
        create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let error = store
            .create_object(world, ObjectKind::Location, &location_fields("hut"))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("called `hut`"));
        let error = store
            .create_object(
                world,
                ObjectKind::Npc,
                &Fields {
                    name: Some("Toma".into()),
                    location_id: Some(99),
                    position: Some("by the door".into()),
                    description: Some(String::new()),
                    background: Some(String::new()),
                    motive: Some(String::new()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("no location with id 99"));
        let changed = store
            .create_object(world, ObjectKind::Location, &location_fields("yard"))
            .await
            .unwrap();
        assert_eq!(changed.id, 2);
        set_stage(&store, world, "ask").await;
        let error = store
            .create_object(world, ObjectKind::Location, &location_fields("field"))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not `create_objects` or `review`"));
    }

    #[tokio::test]
    async fn held_items_are_reviewed_with_their_npc() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let (_, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        let axe_type = create(
            &store,
            world,
            ObjectKind::ItemType,
            Fields {
                name: Some("axe".into()),
                description: Some(String::new()),
                ..Fields::default()
            },
        )
        .await;
        set_stage(&store, world, "review").await;
        store
            .set_reviewed(world, ObjectKind::Npc, toma, true)
            .await
            .unwrap();
        set_stage(&store, world, "create_objects").await;
        let item = create(
            &store,
            world,
            ObjectKind::Item,
            Fields {
                name: Some("wood axe".into()),
                item_type_id: Some(axe_type),
                location_id: Some(hut),
                description: Some(String::new()),
                ..Fields::default()
            },
        )
        .await;
        store.give_item(world, item, toma).await.unwrap();
        assert!(
            store
                .review_list(world)
                .await
                .unwrap()
                .iter()
                .all(|entry| entry.kind != "item")
        );
        assert!(
            store
                .read_object(world, ObjectKind::Item, item)
                .await
                .unwrap()
                .contains("Toma")
        );
        assert!(
            !store
                .review_list(world)
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.id == toma)
                .unwrap()
                .reviewed
        );
    }

    #[tokio::test]
    async fn duplicate_connections_are_refused_by_their_ids() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let fields = Fields {
            name: Some("Hut path".into()),
            from_id: Some(hut),
            to_id: Some(yard),
            travel_time: Some(1),
            description: Some(String::new()),
            ..Fields::default()
        };
        create(&store, world, ObjectKind::Connection, fields.clone()).await;
        let error = store
            .create_object(world, ObjectKind::Connection, &fields)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("already leads"));
    }

    #[tokio::test]
    async fn a_kind_refuses_fields_it_does_not_have_and_creation_needs_the_ones_it_does() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;

        // A field of another kind is refused, and the kind's fields are listed.
        let error = store
            .create_object(
                world,
                ObjectKind::Location,
                &Fields {
                    item_type_id: Some(1),
                    ..location_fields("yard")
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "A location has the fields name, location_kind, description, not `item_type_id`"
            ),
            "{error:#}"
        );

        // An interaction group has no creation of its own, and an NPC needs one.
        let error = store
            .create_object(
                world,
                ObjectKind::Group,
                &Fields {
                    name: Some("family".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("A group is made with an NPC"),
            "{error:#}"
        );
        let error = store
            .create_object(world, ObjectKind::Npc, &npc_fields("Toma"))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("A npc needs location_id"),
            "{error:#}"
        );
        // An interaction group name is unique, though only its ID identifies the interaction group.
        let orchard = create(
            &store,
            world,
            ObjectKind::Location,
            location_fields("orchard"),
        )
        .await;
        let (family, _) =
            interaction_group_with_npc(&store, world, "family", orchard, "Toma").await;
        let mara = create(&store, world, ObjectKind::Npc, npc_at("Mara", orchard)).await;
        let error = store
            .interaction_group_npcs(world, &[mara], "family", orchard, "under the trees")
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("Group {family} is already called `family`")),
            "{error:#}"
        );

        // An item is created at a location.
        let loaf = create(
            &store,
            world,
            ObjectKind::ItemType,
            Fields {
                name: Some("loaf".into()),
                description: Some(String::new()),
                ..Fields::default()
            },
        )
        .await;
        let error = store
            .create_object(
                world,
                ObjectKind::Item,
                &Fields {
                    name: Some("stale loaf".into()),
                    item_type_id: Some(loaf),
                    description: Some(String::new()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("needs location_id"),
            "{error:#}"
        );

        // An update is refused the same way, but needs nothing.
        let error = store
            .update_object(
                world,
                ObjectKind::Location,
                hut,
                &Fields {
                    motive: Some("x".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not `motive`"), "{error:#}");
        store
            .update_object(
                world,
                ObjectKind::Location,
                hut,
                &Fields {
                    description: Some("Smaller.".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap();
    }
}
