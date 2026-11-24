//! The world page and the landing page, which keep what they show up to date while they are open: each hears
//! from the server when game data changes and reads what it shows again through a route that checks who is asking.

use leptos::prelude::*;

use super::DeveloperModeEnableButton;
#[cfg(feature = "hydrate")]
use super::{fetch_json, follow_changes, refresh::refresh_when_changed};
use crate::world_page::{InvitationStatus, PageInvitation, PageMember, WorldLink, WorldPage};

const ROW_CLASSES: &str =
    "flex flex-wrap items-center justify-between gap-3 rounded-box bg-base-200 p-3";

/// A world's page past its outer frame: the name and state, the players, and for the owner the controls and
/// invitation links. `children` is the generation progress while the world is being made.
#[island]
pub fn WorldPageLive(page: WorldPage, children: Children) -> impl IntoView {
    let page = RwSignal::new(page);
    let notice = RwSignal::new(None::<String>);
    #[cfg(feature = "hydrate")]
    {
        let world_id = page.with_untracked(|page| page.id);
        let changes = RwSignal::new(0u64);
        follow_changes(format!("/world/{world_id}/changes/ws"), changes, notice);
        refresh_when_changed(changes, notice, move |busy| {
            fetch_json(
                format!("/world/{world_id}/page"),
                "world page",
                move |read: WorldPage| {
                    if page.try_with_untracked(|page| *page != read) == Some(true) {
                        page.try_set(read);
                    }
                    busy.try_set(false);
                },
                notice,
            );
        });
    }
    view! {
        <WorldTitle page/>
        {children()}
        <WorldFacts page/>
        <section><h2 class="mb-3 text-xl font-semibold">"Players"</h2>
        <ul class="space-y-2">{move || page.with(|page| page.members.clone()).into_iter().map(|member| view! { <PlayerRow member page/> }).collect_view()}</ul></section>
        {move || page.with(|page| page.is_owner).then(|| view! { <InvitationLinks page/> })}
        {move || notice.get().map(|message| view! { <p class="alert alert-warning" role="status">{message}</p> })}
    }
}

/// The world's name and state, and why it failed if it did.
#[component]
fn WorldTitle(page: RwSignal<WorldPage>) -> impl IntoView {
    view! {
        <div class="flex flex-wrap items-center justify-between gap-4">
            <h1 class="card-title text-3xl">{move || page.with(|page| page.name.clone())}</h1>
            <span class="badge badge-lg">{move || page.with(|page| if page.ready { "Complete" } else if page.failure.is_some() { "Failed" } else { "In progress" })}</span>
        </div>
        {move || page.with(|page| page.failure.clone()).map(|failure| view! { <div class="alert alert-error whitespace-pre-wrap">{failure}</div> })}
    }
}

/// What else the world says about itself: its seed prompt and whether Developer Mode is on, and the owner's switch.
#[component]
fn WorldFacts(page: RwSignal<WorldPage>) -> impl IntoView {
    view! {
        {move || {
            let seed = page.with(|page| page.seed.clone());
            (!seed.is_empty()).then(|| view! { <details><summary class="cursor-pointer">"Seed prompt"</summary><p class="whitespace-pre-wrap">{seed}</p></details> })
        }}
        {move || page.with(|page| page.developer_mode).then(|| view! {
            <div class="alert alert-error">"Developer Mode is on: every player can see complete internal game state."</div>
        })}
        {move || page.with(|page| page.is_owner).then(|| view! { <DeveloperModeControl page/> })}
    }
}

#[component]
fn DeveloperModeControl(page: RwSignal<WorldPage>) -> impl IntoView {
    view! {
        <div>{move || {
            let (world_id, enabled) = page.with(|page| (page.id, page.developer_mode));
            if enabled {
                view! {
                    <form action=format!("/world/{world_id}/developer-mode") method="post">
                        <input type="hidden" name="enabled" value="false"/>
                        <button class="btn btn-sm" type="submit">"Disable Developer Mode"</button>
                    </form>
                }.into_any()
            } else {
                view! { <DeveloperModeEnableButton world_id/> }.into_any()
            }
        }}</div>
    }
}

/// One player of the world: who they are, what the viewer may do about them, and their characters.
#[component]
fn PlayerRow(member: PageMember, page: RwSignal<WorldPage>) -> impl IntoView {
    let (world_id, viewer_id, is_owner, create_character) = page.with_untracked(|page| {
        (
            page.id,
            page.viewer_id,
            page.is_owner,
            page.create_character,
        )
    });
    let world_path = format!("/world/{world_id}");
    let is_active = member.access == "active";
    let remove = is_owner && member.user_id != viewer_id && is_active;
    let enter = member.user_id == viewer_id && is_active;
    let create = create_character && enter;
    let away = enter && member.away;
    let player = format!("{} ({})", member.display_name, member.access);
    let remove_path = format!("{world_path}/members/{}", member.user_id);
    view! { <li class=ROW_CLASSES>
        <div class="w-full flex flex-wrap items-center justify-between gap-3">
            <span>{player}</span>
            {away.then(|| view! { <span class="alert alert-warning">"You were disconnected for being AFK: you did not respond in time. Enter the world to continue."</span> })}
            {move || (create && page.with(|page| page.ready)).then(|| view! { <form action=format!("{world_path}/characters") method="post"><button class="btn btn-sm" type="submit">"Create character"</button></form> })}
            {remove.then(|| view! { <form action=remove_path method="post"><button class="btn btn-error btn-sm" type="submit">"Remove"</button></form> })}
        </div>
        <ul class="w-full space-y-2 pl-6">{member.characters.into_iter().map(move |character| {
            let enter_path = format!("/world/{world_id}/characters/{}/play", character.id);
            view! { <li class="flex flex-wrap items-center justify-between gap-3">
                <span>{character.name}</span>
                {enter.then(|| view! { <a class="btn btn-primary btn-sm" href=enter_path>"Enter world"</a> })}
            </li> }
        }).collect_view()}</ul>
    </li> }
}

