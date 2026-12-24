//! RFC-0014 compiler tests: controllable sized primitives (`u8`..`usize`, `i8`..`isize`, `f32`, `f64`),
//! hex/binary/suffixed literals, compile-time range checking, bitwise & shift operators,
//! explicit `as` casts, overflow-control methods, and exact `LayoutEngine` sizes/alignments.

use grapheme_compiler::{
    compile,
    layout::{LayoutEngine, TargetAbi},
};

fn compile_ok(src: &str) -> grapheme_compiler::CompilationArtifact {
    compile(src).unwrap_or_else(|e| panic!("expected compile success, got error: {e}"))
}

fn compile_err(src: &str) -> String {
    match compile(src) {
        Ok(_) => panic!("expected compile failure, but compilation succeeded"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn sized_primitives_layout_sizes_and_alignments_native64_and_wasm32() {
    let src = r#"
struct PacketHeader {
    magic: u8,
    flags: u16,
    seq: u32,
    timestamp: u64,
    offset: usize,
    delta_i8: i8,
    delta_i16: i16,
    delta_i32: i32,
    delta_i64: i64,
    signed_off: isize,
    ratio: f32,
    precise: f64,
}

struct CompactRgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

query Dummy() -> u8 {
    return 0
}
"#;
    let artifact = compile_ok(src);

    // 4 x u8 struct = 4 bytes, align 1 on both ABIs!
    let native_engine = LayoutEngine::new(&artifact.hir, TargetAbi::Native64);
    let wasm_engine = LayoutEngine::new(&artifact.hir, TargetAbi::Wasm32);

    let rgba_n64 = native_engine.layout_named("CompactRgba").unwrap();
    assert_eq!(rgba_n64.size, 4);
    assert_eq!(rgba_n64.align, 1);
    assert!(!rgba_n64.needs_drop);

    let rgba_w32 = wasm_engine.layout_named("CompactRgba").unwrap();
    assert_eq!(rgba_w32.size, 4);
    assert_eq!(rgba_w32.align, 1);

    let hdr_n64 = native_engine.layout_named("PacketHeader").unwrap();
    let hdr_w32 = wasm_engine.layout_named("PacketHeader").unwrap();
    assert_eq!(hdr_n64.align, 8);
    assert_eq!(hdr_w32.align, 8);
    // usize + isize shrink from 8B each on Native64 to 4B each on Wasm32!
    assert!(
        hdr_w32.size < hdr_n64.size,
        "expected Wasm32 layout ({}) to be smaller than Native64 ({})",
        hdr_w32.size,
        hdr_n64.size
    );
}

#[test]
fn hex_binary_underscore_and_suffixed_literals_compile() {
    let src = r#"
query Literals() -> u64 {
    let a: u8 = 0xFF
    let b: u8 = 0b1010_0101u8
    let c: u16 = 65_535u16
    let d: u32 = 0xDEAD_BEEFu32
    let e: i8 = -128i8
    let f: i16 = -32_768i16
    let g: i32 = -2_147_483_648i32
    let h: i64 = 1_000_000i64
    let p: usize = 4096usize
    let q: isize = -4096isize
    let flt: f32 = 1.5f32
    let dbl: f64 = 2.25f64
    let s: String = a.to_string() + b.to_string() + flt.to_string() + dbl.to_string()
    let total: u64 = (a as u64) + (c as u64) + (d as u64) + (e as i64 as u64)
        + (f as i64 as u64) + (g as i64 as u64) + (h as u64) + (p as u64) + (q as i64 as u64)
        + (s.len() as u64)
    return total
}
"#;
    compile_ok(src);
}

#[test]
fn int_and_i64_and_float_and_f64_are_canonical_aliases() {
    let src = r#"
query AliasCompat(x: Int, y: i64, a: Float, b: f64) -> f64 {
    let sum_i: i64 = x + y
    let back_i: Int = sum_i
    let sum_f: f64 = a + b
    let back_f: Float = sum_f
    return back_f + (back_i as f64)
}
"#;
    compile_ok(src);
}

#[test]
fn out_of_range_integer_literals_rejected_at_compile_time() {
    // Contextual u8 overflow
    let err = compile_err("query Bad() -> u8 { let x: u8 = 256\n return x }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");

    // Contextual negative for unsigned u8
    let err = compile_err("query Bad() -> u8 { let x: u8 = -1\n return x }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");

    // Contextual i8 positive overflow
    let err = compile_err("query Bad() -> i8 { let x: i8 = 128\n return x }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");

    // Contextual i8 negative underflow
    let err = compile_err("query Bad() -> i8 { let x: i8 = -129\n return x }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");

    // Suffixed literal overflow
    let err = compile_err("query Bad() -> u8 { return 256u8 }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");

    // Suffixed positive i8 overflow (while -128i8 is valid!)
    let err = compile_err("query Bad() -> i8 { return 128i8 }");
    assert!(err.contains("int_literal_out_of_range"), "got: {err}");
}

#[test]
fn strict_width_and_signedness_mixing_rejected() {
    let err = compile_err("query Mix(a: u8, b: u32) -> u32 { return a + b }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query MixSign(a: u8, b: i8) -> u8 { return a + b }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query MixIntI32(a: Int, b: i32) -> Int { return a + b }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query MixFloats(a: f32, b: f64) -> f64 { return a + b }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query MixBitwise(a: u8, b: u16) -> u16 { return a & b }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query NegUnsigned(a: u8) -> u8 { return -a }");
    assert!(err.contains("type_mismatch"), "got: {err}");

    let err = compile_err("query BitNotFloat(a: f32) -> f32 { return ~a }");
    assert!(err.contains("type_mismatch"), "got: {err}");
}

#[test]
fn explicit_as_casts_validate_allowed_and_disallowed_conversions() {
    let ok_src = r#"
query ValidCasts(b: u8, s: i32, f: f32, ch: Char, flag: Bool) -> u64 {
    let w: u32 = b as u32
    let n: u8 = s as u8
    let re: i8 = b as i8
    let fi: i32 = f as i32
    let f2: f64 = f as f64
    let ci: u32 = ch as u32
    let bc: Char = b as Char
    let bi: u8 = flag as u8
    return (w as u64) + (n as u64) + (re as i64 as u64) + (fi as i64 as u64)
        + (f2 as u64) + (ci as u64) + (bc as u64) + (bi as u64)
}
"#;
    compile_ok(ok_src);

    // Invalid casts rejected cleanly
    let err = compile_err("query Bad(s: String) -> Int { return s as Int }");
    assert!(err.contains("invalid_cast"), "got: {err}");

    let err = compile_err("query Bad(n: Int) -> Bool { return n as Bool }");
    assert!(err.contains("invalid_cast"), "got: {err}");

    let err = compile_err("query Bad(x: u32) -> Char { return x as Char }");
    assert!(err.contains("invalid_cast"), "got: {err}");
}

#[test]
fn bitwise_shifts_compound_assign_and_overflow_methods_compile() {
    let src = r#"
query BitTwiddle(x: u32, y: u8) -> u32 {
    let mut acc: u32 = x
    acc &= 0xFFFF_00FF
    acc |= (y as u32) << 8
    acc ^= 0x0000_AA00
    acc >>= 1
    acc <<= 1
    let inv: u32 = ~acc
    let w: u32 = inv.wrapping_add(1)
    let s: u32 = w.saturating_sub(10)
    let c: u32? = s.checked_mul(2)
    return c ?? 0
}
"#;
    compile_ok(src);
}

#[test]
fn sized_integers_are_valid_map_keys_and_generic_type_args() {
    let src = r#"
struct Pair<K: Key, V> {
    k: K,
    v: V,
}

query BuildTable() -> Map<u16, u8> {
    let p: Pair<u16, u8> = Pair { k: 0x0100, v: 0xAB }
    let m: Map<u16, u8> = Map<u16, u8> {}
    return m.set(p.k, p.v)
}
"#;
    compile_ok(src);
}
