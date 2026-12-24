use grapheme_artifact::{
    DATA_IR_VERSION, MirInst, MirJoinKind, MirMutationKind, MirReturning, data_ir_document,
};
use grapheme_compiler::compile;

const BILLING_PROGRAM: &str = r#"
enum ClaimStatus {
    Pending,
    Approved,
    Rejected,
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

query Pending(patientId: Id<Patient>) on Billing -> [Claim] {
    from claim in claims
    where claim.patient == $patientId
       && claim.status == Pending
    order by claim.id
    take 100
    select claim
}

mutation Approve(id: Id<Claim>, expected: Int) on Billing -> Claim? {
    update claims
    where id == $id && revision == $expected
    set {
        status: Approved
        revision: revision + 1
    }
    returning one
}
"#;

#[test]
fn compiles_billing_database_queries_and_mutations_to_data_ir() {
    let compiled = compile(BILLING_PROGRAM).expect("billing program should compile");
    assert_eq!(compiled.mir.databases.len(), 1);
    let db = &compiled.mir.databases[0];
    assert_eq!(db.name, "Billing");
    assert_eq!(db.tables.len(), 2);
    assert_eq!(db.relations.len(), 1);
    assert_eq!(db.relations[0].from_table, "claims");
    assert_eq!(db.relations[0].from_column, "patient");
    assert_eq!(db.relations[0].to_table, "patients");
    assert_eq!(db.relations[0].to_column, "id");

    let pending = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "Pending")
        .expect("Pending function");
    assert_eq!(pending.database.as_deref(), Some("Billing"));
    match &pending.blocks[0].instructions[0] {
        MirInst::DataQuery { plan } => {
            assert_eq!(plan.database, "Billing");
            assert_eq!(plan.table, "claims");
            assert_eq!(plan.alias, "claim");
            assert!(plan.filter.is_some());
            assert_eq!(plan.order_by.len(), 1);
            assert!(plan.take.is_some());
            assert_eq!(plan.return_type, "[Claim]");
        }
        other => panic!("expected DataQuery instruction, got {other:?}"),
    }

    let approve = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "Approve")
        .expect("Approve function");
    assert_eq!(approve.database.as_deref(), Some("Billing"));
    match &approve.blocks[0].instructions[0] {
        MirInst::DataMutation { plan } => {
            assert_eq!(plan.database, "Billing");
            assert_eq!(plan.kind, MirMutationKind::Update);
            assert_eq!(plan.table, "claims");
            assert!(plan.filter.is_some());
            assert_eq!(plan.assignments.len(), 2);
            assert_eq!(plan.returning, MirReturning::One);
            assert_eq!(plan.return_type, "Claim?");
        }
        other => panic!("expected DataMutation instruction, got {other:?}"),
    }

    let doc = data_ir_document(&compiled.mir.databases, &compiled.mir.functions);
    assert_eq!(doc["$ir"], DATA_IR_VERSION);
    assert_eq!(doc["databases"].as_array().unwrap().len(), 1);
    assert_eq!(doc["plans"].as_array().unwrap().len(), 2);

    let caps: Vec<&str> = compiled
        .mir
        .capabilities
        .iter()
        .map(|cap| cap.0.as_str())
        .collect();
    assert!(caps.contains(&"db.read:Billing.claims"), "{caps:?}");
    assert!(caps.contains(&"db.write:Billing.claims"), "{caps:?}");
}

#[test]
fn compiles_inner_join_and_left_join_with_optionality_lifting() {
    let src = r#"
enum ClaimStatus { Pending, Approved }

struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
    status: ClaimStatus
}

struct InnerRow {
    claim_id: Id<Claim>
    patient_name: String
}

struct LeftRow {
    claim_id: Id<Claim>
    patient_name: String?
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
    relation claims.patient -> patients.id
}

query JoinedInner() on Billing -> [InnerRow] {
    from c in claims
    join p in patients on c.patient == p.id
    order by c.id desc
    skip 5
    take 20
    select InnerRow {
        claim_id: c.id
        patient_name: p.name
    }
}

query JoinedLeft() on Billing -> [LeftRow] {
    from c in claims
    left join p in patients on c.patient == p.id
    select LeftRow {
        claim_id: c.id
        patient_name: p.name
    }
}
"#;
    let compiled = compile(src).expect("inner and left joins should compile");
    let left_fn = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "JoinedLeft")
        .unwrap();
    match &left_fn.blocks[0].instructions[0] {
        MirInst::DataQuery { plan } => {
            assert_eq!(plan.joins.len(), 1);
            assert_eq!(plan.joins[0].kind, MirJoinKind::Left);
            assert_eq!(plan.joins[0].table, "patients");
            assert_eq!(plan.joins[0].alias, "p");
        }
        other => panic!("expected DataQuery, got {other:?}"),
    }
}

#[test]
fn rejects_non_optional_field_from_left_join() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
}

struct BadRow {
    patient_name: String
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
}

query BadLeft() on Billing -> [BadRow] {
    from c in claims
    left join p in patients on c.patient == p.id
    select BadRow {
        patient_name: p.name
    }
}
"#;
    let err = compile(src).expect_err("left join column must be optional");
    assert!(
        err.to_string().contains("type_mismatch"),
        "expected type_mismatch error, got: {err}"
    );
}

