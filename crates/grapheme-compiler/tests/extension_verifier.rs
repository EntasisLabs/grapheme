use std::sync::{Arc, Mutex};

use grapheme_compiler::{
    BuiltinApiVerifier, CompileOptions, EXT_VERIFY_VERSION, ExtensionVerifier,
    ExtensionVerifyDiagnostic, ExtensionVerifyInput, ExtensionVerifyOutput,
    ExtensionVerifySeverity, ExtensionVerifySpan, SyntaxCatalog, compile_program, parse,
};

const API_SYNTAX_GR: &str = include_str!("../../../capabilities/api/syntax.gr");

const VALID_BILLING_API: &str = r#"
enum ClaimError {
    NotFound,
    Validation,
}

struct ClaimInput {
    patient: String
    amount: Int
}

state Billing {
    count: Int = 0
}

query Health() on Billing -> String {
    return "ok"
}

query GetClaim(id: String, region: String) on Billing -> String {
    return id
}

mutation CreateClaim(input: ClaimInput) on Billing -> Int {
    return input.amount
}

api BillingApi on Billing at "/v1" {
    use RequestId
    use Cors(origins: ["https://app.example.com"])

    expose Health as get "/health" {
        access public
    }

    group "/claims" {
        expose GetClaim as get "/{id}" {
            require Auth("billing:read")
            bind id: path.id
            bind region: query.region
        }

        expose CreateClaim as post "/" {
            require Auth("billing:write")
            bind input: body
            respond 201
        }
    }

    errors ClaimError {
        NotFound => 404
        Validation => 422
    }
}
"#;

fn compile_with_api_verifier(
    source: &str,
) -> Result<grapheme_compiler::CompilationArtifact, grapheme_compiler::CompilerError> {
    let syntax_catalog = SyntaxCatalog::compile_source(API_SYNTAX_GR)?.catalog;
    let ast = parse(source)?;
    compile_program(
        ast,
        CompileOptions {
            syntax_catalog,
            extension_verifier: Some(Arc::new(BuiltinApiVerifier)),
            ..CompileOptions::default()
        },
    )
}

#[test]
fn check_api_accepts_normative_billing_api_with_zero_errors() {
    let artifact = compile_with_api_verifier(VALID_BILLING_API)
        .expect("normative BillingApi should pass check_api");
    assert_eq!(artifact.mir.extensions.len(), 1);
    assert_eq!(artifact.mir.extensions[0].name, "BillingApi");
}

#[test]
fn check_api_rejects_duplicate_and_shadowed_routes() {
    // API001: exact duplicate route across nested groups
    let dup = r#"
state Billing { count: Int = 0 }
query Health() on Billing -> String { return "ok" }
query Health2() on Billing -> String { return "ok" }

api BillingApi on Billing at "/v1" {
    expose Health as get "/health" { access public }
    group "/health" {
        expose Health2 as get "/" { access public }
    }
}
"#;
    let err = compile_with_api_verifier(dup).expect_err("duplicate route must fail");
    assert!(err.to_string().contains("API001"), "{err}");

    // API002: shadowed dynamic segments (`/{id}` vs `/{claim_id}`)
    let shadowed = r#"
state Billing { count: Int = 0 }
query GetA(id: String) on Billing -> String { return id }
query GetB(claim_id: String) on Billing -> String { return claim_id }

api BillingApi on Billing at "/v1" {
    expose GetA as get "/claims/{id}" {
        access public
        bind id: path.id
    }
    expose GetB as get "/claims/{claim_id}" {
        access public
        bind claim_id: path.claim_id
    }
}
"#;
    let err = compile_with_api_verifier(shadowed).expect_err("shadowed dynamic route must fail");
    assert!(err.to_string().contains("API002"), "{err}");
}

#[test]
fn check_api_rejects_bad_path_binding_missing_required_param_and_duplicate_bind() {
    // API003: bind path.missing when route only has /{id}
    let bad_path = VALID_BILLING_API.replace("bind id: path.id", "bind id: path.missing");
    let err = compile_with_api_verifier(&bad_path).expect_err("bad path segment must fail");
    assert!(err.to_string().contains("API003"), "{err}");

    // API004: missing required param `region`
    let missing_param = VALID_BILLING_API.replace("bind region: query.region", "");
    let err =
        compile_with_api_verifier(&missing_param).expect_err("unbound required param must fail");
    assert!(err.to_string().contains("API004"), "{err}");
    assert!(err.to_string().contains("region"), "{err}");

    // API005: duplicate bind for `id`
    let dup_bind = VALID_BILLING_API.replace(
        "bind id: path.id",
        "bind id: path.id\n            bind id: query.id",
    );
    let err = compile_with_api_verifier(&dup_bind).expect_err("duplicate bind must fail");
    assert!(err.to_string().contains("API005"), "{err}");
}

#[test]
fn check_api_validates_middleware_guards_and_fail_closed_auth() {
    // API006: unknown middleware
    let bad_mw = VALID_BILLING_API.replace("use RequestId", "use UnknownMw");
    let err = compile_with_api_verifier(&bad_mw).expect_err("unknown middleware must fail");
    assert!(err.to_string().contains("API006"), "{err}");

    // API006: invalid Cors origins type
    let bad_cors = VALID_BILLING_API.replace(
        "use Cors(origins: [\"https://app.example.com\"])",
        "use Cors(origins: \"not-a-list\")",
    );
    let err = compile_with_api_verifier(&bad_cors).expect_err("bad Cors arg must fail");
    assert!(err.to_string().contains("API006"), "{err}");

    // API007: unknown guard
    let bad_guard = VALID_BILLING_API.replace(
        "require Auth(\"billing:read\")",
        "require MagicGuard(\"x\")",
    );
    let err = compile_with_api_verifier(&bad_guard).expect_err("unknown guard must fail");
    assert!(err.to_string().contains("API007"), "{err}");

    // API008: missing both `access` and `require` (fail-closed auth)
    let no_auth = VALID_BILLING_API.replace("access public", "");
    let err = compile_with_api_verifier(&no_auth).expect_err("missing auth policy must fail");
    assert!(err.to_string().contains("API008"), "{err}");
}

