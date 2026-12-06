//! Live friends and presence: `daisy-ipc`'s wire types → what the panels show ([`crate::data`]).
//!
//! The daemon sends the list already sorted (`daisy_ipc::sort_friends`: online, in game, away, offline; favourites
//! first, then by name); [`crate::state::UiState::friend_groups`] keeps that order within each group.

use daisy_ipc::{FriendInfo, FriendRequestInfo, PresenceStatus};

use crate::data::{AvatarTint, Friend, FriendRequest, Presence};
use crate::state::UiState;

pub fn presence_from_ipc(p: PresenceStatus) -> Presence {
    match p {
        PresenceStatus::Online => Presence::Online,
        PresenceStatus::Away => Presence::Away,
        PresenceStatus::DoNotDisturb => Presence::DoNotDisturb,
        PresenceStatus::Invisible => Presence::Invisible,
        PresenceStatus::Offline => Presence::Offline,
    }
}

pub fn presence_to_ipc(p: Presence) -> PresenceStatus {
    match p {
        Presence::Online => PresenceStatus::Online,
        Presence::Away => PresenceStatus::Away,
        Presence::DoNotDisturb => PresenceStatus::DoNotDisturb,
        Presence::Invisible => PresenceStatus::Invisible,
        Presence::Offline => PresenceStatus::Offline,
    }
}

pub fn friend(f: &FriendInfo) -> Friend {
    let presence = presence_from_ipc(f.presence);
    let game = f.game.as_ref().filter(|_| presence.reachable()).map(|g| g.name.clone().unwrap_or_default());
    let status = match (&game, presence) {
        (Some(name), _) if !name.is_empty() => format!("In {name}"),
        (Some(_), _) => "In game".into(),
        (None, p) => p.label().into(),
    };
    Friend { id: f.profile_id.clone(), name: f.display_name.clone(), tint: AvatarTint::for_name(&f.profile_id), presence, status, game }
}

pub fn request(r: &FriendRequestInfo) -> FriendRequest {
    FriendRequest {
        id: r.profile_id.clone(),
        name: r.display_name.clone(),
        tint: AvatarTint::for_name(&r.profile_id),
        sub: "Wants to be friends".into(),
    }
}

/// Replace the shown friends and requests with the daemon's. Picks (UNO picker) of friends that are gone are dropped.
pub fn apply_friends(ui: &mut UiState, friends: &[FriendInfo], requests: &[FriendRequestInfo]) {
    ui.data.friends = friends.iter().map(friend).collect();
    ui.data.requests = requests.iter().map(request).collect();
    let data = &ui.data;
    ui.picks.retain(|id| data.friend(id).is_some());
}

#[cfg(test)]
mod tests {
    use daisy_ipc::FriendGame;

    use super::*;
    use crate::data::OverlayData;

    fn info(id: &str, name: &str, presence: PresenceStatus, game: Option<&str>) -> FriendInfo {
        FriendInfo {
            profile_id: id.into(),
            display_name: name.into(),
            presence,
            game: game.map(|g| FriendGame { product_id: 1, name: (!g.is_empty()).then(|| g.into()) }),
            favorite: false,
        }
    }

    #[test]
    fn presence_round_trips() {
        for p in [Presence::Online, Presence::Away, Presence::DoNotDisturb, Presence::Invisible, Presence::Offline] {
            assert_eq!(presence_from_ipc(presence_to_ipc(p)), p);
        }
    }

    #[test]
    fn friends_become_rows_grouped_online_in_game_away_offline() {
        let mut friends = vec![
            info("4", "nullbyte", PresenceStatus::Offline, None),
            info("2", "Kestrel_9", PresenceStatus::Online, Some("Rainbow Six Siege")),
            info("3", "Brisk", PresenceStatus::Away, None),
            info("1", "Vireo", PresenceStatus::Online, None),
            info("5", "lowtide", PresenceStatus::DoNotDisturb, Some("")),
        ];
        daisy_ipc::sort_friends(&mut friends);
        let requests = [FriendRequestInfo { profile_id: "9".into(), display_name: "Corvid".into() }];
        let mut ui = UiState::new(OverlayData::default());
        ui.picks = vec!["1".into(), "gone".into()];
        apply_friends(&mut ui, &friends, &requests);

        assert_eq!(ui.picks, ["1"]);
        assert_eq!(ui.data.requests[0].name, "Corvid");
        let groups = ui.friend_groups("");
        let names: Vec<(&str, Vec<&str>)> = groups.iter().map(|(l, fs)| (*l, fs.iter().map(|f| f.name.as_str()).collect())).collect();
        assert_eq!(
            names,
            [
                ("Online", vec!["Vireo"]),
                ("In game", vec!["Kestrel_9", "lowtide"]),
                ("Away", vec!["Brisk"]),
                ("Offline", vec!["nullbyte"])
            ]
        );
        let status = |id: &str| ui.data.friend(id).unwrap().status.clone();
        assert_eq!(status("2"), "In Rainbow Six Siege");
        assert_eq!(status("5"), "In game");
        assert_eq!(status("3"), "Away");
        assert_eq!(status("4"), "Offline");
        assert_eq!(ui.data.friend("2").unwrap().tint, AvatarTint::for_name("2"));
    }
}
