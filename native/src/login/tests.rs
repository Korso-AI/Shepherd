use super::*;
#[path = "../../tests/common/vault.rs"]
mod vault;
use vault::Fake;

const ID: &str = "00000000-0000-4000-8000-000000000001";
const HUB: &str = "https://hub.test";
const CONSOLE: &str = "https://console.test";
fn profile(home: &Path, store: &Fake) -> Profile {
    let p = Profile::new(home, "default", HUB, CONSOLE).unwrap();
    p.save(store, ID, "agent", "expired", 0).unwrap();
    p
}
fn renewal() -> Reply {
    Reply {
        device_id: ID.into(),
        agent_token: None,
        management_token: "A".repeat(43),
        expires_at: (OffsetDateTime::now_utc() + Duration::from_secs(900))
            .format(&Rfc3339)
            .unwrap(),
        hub_origin: HUB.into(),
    }
}
#[test]
fn renewal_is_bound_to_both_origins_and_device() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Fake::default();
    let p = profile(tmp.path(), &store);
    assert!(matches!(
        existing(
            tmp.path(),
            "default",
            Some("https://other.test"),
            None,
            &store
        ),
        Err(Origin)
    ));
    let mut r = renewal();
    r.hub_origin = "https://other.test".into();
    assert!(matches!(r.validate(Some(HUB), Some(ID)), Err(Origin)));
    assert!(renewal().validate(Some(HUB), Some("other")).is_err());
    let result = resume(p, ID.into(), false, &store, |p, id| {
        assert_eq!(id, ID);
        assert_eq!(p.console, CONSOLE);
        renewal().validate(Some(&p.hub), Some(id))
    })
    .unwrap();
    assert_eq!(result.management_token(), "A".repeat(43));
    assert_eq!(result.profile.agent(&store, ID).unwrap(), "agent");
    let next = resume(result.profile, ID.into(), false, &store, |_, _| {
        panic!("unexpected renewal")
    })
    .unwrap();
    assert_eq!(next.management_token(), "A".repeat(43));
}

#[test]
fn offline_and_cancelled_logout_warn_and_remove_local_access() {
    for offline in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let store = Fake::default();
        let p = profile(tmp.path(), &store);
        let result = disconnect(
            &p,
            ID,
            &store,
            |p, id| {
                assert!(store.0.borrow().is_empty());
                if !offline {
                    return Err(Cancelled);
                }
                renewal().validate(Some(&p.hub), Some(id))
            },
            |console, id, token| {
                assert!(offline);
                assert_eq!(console, CONSOLE);
                assert_eq!(id, ID);
                assert_eq!(token, "A".repeat(43));
                Err(Pending)
            },
        );
        assert_eq!(result, Err(Pending));
        let warning = io::Error::from(result.unwrap_err()).to_string();
        assert!(warning.contains("may still work"));
        assert!(!warning.contains(&"A".repeat(43)));
        assert!(
            Profile::load(tmp.path(), "default", &store)
                .unwrap()
                .is_none()
        );
    }
}
