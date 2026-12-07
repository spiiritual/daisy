//! A stand-in `daisy-daemon` for looking at the live overlay without Ubisoft: the real `AppState`, friends driver and
//! control pipe handler, with a fake friends connection (made-up names) and a fake signed-in session.
//!
//! ```text
//! cargo run -j 4 -p daisy-app --example fake_friends_daemon -- \\.\pipe\daisy_demo
//! $env:DAISY_CONTROL_PIPE = '\\.\pipe\daisy_demo'
//! cargo run -j 4 -p daisy-app -- --open --screenshot out.png
//! ```
//!
//! Presence picked in the overlay is printed as it reaches the fake connection.

use std::sync::Arc;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::dmx::DmxError;
use daisy_daemon::friends::{
    self, ActivityStatus, Friend, FriendsCommand, FriendsEvent, FriendsProvider, Game, OnlineStatus, Relation, Relationship,
    Status,
};
use daisy_daemon::handler::{handle_control, AppState, StubAvatarProvider};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::mpsc;

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

struct Demo;

fn rel(id: &str, name: &str, relation: Relation) -> Relationship {
    let user = Friend { account_id: Some(id.into()), name_on_platform: Some(name.as_bytes().to_vec()), ..Default::default() };
    Relationship { blacklisted: None, friend: Some(user), relation: Some(relation as i32) }
}

fn status(id: &str, online: OnlineStatus, activity: ActivityStatus, game: Option<(u32, &str)>) -> FriendsEvent {
    FriendsEvent::Status(Status {
        user: Some(Friend { account_id: Some(id.into()), ..Default::default() }),
        online_status: Some(online as i32),
        game: game.map(|(g, n)| Game { uplay_id: Some(g), game_session: None, product_name: Some(n.as_bytes().to_vec()) }),
        activity_status: Some(activity as i32),
        localized_rich_presence: None,
    })
}

#[async_trait]
impl FriendsProvider for Demo {
    async fn run(
        &self,
        _: &AccountSession,
        activity: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        println!("friends connection up, showing us as {activity:?}");
        use {ActivityStatus as A, OnlineStatus as O, Relation as R};
        let list = [
            ("d-kes", "Kestrel_9", R::Friends),
            ("d-mot", "Moth.exe", R::Friends),
            ("d-vir", "Vireo", R::Friends),
            ("d-low", "lowtide", R::Friends),
            ("d-bri", "Brisk", R::Friends),
            ("d-nul", "nullbyte", R::Friends),
            ("d-oak", "Oaken", R::Friends),
            ("d-cor", "Corvid", R::PendingReceivedInvite),
            ("d-hal", "halcyon.rx", R::PendingReceivedInvite),
        ];
        let _ = events.send(FriendsEvent::Relationships(list.iter().map(|(i, n, r)| rel(i, n, *r)).collect()));
        for ev in [
            status("d-kes", O::InGame, A::Normal, Some((635, "Rainbow Six Siege"))),
            status("d-mot", O::InGame, A::Busy, Some((635, "Rainbow Six Siege"))),
            status("d-low", O::InGame, A::Normal, Some((3352, "UNO"))),
            status("d-vir", O::Online, A::Normal, None),
            status("d-bri", O::Online, A::Away, None),
        ] {
            let _ = events.send(ev);
        }
        while let Some(c) = commands.recv().await {
            println!("friends connection got {c:?}");
            // Accept, decline, add and invite all "succeed", so the overlay's toasts can be tried out.
            if let FriendsCommand::Action { id, .. } = &c {
                let _ = events.send(FriendsEvent::ActionDone { id: *id, result: Ok(()) });
            }
            if c == FriendsCommand::Refresh {
                break;
            }
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let name = std::env::args().nth(1).unwrap_or_else(|| r"\\.\pipe\daisy_demo".into());
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 635));
    friends::spawn(state.clone(), Arc::new(Demo));
    state.set_session(AccountSession { profile_id: "demo".into(), display_name: "spiiritual".into(), ..Default::default() });
    println!("serving {name}; Ctrl+C to stop");
    let mut server = ServerOptions::new().first_pipe_instance(true).create(&name)?;
    loop {
        server.connect().await?;
        let client = std::mem::replace(&mut server, ServerOptions::new().create(&name)?);
        tokio::spawn(handle_control(client, state.clone()));
    }
}
