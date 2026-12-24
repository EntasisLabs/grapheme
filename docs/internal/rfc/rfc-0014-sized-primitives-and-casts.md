# RFC-0014: Controllable Sized Primitives, Bitwise Operators, and `as` Casts

- **Status:** Accepted / In Implementation
- **Depends on:** RFC-0008 (Core Data Types), RFC-0009 (Native Layout & Ownership), RFC-0013 (Self-Hosted Compiler)

## Summary

Adds explicit fixed-width numeric primitives (`u8`, `u16`, `u32`, `u64`, `usize`, `i8`, `i16`, `i32`, `i64`, `isize`, `f32`, `f64`), hexadecimal/binary/suffixed numeric literals, bitwise and shift operators (`&`, `|`, `^`, `~`, `<<`, `>>` plus compound assignments), explicit `x as T` cast expressions, exact byte-size/alignment layouts, and explicit overflow-control methods (`.wrapping_*`, `.saturating_*`, `.checked_*`).

These primitives are backend-agnostic: they define exact language, type-system, layout, and runtime semantics across Stage 0 (Rust compiler + SDK), Stage 1 (self-hosted Grapheme compiler + C99 runtime), and future unboxed native compilation backends.

## 1. Type Spelling & Aliases

Fixed-width systems primitives use **lowercase** spellings so low-level layout-sensitive types stay visually distinct from high-level value types (`Int`, `Float`, `Bool`, `Char`, `String`, `Bytes`):

| Type | Kind | Width (`Native64` / `Wasm32`) | Alignment | Range |
| --- | --- | --- | --- | --- |
| `u8` | Unsigned int | 1 B / 1 B | 1 | `0 ..= 255` |
| `u16` | Unsigned int | 2 B / 2 B | 2 | `0 ..= 65_535` |
| `u32` | Unsigned int | 4 B / 4 B | 4 | `0 ..= 4_294_967_295` |
| `u64` | Unsigned int | 8 B / 8 B | 8 | `0 ..= 18_446_744_073_709_551_615` |
| `usize` | Pointer-sized unsigned | 8 B / 4 B | 8 / 4 | target pointer width |
| `i8` | Signed int | 1 B / 1 B | 1 | `-128 ..= 127` |
| `i16` | Signed int | 2 B / 2 B | 2 | `-32_768 ..= 32_767` |
| `i32` | Signed int | 4 B / 4 B | 4 | `-2_147_483_648 ..= 2_147_483_647` |
| `i64` | Signed int | 8 B / 8 B | 8 | `-2^63 ..= 2^63 - 1` |
| `isize` | Pointer-sized signed | 8 B / 4 B | 8 / 4 | target pointer width |
| `f32` | IEEE-754 single float | 4 B / 4 B | 4 | single precision |
| `f64` | IEEE-754 double float | 8 B / 8 B | 8 | double precision |

### Compatibility Aliases
- `Int` is canonically equivalent to `i64`.
- `Float` is canonically equivalent to `f64`.
- All existing programs using `Int` and `Float` remain 100% source- and ABI-compatible.

### Strict Width & Signedness Discipline
- No implicit widening, narrowing, or signed/unsigned mixing is permitted between distinct numeric types.
- `u8 + u32`, `u8 + i8`, `i32 + Int`, `f32 + f64` are compile-time `type_mismatch` errors.
- `Int + i64` and `Float + f64` are permitted via canonical alias equivalence.

## 2. Numeric Literals & Contextual Range Checking

- **Radixes:** decimal (`42`, `1_000_000`), hexadecimal (`0xFF`, `0xDEAD_BEEF`), binary (`0b1010_0101`). Underscores `_` are permitted as visual separators.
- **Explicit suffixes:** optional type suffix on literals (`255u8`, `0xFFu16`, `0b1010u32`, `1u64`, `0usize`, `-128i8`, `42i32`, `1.5f32`, `3.14f64`).
- **Contextual untyped literals:** an unsuffixed integer literal defaults to `Int` (`i64`), or adopts an expected integer type from context (`let` annotation, return type, call argument, struct field, binary operand, assignment target, `match` arm, list element).
- **Compile-time range check (`int_literal_out_of_range`):** both suffixed literals and contextually typed unsuffixed literals must fit in the target integer type's bounds. `let b: u8 = 256`, `let b: u8 = -1`, and `let s: i8 = 128` fail at compile time.

## 3. Bitwise & Shift Operators

- Binary operators: `&` (AND), `|` (OR), `^` (XOR), `<<` (left shift), `>>` (right shift).
- Unary operator: `~` (bitwise NOT, masked to the operand's exact bit width).
- Compound assignments: `&=`, `|=`, `^=`, `<<=`, `>>=`.
- **Shift semantics:**
  - Left operand must be an integer type `T`; right operand may be `T`, `u8`, `u32`, `usize`, or `Int` (or an untyped integer literal).
  - Shift counts `< 0` or `>= bit_width(T)` trap deterministically at runtime.
  - `>>` is **logical (zero-fill)** on unsigned integers and **arithmetic (sign-extending)** on signed integers.
- **Precedence (loosest to tightest):**
  `??` < `||` < `&&` < `==`/`!=`/`<`/`<=`/`>`/`>=` < `|` < `^` < `&` < `<<`/`>>` < `+`/`-` < `*`/`/`/`%` < `as <Type>` < unary (`!`, `-`, `~`, `move`, `ref`, `mut`) < postfix (`.field`, `.0`, `.method(...)`, `?`).
  Placing bitwise operators tighter than comparisons avoids the classic C precedence hazard (`flags & 0x01 == 0` parses as `(flags & 0x01) == 0`).

## 4. Explicit Casts (`x as T`)

`expr as Type` performs explicit value conversions and reserves the same syntactic form for future type projections and object mapping.

### Valid Primitive Casts
- Any integer type `->` any integer type:
  - Widening: zero-extends unsigned sources, sign-extends signed sources.
  - Narrowing: two's-complement truncation to the low `N` bits.
  - Same-width signed/unsigned: bit-preserving reinterpretation (`-1i8 as u8 == 255u8`, `255u8 as i8 == -1i8`).
- Any integer type `<->` `f32` / `f64` / `Float` (float-to-int truncates toward zero with deterministic saturation on out-of-range/NaN).
- `f32` `<->` `f64` / `Float`.
- `Char ->` any integer type (Unicode scalar value, truncated if narrower than `u32`).
- `u8 -> Char` (every `u8` is a valid Unicode scalar value `0..=255`).
- `Bool ->` any integer type (`false -> 0`, `true -> 1`).
- Identity casts `T as T` for any scalar primitive.

All other casts (e.g., `String as Int`, `Int as Bool`, `u32 as Char`) are rejected at compile time with `invalid_cast`.

## 5. Arithmetic Overflow Policy

- Default `+`, `-`, `*`, `/`, `%`, and unary `-` are **checked**: overflow, underflow, signed `MIN / -1`, and division/remainder by zero trap deterministically.
- Every integer type `T` exposes explicit overflow-control methods:
  - `x.wrapping_add(y) -> T`, `x.wrapping_sub(y) -> T`, `x.wrapping_mul(y) -> T`
  - `x.saturating_add(y) -> T`, `x.saturating_sub(y) -> T`, `x.saturating_mul(y) -> T`
  - `x.checked_add(y) -> T?`, `x.checked_sub(y) -> T?`, `x.checked_mul(y) -> T?`
