//! Changing the objects of a world being built: replacing fields, and
//! deleting by flag. A delete only flags an object; nothing is removed.
//! Objects are addressed by the IDs the tools return.

use anyhow::{Context, Result};
use sqlx::{Sqlite, Transaction};

use crate::scenario::{InteractionGroup, Notes};
use crate::tools::reject;

use super::{
    CharacterSheet, Store,
    authoring::{ChangedObject, Fields, Holder, ObjectKind},
};

/// One change to the world being built.
pub enum ObjectChange<'a> {
    Create {
        kind: ObjectKind,
        fields: &'a Fields,
    },
    Update {
        kind: ObjectKind,
        id: i64,
        fields: &'a Fields,
    },
    Delete {
        kind: ObjectKind,
        id: i64,
    },
}

impl ObjectChange<'_> {
    /// How a completed change is reported.
    pub fn past_tense(&self) -> &'static str {
        match self {
            Self::Create { .. } => "Created",
            Self::Update { .. } => "Changed",
            Self::Delete { .. } => "Deleted",
        }
    }
}

impl Store {
    pub async fn change_object(
        &self,
        world_id: i64,
        change: ObjectChange<'_>,
    ) -> Result<ChangedObject> {
        match change {
            ObjectChange::Create { kind, fields } => {
                self.create_object(world_id, kind, fields).await
            }
            ObjectChange::Update { kind, id, fields } => {
                self.update_object(world_id, kind, id, fields).await
            }
            ObjectChange::Delete { kind, id } => self.delete_object(world_id, kind, id).await,
        }
    }

    /// Replace the given fields of an object; the others keep their value, and
    /// the Questioner's review no longer holds for the object.
    pub async fn update_object(
        &self,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
        fields: &Fields,
    ) -> Result<ChangedObject> {
        if kind == ObjectKind::Group {
            return reject("A group cannot be changed; put NPCs together with group_npcs.");
        }
        fields.check(kind, false)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("updating an object in world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["create_objects", "review"]).await?;
        Self::ensure_exists(&mut transaction, world_id, kind, id).await?;
        if let Some(name) = &fields.name {
            Self::ensure_name_free(&mut transaction, world_id, kind, name, id).await?;
        }
        Self::apply_update(&mut transaction, world_id, kind, id, fields).await?;
        Self::clear_review(&mut transaction, kind, id).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing an update in world {world_id}"))?;
        Ok(ChangedObject {
            kind: kind.as_str(),
            id,
            interaction_group: None,
        })
    }

    /// Replace the fields, refusing a change that leaves the object as it was.
    async fn apply_update(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        let before = Self::describe_object(transaction, world_id, kind, id).await?;
        match kind {
            ObjectKind::Location => Self::update_location(transaction, id, fields).await?,
            ObjectKind::Connection => {
                Self::update_connection(transaction, world_id, id, fields).await?
            }
            ObjectKind::Group => unreachable!("a group is refused before it is changed"),
            ObjectKind::Npc => Self::update_npc(transaction, id, fields).await?,
            ObjectKind::ItemType => Self::update_item_type(transaction, id, fields).await?,
            ObjectKind::Item => Self::update_item(transaction, world_id, id, fields).await?,
        }
        // Saying so lets the caller see its work is done instead of repeating it.
        if Self::describe_object(transaction, world_id, kind, id).await? == before {
            return reject(format!("{} {id} already has those values.", kind.as_str()));
        }
        Ok(())
    }

    async fn update_location(
        transaction: &mut Transaction<'_, Sqlite>,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE location SET name = COALESCE(?, name), kind = COALESCE(?, kind), \
             description = COALESCE(?, description) WHERE id = ?",
            fields.name,
            fields.location_kind,
            fields.description,
            id,
        )
        .execute(&mut **transaction)
        .await
        .context("updating a location")?;
        Ok(())
    }

