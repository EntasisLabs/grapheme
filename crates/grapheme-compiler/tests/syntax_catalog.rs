use grapheme_compiler::{
    ConstraintSpec, PatternItem, PrefixedEnumBranch, SYNTAX_CATALOG_SCHEMA, SlotType, SymbolScope,
    SyntaxCatalog, SyntaxConstValue, SyntaxSeverity, SyntaxSymbolKind, SyntaxTargetKind,
    is_core_keyword, is_forbidden_glue_token, is_future_reserved_keyword,
    is_soft_contextual_keyword,
};
use serde_json::Value as JsonValue;

const API_SYNTAX_GR: &str = r#"
// Web framework capability syntax (RFC-0021 Section 1.1)
syntax api on Store {
    header at <base_path: String>?

    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
    clause errors <err: Error | Enum> block ErrorMap

    verify with check_api
}

block Group {
    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
}

block Route {
    clause access <level: public | authenticated | internal>
    clause require <guard: Call>
    clause bind <param: Param(op)> : <source: path.<Ident> | query.<Ident> | header.<Ident> | cookie.<Ident> | body>
    clause respond <status: Int(100..=599)>
    at_most_one access
    at_most_one respond
}

block ErrorMap {
    map <variant: Variant(err)> => <status: Int(400..=599)>
    exhaustive
}
"#;

const MCP_SYNTAX_GR: &str = r#"
// MCP server capability syntax (RFC-0021 Section 1.2)
syntax mcp on Store | Database {
    prop description: String?
    prop version: String?

    clause expose <op: Query | Mutation> as <role: tool | resource | prompt> <name: String>

    unique (role, name)
}
"#;

#[test]
fn compiles_normative_api_syntax_gr() {
    let output =
        SyntaxCatalog::compile_source(API_SYNTAX_GR).expect("api syntax.gr should compile");
    let api = output.catalog.syntax("api").expect("api syntax present");

    // Target: required `on Store`
    let target = api.target.as_ref().expect("target present");
    assert!(target.required);
    assert_eq!(target.kinds, vec![SyntaxTargetKind::Store]);

    // Header: optional `at <base_path: String>?`
    assert_eq!(api.headers.len(), 1);
    assert_eq!(api.headers[0].keyword, "at");
    assert_eq!(api.headers[0].name, "base_path");
    assert_eq!(api.headers[0].ty, SlotType::String);
    assert!(api.headers[0].optional);

    // Verifier hook
    assert_eq!(api.verify.as_deref(), Some("check_api"));

    // Clauses on `api`
    let clause_kws: Vec<&str> = api
        .body
        .clauses
        .iter()
        .map(|c| c.keyword.as_str())
        .collect();
    assert_eq!(clause_kws, vec!["use", "expose", "group", "errors"]);

    // `expose` clause slots include target-scoped `Query | Mutation`
    let expose = &api.body.clauses[1];
    assert_eq!(expose.block.as_deref(), Some("Route"));
    assert!(matches!(
        &expose.pattern[0],
        PatternItem::Slot {
            name,
            ty: SlotType::Symbol { kinds, scope: SymbolScope::Target },
            ..
        } if name == "op" && kinds == &[SyntaxSymbolKind::Query, SyntaxSymbolKind::Mutation]
    ));

    // `block Route` bind clause uses Param(op) and prefix-typed enum union
    let route = output.catalog.block("Route").expect("Route block present");
    let bind = route
        .clauses
        .iter()
        .find(|c| c.keyword == "bind")
        .expect("bind clause");
    assert!(matches!(
        &bind.pattern[0],
        PatternItem::Slot { name, ty: SlotType::ParamOf(op), .. } if name == "param" && op == "op"
    ));
    assert!(matches!(&bind.pattern[1], PatternItem::Glue { token, .. } if token == ":"));
    assert!(matches!(
        &bind.pattern[2],
        PatternItem::Slot {
            name,
            ty: SlotType::PrefixedEnum(branches),
            ..
        } if name == "source" && branches == &[
            PrefixedEnumBranch::Prefixed { prefix: "path".into(), tail: "Ident".into() },
            PrefixedEnumBranch::Prefixed { prefix: "query".into(), tail: "Ident".into() },
            PrefixedEnumBranch::Prefixed { prefix: "header".into(), tail: "Ident".into() },
            PrefixedEnumBranch::Prefixed { prefix: "cookie".into(), tail: "Ident".into() },
            PrefixedEnumBranch::Variant("body".into()),
        ]
    ));

    // `block ErrorMap` uses Variant(err) => Int(400..=599) + exhaustive
    let err_map = output
        .catalog
        .block("ErrorMap")
        .expect("ErrorMap block present");
    let map_rule = err_map.map.as_ref().expect("map rule");
    assert_eq!(map_rule.key_name, "variant");
    assert_eq!(map_rule.key_ty, SlotType::VariantOf("err".into()));
    assert_eq!(map_rule.value_name, "status");
    assert_eq!(map_rule.value_ty, SlotType::IntRange { min: 400, max: 599 });
    assert!(matches!(
        err_map.constraints.first(),
        Some(ConstraintSpec::Exhaustive { .. })
    ));

    // `SYNW01` fires as a non-blocking lint warning on `clause expose`, while `SYNW04` does NOT fire.
    assert!(output.warnings.iter().any(|w| w.code == "SYNW01"));
    assert!(!output.warnings.iter().any(|w| w.code == "SYNW04"));
}

