//! RFC-0014 runtime execution tests in Stage 0 SDK (`grapheme test`).
//! Verifies exact bit-width semantics, hex/binary/suffixed literals, bitwise & shift ops
//! (logical vs arithmetic `>>`), explicit `as` casts, checked overflow traps,
//! `.wrapping_*` / `.saturating_*` / `.checked_*` methods, and `f32` precision.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

fn run_all_pass(src: &str) {
    let report = GraphemeEngine::builder()
        .build()
        .run_tests_source(src, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("failed to compile/run tests: {e}"));
    let tests = report.tests.expect("expected TestReport");
    for c in &tests.cases {
        assert!(c.passed, "test '{}' failed: {:?}", c.name, c.failure);
    }
    assert!(!tests.cases.is_empty(), "expected at least one test case");
}

#[test]
fn sized_primitives_bitwise_shifts_and_casts_execute_accurately() {
    let src = r#"
query PackRgb(r: u8, g: u8, b: u8) -> u32 {
    return ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

query UnpackGreen(rgb: u32) -> u8 {
    return ((rgb >> 8) & 0xFF) as u8
}

query LogicalVsArithmeticShift() -> (u8, i8) {
    let u: u8 = 0x80
    let s: i8 = -128
    return (u >> 1, s >> 1)
}

query BitNotWidths() -> (u8, i8, u16) {
    let a: u8 = ~0u8
    let b: i8 = ~0i8
    let c: u16 = ~0x00FFu16
    return (a, b, c)
}

query CastConversions() -> (u8, i8, u8, i32, u32, Char, u8) {
    let neg_to_u8: u8 = (-1i8) as u8
    let u8_to_i8: i8 = 255u8 as i8
    let trunc: u8 = 0x1234u16 as u8
    let f_to_i: i32 = (-3.9f32) as i32
    let ch_to_u32: u32 = 'A' as u32
    let u8_to_ch: Char = 66u8 as Char
    let bool_to_u8: u8 = true as u8
    return (neg_to_u8, u8_to_i8, trunc, f_to_i, ch_to_u32, u8_to_ch, bool_to_u8)
}

query CompoundBitwiseAssign(init: u32) -> u32 {
    let mut x: u32 = init
    x |= 0b0000_1111
    x &= 0x0000_00FF
    x ^= 0b0101_0101
    x <<= 4
    x >>= 2
    return x
}

query PrecedenceBitwiseVsComparison(flags: u8) -> Bool {
    // Bitwise `&` binds tighter than `==`, so no extra parentheses needed!
    return flags & 0b0000_0100 == 0b0000_0100
}

query MatchHexByte(b: u8) -> String {
    match b {
        0x00 => { return "zero" }
        0x7F => { return "del" }
        0xFF => { return "max" }
        _ => { return "other" }
    }
}

query HighBitU64() -> u64 {
    let hi: u64 = 1u64 << 63
    return hi >> 63
}

test PackAndUnpack {
    let packed = run PackRgb(r: 0x12, g: 0xAB, b: 0x34)
    assert packed == 0x12AB34
    let green = run UnpackGreen(rgb: packed)
    assert green == 0xAB
}

test ShiftSignedness {
    let pair = run LogicalVsArithmeticShift()
    assert pair.0 == 64
    assert pair.1 == -64
}

test BitNotExactWidths {
    let t = run BitNotWidths()
    assert t.0 == 255
    assert t.1 == -1
    assert t.2 == 0xFF00
}

test ExplicitCasts {
    let t = run CastConversions()
    assert t.0 == 255
    assert t.1 == -1
    assert t.2 == 0x34
    assert t.3 == -3
    assert t.4 == 65
    assert t.5 == "B"
    assert t.6 == 1
}

test CompoundOps {
    // 0xA0 | 0x0F = 0xAF; & 0xFF = 0xAF; ^ 0x55 = 0xFA; << 4 = 0xFA0; >> 2 = 0x3E8 = 1000
    let res = run CompoundBitwiseAssign(init: 0xA0)
    assert res == 1000
}

test PrecedenceAndMatch {
    let ok = run PrecedenceBitwiseVsComparison(flags: 0b0000_0110)
    assert ok == true
    let no = run PrecedenceBitwiseVsComparison(flags: 0b0000_0010)
    assert no == false
    let m1 = run MatchHexByte(b: 0xFF)
    assert m1 == "max"
    let m2 = run MatchHexByte(b: 0x00)
    assert m2 == "zero"
}

test U64HighBitShift {
    let r = run HighBitU64()
    assert r == 1
}
"#;
    run_all_pass(src);
}

#[test]
fn overflow_traps_and_wrapping_saturating_checked_methods() {
    let src = r#"
query CheckedAddOverflow(a: u8, b: u8) -> u8 {
    return a + b
}

query CheckedSubUnderflow(a: u8, b: u8) -> u8 {
    return a - b
}

query ShiftOutOfRange(a: u8, sh: u8) -> u8 {
    return a << sh
}

query OverflowMethods(a: u8, b: u8) -> (u8, u8, u8?, u8?) {
    let w: u8 = a.wrapping_add(b)
    let s: u8 = a.saturating_add(b)
    let c_none: u8? = a.checked_add(b)
    let c_some: u8? = a.checked_add(10)
    return (w, s, c_none, c_some)
}

query SignedOverflowMethods() -> (i8, i8, i8?) {
    let a: i8 = -120i8
    let w: i8 = a.wrapping_sub(20i8)
    let s: i8 = a.saturating_sub(20i8)
    let c: i8? = a.checked_sub(20i8)
    return (w, s, c)
}

test CheckedArithmeticTraps {
    assert fails run CheckedAddOverflow(a: 200, b: 100)
    assert fails run CheckedSubUnderflow(a: 0, b: 1)
    assert fails run ShiftOutOfRange(a: 1, sh: 8)
}

test WrappingSaturatingCheckedUnsigned {
    let r = run OverflowMethods(a: 200, b: 100)
    assert r.0 == 44
    assert r.1 == 255
    assert r.2 == None
    assert r.3 == 210
}

test WrappingSaturatingCheckedSigned {
    let r = run SignedOverflowMethods()
    // -120 - 20 = -140 => wraps mod 256 to +116
    assert r.0 == 116
    assert r.1 == -128
    assert r.2 == None
}
"#;
    run_all_pass(src);
}
