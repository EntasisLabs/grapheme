use std::sync::Arc;

use grapheme_artifact::{
    EXT_IR_VERSION, MirCallValue, MirExtensionItem, MirExtensionSlotValue, ext_ir_document,
};
use grapheme_compiler::{
    CompileOptions, MemoryModuleResolver, SyntaxCatalog, compile_program, parse,
};
use serde_json::json;

const API_SYNTAX_GR: &str = r#"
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
syntax mcp on Store | Database {
    prop description: String?
    prop version: String?

    clause expose <op: Query | Mutation> as <role: tool | resource | prompt> <name: String>

    unique (role, name)
}
"#;

const BILLING_DOMAIN_GR: &str = r#"
enum ClaimError {
    NotFound,
    Validation,
}

struct ClaimInput {
    patient: String
    amount: Int
}

struct Claim {
    id: String
    amount: Int
}

state Billing {
    count: Int = 0
}

query Health() on Billing -> Bool {
    return true
}

query GetClaim(id: String) on Billing -> Claim? {
    return None
}

mutation CreateClaim(input: ClaimInput) on Billing -> Int {
    return input.amount
}
"#;

fn compile_with_syntax(
    source: &str,
    syntax_source: &str,
) -> Result<grapheme_compiler::CompilationArtifact, grapheme_compiler::CompilerError> {
    let syntax_catalog = SyntaxCatalog::compile_source(syntax_source)?.catalog;
    let ast = parse(source)?;
    compile_program(
        ast,
        CompileOptions {
            syntax_catalog,
            ..CompileOptions::default()
        },
    )
}