/// The owner's invitation links to the world, and the form to make another.
#[component]
fn InvitationLinks(page: RwSignal<WorldPage>) -> impl IntoView {
    let invitation_path = format!("/world/{}/invitations", page.with_untracked(|page| page.id));
    let form_path = invitation_path.clone();
    view! {
        <section class="border-t border-base-300 pt-6">
            <h2 class="mb-3 text-xl font-semibold">"Invitation links"</h2>
            <form class="join mb-4" action=form_path method="post">
                <input class="input join-item w-full" name="max_uses" type="number" min="1" placeholder="Maximum uses (optional)"/>
                <button class="btn join-item" type="submit">"Create link"</button>
            </form>
            <ul class="space-y-2">{move || page.with(|page| page.invitations.clone()).into_iter().map(|invitation| view! { <InvitationRow invitation invitation_path=invitation_path.clone()/> }).collect_view()}</ul>
        </section>
    }
}

#[component]
fn InvitationRow(invitation: PageInvitation, invitation_path: String) -> impl IntoView {
    let public_invitation_path = format!("/invite/{}", invitation.token);
    let public_invitation_href = public_invitation_path.clone();
    let revoke_path = format!("{invitation_path}/{}/revoke", invitation.token);
    view! {
        <li class=ROW_CLASSES><a class="link link-primary break-all" href=public_invitation_href>{public_invitation_path}</a>
        <span class="badge badge-ghost">{invitation.max_uses.map(|max| (max - invitation.uses).to_string()).unwrap_or_else(|| "unlimited".to_string())}</span>
        <form action=revoke_path method="post"><button class="btn btn-error btn-sm" type="submit">"Revoke"</button></form></li>
    }
}

/// What an invitation link's page offers: to join, to log in first, or why the link does not work. A revoked or
/// used-up link shows so while the page is open. A link that is gone stays gone, so such a page follows nothing.
#[island]
pub fn InvitationLive(
    token: String,
    status: InvitationStatus,
    user_name: Option<String>,
) -> impl IntoView {
    let status = RwSignal::new(status);
    let notice = RwSignal::new(None::<String>);
    #[cfg(feature = "hydrate")]
    if status.get_untracked() != InvitationStatus::Gone {
        let changes = RwSignal::new(0u64);
        follow_changes(format!("/invite/{token}/changes/ws"), changes, notice);
        let status_path = format!("/invite/{token}/status");
        refresh_when_changed(changes, notice, move |busy| {
            fetch_json(
                status_path.clone(),
                "invitation",
                move |read: InvitationStatus| {
                    status.try_set(read);
                    busy.try_set(false);
                },
                notice,
            );
        });
    }
    let join_path = format!("/invite/{token}");
    let signed_in = user_name.is_some();
    view! {
        {user_name.map(|name| view! { <p>{format!("Signed in as {name}.")}</p> })}
        {move || match (status.get(), signed_in) {
            (InvitationStatus::Gone, _) => view! { <p class="alert alert-warning">"This invitation does not exist or was revoked."</p> }.into_any(),
            (InvitationStatus::UsedUp, true) => view! { <p class="alert alert-warning">"This invitation has no uses left."</p> }.into_any(),
            (InvitationStatus::UsedUp, false) => view! {
                <p class="alert alert-warning">"This invitation has no uses left, unless you already play in its world."</p>
                <a class="btn btn-primary" href="/auth/google">"Log in with Google to join"</a>
            }.into_any(),
            (InvitationStatus::Open, true) => view! { <form action=join_path.clone() method="post"><button class="btn btn-primary" type="submit">"Join world"</button></form> }.into_any(),
            (InvitationStatus::Open, false) => view! { <a class="btn btn-primary" href="/auth/google">"Log in with Google to join"</a> }.into_any(),
        }}
        // A gone link has no socket to lose.
        {move || notice.get().filter(|_| status.get() != InvitationStatus::Gone).map(|message| view! { <p class="alert alert-warning" role="status">{message}</p> })}
    }
}

/// The worlds the signed-in user owns, on the landing page.
#[island]
pub fn LandingWorlds(worlds: Vec<WorldLink>) -> impl IntoView {
    let worlds = RwSignal::new(worlds);
    let notice = RwSignal::new(None::<String>);
    #[cfg(feature = "hydrate")]
    {
        let changes = RwSignal::new(0u64);
        follow_changes("/changes/ws".to_string(), changes, notice);
        refresh_when_changed(changes, notice, move |busy| {
            fetch_json(
                "/worlds/list".to_string(),
                "worlds",
                move |read: Vec<WorldLink>| {
                    if worlds.try_with_untracked(|worlds| *worlds != read) == Some(true) {
                        worlds.try_set(read);
                    }
                    busy.try_set(false);
                },
                notice,
            );
        });
    }
    view! {
        <ul class="menu mb-5 rounded-box bg-base-200">{move || worlds.get().into_iter().map(|world| view! { <li><a href=format!("/world/{}", world.id)>{world.name}</a></li> }).collect_view()}</ul>
        {move || notice.get().map(|message| view! { <p class="alert alert-warning mb-5" role="status">{message}</p> })}
    }
}
