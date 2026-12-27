use grapheme_compiler::{compile_program, parse, CompileOptions, SlotType, SyntaxCatalog};

const ISA_SYNTAX_GR: &str = include_str!("../../../capabilities/isa/syntax.gr");
const X86_64_GR: &str = include_str!("../../../capabilities/isa/targets/x86_64.gr");
const AARCH64_GR: &str = include_str!("../../../capabilities/isa/targets/aarch64.gr");

#[test]
fn isa_syntax_gr_loads_and_passes_precheck() {
    let output = SyntaxCatalog::compile_source(ISA_SYNTAX_GR)
        .unwrap_or_else(|err| panic!("isa syntax.gr should compile and precheck cleanly: {err}"));
    assert!(
        output.warnings.is_empty(),
        "isa syntax.gr should precheck with no warnings, got {:?}",
        output.warnings
    );

    let isa = output.catalog.syntax("isa").expect("isa syntax present");
    assert!(isa.target.is_none(), "isa is a standalone declaration");
    assert_eq!(isa.verify.as_deref(), Some("check_isa"));

    let props: Vec<&str> = isa.body.props.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(props, vec!["arch", "endian", "word_bits"]);
    assert_eq!(isa.body.props[0].ty, SlotType::Ident);
    assert!(matches!(
        &isa.body.props[2].ty,
        SlotType::IntRange { min: 8, max: 64 }
    ));

    let clauses: Vec<&str> = isa
        .body
        .clauses
        .iter()
        .map(|c| c.keyword.as_str())
        .collect();
    assert_eq!(clauses, vec!["regs", "inst", "abi"]);

    let regs = output
        .catalog
        .block("RegClass")
        .expect("RegClass block present");
    assert!(regs.map.is_some(), "RegClass is a register map");

    let inst = output.catalog.block("Inst").expect("Inst block present");
    assert!(inst.props.iter().any(|p| p.name == "opcode"));
    assert!(inst.props.iter().any(|p| p.name == "encoding"));
    assert!(inst.clauses.iter().any(|c| c.keyword == "form"));
    assert!(inst.clauses.iter().any(|c| c.keyword == "operand"));

    let form = output
        .catalog
        .block("InstForm")
        .expect("InstForm block present");
    assert!(form.props.iter().any(|p| p.name == "opcode"));
    assert!(form.props.iter().any(|p| p.name == "encoding"));

    let abi = output.catalog.block("Abi").expect("Abi block present");
    assert!(abi.clauses.iter().any(|c| c.keyword == "convention"));
    assert!(abi.clauses.iter().any(|c| c.keyword == "role"));
}

#[test]
fn x86_64_target_lowers_to_grapheme_ext_ir() {
    let syntax_catalog = SyntaxCatalog::compile_source(ISA_SYNTAX_GR)
        .expect("isa syntax.gr")
        .catalog;
    let ast = parse(X86_64_GR).expect("parse x86_64 target");
    let artifact = compile_program(
        ast,
        CompileOptions {
            syntax_catalog,
            ..CompileOptions::default()
        },
    )
    .expect("x86_64 isa target should lower");

    assert_eq!(artifact.mir.extensions.len(), 1);
    let ext = &artifact.mir.extensions[0];
    assert_eq!(ext.schema, "grapheme-ext/1");
    assert_eq!(ext.keyword, "isa");
    assert_eq!(ext.name, "x86_64");
    assert_eq!(ext.verify.as_deref(), Some("check_isa"));
    assert!(ext.items.len() >= 12);

    let doc = grapheme_artifact::ext_ir_document(&artifact.mir.extensions);
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["name"], "x86_64");
}

#[test]
fn aarch64_target_lowers_to_grapheme_ext_ir() {
    let syntax_catalog = SyntaxCatalog::compile_source(ISA_SYNTAX_GR)
        .expect("isa syntax.gr")
        .catalog;
    let ast = parse(AARCH64_GR).expect("parse aarch64 target");
    let artifact = compile_program(
        ast,
        CompileOptions {
            syntax_catalog,
            ..CompileOptions::default()
        },
    )
    .expect("aarch64 isa target should lower");

    assert_eq!(artifact.mir.extensions.len(), 1);
    let ext = &artifact.mir.extensions[0];
    assert_eq!(ext.schema, "grapheme-ext/1");
    assert_eq!(ext.keyword, "isa");
    assert_eq!(ext.name, "aarch64");
    assert_eq!(ext.verify.as_deref(), Some("check_isa"));
    assert!(ext.items.len() >= 12);

    let doc = grapheme_artifact::ext_ir_document(&artifact.mir.extensions);
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["name"], "aarch64");
}

#[test]
fn isa_schema_rejects_duplicate_mnemonic_and_missing_required_props() {
    let syntax_catalog = SyntaxCatalog::compile_source(ISA_SYNTAX_GR)
        .expect("isa syntax.gr")
        .catalog;

    let missing_arch = r#"
query Marker() -> String { return "x" }
isa broken {
    endian: little
    word_bits: 64
}
"#;
    let err = compile_program(
        parse(missing_arch).expect("parse"),
        CompileOptions {
            syntax_catalog: syntax_catalog.clone(),
            ..CompileOptions::default()
        },
    )
    .expect_err("missing arch must fail");
    assert!(
        err.to_string().contains("arch"),
        "expected missing arch diagnostic, got {err}"
    );

    let dup_inst = r#"
query Marker() -> String { return "x" }
isa broken {
    arch: x86_64
    endian: little
    word_bits: 64
    inst nop {
        opcode: 144
        encoding: "90"
    }
    inst nop {
        opcode: 144
        encoding: "90"
    }
}
"#;
    let err = compile_program(
        parse(dup_inst).expect("parse"),
        CompileOptions {
            syntax_catalog,
            ..CompileOptions::default()
        },
    )
    .expect_err("duplicate mnemonic must fail");
    assert!(
        err.to_string().contains("duplicate") && err.to_string().contains("mnemonic"),
        "expected unique mnemonic diagnostic, got {err}"
    );
}
