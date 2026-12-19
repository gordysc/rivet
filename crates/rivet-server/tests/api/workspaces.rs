//! Workspaces and invites.

use rivet_core::ErrorCode;
use rivet_core::account::{Me, Secret};
use rivet_core::channel::{Browse, Create as CreateChannel};
use rivet_core::workspace::{AcceptInvite, Boot, Create, CreateInvite, Role};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{Person, serve};

#[sqlx::test]
async fn a_new_workspace_is_ready_to_use(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada Lovelace").await;
    let boot = ada.boot().await;
    assert_eq!((boot.members.len(), boot.members[0].display_name.as_str(), boot.members[0].role), (1, "Ada", Role::Owner));
    assert_eq!(boot.channels.iter().map(|c| c.channel.name.as_str()).collect::<Vec<_>>(), ["general", "random"]);
    assert!(boot.channels.iter().all(|c| c.channel.member_count == 1));

    // Names can repeat, links can't. An organisation can have many workspaces.
    let first = ada.workspace.clone().unwrap();
    let second = ada.call(Create { name: "Acme".into(), org_id: Some(first.workspace.org_id) }).await.unwrap();
    assert_eq!(first.workspace.slug, "acme");
    assert_ne!(second.workspace.slug, "acme");
    assert_eq!(ada.call(Me {}).await.unwrap().workspaces.len(), 2);

    let eve = Person::sign_up(&address, "Eve").await;
    assert_eq!(eve.refused(Create { name: "Mine".into(), org_id: Some(first.workspace.org_id) }).await, ErrorCode::Forbidden);
}

#[sqlx::test]
async fn workspaces_are_closed_to_outsiders(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let eve = Person::founder(&address, "Eve").await;
    let trespasser = Person { workspace: ada.workspace.clone(), ..eve.clone() };
    assert_eq!(trespasser.refused(Boot {}).await, ErrorCode::Forbidden);
    // A channel from another workspace can't be reached through one's own.
    let general = ada.channel("general").await;
    assert_eq!(eve.refused(rivet_core::channel::Join { channel: general }).await, ErrorCode::NotFound);
}

#[sqlx::test]
async fn invites_let_in_as_many_as_they_say(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let invite = ada.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    let mut bob = Person::sign_up(&address, "Bob").await;
    bob.workspace = Some(bob.call(AcceptInvite { code: invite.code.clone() }).await.unwrap());
    assert_eq!(bob.boot().await.channels.len(), 2, "new members start in the first channels");

    let eve = Person::sign_up(&address, "Eve").await;
    assert_eq!(eve.refused(AcceptInvite { code: invite.code }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(AcceptInvite { code: Secret::new("rvi_guess") }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(CreateInvite { role: Role::Admin, max_uses: None, expires_in_days: 7 }).await, ErrorCode::Forbidden);
}

#[sqlx::test]
async fn guests_see_only_what_they_are_added_to(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let guest = ada.invite("Gus", Role::Guest).await;
    assert!(guest.boot().await.channels.is_empty());
    let general = ada.channel("general").await;
    assert_eq!(guest.refused(rivet_core::channel::Join { channel: general }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(Browse { query: String::new(), after: None }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(CreateChannel { name: "mine".into(), purpose: String::new(), private: false }).await, ErrorCode::Forbidden);
}
