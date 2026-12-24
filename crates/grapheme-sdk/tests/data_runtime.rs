//! RFC-0018 Phase 2: in-memory driver executes relational queries and mutations.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

const BILLING: &str = r#"
enum ClaimStatus {
    Pending,
    Approved,
    Denied,
}

struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
    status: ClaimStatus
    revision: Int
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
    relation claims.patient -> patients.id
}

query Pending($patientId: Id<Patient>) on Billing -> [Claim] {
    from claim in claims
    where claim.patient == $patientId
       && claim.status == Pending
    order by claim.id
    take 100
    select claim
}

query PendingWithPatient() on Billing -> [PendingSummary] {
    from claim in claims
    join patient in patients on claim.patient == patient.id
    where claim.status == Pending
    order by claim.id
    select PendingSummary {
        claimId: claim.id,
        patientName: patient.name
    }
}

struct PendingSummary {
    claimId: Id<Claim>
    patientName: String
}

mutation Approve($id: Id<Claim>, $expected: Int) on Billing -> Claim? {
    update claims
    where id == $id && revision == $expected
    set {
        status: Approved
        revision: revision + 1
    }
    returning one
}

mutation CreatePatient($id: Id<Patient>, $name: String) on Billing -> Patient {
    insert patients {
        id: $id
        name: $name
    }
    returning one
}

state BillingState {
    approved: Int = 0
}

task ApproveSelected($id: Id<Claim>, $expected: Int) on BillingState {
  call Approve(id: $id, expected: $expected)
  apply { approved: 1 }
}

test ApprovesPendingClaim on Billing {
    given {
        patients: [
            { id: "p1", name: "Ada" }
        ],
        claims: [
            { id: "c1", patient: "p1", status: Pending, revision: 1 },
            { id: "c2", patient: "p1", status: Approved, revision: 1 }
        ]
    }
    let pending = run Pending(patientId: "p1")
    assert pending == [{ id: "c1", patient: "p1", status: Pending, revision: 1 }]
    let approved = run Approve(id: "c1", expected: 1)
    assert approved.status == Approved
    assert approved.revision == 2
    let after = run Pending(patientId: "p1")
    assert after == []
}
"#;

#[test]
fn test_blocks_seed_with_given_and_run_queries_and_mutations() {
    let report = GraphemeEngine::builder()
        .build()
        .run_tests_source(BILLING, &TestRunOptions::all())
        .expect("billing tests should compile");
    assert!(report.passed, "failures: {report:#?}");
    assert_eq!(report.tests.as_ref().unwrap().passed_count, 1);
}

#[test]
fn store_session_runs_relational_mutations_and_queries() {
    let engine = GraphemeEngine::builder().build();
    let session = engine.store_session(BILLING).expect("session");
    session
        .seed_database(
            "Billing",
            json!({
                "patients": [{ "id": "p1", "name": "Ada" }],
                "claims": [
                    { "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 }
                ]
            })
            .as_object()
            .unwrap(),
        )
        .expect("seed");

    let pending = session
        .query_data("Pending", Some(json!({ "patientId": "p1" })))
        .expect("Pending");
    assert_eq!(pending[0]["id"], json!("c1"));

    let joined = session
        .query_data("PendingWithPatient", None)
        .expect("join");
    assert_eq!(joined, json!([{ "claimId": "c1", "patientName": "Ada" }]));

    let approved = session
        .invoke_data("Approve", Some(json!({ "id": "c1", "expected": 1 })))
        .expect("Approve");
    assert_eq!(approved["status"], json!("Approved"));
    assert_eq!(approved["revision"], json!(2));

    let after = session
        .query_data("Pending", Some(json!({ "patientId": "p1" })))
        .expect("Pending after approve");
    assert_eq!(after, json!([]));
}

#[test]
fn store_session_task_can_call_relational_mutation() {
    let engine = GraphemeEngine::builder().build();
    let mut session = engine.store_session(BILLING).expect("session");
    session
        .seed_database(
            "Billing",
            json!({
                "patients": [{ "id": "p1", "name": "Ada" }],
                "claims": [
                    { "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 }
                ]
            })
            .as_object()
            .unwrap(),
        )
        .expect("seed");

    session
        .invoke(
            "ApproveSelected",
            Some(json!({ "id": "c1", "expected": 1 })),
        )
        .expect("task");
    assert_eq!(
        session.snapshot("BillingState").unwrap()["approved"],
        json!(1)
    );

    let after = session
        .query_data("Pending", Some(json!({ "patientId": "p1" })))
        .expect("Pending after task");
    assert_eq!(after, json!([]));
}

#[test]
fn returning_one_traps_when_multiple_rows_match() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}
database Billing {
    patients: Table<Patient> key id
}
mutation RenameAll() on Billing -> Patient? {
    update patients
    where true
    set { name: "x" }
    returning one
}
test Trap on Billing {
    given {
        patients: [
            { id: "p1", name: "Ada" },
            { id: "p2", name: "Grace" }
        ],
    }
    run RenameAll()
}
"#;
    let report = GraphemeEngine::builder()
        .build()
        .run_tests_source(src, &TestRunOptions::all())
        .expect("compile");
    assert!(!report.passed, "returning one must trap: {report:#?}");
    let failure = report.tests.as_ref().unwrap().cases[0]
        .failure
        .clone()
        .unwrap_or_default();
    assert!(
        failure.contains("returning one matched"),
        "unexpected failure: {failure}"
    );
}
