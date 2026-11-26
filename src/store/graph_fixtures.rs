//! Worlds and long chains of GM chats for the tests of the chat graph.

use super::Store;
use crate::store::TestWorld;

pub(super) async fn world(name: &str) -> TestWorld {
    let world = TestWorld::hut(name, "warden@example.test", "Warden").await;
    world
        .store
        .set_developer_mode(world.owner.id, world.installed.world_id, true)
        .await
        .unwrap();
    world
}

pub(super) async fn foreign_world(store: &Store) -> i64 {
    let owner = store
        .find_or_create_user("other@example.test", "Other")
        .await
        .unwrap();
    store
        .install_scenario(&owner, &crate::scenario::Scenario::hut())
        .await
        .unwrap()
        .world_id
}

/// `length` chats of `world_id`, each continuing the one before, with a chat of `foreign` between each, in one
/// transaction so a long history is quick to make. Returns the chats, oldest first.
pub(super) async fn chain(store: &Store, world_id: i64, foreign: i64, length: usize) -> Vec<i64> {
    let location_of = |world: i64| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1",
        )
        .bind(world)
        .fetch_one(&store.pool())
        .await
        .unwrap()
    };
    let (location, foreign_location) = (location_of(world_id).await, location_of(foreign).await);
    let mut transaction = store.pool().begin().await.unwrap();
    let mut chats: Vec<i64> = Vec::new();
    for number in 0..length {
        let sources: Vec<(i64, i64)> = chats.last().map(|&chat| (chat, 0)).into_iter().collect();
        let (_, chat) = Store::spawn_interaction_group_chat(
            &mut transaction,
            world_id,
            location,
            &format!("chain {number}"),
            &sources,
        )
        .await
        .unwrap();
        chats.push(chat);
        Store::spawn_interaction_group_chat(
            &mut transaction,
            foreign,
            foreign_location,
            &format!("elsewhere {number}"),
            &[],
        )
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();
    chats
}