#[test]
fn lowers_normative_api_billing_web_framework_end_to_end() {
    let source = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing at "/v1" {{
    use RequestId
    use Cors(origins: ["https://app.example.com"])

    expose Health as get "/health" {{
        access public
    }}

    group "/claims" {{
        expose GetClaim as get "/{{id}}" {{
            require Auth("billing:read")
            bind id: path.id
        }}

        expose CreateClaim as post "/" {{
            require Auth("billing:write")
            bind input: body
            respond 201
        }}
    }}

    errors ClaimError {{
        NotFound   => 404
        Validation => 422
    }}
}}
"#
    );

    let artifact = compile_with_syntax(&source, API_SYNTAX_GR).expect("BillingApi should compile");
    assert_eq!(artifact.mir.extensions.len(), 1);

    let ext = &artifact.mir.extensions[0];
    assert_eq!(ext.schema, EXT_IR_VERSION);
    assert_eq!(ext.keyword, "api");
    assert_eq!(ext.name, "BillingApi");
    assert_eq!(ext.verify.as_deref(), Some("check_api"));

    let target = ext.target.as_ref().expect("target resolved");
    assert_eq!(target.name, "Billing");
    assert_eq!(target.kind, "Store");

    assert_eq!(
        ext.headers.get("at"),
        Some(&MirExtensionSlotValue::Literal(json!("/v1")))
    );

    // Items: use RequestId, use Cors(...), expose Health, group "/claims", errors ClaimError
    assert_eq!(ext.items.len(), 5);

    // 1. `use RequestId`
    assert!(matches!(
        &ext.items[0],
        MirExtensionItem::Clause { clause, slots, .. }
            if clause == "use"
            && slots.get("middleware") == Some(&MirExtensionSlotValue::Call(MirCallValue {
                call: "RequestId".into(),
                args: Default::default(),
            }))
    ));

    // 2. `use Cors(origins: ["https://app.example.com"])`
    if let MirExtensionItem::Clause { clause, slots, .. } = &ext.items[1] {
        assert_eq!(clause, "use");
        let MirExtensionSlotValue::Call(call) = slots.get("middleware").unwrap() else {
            panic!("expected Call value");
        };
        assert_eq!(call.call, "Cors");
        assert_eq!(
            call.args.get("origins"),
            Some(&json!(["https://app.example.com"]))
        );
    } else {
        panic!("expected clause");
    }

    // 4. `group "/claims"` with enriched `GetClaim` and `CreateClaim`
    if let MirExtensionItem::Clause {
        clause,
        slots,
        children,
        ..
    } = &ext.items[3]
    {
        assert_eq!(clause, "group");
        assert_eq!(
            slots.get("prefix"),
            Some(&MirExtensionSlotValue::Literal(json!("/claims")))
        );
        assert_eq!(children.len(), 2);

        // `expose GetClaim as get "/{id}"`
        if let MirExtensionItem::Clause {
            clause,
            slots,
            children: route_items,
            ..
        } = &children[0]
        {
            assert_eq!(clause, "expose");
            let MirExtensionSlotValue::Operation(op) = slots.get("op").unwrap() else {
                panic!("expected resolved Operation for GetClaim");
            };
            assert_eq!(op.symbol, "GetClaim");
            assert_eq!(op.decl_kind, "Query");
            assert_eq!(op.target.as_deref(), Some("Billing"));
            assert_eq!(op.params.len(), 1);
            assert_eq!(op.params[0].name, "id");
            assert_eq!(op.params[0].type_name, "String");
            assert_eq!(op.return_type.as_deref(), Some("Claim?"));

            // `bind id: path.id` -> structured Prefixed { prefix: "path", field: "id" }
            if let MirExtensionItem::Clause {
                clause: b_kw,
                slots: b_slots,
                ..
            } = &route_items[1]
            {
                assert_eq!(b_kw, "bind");
                assert_eq!(
                    b_slots.get("param"),
                    Some(&MirExtensionSlotValue::Literal(json!("id")))
                );
                assert_eq!(
                    b_slots.get("source"),
                    Some(&MirExtensionSlotValue::Prefixed {
                        prefix: "path".into(),
                        field: "id".into(),
                    })
                );
            } else {
                panic!("expected bind clause");
            }
        } else {
            panic!("expected expose clause");
        }

        // `expose CreateClaim as post "/"` -> `bind input: body`, `respond 201`
        if let MirExtensionItem::Clause {
            children: route_items,
            ..
        } = &children[1]
        {
            if let MirExtensionItem::Clause { slots: b_slots, .. } = &route_items[1] {
                assert_eq!(
                    b_slots.get("source"),
                    Some(&MirExtensionSlotValue::Variant {
                        variant: "body".into()
                    })
                );
            } else {
                panic!("expected bind clause");
            }
            if let MirExtensionItem::Clause {
                clause: r_kw,
                slots: r_slots,
                ..
            } = &route_items[2]
            {
                assert_eq!(r_kw, "respond");
                assert_eq!(
                    r_slots.get("status"),
                    Some(&MirExtensionSlotValue::Literal(json!(201)))
                );
            } else {
                panic!("expected respond clause");
            }
        } else {
            panic!("expected CreateClaim expose clause");
        }
    } else {
        panic!("expected group clause");
    }

    // 5. `errors ClaimError { NotFound => 404, Validation => 422 }`
    if let MirExtensionItem::Clause {
        clause,
        slots,
        entries,
        ..
    } = &ext.items[4]
    {
        assert_eq!(clause, "errors");
        let MirExtensionSlotValue::Symbol(sym) = slots.get("err").unwrap() else {
            panic!("expected Symbol for ClaimError");
        };
        assert_eq!(sym.symbol, "ClaimError");
        assert_eq!(sym.decl_kind, "Enum");
        assert_eq!(sym.variants, vec!["NotFound", "Validation"]);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].key,
            MirExtensionSlotValue::Literal(json!("NotFound"))
        );
        assert_eq!(entries[0].value, MirExtensionSlotValue::Literal(json!(404)));
        assert_eq!(
            entries[1].key,
            MirExtensionSlotValue::Literal(json!("Validation"))
        );
        assert_eq!(entries[1].value, MirExtensionSlotValue::Literal(json!(422)));
    } else {
        panic!("expected errors clause");
    }

    // Versioned `grapheme-ext/1` document helper
    let doc = ext_ir_document(&artifact.mir.extensions);
    assert_eq!(doc["$ir"], EXT_IR_VERSION);
    assert_eq!(doc["extensions"][0]["name"], "BillingApi");
}

#[test]
fn lowers_normative_mcp_tool_server_and_enforces_unique_constraint() {
    let ok_source = format!(
        r#"{BILLING_DOMAIN_GR}

mcp BillingTools on Billing {{
    description: "Billing domain tools"
    expose GetClaim as tool "get_claim"
    expose CreateClaim as tool "create_claim"
}}
"#
    );
    let artifact = compile_with_syntax(&ok_source, MCP_SYNTAX_GR).expect("mcp should compile");
    assert_eq!(artifact.mir.extensions.len(), 1);
    let ext = &artifact.mir.extensions[0];
    assert_eq!(ext.keyword, "mcp");
    assert_eq!(ext.items.len(), 3);

    // Duplicate (role, name) violates `unique (role, name)`
    let dup_source = format!(
        r#"{BILLING_DOMAIN_GR}

mcp BillingTools on Billing {{
    expose GetClaim as tool "same_name"
    expose CreateClaim as tool "same_name"
}}
"#
    );
    let err = compile_with_syntax(&dup_source, MCP_SYNTAX_GR)
        .expect_err("duplicate tool name must fail closed");
    assert!(
        err.to_string().contains("duplicate (role, name)"),
        "got: {err}"
    );
}

