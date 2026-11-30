use k8s_openapi::api::core::v1::ConfigMap;
use relay_controller::identity::{apply_delivery, IdentityTable};

mod common;
use common::identity_cm;

const ALICE: &str = "https://issuer.example#alice";
const BOB: &str = "https://issuer.example#bob";

fn sorted_agents(table: &IdentityTable, subject: &str) -> Vec<String> {
    let mut got = table.agents_for(subject);
    got.sort();
    got
}

#[test]
fn a_well_formed_configmap_yields_its_subjects_list_and_handles() {
    let cms = vec![identity_cm(
        "user-0a1b2c3d4e",
        Some(ALICE),
        "beta,alpha",
        &[("slack", "U0123ABCDEF"), ("telegram", "7133824091")],
    )];
    let (table, errors) = apply_delivery(&cms);
    assert!(errors.is_empty(), "fixture must parse: {errors:?}");

    assert_eq!(
        sorted_agents(&table, ALICE),
        vec!["alpha".to_string(), "beta".to_string()],
        "the subject's whole list, straight from the watched data"
    );
    assert_eq!(table.resolve_handle("slack", "U0123ABCDEF"), Some(ALICE));
    assert_eq!(table.resolve_handle("telegram", "7133824091"), Some(ALICE));
    assert_eq!(table.resolve_handle("slack", "U999ZZZZZZZ"), None);
    assert_eq!(table.resolve_handle("email", "U0123ABCDEF"), None);
    assert!(sorted_agents(&table, BOB).is_empty());
}

#[test]
fn an_invalid_configmap_is_absent_and_does_not_suppress_its_neighbours() {
    let cms = vec![
        identity_cm("user-badbadbad", None, "alpha", &[]),
        identity_cm(
            "user-0a1b2c3d4e",
            Some(BOB),
            "alpha",
            &[("slack", "U0000000001")],
        ),
    ];
    let (table, errors) = apply_delivery(&cms);

    assert_eq!(
        sorted_agents(&table, BOB),
        vec!["alpha".to_string()],
        "the valid subject beside the broken one must survive"
    );
    assert!(
        table.resolve_handle("slack", "U0000000001").is_some(),
        "the valid subject's handle must survive"
    );
    assert!(
        table.agents_for("https://issuer.example#nobody").is_empty(),
        "a ConfigMap without a subject is absent, never defaulted"
    );
    assert_eq!(errors.len(), 1, "exactly the broken one is reported");
    assert_eq!(errors[0].key, "user-badbadbad");
    assert!(
        !errors[0].reason.trim().is_empty(),
        "the rejection must state a reason"
    );
}

#[test]
fn a_handle_claimed_by_two_subjects_is_absent_for_both() {
    let cms = vec![
        identity_cm(
            "user-0a1b2c3d4e",
            Some(ALICE),
            "alpha",
            &[("slack", "U0123ABCDEF")],
        ),
        identity_cm(
            "user-9f8e7d6c5b",
            Some(BOB),
            "beta",
            &[("slack", "U0123ABCDEF")],
        ),
    ];
    let (table, errors) = apply_delivery(&cms);

    assert_eq!(
        table.resolve_handle("slack", "U0123ABCDEF"),
        None,
        "a doubly-claimed handle resolves to no one"
    );
    assert!(
        !errors.is_empty(),
        "the conflict must be reported so the sysadmin can fix the binding"
    );
    let reasons = errors.iter().map(|e| e.reason.as_str()).collect::<Vec<_>>();
    assert!(
        reasons.iter().any(|r| r.contains("U0123ABCDEF")),
        "the report must name the contested handle; got {reasons:?}"
    );
    assert_eq!(sorted_agents(&table, ALICE), vec!["alpha".to_string()]);
    assert_eq!(sorted_agents(&table, BOB), vec!["beta".to_string()]);
}

#[test]
fn a_broken_configmap_does_not_block_a_revocation_in_the_same_delivery() {
    let cms = vec![identity_cm(
        "user-0a1b2c3d4e",
        Some(ALICE),
        "alpha",
        &[("slack", "")],
    )];
    let (table, errors) = apply_delivery(&cms);

    assert!(
        table.agents_for(ALICE).is_empty(),
        "the broken ConfigMap must be absent, not kept"
    );
    assert_eq!(table.resolve_handle("slack", "U0123ABCDEF"), None);
    assert_eq!(
        errors.len(),
        1,
        "exactly the broken one is reported: {errors:?}"
    );
    assert_eq!(errors[0].key, "user-0a1b2c3d4e");
}

#[test]
fn an_empty_delivery_yields_an_empty_table_and_no_errors() {
    let empty: [ConfigMap; 0] = [];
    let (table, errors) = apply_delivery(&empty);
    assert!(errors.is_empty());
    assert!(table.agents_for(ALICE).is_empty());
    assert_eq!(table.resolve_handle("slack", "U0123ABCDEF"), None);
}
