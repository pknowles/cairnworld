//! The Questioner's review of the objects the Storyteller built: what it
//! reads, which objects it has marked reviewed, and whether the core objects
//! are whole enough to end the phase.

use anyhow::{Context, Result};
use sqlx::{Sqlite, Transaction};

use super::{Store, authoring::ObjectKind};

/// One top-level object and whether the Questioner has reviewed it.
#[derive(Debug, PartialEq)]
pub struct ReviewEntry {
    pub kind: String,
    pub id: i64,
    pub name: String,
    pub reviewed: bool,
}

impl Store {
    /// Every top-level object of the world with whether the Questioner has
    /// reviewed it. What an object holds (an NPC's items) is part of it.
    pub async fn review_list(&self, world_id: i64) -> Result<Vec<ReviewEntry>> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring a connection")?;
        Self::review_entries(&mut connection, world_id).await
    }

    pub(super) async fn review_entries(
        connection: &mut sqlx::SqliteConnection,
        world_id: i64,
    ) -> Result<Vec<ReviewEntry>> {
        sqlx::query_as!(
            ReviewEntry,
            "SELECT 'location' AS \"kind!: String\", id AS \"id!: i64\", name AS \"name!: String\", \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'location' AND object_id = location.id) AS \"reviewed!: bool\" \
               FROM location WHERE world_id = ?1 AND deleted = 0 \
             UNION ALL \
             SELECT 'connection', connection.id, connection.name, \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'connection' AND object_id = connection.id) \
               FROM connection \
              WHERE connection.world_id = ?1 AND connection.deleted = 0 \
             UNION ALL \
             SELECT 'group', id, name, \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'group' AND object_id = interaction_group.id) \
               FROM interaction_group WHERE world_id = ?1 AND deleted = 0 \
             UNION ALL \
             SELECT 'npc', id, name, \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'npc' AND object_id = character.id) \
               FROM character WHERE world_id = ?1 AND role = 'npc' AND deleted = 0 \
             UNION ALL \
             SELECT 'item_type', id, name, \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'item_type' AND object_id = item_type.id) \
               FROM item_type WHERE world_id = ?1 AND deleted = 0 \
             UNION ALL \
             SELECT 'item', id, name, \
                    EXISTS(SELECT 1 FROM object_reviewed WHERE kind = 'item' AND object_id = item.id) \
               FROM item JOIN item_location ON item_location.item_id = item.id WHERE world_id = ?1 AND item.deleted = 0",
            world_id,
        )
        .fetch_all(connection)
        .await
        .with_context(|| format!("listing the objects of world {world_id}"))
    }

    /// Each character in an interaction group, one row each: (interaction group ID, the interaction group's location name,
    /// character ID, character name, the character's position text).
    pub async fn interaction_group_locations(
        &self,
        world_id: i64,
    ) -> Result<Vec<(i64, String, i64, String, Option<String>)>> {
        let rows = sqlx::query!(
            "SELECT interaction_group.id AS \"interaction_group_id!: i64\", location.name AS \"location!: String\", \
                    character.id AS \"character_id!: i64\", character.name AS \"character!: String\", \
                    character_interaction_group.description AS \"position?: String\" \
             FROM character_interaction_group JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN location ON location.id = interaction_group.location_id \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE interaction_group.world_id = ? AND interaction_group.deleted = 0 \
             AND interaction_group.retired_at IS NULL ORDER BY interaction_group.id, character.id",
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("listing where the interaction interaction groups of world {world_id} are"))?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.interaction_group_id,
                    row.location,
                    row.character_id,
                    row.character,
                    row.position,
                )
            })
            .collect())
    }

    /// Each connection with the names of the locations it joins: (connection ID,
    /// from, to, travel time).
    pub async fn connection_ends(&self, world_id: i64) -> Result<Vec<(i64, String, String, i64)>> {
        let rows = sqlx::query!(
            "SELECT connection.id AS \"id!: i64\", from_location.name AS \"from_name!: String\", \
                    to_location.name AS \"to_name!: String\", connection.travel_time AS \"travel_time!: i64\" \
             FROM connection \
             JOIN location AS from_location ON from_location.id = connection.from_location_id \
             JOIN location AS to_location ON to_location.id = connection.to_location_id \
             WHERE connection.world_id = ? AND connection.deleted = 0 ORDER BY connection.id",
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("listing the connections of world {world_id}"))?;
        Ok(rows
            .into_iter()
            .map(|row| (row.id, row.from_name, row.to_name, row.travel_time))
            .collect())
    }

    /// The names of the world's objects, for matching names mentioned in text.
    pub async fn object_names(&self, world_id: i64) -> Result<Vec<String>> {
        sqlx::query_scalar!(
            "SELECT name AS \"name!: String\" FROM location WHERE world_id = ?1 AND deleted = 0 \
             UNION SELECT name FROM interaction_group WHERE world_id = ?1 AND deleted = 0 \
             UNION SELECT name FROM character WHERE world_id = ?1 AND role = 'npc' AND deleted = 0 \
             UNION SELECT name FROM item_type WHERE world_id = ?1 AND deleted = 0 \
             UNION SELECT name FROM item WHERE world_id = ?1 AND deleted = 0",
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("listing the object names of world {world_id}"))
    }

    /// Record that the Questioner has reviewed an object, or that it has not.
    pub async fn set_reviewed(
        &self,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
        reviewed: bool,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("reviewing an object of world {world_id}"))?;
        Self::ensure_stage(&mut transaction, world_id, &["review"]).await?;
        Self::ensure_exists(&mut transaction, world_id, kind, id).await?;
        let kind = kind.as_str();
        if reviewed {
            sqlx::query!(
                "INSERT OR IGNORE INTO object_reviewed (kind, object_id) VALUES (?, ?)",
                kind,
                id,
            )
            .execute(&mut *transaction)
            .await
            .context("recording a review")?;
        } else {
            sqlx::query!(
                "DELETE FROM object_reviewed WHERE kind = ? AND object_id = ?",
                kind,
                id,
            )
            .execute(&mut *transaction)
            .await
            .context("clearing a review")?;
        }
        transaction
            .commit()
            .await
            .with_context(|| format!("committing a review in world {world_id}"))
    }

    /// Everything the Questioner may read about one object, as JSON text.
    pub async fn read_object(&self, world_id: i64, kind: ObjectKind, id: i64) -> Result<String> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .with_context(|| format!("reading an object of world {world_id}"))?;
        Self::describe_object(&mut transaction, world_id, kind, id).await
    }

    /// `read_object` within a transaction already open, so a change can be compared with what was
    /// there before it.
    pub(super) async fn describe_object(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        kind: ObjectKind,
        id: i64,
    ) -> Result<String> {
        Self::ensure_exists(transaction, world_id, kind, id).await?;
        let transaction = &mut **transaction;
        let mut object = match kind {
            ObjectKind::Location => Self::describe_location(transaction, id).await?,
            ObjectKind::Connection => Self::describe_connection(transaction, id).await?,
            ObjectKind::Group => Self::describe_interaction_group(transaction, id).await?,
            ObjectKind::Npc => Self::describe_npc(transaction, id).await?,
            ObjectKind::ItemType => Self::describe_item_type(transaction, id).await?,
            ObjectKind::Item => Self::describe_item(transaction, id).await?,
        };
        crate::prompts::drop_blanks(&mut object);
        serde_json::to_string_pretty(&object).context("encoding an object")
    }

    /// A location with where it leads.
    async fn describe_location(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT name, kind, description FROM location WHERE id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading a location")?;
        let leads_to: Vec<String> = sqlx::query_scalar!(
            "SELECT target.name || ' (' || connection.travel_time || ')' AS \"leads_to!: String\" \
             FROM connection JOIN location AS target ON target.id = connection.to_location_id \
             WHERE connection.from_location_id = ? AND connection.deleted = 0",
            id,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("reading a location's connections")?;
        Ok(serde_json::json!({
            "name": row.name, "kind": row.kind, "description": row.description,
            "leads_to": leads_to,
        }))
    }

    /// A connection with the names of the locations it joins.
    async fn describe_connection(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT connection.name, origin.name AS origin, target.name AS target, connection.travel_time, connection.description \
             FROM connection \
             JOIN location AS origin ON origin.id = connection.from_location_id \
             JOIN location AS target ON target.id = connection.to_location_id \
             WHERE connection.id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading a connection")?;
        Ok(serde_json::json!({
            "name": row.name, "from": row.origin, "to": row.target,
            "travel_time": row.travel_time, "description": row.description,
        }))
    }

    /// An interaction group with its location and members.
    async fn describe_interaction_group(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT interaction_group.name, location.name AS location \
             FROM interaction_group JOIN location ON location.id = interaction_group.location_id \
             WHERE interaction_group.id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading an interaction interaction group")?;
        let members: Vec<String> = sqlx::query_scalar!(
            "SELECT character.name FROM character_interaction_group \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE character_interaction_group.interaction_group_id = ? AND character.deleted = 0",
            id,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("reading an interaction interaction group's members")?;
        Ok(serde_json::json!({
            "name": row.name, "location": row.location, "members": members,
        }))
    }

    /// An NPC with its interaction group, where it is and what it carries.
    async fn describe_npc(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT character.name, character.description, character.background, \
                    character.motive, character.ambition, character.sheet, \
                    interaction_group.name AS \"interaction_group_name?\", location.name AS \"location?\", \
                    character_interaction_group.description AS \"position?\" \
             FROM character \
             LEFT JOIN character_interaction_group ON character_interaction_group.character_id = character.id \
             LEFT JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             LEFT JOIN location ON location.id = interaction_group.location_id \
             WHERE character.id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading an NPC")?;
        let items: Vec<String> = sqlx::query_scalar!(
            "SELECT item.name FROM item_character \
             JOIN item ON item.id = item_character.item_id \
             WHERE item_character.character_id = ? AND item.deleted = 0",
            id,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("reading an NPC's items")?;
        Ok(serde_json::json!({
            "name": row.name, "group": row.interaction_group_name, "location": row.location,
            "position": row.position, "description": row.description,
            "background": row.background, "motive": row.motive,
            "ambition": row.ambition,
            "sheet": serde_json::from_str::<serde_json::Value>(&row.sheet)
                .context("decoding an NPC sheet")?,
            "items": items,
        }))
    }

    /// An item type with its stats.
    async fn describe_item_type(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT name, description, stats FROM item_type WHERE id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading an item type")?;
        Ok(serde_json::json!({
            "name": row.name, "description": row.description,
            "stats": serde_json::from_str::<serde_json::Value>(&row.stats)
                .context("decoding item type stats")?,
        }))
    }

    /// An item with where it lies or who holds it.
    async fn describe_item(
        transaction: &mut sqlx::SqliteConnection,
        id: i64,
    ) -> Result<serde_json::Value> {
        let row = sqlx::query!(
            "SELECT item.name, item.description, item_type.name AS item_type, \
                    location.name AS \"location?\", holder.name AS \"held_by?\" \
             FROM item JOIN item_type ON item_type.id = item.item_type_id \
             LEFT JOIN item_location ON item_location.item_id = item.id \
             LEFT JOIN location ON location.id = item_location.location_id \
             LEFT JOIN item_character ON item_character.item_id = item.id \
             LEFT JOIN character AS holder ON holder.id = item_character.character_id \
             WHERE item.id = ?",
            id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("reading an item")?;
        Ok(serde_json::json!({
            "name": row.name, "item_type": row.item_type,
            "location": row.location, "held_by": row.held_by,
            "description": row.description,
        }))
    }

    /// Why the core objects cannot yet end the world's creation: empty when
    /// they can. Used to refuse the Questioner's completion and again where it
    /// takes effect.
    pub async fn core_object_problems(&self, world_id: i64) -> Result<Vec<String>> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring a connection")?;
        Self::core_problems(&mut connection, world_id).await
    }

    /// The locations that cannot be reached from the first one, if any, said
    /// as the readiness check says it.
    pub async fn unreachable_locations(&self, world_id: i64) -> Result<Option<String>> {
        let locations = sqlx::query!(
            "SELECT id, name FROM location WHERE world_id = ? AND deleted = 0 ORDER BY id",
            world_id
        )
        .fetch_all(&self.pool)
        .await
        .context("loading locations")?;
        let links = sqlx::query!(
            "SELECT from_location_id, to_location_id FROM connection WHERE world_id = ? AND deleted = 0",
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading connections")?;
        let named: Vec<(i64, &str)> = locations
            .iter()
            .map(|location| (location.id, location.name.as_str()))
            .collect();
        let ends: Vec<(i64, i64)> = links
            .iter()
            .map(|link| (link.from_location_id, link.to_location_id))
            .collect();
        Ok(unreachable_locations(&named, &ends))
    }

    pub(super) async fn core_problems(
        connection: &mut sqlx::SqliteConnection,
        world_id: i64,
    ) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        let locations = sqlx::query!(
            "SELECT id, name FROM location WHERE world_id = ? AND deleted = 0",
            world_id
        )
        .fetch_all(&mut *connection)
        .await
        .context("loading locations")?;
        if locations.is_empty() {
            problems.push("The world has no locations.".to_string());
        }
        let links = sqlx::query!(
            "SELECT from_location_id, to_location_id FROM connection WHERE world_id = ? AND deleted = 0",
            world_id,
        )
        .fetch_all(&mut *connection)
        .await
        .context("loading connections")?;
        let ends: Vec<(i64, i64)> = links
            .iter()
            .map(|link| (link.from_location_id, link.to_location_id))
            .collect();
        let named: Vec<(i64, &str)> = locations
            .iter()
            .map(|location| (location.id, location.name.as_str()))
            .collect();
        problems.extend(unreachable_locations(&named, &ends));
        let interaction_groups = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM interaction_group WHERE world_id = ? AND deleted = 0",
            world_id
        )
        .fetch_one(&mut *connection)
        .await
        .context("counting interaction interaction groups")?;
        if interaction_groups == 0 {
            problems.push("The world has no groups.".to_string());
        }
        let incomplete = sqlx::query_scalar!(
            "SELECT name FROM character WHERE world_id = ? AND role = 'npc' AND deleted = 0 \
             AND (trim(background) = '' OR trim(motive) = '')",
            world_id,
        )
        .fetch_all(&mut *connection)
        .await
        .context("checking NPC fields")?;
        for name in incomplete {
            problems.push(format!("NPC {name} needs a background and a motive."));
        }
        let unreviewed: Vec<String> = Self::review_entries(connection, world_id)
            .await?
            .into_iter()
            .filter(|entry| !entry.reviewed)
            .map(|entry| format!("{} {}", entry.kind, entry.name))
            .collect();
        if !unreviewed.is_empty() {
            problems.push(format!("Not yet reviewed: {}.", unreviewed.join("; ")));
        }
        Ok(problems)
    }

    /// TEMPORARY: put Adventurers that joined while the world was being created
    /// into its first interaction group. Entry placement belongs to the Storyteller after
    /// character creation; replace this when that gameplay flow exists.
    pub(super) async fn place_waiting_adventurers(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
    ) -> Result<()> {
        let first = sqlx::query!(
            "SELECT character_interaction_group.interaction_group_id, character_interaction_group.description AS position \
             FROM character_interaction_group JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             WHERE interaction_group.world_id = ? AND interaction_group.deleted = 0 AND interaction_group.retired_at IS NULL \
             ORDER BY interaction_group.id, character_interaction_group.character_id LIMIT 1",
            world_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("finding the first interaction interaction group with members in world {world_id}"))?;
        let waiting = sqlx::query_scalar!(
            "SELECT character.id FROM character              LEFT JOIN character_interaction_group ON character_interaction_group.character_id = character.id              WHERE character.world_id = ? AND character.role = 'pc'                AND character_interaction_group.character_id IS NULL",
            world_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("finding the waiting Adventurers of world {world_id}"))?;
        for character_id in waiting {
            Self::place_adventurer(
                transaction,
                character_id,
                (first.interaction_group_id, &first.position),
            )
            .await?;
        }
        Ok(())
    }
}

