//! The plugin contract summary (`GET /_mm/client/v1/plugin-capabilities`) is
//! built from code constants, never a second literal, so it cannot drift from
//! what the server enforces. No database needed.

use mm_api::creator::{PLUGIN_CONTRACT_VERSION, plugin_capabilities};
use mm_db::creator_keys::{KNOWN_SCOPES, MAX_ACTIVE_KEYS_PER_CREATOR};

#[test]
fn capabilities_scopes_equal_known_scopes() {
    let body = plugin_capabilities();
    let scopes: Vec<&str> = body["scopes"]
        .as_array()
        .expect("scopes array")
        .iter()
        .map(|s| s.as_str().expect("scope string"))
        .collect();
    assert_eq!(scopes, KNOWN_SCOPES);
    assert_eq!(body["limits"]["max_keys"], MAX_ACTIVE_KEYS_PER_CREATOR);
    assert_eq!(body["contract_version"], PLUGIN_CONTRACT_VERSION);
}

#[test]
fn contract_version_major_is_1() {
    let (major, minor) = PLUGIN_CONTRACT_VERSION
        .split_once('.')
        .expect("MAJOR.MINOR");
    assert_eq!(major, "1");
    minor.parse::<u32>().expect("numeric minor");
}

/// Capabilities only names event kinds under the current namespace.
#[test]
fn capabilities_event_kinds_are_dev_namespace() {
    let body = plugin_capabilities();
    let kinds = body["event_kinds"].as_array().expect("event_kinds array");
    assert!(!kinds.is_empty());
    for kind in kinds {
        let kind = kind.as_str().expect("kind string");
        assert!(kind.starts_with("dev.matrixmedia."), "{kind}");
        let schema = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/events")
            .join(format!("{kind}.json"));
        assert!(schema.exists(), "{kind} has a contract schema");
    }
}

/// When the contract pack is present, its README names the same version.
#[test]
fn contract_pack_readme_names_the_same_version() {
    let readme = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/plugin/v1/README.md");
    let Ok(text) = std::fs::read_to_string(&readme) else {
        return;
    };
    let pinned = format!("plugin-contract v{PLUGIN_CONTRACT_VERSION}");
    assert!(
        text.contains(&pinned),
        "{} must name {pinned}",
        readme.display()
    );
}
