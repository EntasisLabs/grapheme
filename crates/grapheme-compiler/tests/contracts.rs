use grapheme_compiler::{
    layout::{LayoutEngine, TargetAbi},
    parser,
    pipeline::{CompileOptions, compile_program},
    proofs,
};

fn compile_ok(src: &str) -> grapheme_compiler::pipeline::CompilationArtifact {
    let ast = parser::parse(src).unwrap_or_else(|e| panic!("parse failed:\n{e}\n---\n{src}"));
    compile_program(ast, CompileOptions::default())
        .unwrap_or_else(|e| panic!("compile failed:\n{e}\n---\n{src}"))
}

fn compile_err(src: &str) -> String {
    let ast = match parser::parse(src) {
        Ok(a) => a,
        Err(e) => return e.to_string(),
    };
    compile_program(ast, CompileOptions::default())
        .expect_err("expected compilation to fail")
        .to_string()
}

#[test]
fn canonical_rfc0011_contracts_sign_derive_proofs_and_generic_receiver() {
    let src = r#"
contract Display {
    query Format() on ref Self -> String
}

contract Debug: Display {
    query Inspect() on ref Self -> String {
        return self.Format()
    }
}

contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

@sign(Debug, Display { field: "pos" })
struct Parser {
    source: String
    pos: Int
}

sign Cursor for Parser {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let ch = self.source.char_at(self.pos)
        self.pos += 1
        return ch
    }
}

query Read<T: Cursor>() on ref T -> Char? {
    return self.Peek()
}

query RunDemo() -> String {
    let mut p = Parser { source: "abc", pos: 0 }
    let _c0 = p.Read()
    let _c1 = p.Advance()
    let _c2 = p.Peek()
    let f = p.Format()
    let d = p.Inspect()
    return f + ":" + d
}
"#;
    let artifact = compile_ok(src);

    // Monomorphized `Read__Parser` and lowered signed methods should exist in HIR & MIR.
    assert!(
        artifact.hir.executable_defs.iter().any(|e| e.name == "Read__Parser"),
        "expected Read__Parser in HIR"
    );
    assert!(
        artifact
            .hir
            .executable_defs
            .iter()
            .any(|e| e.name == "Parser__Cursor__Peek"),
        "expected Parser__Cursor__Peek in HIR"
    );
    assert!(
        artifact
            .hir
            .executable_defs
            .iter()
            .any(|e| e.name == "Parser__Cursor__Advance"),
        "expected Parser__Cursor__Advance in HIR"
    );

    // Synthesized contract proofs must all prove cleanly via `proofs::verify_program`.
    let report = proofs::verify_program(&artifact, None);
    assert!(report.passed, "expected contract proofs to pass: {report:?}");
    assert!(
        report.total_proofs >= 2,
        "expected synthesized contract proofs for Peek and Advance, got {}",
        report.total_proofs
    );
}

#[test]
fn inherent_on_blocks_multi_sign_generic_contracts_and_disambiguation() {
    let src = r##"
contract Display {
    query Format() on ref Self -> String
}

contract Debug: Display {
    query Inspect() on ref Self -> String {
        return self.Format()
    }
}

contract Clone {
    query Clone() on ref Self -> Self
}

contract Into<U> {
    query Convert() on Self -> U
}

contract Alpha {
    query Tag() on ref Self -> String
}

contract Beta {
    query Tag() on ref Self -> String
}

struct Token {
    text: String
    line: Int
}

on Token {
    query New(text: String, line: Int) -> Self {
        return Token { text: move text, line: line }
    }

    query IsFirstLine() on ref Self -> Bool {
        return self.line == 1
    }
}

on Token sign Debug, Clone, Display {
    query Format() on ref Self -> String {
        return self.text + "@" + self.line.to_string()
    }

    query Clone() on ref Self -> Self {
        return Token { text: self.text, line: self.line }
    }
}

sign Into<String> for Token {
    query Convert() on Self -> String {
        return self.text
    }
}

sign Alpha for Token {
    query Tag() on ref Self -> String {
        return "alpha:" + self.text
    }
}

sign Beta for Token {
    query Tag() on ref Self -> String {
        return "beta:" + self.text
    }
}

struct Spanned<T> {
    value: T
    offset: Int
}

on<T> Spanned<T> {
    query Offset() on ref Self -> Int {
        return self.offset
    }
}

on<T: Display> Spanned<T> sign Display, Debug {
    query Format() on ref Self -> String {
        return self.value.Format() + "#" + self.offset.to_string()
    }
}

query ShowDebug<T: Debug>(val: ref T) -> String {
    // Transitive supercontract bound: T: Debug implies T: Display!
    return val.Format() + "|" + val.Inspect()
}

query Exercise() -> String {
    let tok = Token::New("let", 1)
    let _first = tok.IsFirstLine()
    let copy = tok.Clone()
    let s = Spanned { value: copy, offset: 4 }
    let _off = s.Offset()
    let a = Alpha::Tag(ref tok)
    let b = Beta::Tag(ref tok)
    let shown = ShowDebug(val: ref s)
    let raw = tok.Convert()
    return a + "/" + b + "/" + shown + "/" + raw
}
"##;
    let artifact = compile_ok(src);
    assert!(
        artifact
            .hir
            .executable_defs
            .iter()
            .any(|e| e.name == "Spanned__Token__Display__Format")
    );
    assert!(
        artifact
            .hir
            .executable_defs
            .iter()
            .any(|e| e.name == "Token__New")
    );
}

