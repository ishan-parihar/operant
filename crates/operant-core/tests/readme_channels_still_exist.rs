#![allow(clippy::expect_used, clippy::unwrap_used)]
//! README Channels row vs the platform!("id", ...) registry (issue #1). Offline.

use std::path::PathBuf;

#[test]
#[rustfmt::skip]
fn readme_channels_match_platform_registry() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let src = std::fs::read_to_string(root.join("crates/operant-cli/src/gateway_platforms.rs")).unwrap();
    let row = readme.lines().find(|l| l.contains("**Channels**")).unwrap();
    let named: Vec<String> = row.split('|').nth(2).unwrap().split('\u{b7}')
        .filter_map(|t| t.split_whitespace().next().map(str::to_lowercase)).collect();
    let ids: Vec<&str> = src.match_indices("platform!(\"")
        .map(|(i, _)| src[i + 11..].split('"').next().unwrap()).collect();
    assert_eq!(named.len(), 7, "Channels row drifted: {named:?}");
    assert_eq!(ids.len(), 7, "platform table drifted: {ids:?}");
    for n in &named {
        assert!(ids.iter().any(|id| id.contains(n.as_str())), "README channel '{n}' unregistered");
    }
    for id in &ids {
        assert!(named.iter().any(|n| id.contains(n.as_str())), "platform '{id}' missing from README");
    }
}