#[test]
fn compiles_insert_and_delete_mutations() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

database Billing {
    patients: Table<Patient> key id
}

mutation CreatePatient(id: Id<Patient>, name: String) on Billing -> Patient {
    insert patients {
        id: $id
        name: $name
    }
    returning one
}

mutation PurgeAll() on Billing -> Int {
    delete patients
    where true
    returning count
}
"#;
    let compiled = compile(src).expect("insert and delete mutations should compile");
    let create = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "CreatePatient")
        .unwrap();
    match &create.blocks[0].instructions[0] {
        MirInst::DataMutation { plan } => {
            assert_eq!(plan.kind, MirMutationKind::Insert);
            assert_eq!(plan.returning, MirReturning::One);
        }
        other => panic!("expected DataMutation, got {other:?}"),
    }
    let purge = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "PurgeAll")
        .unwrap();
    match &purge.blocks[0].instructions[0] {
        MirInst::DataMutation { plan } => {
            assert_eq!(plan.kind, MirMutationKind::Delete);
            assert_eq!(plan.returning, MirReturning::Count);
        }
        other => panic!("expected DataMutation, got {other:?}"),
    }
}

#[test]
fn rejects_bare_parameter_without_dollar_prefix() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

database Billing {
    patients: Table<Patient> key id
}

query Find(id: Id<Patient>) on Billing -> [Patient] {
    from p in patients
    where p.id == id
    select p
}
"#;
    let err = compile(src).expect_err("bare parameter without $ must fail");
    assert!(
        err.to_string().contains("bare_data_param"),
        "expected bare_data_param, got: {err}"
    );
}

#[test]
fn rejects_nominal_id_mismatch() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
}

query BadId(claimId: Id<Claim>) on Billing -> [Claim] {
    from c in claims
    where c.patient == $claimId
    select c
}
"#;
    let err = compile(src).expect_err("Id<Patient> == Id<Claim> must fail");
    assert!(
        err.to_string().contains("type_mismatch"),
        "expected type_mismatch, got: {err}"
    );
}

#[test]
fn rejects_relation_type_mismatch() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
    relation claims.id -> patients.id
}
"#;
    let err = compile(src).expect_err("mismatched Id<Claim> -> Id<Patient> relation must fail");
    assert!(
        err.to_string().contains("relation_type_mismatch"),
        "expected relation_type_mismatch, got: {err}"
    );
}

#[test]
fn rejects_unfiltered_update_and_delete_in_v1() {
    let update_src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

database Billing {
    patients: Table<Patient> key id
}

mutation BadUpdate(name: String) on Billing -> Int {
    update patients
    set { name: $name }
    returning count
}
"#;
    assert!(
        compile(update_src).is_err(),
        "unfiltered update must be rejected in v1"
    );

    let delete_src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

database Billing {
    patients: Table<Patient> key id
}

mutation BadDelete() on Billing -> Int {
    delete patients
    returning count
}
"#;
    assert!(
        compile(delete_src).is_err(),
        "unfiltered delete must be rejected in v1"
    );
}

#[test]
fn rejects_update_returning_one_as_non_optional() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

database Billing {
    patients: Table<Patient> key id
}

mutation Rename(id: Id<Patient>, name: String) on Billing -> Patient {
    update patients
    where id == $id
    set { name: $name }
    returning one
}
"#;
    let err = compile(src).expect_err("update returning one must return Patient?, not Patient");
    assert!(
        err.to_string().contains("type_mismatch"),
        "expected type_mismatch, got: {err}"
    );
}

#[test]
fn accepts_defaulted_int_param_in_take_and_preserves_signed_sized_int_literals() {
    let src = r#"
struct Sample {
    id: Id<Sample>
    delta: i8
}

database Metrics {
    samples: Table<Sample> key id
}

query NegSamples(limit: Int = 20) on Metrics -> [Sample] {
    from s in samples
    where s.delta == -1i8
    take $limit
    select s
}
"#;
    let compilation = compile(src).expect("defaulted take param and -1i8 literal should compile");
    let fn_def = compilation
        .mir
        .functions
        .iter()
        .find(|f| f.name == "NegSamples")
        .expect("NegSamples MIR function");
    let plan = fn_def
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .find_map(|inst| match inst {
            MirInst::DataQuery { plan } => Some(plan),
            _ => None,
        })
        .expect("DataQuery plan");
    let filter_json = serde_json::to_string(&plan.filter).expect("serialize filter");
    assert!(
        filter_json.contains("-1"),
        "expected signed literal -1 in filter JSON, got: {filter_json}"
    );
    assert!(
        !filter_json.contains("255"),
        "signed -1i8 must not serialize as unsigned 255: {filter_json}"
    );
}

#[test]
fn rejects_relation_targeting_non_key_column() {
    let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}

struct Note {
    id: Id<Note>
    author: String
}

database Billing {
    patients: Table<Patient> key id
    notes: Table<Note> key id
    relation notes.author -> patients.name
}
"#;
    let err = compile(src).expect_err("relation targeting non-key column must fail");
    assert!(
        err.to_string().contains("relation_target_not_key"),
        "expected relation_target_not_key, got: {err}"
    );
}