#[test]
fn contract_coherence_supercontract_signature_and_bound_diagnostics() {
    // 1. Supercontract cycle
    let err = compile_err(
        r#"
contract A: B { query Fa() on ref Self -> Int }
contract B: A { query Fb() on ref Self -> Int }
"#,
    );
    assert!(err.contains("contract_cycle"), "got: {err}");

    // 2. Missing supercontract
    let err = compile_err(
        r#"
contract Display { query Format() on ref Self -> String }
contract Debug: Display {
    query Inspect() on ref Self -> String { return self.Format() }
}
struct Foo { x: Int }
sign Debug for Foo {}
"#,
    );
    assert!(err.contains("missing_supercontract"), "got: {err}");

    // 3. Duplicate contract sign
    let err = compile_err(
        r#"
contract Display { query Format() on ref Self -> String }
struct Foo { x: Int }
sign Display for Foo {
    query Format() on ref Self -> String { return "a" }
}
sign Display for Foo {
    query Format() on ref Self -> String { return "b" }
}
"#,
    );
    assert!(err.contains("duplicate_contract_sign"), "got: {err}");

    // 4. Missing required contract method
    let err = compile_err(
        r#"
contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?
}
struct P { s: String }
sign Cursor for P {
    query Peek() on ref Self -> Char? { return self.s.char_at(0) }
}
"#,
    );
    assert!(err.contains("missing_contract_method"), "got: {err}");

    // 5. Unknown method inside `on T sign ...` (catches typos)
    let err = compile_err(
        r#"
contract Display { query Format() on ref Self -> String }
struct P { x: Int }
on P sign Display {
    query Formatt() on ref Self -> String { return "oops" }
}
"#,
    );
    assert!(err.contains("unknown_contract_method"), "got: {err}");

    // 6. Ambiguous multi-sign method name collision
    let err = compile_err(
        r#"
contract A { query Tag() on ref Self -> String }
contract B { query Tag() on ref Self -> String }
struct P { x: Int }
on P sign A, B {
    query Tag() on ref Self -> String { return "x" }
}
"#,
    );
    assert!(err.contains("ambiguous_multi_sign_method"), "got: {err}");

    // 7. Ambiguous method call across two signed contracts
    let err = compile_err(
        r#"
contract A { query Tag() on ref Self -> String }
contract B { query Tag() on ref Self -> String }
struct P { x: Int }
sign A for P { query Tag() on ref Self -> String { return "a" } }
sign B for P { query Tag() on ref Self -> String { return "b" } }
query Run(p: ref P) -> String {
    return p.Tag()
}
"#,
    );
    assert!(err.contains("ambiguous_method_call"), "got: {err}");

    // 8. Signature mismatch (mut vs ref receiver)
    let err = compile_err(
        r#"
contract Cursor {
    query Peek() on ref Self -> Char?
}
struct P { s: String }
sign Cursor for P {
    query Peek() on mut Self -> Char? { return self.s.char_at(0) }
}
"#,
    );
    assert!(err.contains("contract_signature_mismatch"), "got: {err}");

    // 9. Missing contract bound at generic definition site
    let err = compile_err(
        r#"
contract Cursor { query Peek() on ref Self -> Char? }
query BadRead<T>() on ref T -> Char? {
    return self.Peek()
}
"#,
    );
    assert!(err.contains("missing_type_bound"), "got: {err}");

    // 10. Unsatisfied contract bound at instantiation site
    let err = compile_err(
        r#"
contract Cursor { query Peek() on ref Self -> Char? }
struct Plain { x: Int }
query Read<T: Cursor>() on ref T -> Char? { return self.Peek() }
query Bad() -> Char? {
    let p = Plain { x: 1 }
    return p.Read()
}
"#,
    );
    assert!(err.contains("unsatisfied_type_bound"), "got: {err}");

    // 11. Structural @sign(Key) rejects non-keyable Float field
    let err = compile_err(
        r#"
@sign(Key)
struct BadKey {
    weight: Float
}
query Run() -> Int { return 0 }
"#,
    );
    assert!(err.contains("unsatisfied_type_bound"), "got: {err}");

    // 12. Calling mutating method on read-only borrow rejected
    let err = compile_err(
        r#"
contract Cursor {
    query Advance() on mut Self -> Char?
}
struct P { s: String, pos: Int }
sign Cursor for P {
    query Advance() on mut Self -> Char? {
        let ch = self.s.char_at(self.pos)
        self.pos += 1
        return ch
    }
}
query BadStep(p: ref P) -> Char? {
    return p.Advance()
}
"#,
    );
    assert!(err.contains("immutable_receiver"), "got: {err}");
}

