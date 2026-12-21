//! `docs/ERRORS.md` lists every router error with its number and message.

mod error_map_common;

#[test]
fn router_error_map_matches_the_router() {
    error_map_common::assert_map_matches(
        include_str!("../../../docs/ERRORS.md"),
        include_str!("../../../programs/pipeline/src/lib.rs"),
    );
}