#[test]
fn fails_closed_on_unregistered_extension_keyword() {
    let source = format!(
        r#"{BILLING_DOMAIN_GR}

mcp BillingTools on Billing {{
    expose GetClaim as tool "get_claim"
}}
"#
    );
    let ast = parse(&source).expect("envelope parses generically");
    let err = compile_program(ast, CompileOptions::default())
        .expect_err("unregistered keyword must fail closed");
    assert!(
        err.to_string().contains("unknown declaration kind 'mcp'"),
        "got: {err}"
    );
}

#[test]
fn fails_closed_on_wrong_target_cross_store_op_bad_param_and_bad_prefixed_enum() {
    // 1. Cross-store op exposure rejected
    let cross_store = format!(
        r#"{BILLING_DOMAIN_GR}

state OtherStore {{
    x: Int = 0
}}

query OtherHealth() on OtherStore -> Bool {{
    return true
}}

api BillingApi on Billing {{
    expose OtherHealth as get "/other" {{
        access public
    }}
}}
"#
    );
    let err = compile_with_syntax(&cross_store, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("not enclosing target 'Billing'"),
        "got: {err}"
    );

    // 2. Invalid Param(op) rejected
    let bad_param = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose GetClaim as get "/{{id}}" {{
        bind nonexistent: path.id
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad_param, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("has no parameter 'nonexistent'"),
        "got: {err}"
    );

    // 3. PrefixedEnum typo (`pth.id` and `bdy`) caught declaratively
    let bad_prefix = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose GetClaim as get "/{{id}}" {{
        bind id: pth.id
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad_prefix, API_SYNTAX_GR).unwrap_err();
    assert!(err.to_string().contains("path.<Ident>"), "got: {err}");

    let bad_variant = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose CreateClaim as post "/" {{
        bind input: bdy
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad_variant, API_SYNTAX_GR).unwrap_err();
    assert!(err.to_string().contains("body"), "got: {err}");

    // 4. Out-of-range HTTP status caught declaratively
    let bad_status = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose CreateClaim as post "/" {{
        respond 999
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad_status, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("out of allowed range 100..=599"),
        "got: {err}"
    );

    // 5. `at_most_one respond` enforced
    let dup_respond = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose CreateClaim as post "/" {{
        respond 200
        respond 201
    }}
}}
"#
    );
    let err = compile_with_syntax(&dup_respond, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("may appear at most once"),
        "got: {err}"
    );
}

#[test]
fn fails_closed_on_invalid_variant_and_non_exhaustive_error_map() {
    let bad_variant = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    errors ClaimError {{
        NotFound   => 404
        NoSuchErr  => 422
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad_variant, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("has no variant 'NoSuchErr'"),
        "got: {err}"
    );

    let non_exhaustive = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    errors ClaimError {{
        NotFound => 404
    }}
}}
"#
    );
    let err = compile_with_syntax(&non_exhaustive, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("non-exhaustive mapping")
            && err.to_string().contains("Validation"),
        "got: {err}"
    );
}

