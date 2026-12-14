use shepherd::wire::*;

fn fixture_mismatches() -> usize {
    let mut failures = 0;
    macro_rules! check {
        ($ty:ty, $raw:expr, $expected:expr) => {{
            let actual = decode::<$ty>($raw.as_bytes())
                .map(|v| serde_json::to_value(v).unwrap())
                .ok();
            let expected: Option<serde_json::Value> = serde_json::from_str($expected).unwrap();
            if actual != expected {
                eprintln!("{} disagreed with Zod", stringify!($ty));
                failures += 1;
            }
        }};
    }
    include!("fixtures.rs.inc");
    failures
}

#[test]
fn wire_parity() {
    assert_eq!(fixture_mismatches(), 0);
    assert!(decode::<JoinResponse>(br#"{"agentName":"a"}"#).is_err());
}