#[test]
fn contract_proof_obligations_enforced_at_compile_time() {
    // Violates `forbids net, fs` inside a signed Cursor method
    let err = compile_err(
        r#"
contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

struct BadParser {
    source: String
    pos: Int
}

sign Cursor for BadParser {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let _x = fs.read(path: "/etc/hosts")
        self.pos += 1
        return self.source.char_at(self.pos)
    }
}

query Main() -> Char? {
    let mut p = BadParser { source: "hi", pos: 0 }
    return p.Advance()
}
"#,
    );
    assert!(
        err.contains("contract_proof_violation"),
        "expected contract_proof_violation for forbids fs, got: {err}"
    );

    // Violates `pure Peek` via impure capability call
    let err = compile_err(
        r#"
contract Cursor {
    query Peek() on ref Self -> Char?

    proof {
        pure Peek
    }
}

struct ImpureParser {
    source: String
}

sign Cursor for ImpureParser {
    query Peek() on ref Self -> Char? {
        let _r = http.get(url: "https://example.com")
        return self.source.char_at(0)
    }
}

query Main() -> Char? {
    let p = ImpureParser { source: "hi" }
    return p.Peek()
}
"#,
    );
    assert!(
        err.contains("contract_proof_violation"),
        "expected contract_proof_violation for pure Peek, got: {err}"
    );
}

#[test]
fn ownership_return_provenance_and_native_layout_with_contracts() {
    // Valid return provenance `-> ref String? on self` through inherent method
    let ok_src = r#"
@sign(Display, Debug, Clone)
struct SourceBuf {
    text: String
    pos: Int
}

on SourceBuf {
    query SliceRef(start: Int, end: Int) on ref Self -> ref String? on self {
        return self.text.slice_ref(start, end)
    }
}

query Main() -> String {
    let buf = SourceBuf { text: "hello world", pos: 0 }
    let view = buf.SliceRef(0, 5)
    return buf.Format() + ":" + buf.Inspect()
}
"#;
    let artifact = compile_ok(ok_src);
    let lay64 = LayoutEngine::new(&artifact.hir, TargetAbi::Native64)
        .layout_all()
        .expect("Native64 layout");
    let lay32 = LayoutEngine::new(&artifact.hir, TargetAbi::Wasm32)
        .layout_all()
        .expect("Wasm32 layout");
    assert!(lay64.structs["SourceBuf"].size >= 16);
    assert!(lay32.structs["SourceBuf"].size >= 12);

    // Mutating `buf` while `view` borrows from `buf` via `on self` must be rejected by RFC-0009!
    let bad_src = r#"
struct SourceBuf {
    text: String
    pos: Int
}

on SourceBuf {
    query SliceRef(start: Int, end: Int) on ref Self -> ref String? on self {
        return self.text.slice_ref(start, end)
    }

    query Bump() on mut Self -> Int {
        self.pos += 1
        return self.pos
    }
}

query Bad() -> Int {
    let mut buf = SourceBuf { text: "hello", pos: 0 }
    let view = buf.SliceRef(0, 3)
    let n = buf.Bump()
    let _v = view
    return n
}
"#;
    let err = compile_err(bad_src);
    assert!(
        err.contains("aliasing_mut"),
        "expected RFC-0009 aliasing_mut error, got: {err}"
    );
}

#[test]
fn named_arg_method_calls_on_self_and_locals_dispatch_cleanly() {
    let src = r#"
contract Accumulator {
    query Add(delta: Int, scale: Int) on mut Self -> Int
}

struct Counter {
    total: Int
}

sign Accumulator for Counter {
    query Add(delta: Int, scale: Int) on mut Self -> Int {
        self.total += delta * scale
        return self.total
    }
}

on Counter {
    query AddTwice(step: Int) on mut Self -> Int {
        self.Add(delta: step, scale: 1)
        return self.Add(delta: step, scale: 2)
    }
}

query Apply<T: Accumulator>(d: Int) on mut T -> Int {
    return self.Add(delta: d, scale: 3)
}

query Demo() -> Int {
    let mut c = Counter { total: 0 }
    let _a = c.AddTwice(step: 2)
    return c.Apply(d: 4)
}
"#;
    compile_ok(src);
}

#[test]
fn two_phase_mut_method_call_with_ref_self_argument_verifies_mir() {
    let src = r#"
struct Buf {
    text: String
    log: [String]
}

on Buf {
    query Peek() on ref Self -> String {
        return self.text
    }

    query Record(msg: String) on mut Self -> Int {
        self.log = self.log.push(msg)
        return self.log.len()
    }

    query Step() on mut Self -> Int {
        return self.Record(msg: "saw:" + self.Peek())
    }
}
"#;
    let artifact = compile_ok(src);
    for func in &artifact.mir.functions {
        grapheme_compiler::mir_verify::verify_function(func)
            .unwrap_or_else(|e| panic!("MIR verification failed for '{}': {e}", func.name));
    }
}
