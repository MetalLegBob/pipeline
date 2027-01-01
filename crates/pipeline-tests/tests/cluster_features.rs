//! The tests run on LiteSVM's list of the features mainnet has on. Features change how
//! programs see accounts and what rent costs, so the list has to keep up.

/// `scripts/check-token-programs.sh` writes the addresses of mainnet's active features to the
/// file this reads.
#[test]
#[ignore = "needs the cluster's features: scripts/check-token-programs.sh"]
fn the_tests_run_with_every_feature_mainnet_has_on() {
    let path = std::env::var("PIPELINE_CLUSTER_FEATURES").expect("PIPELINE_CLUSTER_FEATURES");
    let active = std::fs::read_to_string(path).unwrap();
    assert!(active.lines().count() > 200, "that isn't the whole list");
    let ours = litesvm::LiteSVM::mainnet_feature_set();
    let missing: Vec<_> = ours
        .inactive()
        .iter()
        .filter(|id| active.lines().any(|line| line == id.to_string()))
        .collect();
    assert!(
        missing.is_empty(),
        "mainnet has turned these on; upgrade LiteSVM: {missing:?}"
    );
}