/// Which locations cannot be reached from the first, when connections run
/// both ways.
fn unreachable_locations(locations: &[(i64, &str)], links: &[(i64, i64)]) -> Option<String> {
    let (first_id, first_name) = *locations.first()?;
    let mut reached = std::collections::HashSet::from([first_id]);
    let mut grew = true;
    while grew {
        grew = false;
        for &(a, b) in links {
            if reached.contains(&a) != reached.contains(&b) {
                reached.insert(a);
                reached.insert(b);
                grew = true;
            }
        }
    }
    let apart: Vec<&str> = locations
        .iter()
        .filter(|(id, _)| !reached.contains(id))
        .map(|(_, name)| *name)
        .collect();
    (!apart.is_empty()).then(|| {
        format!(
            "These locations cannot be reached from {first_name}: {}.",
            apart.join(", ")
        )
    })
}

#[cfg(test)]
mod id_tests {
    use crate::store::authoring::fixtures::*;
    use crate::store::{Fields, ObjectKind};

    #[test]
    fn locations_that_no_connection_leads_to_are_named() {
        let places = [(1, "Quay"), (2, "Cellar"), (3, "Tower"), (4, "Watch")];
        // Connections work both ways, and only the first location's side counts.
        let said = super::unreachable_locations(&places, &[(2, 1), (3, 2)]);
        assert_eq!(
            said.as_deref(),
            Some("These locations cannot be reached from Quay: Watch.")
        );
        assert_eq!(
            super::unreachable_locations(&places, &[(1, 2), (3, 2), (4, 3)]),
            None
        );
        assert_eq!(super::unreachable_locations(&[], &[]), None);
    }

