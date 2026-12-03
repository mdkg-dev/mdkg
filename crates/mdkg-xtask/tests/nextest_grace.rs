use toml_edit::{DocumentMut, Item};

#[test]
fn nextest_timeouts_have_zero_grace() {
    let root = mdkg_xtask::checkout().expect("find the checkout under test");
    let config: DocumentMut = std::fs::read_to_string(root.join(".config/nextest.toml"))
        .expect("read nextest settings")
        .parse()
        .expect("parse nextest TOML");
    let profile = &config["profile"]["default"];
    let assert_zero_grace = |timeout: &Item| {
        assert_eq!(
            timeout.get("grace-period").and_then(Item::as_str),
            Some("0s"),
            "slow-timeout = {timeout}"
        );
    };
    assert_zero_grace(&profile["slow-timeout"]);
    let overrides = profile["overrides"]
        .as_array_of_tables()
        .expect("default overrides");
    let mut found = false;
    for timeout in overrides
        .iter()
        .filter_map(|entry| entry.get("slow-timeout"))
    {
        if timeout.get("terminate-after").and_then(Item::as_integer) == Some(6) {
            assert_zero_grace(timeout);
            found = true;
        }
    }
    assert!(found, "missing six-period slow-timeout override");
}