#[test]
fn resolves_cross_file_imported_target_and_alias_and_rejects_import_clash() {
    let syntax_catalog = SyntaxCatalog::compile_source(API_SYNTAX_GR)
        .expect("api syntax compiles")
        .catalog;

    // Namespace-qualified target (`billing::Billing`) + aliased/qualified symbols
    let resolver = Arc::new(
        MemoryModuleResolver::new()
            .with_file("/billing.gr", BILLING_DOMAIN_GR)
            .with_file(
                "/other.gr",
                r#"
state Billing {
    other: Int = 0
}
"#,
            ),
    );

    let namespaced_src = r#"
import billing from "./billing.gr"

api BillingApi on billing::Billing at "/v1" {
    expose GetClaim as get "/{id}" {
        bind id: path.id
    }

    errors billing::ClaimError {
        NotFound   => 404
        Validation => 422
    }
}
"#;
    let ast = parse(namespaced_src).expect("parse namespaced api");
    let artifact = compile_program(
        ast,
        CompileOptions {
            syntax_catalog: syntax_catalog.clone(),
            source_path: Some("/api.gr".into()),
            module_resolver: Some(resolver.clone()),
            ..CompileOptions::default()
        },
    )
    .expect("cross-file namespaced api should compile");
    assert_eq!(artifact.mir.extensions.len(), 1);

    // Import clash on bare `Billing` fails closed; alias resolves it cleanly
    let clash_src = r#"
import { Billing } from "./billing.gr"
import { Billing } from "./other.gr"

api BillingApi on Billing {
    use RequestId
}
"#;
    let clash_ast = parse(clash_src).expect("parse clash");
    let clash_err = compile_program(
        clash_ast,
        CompileOptions {
            syntax_catalog: syntax_catalog.clone(),
            source_path: Some("/api.gr".into()),
            module_resolver: Some(resolver.clone()),
            ..CompileOptions::default()
        },
    )
    .expect_err("ambiguous bare import must fail closed");
    assert!(
        clash_err.to_string().contains("Billing")
            || clash_err.to_string().contains("conflict")
            || clash_err.to_string().contains("duplicate"),
        "got: {clash_err}"
    );

    let aliased_src = r#"
import { Billing as BillingStore, Health } from "./billing.gr"
import { Billing as OtherBilling } from "./other.gr"

api BillingApi on BillingStore {
    expose Health as get "/health" {
        access public
    }
}
"#;
    let aliased_ast = parse(aliased_src).expect("parse aliased");
    let aliased_artifact = compile_program(
        aliased_ast,
        CompileOptions {
            syntax_catalog,
            source_path: Some("/api.gr".into()),
            module_resolver: Some(resolver),
            ..CompileOptions::default()
        },
    )
    .expect("aliased cross-file import should compile");
    assert_eq!(aliased_artifact.mir.extensions.len(), 1);
}

#[test]
fn utf8_extension_body_does_not_panic_and_tracks_char_columns() {
    let source = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose Health as get "/health" {{
        access public
    }}
    // euro € emdash — arrow →
}}
"#
    );
    let artifact = compile_with_syntax(&source, API_SYNTAX_GR)
        .expect("UTF-8 comments in extension body should compile");
    assert_eq!(artifact.mir.extensions.len(), 1);

    let bad = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose Health as get "/he\qalth" {{
        access public
    }}
}}
"#
    );
    let err = compile_with_syntax(&bad, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("invalid string escape"),
        "got: {err}"
    );
}

#[test]
fn imported_module_extensions_are_linked_and_fail_closed() {
    let syntax_catalog = SyntaxCatalog::compile_source(API_SYNTAX_GR)
        .expect("api syntax compiles")
        .catalog;
    let resolver = Arc::new(
        MemoryModuleResolver::new()
            .with_file(
                "/billing.gr",
                format!(
                    r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    expose Health as get "/health" {{
        access public
    }}
}}
"#
                ),
            )
            .with_file(
                "/unknown.gr",
                r#"
mcp GhostTools {
    expose Nope as tool "nope"
}
"#,
            ),
    );

    let imported_src = r#"
import billing from "./billing.gr"

query Ping() -> Bool {
    return true
}
"#;
    let ast = parse(imported_src).expect("parse import");
    let artifact = compile_program(
        ast,
        CompileOptions {
            syntax_catalog: syntax_catalog.clone(),
            source_path: Some("/main.gr".into()),
            module_resolver: Some(resolver.clone()),
            ..CompileOptions::default()
        },
    )
    .expect("imported api extension should be linked");
    assert_eq!(artifact.mir.extensions.len(), 1);
    assert_eq!(artifact.mir.extensions[0].keyword, "api");

    let unknown_src = r#"
import unknown from "./unknown.gr"

query Ping() -> Bool {
    return true
}
"#;
    let unknown_ast = parse(unknown_src).expect("parse unknown import");
    let err = compile_program(
        unknown_ast,
        CompileOptions {
            syntax_catalog,
            source_path: Some("/main.gr".into()),
            module_resolver: Some(resolver),
            ..CompileOptions::default()
        },
    )
    .expect_err("imported unregistered syntax must fail closed");
    assert!(
        err.to_string().contains("unknown declaration kind 'mcp'")
            || err.to_string().contains("mcp"),
        "got: {err}"
    );
}