    /// Interaction groups the Storyteller emptied are removed; a waiting Adventurer joins one that is still
    /// there, at a position one of its members already has.
    #[tokio::test]
    async fn a_waiting_adventurer_joins_the_first_interaction_group_that_still_exists() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let (_, toma) = interaction_group_with_npc(&store, world, "hut folk", hut, "Toma").await;
        store
            .interaction_group_npcs(world, &[toma], "yard folk", yard, "by the well")
            .await
            .unwrap();

        let mut transaction = store.pool.begin().await.unwrap();
        crate::store::Store::place_waiting_adventurers(&mut transaction, world)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        let placed: Vec<(String, String)> = sqlx::query_as(
            "SELECT interaction_group.name, character_interaction_group.description FROM character_interaction_group \
             JOIN interaction_group ON interaction_group.id = character_interaction_group.interaction_group_id \
             JOIN character ON character.id = character_interaction_group.character_id \
             WHERE character.role = 'pc'",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(placed, [("yard folk".into(), "by the well".into())]);
    }

    #[tokio::test]
    async fn core_objects_are_not_whole_until_connected_complete_and_reviewed() {
        let (store, _db, world) = world_creating_objects().await;
        let hut = create(&store, world, ObjectKind::Location, location_fields("hut")).await;
        let yard = create(&store, world, ObjectKind::Location, location_fields("yard")).await;
        let toma = store
            .create_object(
                world,
                ObjectKind::Npc,
                &Fields {
                    name: Some("Toma".into()),
                    location_id: Some(hut),
                    position: Some("by the door".into()),
                    description: Some(String::new()),
                    background: Some(String::new()),
                    motive: Some(String::new()),
                    ..Fields::default()
                },
            )
            .await
            .unwrap()
            .id;
        let problems = store.core_object_problems(world).await.unwrap().join(" ");
        assert!(problems.contains("cannot be reached"), "{problems}");
        assert!(
            problems.contains("NPC Toma needs a background and a motive"),
            "{problems}"
        );
        assert!(problems.contains("Not yet reviewed"), "{problems}");

        create(
            &store,
            world,
            ObjectKind::Connection,
            Fields {
                name: Some("Hut path".into()),
                from_id: Some(hut),
                to_id: Some(yard),
                travel_time: Some(1),
                description: Some(String::new()),
                ..Fields::default()
            },
        )
        .await;
        set_stage(&store, world, "review").await;
        for entry in store.review_list(world).await.unwrap() {
            let kind = match entry.kind.as_str() {
                "location" => ObjectKind::Location,
                "connection" => ObjectKind::Connection,
                "group" => ObjectKind::Group,
                "npc" => ObjectKind::Npc,
                other => panic!("unexpected {other}"),
            };
            store
                .set_reviewed(world, kind, entry.id, true)
                .await
                .unwrap();
        }
        let problems = store.core_object_problems(world).await.unwrap().join(" ");
        assert!(!problems.contains("Not yet reviewed"), "{problems}");
        assert!(!problems.contains("cannot be reached"), "{problems}");
        assert!(
            problems.contains("NPC Toma needs a background and a motive"),
            "{problems}"
        );
        assert!(
            store
                .read_object(world, ObjectKind::Npc, toma)
                .await
                .unwrap()
                .contains("Toma")
        );
        // A missing id says which ones exist.
        let missing = store
            .read_object(world, ObjectKind::Npc, toma + 100)
            .await
            .unwrap_err();
        assert!(
            format!("{missing:#}").contains(&format!("Existing npc ids: {toma}.")),
            "{missing:#}"
        );
    }
}