#[test]
fn check_api_warns_on_unmapped_throws_error_and_passes_target_reflection() {
    let source = r#"
error UnmappedErr {
    detail: String
}

state Billing {
    count: Int = 0
}

query Failing() on Billing -> String throws UnmappedErr {
    return "ok"
}

api BillingApi on Billing at "/v1" {
    expose Failing as get "/fail" {
        access public
    }
}
"#;
    let artifact = compile_with_api_verifier(source).expect("warning should not fail build");
    assert!(
        artifact
            .lint_warnings
            .iter()
            .any(|w| w.code == "APIW01" && w.message.contains("UnmappedErr")),
        "expected APIW01 warning for unmapped UnmappedErr, got {:?}",
        artifact.lint_warnings
    );

    // Verify `grapheme-ext-verify/1` input carries TargetReflection and propagates custom spans.
    #[derive(Debug)]
    struct CapturingVerifier(Mutex<Option<ExtensionVerifyInput>>);

    impl ExtensionVerifier for CapturingVerifier {
        fn verify(
            &self,
            _fn_name: &str,
            input: &ExtensionVerifyInput,
        ) -> Result<ExtensionVerifyOutput, String> {
            *self.0.lock().unwrap() = Some(input.clone());
            Ok(ExtensionVerifyOutput {
                diagnostics: vec![ExtensionVerifyDiagnostic {
                    severity: ExtensionVerifySeverity::Warning,
                    code: Some("CUSTW01".to_string()),
                    message: "custom verifier ran".to_string(),
                    span: Some(ExtensionVerifySpan {
                        line: 14,
                        column: 1,
                        end_line: None,
                        end_column: None,
                    }),
                    hint: None,
                }],
            })
        }
    }

    let verifier = Arc::new(CapturingVerifier(Mutex::new(None)));
    let syntax_catalog = SyntaxCatalog::compile_source(API_SYNTAX_GR)
        .unwrap()
        .catalog;
    let ast = parse(source).unwrap();
    let compiled = compile_program(
        ast,
        CompileOptions {
            syntax_catalog,
            extension_verifier: Some(verifier.clone()),
            ..CompileOptions::default()
        },
    )
    .expect("compile with capturing verifier");

    assert!(
        compiled.lint_warnings.iter().any(|w| w.code == "CUSTW01"),
        "expected CUSTW01 warning"
    );
    let captured = verifier.0.lock().unwrap().clone().expect("captured input");
    assert_eq!(captured.schema, EXT_VERIFY_VERSION);
    assert_eq!(captured.verifier, "check_api");
    let target = captured.target.expect("target reflection");
    assert_eq!(target.name, "Billing");
    assert_eq!(target.kind, "Store");
    assert!(target.fields.iter().any(|f| f.name == "count"));
    assert!(target.operations.iter().any(|op| op.symbol == "Failing"));
    assert!(target.errors.iter().any(|e| e.name == "UnmappedErr"));
    let unmapped = target
        .errors
        .iter()
        .find(|e| e.name == "UnmappedErr")
        .expect("UnmappedErr reflection");
    assert_eq!(unmapped.variants, vec!["detail".to_string()]);
}

#[test]
fn check_api_rejects_invalid_auth_siblings_and_malformed_route_paths() {
    let sibling = VALID_BILLING_API.replace(
        "require Auth(\"billing:read\")",
        "require Auth(\"billing:read\", scope: 1)",
    );
    let err = compile_with_api_verifier(&sibling).expect_err("invalid Auth sibling must fail");
    assert!(err.to_string().contains("API007"), "{err}");

    let dup_param = r#"
state Billing { count: Int = 0 }
query GetPair(id: String) on Billing -> String { return id }

api BillingApi on Billing at "/v1" {
    expose GetPair as get "/{id}/{id}" {
        access public
        bind id: path.id
    }
}
"#;
    let err = compile_with_api_verifier(dup_param).expect_err("duplicate path param must fail");
    assert!(err.to_string().contains("API003"), "{err}");

    let malformed = r#"
state Billing { count: Int = 0 }
query GetClaim(id: String) on Billing -> String { return id }

api BillingApi on Billing at "/v1" {
    expose GetClaim as get "/claims/{id" {
        access public
        bind id: path.id
    }
}
"#;
    let err = compile_with_api_verifier(malformed).expect_err("malformed braces must fail");
    assert!(err.to_string().contains("API003"), "{err}");

    let numeric = r#"
state Billing { count: Int = 0 }
query GetClaim(id: String) on Billing -> String { return id }

api BillingApi on Billing at "/v1" {
    expose GetClaim as get "/claims/{123}" {
        access public
        bind id: path.id
    }
}
"#;
    let err = compile_with_api_verifier(numeric).expect_err("numeric param name must fail");
    assert!(err.to_string().contains("API003"), "{err}");

    let conflict = r#"
state Billing { count: Int = 0 }
query Health() on Billing -> String { return "ok" }

api BillingApi on Billing at "/v1" {
    expose Health as get "/health" {
        access public
        require Auth("billing:read")
    }
}
"#;
    let err =
        compile_with_api_verifier(conflict).expect_err("access public + require Auth must fail");
    assert!(err.to_string().contains("API008"), "{err}");
}