#[test]
fn compiles_normative_mcp_syntax_gr() {
    let output =
        SyntaxCatalog::compile_source(MCP_SYNTAX_GR).expect("mcp syntax.gr should compile");
    let mcp = output.catalog.syntax("mcp").expect("mcp syntax present");

    let target = mcp.target.as_ref().expect("target present");
    assert!(target.required);
    assert_eq!(
        target.kinds,
        vec![SyntaxTargetKind::Store, SyntaxTargetKind::Database]
    );
    assert_eq!(mcp.body.props.len(), 2);
    assert_eq!(mcp.body.props[0].name, "description");
    assert!(mcp.body.props[0].optional);
    assert_eq!(mcp.body.props[1].name, "version");
    assert!(mcp.body.props[1].optional);
    assert!(matches!(
        mcp.body.constraints.first(),
        Some(ConstraintSpec::Unique { fields, .. }) if fields == &["role", "name"]
    ));
}

#[test]
fn json_wire_format_roundtrips_losslessly() {
    let compiled = SyntaxCatalog::compile_source(API_SYNTAX_GR).expect("api compiles");
    let json_text = compiled
        .catalog
        .to_json_pretty()
        .expect("serialize catalog");

    let decoded: JsonValue = serde_json::from_str(&json_text).expect("valid json");
    assert_eq!(decoded["$schema"], SYNTAX_CATALOG_SCHEMA);
    assert_eq!(decoded["syntaxes"][0]["keyword"], "api");
    assert_eq!(decoded["syntaxes"][0]["headers"][0]["keyword"], "at");
    assert_eq!(
        decoded["blocks"]["Route"]["clauses"][2]["pattern"][2]["type"]["prefixed_enum"][0]["prefix"],
        "path"
    );
    assert_eq!(
        decoded["blocks"]["Route"]["clauses"][2]["pattern"][2]["type"]["prefixed_enum"][4]["variant"],
        "body"
    );
    assert_eq!(
        decoded["blocks"]["ErrorMap"]["map"]["key"]["type"]["variant_of"],
        "err"
    );

    let reparsed = SyntaxCatalog::parse_json(&json_text).expect("roundtrip parse");
    assert_eq!(compiled.catalog.to_json_value(), reparsed.to_json_value());
}