    async fn update_connection(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        if fields.travel_time.is_some_and(|time| time < 0) {
            return reject("A connection's travel time cannot be negative.");
        }
        let ends = sqlx::query!(
            "SELECT from_location_id, to_location_id FROM connection WHERE id = ?",
            id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("reading a connection's ends")?;
        let from = fields.from_id.unwrap_or(ends.from_location_id);
        let to = fields.to_id.unwrap_or(ends.to_location_id);
        Self::ensure_ends(transaction, world_id, from, to, Some(id)).await?;
        sqlx::query!(
            "UPDATE connection SET name = COALESCE(?, name), from_location_id = ?, \
             to_location_id = ?, travel_time = COALESCE(?, travel_time), \
             description = COALESCE(?, description) WHERE id = ?",
            fields.name,
            from,
            to,
            fields.travel_time,
            fields.description,
            id,
        )
        .execute(&mut **transaction)
        .await
        .context("updating a connection")?;
        Ok(())
    }

    async fn update_npc(
        transaction: &mut Transaction<'_, Sqlite>,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        if let Some(sheet) = &fields.sheet {
            CharacterSheet::check(sheet).context("the NPC's new sheet")?;
        }
        let sheet = fields
            .sheet
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("encoding an NPC sheet")?;
        sqlx::query!(
            "UPDATE character SET name = COALESCE(?, name), \
             description = COALESCE(?, description), background = COALESCE(?, background), \
             motive = COALESCE(?, motive), ambition = COALESCE(?, ambition), \
             sheet = COALESCE(?, sheet) WHERE id = ?",
            fields.name,
            fields.description,
            fields.background,
            fields.motive,
            fields.ambition,
            sheet,
            id,
        )
        .execute(&mut **transaction)
        .await
        .context("updating an NPC")?;
        Ok(())
    }

    async fn update_item_type(
        transaction: &mut Transaction<'_, Sqlite>,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        let stats = fields
            .stats
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("encoding item type stats")?;
        sqlx::query!(
            "UPDATE item_type SET name = COALESCE(?, name), \
             description = COALESCE(?, description), stats = COALESCE(?, stats) WHERE id = ?",
            fields.name,
            fields.description,
            stats,
            id,
        )
        .execute(&mut **transaction)
        .await
        .context("updating an item type")?;
        Ok(())
    }

    async fn update_item(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        id: i64,
        fields: &Fields,
    ) -> Result<()> {
        if let Some(item_type) = fields.item_type_id {
            Self::ensure_exists(transaction, world_id, ObjectKind::ItemType, item_type).await?;
        }
        sqlx::query!(
            "UPDATE item SET name = COALESCE(?, name), \
             item_type_id = COALESCE(?, item_type_id), \
             description = COALESCE(?, description) WHERE id = ?",
            fields.name,
            fields.item_type_id,
            fields.description,
            id,
        )
        .execute(&mut **transaction)
        .await
        .context("updating an item")?;
        // Whoever held the item, and whoever holds it now, changed with it.
        Self::clear_holder_review(transaction, id).await?;
        if let Some(location) = fields.location_id {
            Self::ensure_exists(transaction, world_id, ObjectKind::Location, location).await?;
            Self::move_item(transaction, id, Holder::Location(location)).await?;
            Self::clear_holder_review(transaction, id).await?;
        }
        Ok(())
    }

