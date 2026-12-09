//! This test target compiles the crate on its own. It imports only
//! `pareto-admin-types`, so a gateway dependency would have to be declared in
//! the crate's manifest to build it; the assertion below catches that.
//!
//! The HTTP host consumes these types through its route modules; nothing here
//! imports it.

#[test]
fn the_crate_has_no_gateway_dependency() {
    let manifest = include_str!("../Cargo.toml");
    assert!(
        !manifest.contains("pareto-gateway"),
        "the admin types crate must not depend on the HTTP host"
    );
    assert!(
        manifest.contains("pareto-core"),
        "the views render core domain rows"
    );
}

#[test]
fn a_response_type_is_usable_without_the_gateway() {
    let view = pareto_admin_types::QualityOverrideView {
        model_id: "m1".to_string(),
        score: 1234.5,
    };
    let json = serde_json::to_value(view).expect("serializes");
    assert_eq!(json["model_id"], "m1");
    assert_eq!(json["score"], 1234.5);
}