#[test]
fn error_declarations_expose_field_variants_for_exhaustive_maps() {
    let source = r#"
error ClaimError {
    NotFound: String,
    Validation: String,
}

struct Claim {
    id: String
}

state Billing {
    count: Int = 0
}

query GetClaim(id: String) on Billing -> Claim? {
    return None
}

api BillingApi on Billing {
    errors ClaimError {
        NotFound   => 404
        Validation => 422
    }
}
"#;
    let artifact = compile_with_syntax(source, API_SYNTAX_GR).expect("error variants map");
    let err_item = artifact.mir.extensions[0]
        .items
        .iter()
        .find(|item| matches!(item, MirExtensionItem::Clause { clause, .. } if clause == "errors"))
        .expect("errors clause");
    match err_item {
        MirExtensionItem::Clause { slots, entries, .. } => {
            match slots.get("err") {
                Some(MirExtensionSlotValue::Symbol(sym)) => {
                    assert_eq!(sym.variants, vec!["NotFound", "Validation"]);
                }
                other => panic!("expected error symbol, got {other:?}"),
            }
            assert_eq!(entries.len(), 2);
        }
        _ => unreachable!(),
    }

    let missing = r#"
error ClaimError {
    NotFound: String,
    Validation: String,
}

state Billing {
    count: Int = 0
}

api BillingApi on Billing {
    errors ClaimError {
        NotFound => 404
    }
}
"#;
    let err = compile_with_syntax(missing, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("non-exhaustive mapping")
            && err.to_string().contains("Validation"),
        "got: {err}"
    );
}

#[test]
fn optional_ident_slot_does_not_swallow_following_clause() {
    let syntax = r#"
syntax mcp on Store {
    clause expose <op: Query> <alias: Ident>?
}
"#;
    let source = r#"
state Billing { count: Int = 0 }
query GetClaim() on Billing -> Bool { return true }
query CreateClaim() on Billing -> Bool { return true }

mcp BillingTools on Billing {
    expose GetClaim
    expose CreateClaim
}
"#;
    let artifact = compile_with_syntax(source, syntax).expect("optional alias omitted");
    let items = &artifact.mir.extensions[0].items;
    assert_eq!(items.len(), 2);
    match &items[0] {
        MirExtensionItem::Clause { slots, .. } => {
            assert!(slots.contains_key("op"));
            assert!(!slots.contains_key("alias"), "alias must stay unbound");
        }
        other => panic!("expected clause, got {other:?}"),
    }

    let bad_alias = r#"
state Billing { count: Int = 0 }
query GetClaim() on Billing -> Bool { return true }

mcp BillingTools on Billing {
    expose GetClaim 12
}
"#;
    let err = compile_with_syntax(bad_alias, syntax).unwrap_err();
    assert!(
        err.to_string().contains("expected") || err.to_string().contains("unexpected"),
        "optional slot that begins must surface the error, got: {err}"
    );
}

#[test]
fn unbound_operations_do_not_use_input_type_as_target() {
    let syntax = r#"
syntax api {
    clause expose <op: any Query>
}
"#;
    let source = r#"
struct ClaimInput { id: String }
query Health(input: ClaimInput) -> Bool { return true }

api BillingApi {
    expose Health
}
"#;
    let artifact = compile_with_syntax(source, syntax).expect("unbound query");
    match &artifact.mir.extensions[0].items[0] {
        MirExtensionItem::Clause { slots, .. } => match slots.get("op") {
            Some(MirExtensionSlotValue::Operation(op)) => {
                assert_eq!(op.target, None);
            }
            other => panic!("expected operation, got {other:?}"),
        },
        other => panic!("expected clause, got {other:?}"),
    }
}

#[test]
fn call_arguments_reject_unknown_idents_duplicate_names_and_dollar_keys() {
    let unknown = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    use Cors(origins: mystery)
}}
"#
    );
    let err = compile_with_syntax(&unknown, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("unknown identifier 'mystery'"),
        "got: {err}"
    );

    let dup = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    use Cors(origins: ["a"], origins: ["b"])
}}
"#
    );
    let err = compile_with_syntax(&dup, API_SYNTAX_GR).unwrap_err();
    assert!(
        err.to_string().contains("duplicate named call argument"),
        "got: {err}"
    );

    let dollar = format!(
        r#"{BILLING_DOMAIN_GR}

api BillingApi on Billing {{
    use Cors($0: "x")
}}
"#
    );
    // `$0` is not an Ident in the extension lexer, so this may fail as unexpected
    // punctuation or as a named-arg collision if `$0` is tokenized as ident.
    let err = compile_with_syntax(&dollar, API_SYNTAX_GR).unwrap_err();
    assert!(
        !err.to_string().is_empty(),
        "named $0 must be rejected, got: {err}"
    );
}

#[test]
fn optional_target_can_omit_on_and_resolve_operations() {
    let syntax = r#"
syntax api on Store? {
    clause expose <op: Query>
}
"#;
    let source = r#"
state Billing { count: Int = 0 }
query Health() on Billing -> Bool { return true }

api BillingApi {
    expose Health
}
"#;
    let artifact = compile_with_syntax(source, syntax).expect("optional target omitted");
    assert_eq!(artifact.mir.extensions.len(), 1);
    assert!(artifact.mir.extensions[0].target.is_none());
}