    /// Put NPCs together in an interaction group at a location, writing where in the
    /// location they are to each of them. The interaction group is new, unless the name is
    /// that of an interaction group one of them is already in, which is then kept. An interaction group
    /// left without a member goes. Returns the interaction group.
    pub async fn interaction_group_npcs(
        &self,
        world_id: i64,
        npc_ids: &[i64],
        name: &str,
        location_id: i64,
        description: &str,
    ) -> Result<i64> {
        if npc_ids.is_empty() {
            return reject("Name at least one NPC.");
        }
        if description.trim().is_empty() {
            return reject("Say where in the location the NPCs are.");
        }
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("grouping NPCs in world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["create_objects", "review"]).await?;
        for id in npc_ids {
            Self::ensure_exists(&mut transaction, world_id, ObjectKind::Npc, *id).await?;
        }
        Self::ensure_exists(
            &mut transaction,
            world_id,
            ObjectKind::Location,
            location_id,
        )
        .await?;
        let current = Self::interaction_groups_of(&mut transaction, npc_ids).await?;
        let new_interaction_group = Self::interaction_group_to_join(
            &mut transaction,
            world_id,
            name,
            location_id,
            &current,
        )
        .await?;
        Self::move_npcs(
            &mut transaction,
            npc_ids,
            &current,
            new_interaction_group,
            description,
        )
        .await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing grouping in world {world_id}"))?;
        Ok(new_interaction_group)
    }

    /// The interaction group each NPC is in now, in the order given.
    async fn interaction_groups_of(
        transaction: &mut Transaction<'_, Sqlite>,
        npc_ids: &[i64],
    ) -> Result<Vec<i64>> {
        let mut current = Vec::new();
        for &npc in npc_ids {
            current.push(
                sqlx::query_scalar!(
                    "SELECT interaction_group_id FROM character_interaction_group WHERE character_id = ?",
                    npc,
                )
                .fetch_one(&mut **transaction)
                .await
                .context("finding an NPC's interaction interaction group")?,
            );
        }
        Ok(current)
    }

    /// The interaction group the NPCs are put in: a new one, or the one of that name one of them is
    /// already in, moved to the location.
    async fn interaction_group_to_join(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        name: &str,
        location_id: i64,
        current: &[i64],
    ) -> Result<i64> {
        match Self::find_by_name(transaction, world_id, ObjectKind::Group, name, true).await? {
            // One of them is in it: keep it, which leaves no group by that name behind.
            Some(existing) if current.contains(&existing) => {
                sqlx::query!(
                    "UPDATE interaction_group SET location_id = ? WHERE id = ?",
                    location_id,
                    existing,
                )
                .execute(&mut **transaction)
                .await
                .context("moving an interaction interaction group")?;
                Ok(existing)
            }
            Some(existing) => reject(format!(
                "Group {existing} is already called `{name}`; name the new group something else."
            )),
            None => {
                let interaction_group = InteractionGroup {
                    name: name.to_string(),
                    location: String::new(),
                    notes: Notes::default(),
                };
                Self::insert_interaction_group(
                    transaction,
                    world_id,
                    location_id,
                    &interaction_group,
                )
                .await
            }
        }
    }

    /// Move the NPCs into the interaction group, writing where in the location each is. An interaction group goes with
    /// its last character.
    async fn move_npcs(
        transaction: &mut Transaction<'_, Sqlite>,
        npc_ids: &[i64],
        current: &[i64],
        new_interaction_group: i64,
        description: &str,
    ) -> Result<()> {
        for (&npc, &old) in npc_ids.iter().zip(current) {
            sqlx::query!(
                "UPDATE character_interaction_group SET interaction_group_id = ?, description = ? WHERE character_id = ?",
                new_interaction_group,
                description,
                npc,
            )
            .execute(&mut **transaction)
            .await
            .context("moving an NPC to another interaction interaction group")?;
            if old != new_interaction_group && Self::active_members(transaction, old).await? == 0 {
                Self::flag_deleted(transaction, ObjectKind::Group, old).await?;
            }
            Self::clear_review(transaction, ObjectKind::Npc, npc).await?;
        }
        Ok(())
    }

    /// An NPC picks the item up, wherever it was.
    pub async fn give_item(&self, world_id: i64, item_id: i64, npc_id: i64) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("giving an item in world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["create_objects", "review"]).await?;
        Self::ensure_exists(&mut transaction, world_id, ObjectKind::Item, item_id).await?;
        Self::ensure_exists(&mut transaction, world_id, ObjectKind::Npc, npc_id).await?;
        // Whoever held the item, and whoever holds it now, changed with it.
        Self::clear_holder_review(&mut transaction, item_id).await?;
        Self::move_item(&mut transaction, item_id, Holder::Character(npc_id)).await?;
        Self::clear_holder_review(&mut transaction, item_id).await?;
        Self::clear_review(&mut transaction, ObjectKind::Item, item_id).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing giving in world {world_id}"))
    }

    /// Flag an object as deleted. What depends on it blocks the delete, which
    /// says what to deal with first; nothing is removed.
    pub async fn delete_object(
        &self,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
    ) -> Result<ChangedObject> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("deleting an object in world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["create_objects", "review"]).await?;
        Self::ensure_exists(&mut transaction, world_id, kind, id).await?;
        let deleted = match kind {
            ObjectKind::Location => Self::delete_location(&mut transaction, id).await,
            ObjectKind::Connection => Self::flag_deleted(&mut transaction, kind, id).await,
            ObjectKind::Item => Self::delete_item(&mut transaction, id).await,
            ObjectKind::Group => {
                reject("A group is deleted along with its last character; delete or move them.")
            }
            ObjectKind::Npc => Self::delete_npc(&mut transaction, id).await,
            ObjectKind::ItemType => Self::delete_item_type(&mut transaction, id).await,
        };
        deleted?;
        transaction
            .commit()
            .await
            .with_context(|| format!("committing a delete in world {world_id}"))?;
        Ok(ChangedObject {
            kind: kind.as_str(),
            id,
            interaction_group: None,
        })
    }

    /// Whoever held the item changed with it.
    async fn delete_item(transaction: &mut Transaction<'_, Sqlite>, id: i64) -> Result<()> {
        Self::clear_holder_review(transaction, id).await?;
        Self::flag_deleted(transaction, ObjectKind::Item, id).await
    }

    /// A location with items or interaction groups in it is not deleted; its connections go with it.
    async fn delete_location(transaction: &mut Transaction<'_, Sqlite>, id: i64) -> Result<()> {
        let lying_here = sqlx::query_scalar!(
            "SELECT item.name FROM item_location JOIN item ON item.id = item_location.item_id \
             WHERE item_location.location_id = ? AND item.deleted = 0",
            id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding the items at a location")?;
        if !lying_here.is_empty() {
            return reject(format!(
                "These items lie at location {id}: {}. Move or delete them first.",
                lying_here.join(", ")
            ));
        }
        let interaction_groups = sqlx::query!(
            "SELECT id, name FROM interaction_group WHERE location_id = ? AND deleted = 0",
            id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding the interaction interaction groups at a location")?;
        // An interaction group is never empty, so one here still has characters.
        if !interaction_groups.is_empty() {
            return reject(format!(
                "These groups are at location {id}: {}. Move or delete their NPCs first.",
                interaction_groups
                    .iter()
                    .map(|interaction_group| format!(
                        "{} ({})",
                        interaction_group.name, interaction_group.id
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let connections = sqlx::query_scalar!(
            "SELECT id FROM connection \
             WHERE (from_location_id = ?1 OR to_location_id = ?1) AND deleted = 0",
            id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding the connections of a location")?;
        for connection in connections {
            Self::flag_deleted(transaction, ObjectKind::Connection, connection).await?;
        }
        Self::flag_deleted(transaction, ObjectKind::Location, id).await
    }

    /// An NPC carrying items is not deleted; its interaction group goes with its last character.
    async fn delete_npc(transaction: &mut Transaction<'_, Sqlite>, id: i64) -> Result<()> {
        let carried = sqlx::query!(
            "SELECT item.id, item.name FROM item_character \
             JOIN item ON item.id = item_character.item_id \
             WHERE item_character.character_id = ? AND item.deleted = 0",
            id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding what an NPC carries")?;
        if !carried.is_empty() {
            return reject(format!(
                "NPC {id} carries {}. Move or delete them first.",
                carried
                    .iter()
                    .map(|item| format!("{} ({})", item.name, item.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let interaction_group = sqlx::query_scalar!(
            "SELECT interaction_group_id FROM character_interaction_group WHERE character_id = ?",
            id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("finding an NPC's interaction interaction group")?;
        Self::flag_deleted(transaction, ObjectKind::Npc, id).await?;
        if let Some(interaction_group) = interaction_group
            && Self::active_members(transaction, interaction_group).await? == 0
        {
            Self::flag_deleted(transaction, ObjectKind::Group, interaction_group).await?;
        }
        Ok(())
    }

    /// An item type with items of it is not deleted.
    async fn delete_item_type(transaction: &mut Transaction<'_, Sqlite>, id: i64) -> Result<()> {
        let using = sqlx::query!(
            "SELECT id, name FROM item WHERE item_type_id = ? AND deleted = 0",
            id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding the items of an item type")?;
        if !using.is_empty() {
            return reject(format!(
                "These items are of item type {id}: {}. Delete them first.",
                using
                    .iter()
                    .map(|item| format!("{} ({})", item.name, item.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Self::flag_deleted(transaction, ObjectKind::ItemType, id).await
    }

    /// Refuse a name another object of the kind already has.
    async fn ensure_name_free(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        name: &str,
        own_id: i64,
    ) -> Result<()> {
        match Self::find_by_name(transaction, world_id, kind, name, true).await? {
            Some(other) if other != own_id => reject(format!(
                "The world already has {} {other} called `{name}`; give id {other} to change it.",
                kind.as_str()
            )),
            _ => Ok(()),
        }
    }

    async fn flag_deleted(
        transaction: &mut Transaction<'_, Sqlite>,
        kind: ObjectKind,
        id: i64,
    ) -> Result<()> {
        match kind {
            ObjectKind::Location => {
                sqlx::query!("UPDATE location SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
            ObjectKind::Connection => {
                sqlx::query!("UPDATE connection SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
            ObjectKind::Group => {
                sqlx::query!("UPDATE interaction_group SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
            ObjectKind::Npc => {
                sqlx::query!("UPDATE character SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
            ObjectKind::ItemType => {
                sqlx::query!("UPDATE item_type SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
            ObjectKind::Item => {
                sqlx::query!("UPDATE item SET deleted = 1 WHERE id = ?", id)
                    .execute(&mut **transaction)
                    .await
            }
        }
        .with_context(|| format!("deleting {} {id}", kind.as_str()))?;
        Self::clear_review(transaction, kind, id).await
    }

    /// How many characters that are not deleted are in the interaction group.
    async fn active_members(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT COUNT(*) FROM character_interaction_group \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE character_interaction_group.interaction_group_id = ? AND character.deleted = 0",
            interaction_group_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| {
            format!("counting the members of interaction group {interaction_group_id}")
        })
    }

    /// The NPC holding an item changed with it, so its review no longer holds.
    async fn clear_holder_review(
        transaction: &mut Transaction<'_, Sqlite>,
        item_id: i64,
    ) -> Result<()> {
        if let Some(npc) = sqlx::query_scalar!(
            "SELECT character_id FROM item_character WHERE item_id = ?",
            item_id,
        )
        .fetch_optional(&mut **transaction)
        .await
        .context("finding the holder of an item")?
        {
            Self::clear_review(transaction, ObjectKind::Npc, npc).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod id_tests {
    use crate::store::authoring::fixtures::*;
    use crate::store::{Fields, ObjectKind};

    #[tokio::test]
    async fn a_connections_ends_can_change_to_two_different_locations_it_does_not_already_join() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let well = create(&store, world, ObjectKind::Location, location_fields("well")).await;
        let connect = |name: &str, from, to| Fields {
            name: Some(name.into()),
            from_id: Some(from),
            to_id: Some(to),
            travel_time: Some(1),
            description: Some(String::new()),
            ..Fields::default()
        };
        let path = create(
            &store,
            world,
            ObjectKind::Connection,
            connect("path", hut, yard),
        )
        .await;
        create(
            &store,
            world,
            ObjectKind::Connection,
            connect("lane", hut, well),
        )
        .await;
        let change = |fields: Fields| {
            let store = store.clone();
            async move {
                store
                    .update_object(world, ObjectKind::Connection, path, &fields)
                    .await
            }
        };
        let refused = |result: anyhow::Result<_>| format!("{:#}", result.expect_err("a refusal"));
        assert!(
            refused(
                change(Fields {
                    to_id: Some(hut),
                    ..Fields::default()
                })
                .await
            )
            .contains("cannot join a location to itself")
        );
        assert!(
            refused(
                change(Fields {
                    to_id: Some(well),
                    ..Fields::default()
                })
                .await
            )
            .contains("already leads from location")
        );
        assert!(
            refused(
                change(Fields {
                    from_id: Some(99),
                    ..Fields::default()
                })
                .await
            )
            .contains("no location with id 99")
        );
        change(Fields {
            from_id: Some(well),
            ..Fields::default()
        })
        .await
        .unwrap();
        let read = store
            .read_object(world, ObjectKind::Connection, path)
            .await
            .unwrap();
        assert!(read.contains("well") && read.contains("yard"), "{read}");
    }

    #[tokio::test]
    async fn an_update_replaces_only_given_fields_and_unreviews_the_object() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let (_, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        set_stage(&store, world, "review").await;
        store
            .set_reviewed(world, ObjectKind::Npc, toma, true)
            .await
            .unwrap();
        set_stage(&store, world, "create_objects").await;
        store
            .update_object(
                world,
                ObjectKind::Npc,
                toma,
                &Fields {
                    name: Some("Tomas".into()),
                    motive: Some("Leave the valley.".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap();
        let read = store
            .read_object(world, ObjectKind::Npc, toma)
            .await
            .unwrap();
        assert!(
            read.contains("Leave the valley.") && read.contains("Has a past."),
            "{read}"
        );
        assert!(
            !store
                .review_list(world)
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.kind == "npc" && entry.id == toma)
                .unwrap()
                .reviewed
        );
        // The same update again changes nothing: it says so and leaves the review mark alone.
        set_stage(&store, world, "review").await;
        store
            .set_reviewed(world, ObjectKind::Npc, toma, true)
            .await
            .unwrap();
        set_stage(&store, world, "create_objects").await;
        let marked = || async {
            store
                .review_list(world)
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.kind == "npc" && entry.id == toma)
                .unwrap()
                .reviewed
        };
        assert!(marked().await, "set up: the object is reviewed");
        let error = store
            .update_object(
                world,
                ObjectKind::Npc,
                toma,
                &Fields {
                    name: Some("Tomas".into()),
                    motive: Some("Leave the valley.".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("already has those values"),
            "{error:#}"
        );
        assert!(
            store
                .review_list(world)
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.kind == "npc" && entry.id == toma)
                .unwrap()
                .reviewed,
            "a refused update must not clear the review"
        );
        let error = store
            .update_object(
                world,
                ObjectKind::Location,
                yard,
                &Fields {
                    name: Some("hut".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("called `hut`"));
    }

    #[tokio::test]
    async fn deletion_flags_an_npc_and_removes_it_from_scheduling() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let (_, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        let mara = create(&store, world, ObjectKind::Npc, npc_at("Mara", hut)).await;
        let kin = store
            .interaction_group_npcs(world, &[toma, mara], "kin", hut, "by the fire")
            .await
            .unwrap();
        assert_eq!(
            store.interaction_group_npc_ids(kin).await.unwrap(),
            vec![toma, mara]
        );
        store
            .delete_object(world, ObjectKind::Npc, toma)
            .await
            .unwrap();
        assert_eq!(
            store.interaction_group_npc_ids(kin).await.unwrap(),
            vec![mara]
        );
        assert!(store.npc_scene(mara).await.unwrap().present.is_empty());
        let error = store
            .create_object(world, ObjectKind::Npc, &npc_at("Toma", hut))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("called `Toma`"));
    }

    #[tokio::test]
    async fn grouping_under_the_name_of_a_members_own_interaction_group_keeps_that_interaction_group()
     {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let (family, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        let (guild, mara) = interaction_group_with_npc(&store, world, "guild", hut, "Mara").await;
        let (_, kin) = interaction_group_with_npc(&store, world, "kin", hut, "Kai").await;
        // A name that belongs to an interaction group none of them is in is refused.
        let error = store
            .interaction_group_npcs(world, &[toma, mara], "kin", yard, "by the well")
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("is already called `kin`"),
            "{error:#}"
        );
        // The name of one of their own interaction groups keeps that interaction group, now at the new location.
        let kept = store
            .interaction_group_npcs(world, &[toma, mara], "family", yard, "by the well")
            .await
            .unwrap();
        assert_eq!(kept, family);
        assert_eq!(
            store.interaction_group_npc_ids(family).await.unwrap(),
            vec![toma, mara]
        );
        assert!(
            store
                .interaction_group_npc_ids(guild)
                .await
                .unwrap()
                .is_empty()
        );
        let _ = kin;
    }

    #[tokio::test]
    async fn a_interaction_group_goes_with_its_last_npc_whether_moved_or_deleted() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let (family, toma) = interaction_group_with_npc(&store, world, "family", hut, "Toma").await;
        let (guild, mara) = interaction_group_with_npc(&store, world, "guild", hut, "Mara").await;
        let interaction_groups = |store: &crate::store::Store| {
            let store = store.clone();
            async move {
                store
                    .review_list(world)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|entry| entry.kind == "group")
                    .map(|entry| entry.name)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(interaction_groups(&store).await, ["family", "guild"]);

        // An interaction group has no update: NPCs move between interaction groups instead.
        let error = store
            .update_object(
                world,
                ObjectKind::Group,
                family,
                &Fields {
                    name: Some("clan".into()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("A group cannot be changed"),
            "{error:#}"
        );

        // Moving the last NPC out takes the interaction group with it.
        let merged = store
            .interaction_group_npcs(world, &[toma, mara], "merged", hut, "by the fire")
            .await
            .unwrap();
        assert_eq!(interaction_groups(&store).await, ["merged"]);
        assert_eq!(
            store.interaction_group_npc_ids(merged).await.unwrap(),
            vec![toma, mara]
        );
        let _ = (family, guild);

        // Deleting the last NPC takes the interaction group as well.
        for npc in [toma, mara] {
            store
                .delete_object(world, ObjectKind::Npc, npc)
                .await
                .unwrap();
        }
        assert!(interaction_groups(&store).await.is_empty());
    }
}
