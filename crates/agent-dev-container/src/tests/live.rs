//! Checks against the outside world, which can fail without a change here. Run them before a
//! release: `cargo test --workspace -- --ignored`.

use super::addresses;
use crate::sandbox::GITHUB_RANGES;
use std::collections::HashSet;
use std::process::Command;

/// Stale ranges matter as much as missing ones: they may belong to someone else now.
#[test]
#[ignore = "needs the network"]
fn github_ranges_are_current() {
    let output = Command::new("curl").args(["-fsS", "https://api.github.com/meta"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let published: Vec<&str> = ["web", "api", "git"]
        .iter()
        .flat_map(|service| meta[service].as_array().unwrap())
        .map(|cidr| cidr.as_str().unwrap())
        .filter(|cidr| !cidr.contains(':'))
        .collect();

    let outside = |ranges: &[&str], others: &[&str]| -> Vec<String> {
        let others: HashSet<u32> = others.iter().flat_map(|cidr| addresses(cidr)).collect();
        let outside = ranges.iter().filter(|cidr| !addresses(cidr).all(|address| others.contains(&address)));
        outside.map(|cidr| cidr.to_string()).collect()
    };
    let (missing, stale) = (outside(&published, GITHUB_RANGES), outside(GITHUB_RANGES, &published));
    assert!(missing.is_empty() && stale.is_empty(), "missing: {missing:#?}\nno longer GitHub's: {stale:#?}");
}
