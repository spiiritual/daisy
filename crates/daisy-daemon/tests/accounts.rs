use std::sync::Arc;

use daisy_daemon::accounts::{remember_me_key, AccountError, AccountStore, MemorySecretStore, SecretStore};
use daisy_daemon::auth::{AccountSession, DirectLogin};

fn login(profile: &str, user: &str, username: &str, display: &str, rm: Option<&str>) -> DirectLogin {
    DirectLogin {
        session: AccountSession {
            profile_id: profile.into(),
            user_id: user.into(),
            username: username.into(),
            display_name: display.into(),
            email: format!("{username}@example.com"),
            ticket: "SESSION_TICKET_SECRET".into(),
            session_id: "SESSION_ID_SECRET".into(),
            ..Default::default()
        },
        remember_me_ticket: rm.map(String::from),
    }
}

fn store() -> (tempfile::TempDir, Arc<MemorySecretStore>, AccountStore<Arc<MemorySecretStore>>) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = AccountStore::new(dir.path().join("daisy").join("accounts.json"), secrets.clone());
    (dir, secrets, store)
}

#[test]
fn saves_accounts_without_secrets_on_disk() {
    let (_dir, secrets, store) = store();
    assert!(matches!(store.resolve(None), Err(AccountError::NoAccounts)));
    assert!(store.list().unwrap().is_empty(), "no file yet means no accounts");

    let a = store.save_login(&login("prof-a", "user-a", "alice", "Alice", Some("RM_A_SECRET"))).unwrap();
    assert!(a.default, "the first account becomes the default");
    let b = store.save_login(&login("prof-b", "user-b", "bob", "Bobby", Some("RM_B_SECRET"))).unwrap();
    assert!(!b.default);

    let json = std::fs::read_to_string(store.path()).unwrap();
    for secret in ["RM_A_SECRET", "RM_B_SECRET", "SESSION_TICKET_SECRET", "SESSION_ID_SECRET", "@example.com"] {
        assert!(!json.contains(secret), "accounts.json holds {secret:?}: {json}");
    }
    assert!(json.contains("prof-a") && json.contains("Bobby"));

    assert_eq!(secrets.keys(), vec![remember_me_key("prof-a"), remember_me_key("prof-b")]);
    assert_eq!(store.remember_me(&a).unwrap(), "RM_A_SECRET");
    assert_eq!(store.remember_me(&b).unwrap(), "RM_B_SECRET");

    // Signing in again updates the entry (and the ticket) instead of duplicating it.
    store.save_login(&login("prof-b", "user-b", "bob", "Bob Renamed", Some("RM_B2_SECRET"))).unwrap();
    let list = store.list().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].display_name, "Bob Renamed");
    assert!(list[0].default && !list[1].default, "a re-login doesn't steal the default");
    assert_eq!(store.remember_me(&list[1]).unwrap(), "RM_B2_SECRET");
}

#[test]
fn a_login_without_remember_me_is_not_stored() {
    let (_dir, secrets, store) = store();
    assert!(matches!(store.save_login(&login("p", "u", "n", "N", None)), Err(AccountError::NoRememberMeTicket)));
    assert!(matches!(store.save_login(&login("p", "u", "n", "N", Some(""))), Err(AccountError::NoRememberMeTicket)));
    assert!(store.list().unwrap().is_empty());
    assert!(secrets.keys().is_empty());
}

#[test]
fn resolves_by_id_or_name() {
    let (_dir, _secrets, store) = store();
    store.save_login(&login("prof-a", "user-a", "alice", "Alice", Some("RM_A"))).unwrap();
    store.save_login(&login("prof-b", "user-b", "bob", "Shared", Some("RM_B"))).unwrap();
    store.save_login(&login("prof-c", "user-c", "carol", "Shared", Some("RM_C"))).unwrap();

    assert_eq!(store.resolve(None).unwrap().profile_id, "prof-a", "the default");
    assert_eq!(store.resolve(Some("prof-b")).unwrap().profile_id, "prof-b");
    assert_eq!(store.resolve(Some("user-c")).unwrap().profile_id, "prof-c");
    assert_eq!(store.resolve(Some("BOB")).unwrap().profile_id, "prof-b", "names ignore case");
    assert_eq!(store.resolve(Some("alice")).unwrap().profile_id, "prof-a");
    assert!(matches!(store.resolve(Some("Shared")), Err(AccountError::Ambiguous(_, 2))));
    assert!(matches!(store.resolve(Some("nobody")), Err(AccountError::NotFound(_))));
    assert_eq!(store.resolve(Some("  ")).unwrap().profile_id, "prof-a", "a blank selector means the default");
}