#[test]
fn json_rejects_unsupported_schema() {
    let err = SyntaxCatalog::parse_json(r#"{ "$schema": "grapheme-syntax/99", "syntaxes": [] }"#)
        .expect_err("wrong schema should fail");
    assert!(
        err.to_string()
            .contains("unsupported syntax catalog schema")
    );
}

#[test]
fn supports_consts_in_int_range_and_single_line_blocks() {
    let src = r#"
const MIN_PORT = 1024
const MAX_PORT = 65535
const DEFAULT_HOST = "127.0.0.1"

syntax daemon { clause listen <port: Int(MIN_PORT..=MAX_PORT)>; prop host: String? }
"#;
    let out = SyntaxCatalog::compile_source(src).expect("daemon syntax compiles");
    assert_eq!(
        out.catalog.consts().get("DEFAULT_HOST"),
        Some(&SyntaxConstValue::String("127.0.0.1".into()))
    );
    let daemon = out.catalog.syntax("daemon").unwrap();
    assert!(matches!(
        &daemon.body.clauses[0].pattern[0],
        PatternItem::Slot {
            ty: SlotType::IntRange {
                min: 1024,
                max: 65535
            },
            ..
        }
    ));
}

#[test]
fn merge_disjoint_and_idempotent_and_fail_closed_syn003() {
    let mut combined = SyntaxCatalog::compile_source(API_SYNTAX_GR)
        .expect("api compiles")
        .catalog;
    let mcp = SyntaxCatalog::compile_source(MCP_SYNTAX_GR)
        .expect("mcp compiles")
        .catalog;

    // Disjoint merge succeeds
    combined.merge(&mcp).expect("api + mcp merge cleanly");
    assert!(combined.syntax("api").is_some());
    assert!(combined.syntax("mcp").is_some());

    // Identical re-merge is idempotent
    combined.merge(&mcp).expect("idempotent re-merge succeeds");

    // Conflicting head keyword fails closed with SYN003 and leaves catalog unchanged
    let conflicting_mcp = SyntaxCatalog::compile_source(
        r#"
syntax mcp {
    clause tool <name: String>
}
"#,
    )
    .expect("conflicting mcp parses")
    .catalog;

    let err = combined
        .merge(&conflicting_mcp)
        .expect_err("conflicting keyword must fail closed");
    assert!(err.to_string().contains("SYN003"), "got: {err}");
    // Original mcp spec remained intact
    assert!(combined.syntax("mcp").unwrap().target.is_some());
}

#[test]
fn syn001_rejects_core_keyword_collisions() {
    for kw in ["query", "view", "database", "struct", "proof", "if"] {
        let src = format!("syntax {kw} {{\n    clause item <name: String>\n}}\n");
        let failure = SyntaxCatalog::compile_source_detailed(&src)
            .expect_err(&format!("core keyword `{kw}` must fail SYN001"));
        assert!(
            failure.errors.iter().any(|d| d.code == "SYN001"
                && d.severity == SyntaxSeverity::Error
                && d.span.is_some()),
            "expected SYN001 with span for `{kw}`, got {:?}",
            failure.errors
        );
    }
}

#[test]
fn syn002_rejects_future_reserved_keyword_collisions() {
    for kw in [
        "syntax", "macro", "comptime", "fn", "impl", "trait", "async",
    ] {
        let src = format!("syntax {kw} {{\n    clause item <name: String>\n}}\n");
        let failure = SyntaxCatalog::compile_source_detailed(&src)
            .expect_err(&format!("future-reserved `{kw}` must fail SYN002"));
        assert!(
            failure.errors.iter().any(|d| d.code == "SYN002"),
            "expected SYN002 for `{kw}`, got {:?}",
            failure.errors
        );
    }
}

#[test]
fn syn003_rejects_duplicate_syntax_in_single_file() {
    let src = r#"
syntax router {
    clause get <path: String>
}
syntax router {
    clause post <path: String>
}
"#;
    let failure = SyntaxCatalog::compile_source_detailed(src).expect_err("duplicate syntax fails");
    assert!(failure.errors.iter().any(|d| d.code == "SYN003"));
}

#[test]
fn syn004_rejects_ll1_dispatch_ambiguities() {
    // (a) Duplicate clause keyword
    let dup_clause = r#"
syntax router {
    clause route <path: String>
    clause route <method: get | post> <path: String>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(dup_clause).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN004"));

    // (b) Prop colliding with clause keyword
    let prop_clash = r#"
syntax router {
    clause version <v: String>
    prop version: String
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(prop_clash).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN004"));

    // (c) Mixing `map` with `clause`
    let mixed_map = r#"
syntax codes {
    clause extra <name: String>
    map <k: Ident> => <v: Int>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(mixed_map).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN004"));

    // (d) Duplicate header modifier keyword
    let dup_header = r#"
syntax router {
    header at <base: String>
    header at <prefix: String>
    clause route <path: String>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(dup_header).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN004"));
}

#[test]
fn syn005_rejects_invalid_dependent_param_and_variant_slots() {
    // Unbound Param(op)
    let unbound_param = r#"
syntax router {
    clause bind <p: Param(op)> : <src: String>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(unbound_param).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN005"));

    // Param(op) bound to wrong type (`String` instead of Query|Mutation|Task)
    let wrong_param = r#"
syntax router {
    clause route <op: String> block Route
}
block Route {
    clause bind <p: Param(op)> : <src: String>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(wrong_param).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN005"));

    // Variant(err) bound to Query instead of Enum|Error
    let wrong_variant = r#"
syntax router on Store {
    clause errors <err: Query> block ErrMap
}
block ErrMap {
    map <v: Variant(err)> => <code: Int>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(wrong_variant).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN005"));
}

#[test]
fn syn006_rejects_forbidden_delimiter_glue_tokens() {
    // Raw delimiter glue (`@` and `$`)
    let raw_delim = r#"
syntax router {
    clause tag @ <name: String>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(raw_delim).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN006"));

    // Quoted delimiter glue (`"{"`, `";"`, `"//"`)
    for tok in ["\"{\"", "\"}\"", "\";\"", "\"//\"", "\"@\""] {
        let src = format!("syntax router {{\n    clause item {tok} <name: String>\n}}\n");
        let err = SyntaxCatalog::compile_source_detailed(&src)
            .expect_err(&format!("glue {tok} must fail SYN006"));
        assert!(
            err.errors.iter().any(|d| d.code == "SYN006"),
            "expected SYN006 for {tok}, got {:?}",
            err.errors
        );
    }
}

#[test]
fn syn007_rejects_malformed_schema_constraints() {
    // Undeclared block reference
    let missing_block = r#"
syntax router {
    clause route <path: String> block MissingBlock
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(missing_block).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));

    // Inverted Int range
    let bad_range = r#"
syntax router {
    clause respond <code: Int(599..=100)>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(bad_range).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));

    // 1-variant inline enum
    let single_enum = r#"
syntax router {
    clause mode <m: onlyone>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(single_enum).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));

    // Duplicate prefix/variant in prefix-typed enum (`path` and `path.<Ident>`)
    let dup_prefix = r#"
syntax router {
    clause bind <src: path | path.<Ident>>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(dup_prefix).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));

    // `unique` referencing undeclared slot
    let bad_unique = r#"
syntax router {
    clause route <path: String>
    unique (path, nonexistent)
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(bad_unique).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));

    // `exhaustive` outside a Variant(...) map block
    let bad_exhaustive = r#"
syntax router {
    clause route <path: String>
    exhaustive
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(bad_exhaustive).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN007"));
}

#[test]
fn syn008_rejects_duplicate_slot_capture_names() {
    let dup_clause_slot = r#"
syntax router {
    clause pair <x: String> -> <x: Int>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(dup_clause_slot).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN008"));

    let dup_map_slot = r#"
syntax codes {
    map <k: Ident> => <k: Int>
}
"#;
    let err = SyntaxCatalog::compile_source_detailed(dup_map_slot).unwrap_err();
    assert!(err.errors.iter().any(|d| d.code == "SYN008"));
}

#[test]
fn emits_expected_warnings_synw01_through_synw04() {
    // SYNW01: contextual head word `slot` + clause word `expose`
    let w1 = SyntaxCatalog::compile_source(
        r#"
syntax slot {
    clause expose <name: String>
}
"#,
    )
    .expect("SYNW01 is a warning, not an error");
    assert_eq!(w1.warnings.iter().filter(|w| w.code == "SYNW01").count(), 2);

    // SYNW02: non-lowercase head keyword
    let w2 = SyntaxCatalog::compile_source(
        r#"
syntax MyApi {
    clause route <path: String>
}
"#,
    )
    .expect("SYNW02 is a warning");
    assert!(w2.warnings.iter().any(|w| w.code == "SYNW02"));

    // SYNW03: enum branch shadows `true` / `None`
    let w3 = SyntaxCatalog::compile_source(
        r#"
syntax flags {
    clause toggle <val: true | auto | None>
}
"#,
    )
    .expect("SYNW03 is a warning");
    assert_eq!(w3.warnings.iter().filter(|w| w.code == "SYNW03").count(), 2);

    // SYNW04: unused `on Store` target (no target-scoped symbol, no verify hook)
    let w4 = SyntaxCatalog::compile_source(
        r#"
syntax meta on Store {
    prop owner: String
}
"#,
    )
    .expect("SYNW04 is a warning");
    assert!(w4.warnings.iter().any(|w| w.code == "SYNW04"));

    // `any Query` explicitly opts out of target scoping -> SYNW04 fires because target is unused
    let w4_any = SyntaxCatalog::compile_source(
        r#"
syntax meta on Store {
    clause link <op: any Query>
}
"#,
    )
    .expect("any Query compiles");
    assert!(w4_any.warnings.iter().any(|w| w.code == "SYNW04"));
}

#[test]
fn keyword_helper_tables_are_consistent() {
    assert!(is_core_keyword("query"));
    assert!(is_core_keyword("database"));
    assert!(is_future_reserved_keyword("syntax"));
    assert!(is_future_reserved_keyword("comptime"));
    assert!(is_soft_contextual_keyword("expose"));
    assert!(is_forbidden_glue_token("{"));
    assert!(is_forbidden_glue_token("@"));
    assert!(!is_core_keyword("api"));
    assert!(!is_future_reserved_keyword("api"));
    assert!(!is_core_keyword("mcp"));
    assert!(!is_future_reserved_keyword("mcp"));
}
