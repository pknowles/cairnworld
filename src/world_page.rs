//! What a world's page and the landing page show, as data the server sends and an open page keeps up to date.

use serde::{Deserialize, Serialize};

/// A world's page for one viewer: the world, its players, and, for the owner, its invitation links.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorldPage {
    pub id: i64,
    pub name: String,
    pub viewer_id: i64,
    pub is_owner: bool,
    /// Whether players may make another character (`[testing] create_character_button`).
    pub create_character: bool,
    /// Initialization is finished and players can act.
    pub ready: bool,
    /// Why initialization stopped, once it failed.
    pub failure: Option<String>,
    pub seed: String,
    pub developer_mode: bool,
    pub members: Vec<PageMember>,
    pub invitations: Vec<PageInvitation>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PageMember {
    pub user_id: i64,
    pub display_name: String,
    pub access: String,
    /// Missed too many response deadlines in a row, so was disconnected as away.
    pub away: bool,
    pub characters: Vec<PageCharacter>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PageCharacter {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PageInvitation {
    pub token: String,
    pub max_uses: Option<i64>,
    pub uses: i64,
}

/// Whether an invitation link works for whoever opens it, as the invitation page shows it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum InvitationStatus {
    /// The viewer can join, or return, through it.
    Open,
    /// Every use is taken, and the viewer is not already a player of its world.
    UsedUp,
    /// There is no such invitation: it was revoked, or never existed.
    Gone,
}

/// A world the signed-in user owns, as the landing page lists it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorldLink {
    pub id: i64,
    pub name: String,
}