#[test]
fn default_and_remove() {
    let (_dir, secrets, store) = store();
    store.save_login(&login("prof-a", "user-a", "alice", "Alice", Some("RM_A"))).unwrap();
    store.save_login(&login("prof-b", "user-b", "bob", "Bob", Some("RM_B"))).unwrap();

    assert_eq!(store.set_default("bob").unwrap().profile_id, "prof-b");
    let list = store.list().unwrap();
    assert_eq!(list.iter().filter(|a| a.default).map(|a| a.profile_id.as_str()).collect::<Vec<_>>(), ["prof-b"]);
    assert_eq!(store.resolve(None).unwrap().profile_id, "prof-b");

    // Removing the default promotes the remaining account and deletes the removed one's secret.
    assert_eq!(store.remove("prof-b").unwrap().profile_id, "prof-b");
    assert_eq!(secrets.keys(), vec![remember_me_key("prof-a")]);
    let list = store.list().unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].default);
    assert!(matches!(store.remove("prof-b"), Err(AccountError::NotFound(_))));

    store.remove("alice").unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(secrets.keys().is_empty());
    assert!(matches!(store.set_default("alice"), Err(AccountError::NoAccounts)));
}

#[test]
fn several_accounts_and_no_default_needs_a_choice() {
    let (_dir, _secrets, store) = store();
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    std::fs::write(
        store.path(),
        r#"{"version":1,"accounts":[
            {"profile_id":"p1","user_id":"u1","username":"a","display_name":"A"},
            {"profile_id":"p2","user_id":"u2","username":"b","display_name":"B"}]}"#,
    )
    .unwrap();
    assert!(matches!(store.resolve(None), Err(AccountError::NoDefault)));
    assert_eq!(store.resolve(Some("b")).unwrap().profile_id, "p2");
}

#[test]
fn missing_secret_and_rotation() {
    let (_dir, secrets, store) = store();
    let a = store.save_login(&login("prof-a", "user-a", "alice", "Alice", Some("RM_A"))).unwrap();
    store.update_remember_me(&a, "RM_A_ROTATED").unwrap();
    assert_eq!(store.remember_me(&a).unwrap(), "RM_A_ROTATED");
    store.update_remember_me(&a, "").unwrap();
    assert_eq!(store.remember_me(&a).unwrap(), "RM_A_ROTATED", "an empty ticket never replaces a good one");

    secrets.delete(&remember_me_key("prof-a")).unwrap();
    let err = store.remember_me(&a).unwrap_err();
    assert!(matches!(err, AccountError::MissingSecret(ref p) if p == "prof-a"));
    assert!(err.to_string().contains("login"), "{err}");
}

#[test]
fn corrupt_index_is_an_error_not_a_reset() {
    let (_dir, _secrets, store) = store();
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    std::fs::write(store.path(), b"{not json").unwrap();
    assert!(matches!(store.list(), Err(AccountError::Corrupt(_))));
    assert!(store.save_login(&login("p", "u", "n", "N", Some("RM"))).is_err(), "never overwrites an index it can't read");
    assert_eq!(std::fs::read(store.path()).unwrap(), b"{not json");
}

/// Round trip through the real Windows Credential Manager under a throwaway name, including a secret long enough to
/// need several credentials. Ignored by default so the test suite never touches the host's credentials:
/// `cargo test -p daisy-daemon --test accounts -- --ignored`.
#[cfg(windows)]
#[test]
#[ignore]
fn credential_manager_round_trip() {
    use daisy_daemon::accounts::CredentialManager;
    let key = format!("daisy-test/{}/{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    let cm = CredentialManager;
    assert_eq!(cm.get(&key).unwrap(), None);
    let long: String = (0..7000).map(|i| char::from(b'A' + (i % 26) as u8)).collect();
    cm.set(&key, &long).unwrap();
    assert_eq!(cm.get(&key).unwrap().as_deref(), Some(long.as_str()));
    cm.set(&key, "short").unwrap();
    assert_eq!(cm.get(&key).unwrap().as_deref(), Some("short"));
    cm.delete(&key).unwrap();
    assert_eq!(cm.get(&key).unwrap(), None);
    assert_eq!(cm.get(&format!("{key}#1")).unwrap(), None, "continuation parts were cleaned up");
    cm.delete(&key).unwrap();
}
