/// ─────────────────────────────────────────────────────────────
///  Grapheme  —  AST Node Definitions
///  Every node in the grammar maps to a typed Rust struct/enum.
///  These are pure data; no execution logic lives here.
/// ─────────────────────────────────────────────────────────────
use serde::{Deserialize, Serialize};

// ── Primitives ────────────────────────────────────────────────

/// A runtime value — literals, variables, or composites
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Int(i64),
    /// Untyped integer literal exceeding `i64::MAX` (e.g. `0xFFFF_FFFF_FFFF_FFFF`).
    UInt(u64),
    /// Explicitly suffixed sized integer literal (e.g. `255u8`, `-7i16`, `0xFFu32`).
    /// `bits` stores the canonical 64-bit representation (zero-extended for unsigned, sign-extended for signed).
    SizedInt {
        bits: u64,
        kind: ScalarKind,
    },
    Float(f64),
    /// Explicitly suffixed sized float literal (`1.5f32`, `3.14f64`).
    SizedFloat {
        value: f64,
        kind: ScalarKind,
    },
    Bool(bool),
    #[serde(alias = "Null")]
    None,
    String(String),
    Char(char),
    Variable(String), // $name or $name.field
    Symbol(String),   // unquoted symbol target
    /// `Name.key` or `item.field` — a bare path with at least one dot. `$` is not part of it.
    Path(String),
    List(Vec<Value>),
    Tuple(Vec<Value>),
    Variant {
        enum_name: String,
        variant: String,
        payload: ValueVariantPayload,
    },
    Map {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_ty: Option<Box<TypeRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        val_ty: Option<Box<TypeRef>>,
        entries: Vec<(Value, Value)>,
    },
    Set {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elem_ty: Option<Box<TypeRef>>,
        items: Vec<Value>,
    },
    Object(Vec<(String, Value)>),
    Expr(Box<ValueExpr>), // pure expression over values
    /// A style length: `16px`, `4vw`, `60ch`, `1rem`, `1em`, `clamp` / `min` / `max`,
    /// or `+` / `-` of those. Only valid inside `style`.
    Length(LengthExpr),
}

/// Payload inside a [`Value::Variant`] expression (`Expr::IntLit(42)`, `Expr::Binary { ... }`, `Expr::Empty`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ValueVariantPayload {
    Unit,
    Tuple(Vec<Value>),
    Record(Vec<(String, Value)>),
}

/// A length written in `style`. Plain px (`16` or `16px`) is [`LengthUnit::Px`].
/// `Add` and `Sub` are left-associative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LengthExpr {
    Unit(LengthNum, LengthUnit),
    Clamp(Box<LengthExpr>, Box<LengthExpr>, Box<LengthExpr>),
    /// Two or more lengths.
    Min(Vec<LengthExpr>),
    /// Two or more lengths.
    Max(Vec<LengthExpr>),
    Add(Box<LengthExpr>, Box<LengthExpr>),
    Sub(Box<LengthExpr>, Box<LengthExpr>),
}

/// The number in a length literal. Integers stay integers in the IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LengthNum {
    Int(i64),
    Float(f64),
}

/// Unit suffix on a style length. `px` is also the unit of a bare number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LengthUnit {
    Px,
    Rem,
    Em,
    Vw,
    Vh,
    Ch,
}

impl LengthUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Px => "px",
            Self::Rem => "rem",
            Self::Em => "em",
            Self::Vw => "vw",
            Self::Vh => "vh",
            Self::Ch => "ch",
        }
    }
}

/// A pure value expression. Evaluated at runtime against the current scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ValueExpr {
    Unary(UnaryOp, Value),
    Binary(BinaryOp, Value, Value),
    Cast {
        expr: Box<Value>,
        target_ty: TypeRef,
    },
    If(Value, Value, Value),
    MethodCall {
        receiver: Box<Value>,
        method: String,
        args: Vec<Value>,
    },
    TupleIndex {
        tuple: Box<Value>,
        index: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Coalesce,
}

impl UnaryOp {
    pub fn as_str(self) -> &'static str {
        match self {
            UnaryOp::Not => "!",
            UnaryOp::Neg => "neg",
            UnaryOp::BitNot => "~",
        }
    }
}

impl BinaryOp {
    pub fn from_token(token: &str) -> Option<Self> {
        Some(match token {
            "+" => BinaryOp::Add,
            "-" => BinaryOp::Sub,
            "*" => BinaryOp::Mul,
            "/" => BinaryOp::Div,
            "%" => BinaryOp::Rem,
            "&" => BinaryOp::BitAnd,
            "|" => BinaryOp::BitOr,
            "^" => BinaryOp::BitXor,
            "<<" => BinaryOp::Shl,
            ">>" => BinaryOp::Shr,
            "==" => BinaryOp::Eq,
            "!=" => BinaryOp::Ne,
            "<" => BinaryOp::Lt,
            "<=" => BinaryOp::Le,
            ">" => BinaryOp::Gt,
            ">=" => BinaryOp::Ge,
            "&&" => BinaryOp::And,
            "||" => BinaryOp::Or,
            "??" => BinaryOp::Coalesce,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Rem => "%",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
            BinaryOp::Eq => "==",
            BinaryOp::Ne => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::And => "&&",
            BinaryOp::Or => "||",
            BinaryOp::Coalesce => "??",
        }
    }
}

/// A directive annotation: @name(args...)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Directive {
    pub name: String,
    pub args: Vec<(String, Value)>,
}

// ── Type System ───────────────────────────────────────────────

/// Built-in structural type bounds (RFC-0010) and user contract bounds (RFC-0011).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TypeBound {
    /// Structural equality (`==`, `!=`).
    Eq,
    /// Total ordering (`<`, `<=`, `>`, `>=`; implies `Eq`).
    Ord,
    /// Deterministic map key / set element keyability (implies `Eq` and `Ord`).
    Key,
    /// User-defined or standard behavioral contract bound (`Cursor`, `Display`, `Into<String>`).
    Contract {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<TypeRef>,
    },
}

impl TypeBound {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "Eq" => Some(Self::Eq),
            "Ord" => Some(Self::Ord),
            "Key" => Some(Self::Key),
            _ => None,
        }
    }

    pub fn from_contract_or_builtin(name: String, args: Vec<TypeRef>) -> Self {
        if args.is_empty()
            && let Some(builtin) = Self::from_name(&name)
        {
            return builtin;
        }
        Self::Contract { name, args }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Eq => "Eq",
            Self::Ord => "Ord",
            Self::Key => "Key",
            Self::Contract { name, .. } => name.as_str(),
        }
    }
}

/// Generic type parameter declaration: `T` or `T: Eq + Ord + Cursor` (RFC-0010 / RFC-0011).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeParam {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<TypeBound>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TypeRef {
    Named(String),
    /// Parameterized user generic type application: `Spanned<Expr>`, `Result<Int, String>` (RFC-0010).
    Generic {
        name: String,
        args: Vec<TypeRef>,
    },
    List(Box<TypeRef>),
    Tuple(Vec<TypeRef>),
    Map(Box<TypeRef>, Box<TypeRef>),
    Set(Box<TypeRef>),
    /// Nominal phantom-typed entity identifier: `Id<Patient>` (RFC-0018).
    Id(Box<TypeRef>),
    Optional(Box<TypeRef>),
    Ref(Box<TypeRef>),
    Scalar(ScalarKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScalarKind {
    String,
    Int,
    Float,
    Bool,
    Char,
    Bytes,
    None,
    Any,
    Json,
    U8,
    U16,
    U32,
    U64,
    USize,
    I8,
    I16,
    I32,
    I64,
    ISize,
    F32,
    F64,
}

impl ScalarKind {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "String" => Self::String,
            "Int" => Self::Int,
            "Float" => Self::Float,
            "Bool" => Self::Bool,
            "Char" => Self::Char,
            "Bytes" => Self::Bytes,
            "None" => Self::None,
            "Any" => Self::Any,
            "Json" => Self::Json,
            "u8" => Self::U8,
            "u16" => Self::U16,
            "u32" => Self::U32,
            "u64" => Self::U64,
            "usize" => Self::USize,
            "i8" => Self::I8,
            "i16" => Self::I16,
            "i32" => Self::I32,
            "i64" => Self::I64,
            "isize" => Self::ISize,
            "f32" => Self::F32,
            "f64" => Self::F64,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "String",
            Self::Int => "Int",
            Self::Float => "Float",
            Self::Bool => "Bool",
            Self::Char => "Char",
            Self::Bytes => "Bytes",
            Self::None => "None",
            Self::Any => "Any",
            Self::Json => "Json",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::USize => "usize",
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::ISize => "isize",
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }

    pub const fn is_signed_int(self) -> bool {
        matches!(
            self,
            Self::Int | Self::I8 | Self::I16 | Self::I32 | Self::I64 | Self::ISize
        )
    }

    pub const fn is_unsigned_int(self) -> bool {
        matches!(
            self,
            Self::U8 | Self::U16 | Self::U32 | Self::U64 | Self::USize
        )
    }

    pub const fn is_integer(self) -> bool {
        self.is_signed_int() || self.is_unsigned_int()
    }

    pub const fn is_float(self) -> bool {
        matches!(self, Self::Float | Self::F32 | Self::F64)
    }

    pub const fn is_numeric(self) -> bool {
        self.is_integer() || self.is_float()
    }

    /// True if `self` and `other` represent the exact same numeric/scalar type
    /// (including canonical aliases `Int == i64` and `Float == f64`).
    pub const fn equivalent_to(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Int, Self::I64)
                | (Self::I64, Self::Int)
                | (Self::Float, Self::F64)
                | (Self::F64, Self::Float)
        ) || (self as u8 == other as u8)
    }

    /// Bit width on the default 64-bit native execution model (`usize`/`isize` = 64).
    pub const fn bit_width(self) -> Option<u32> {
        Some(match self {
            Self::U8 | Self::I8 => 8,
            Self::U16 | Self::I16 => 16,
            Self::U32 | Self::I32 | Self::F32 => 32,
            Self::U64
            | Self::USize
            | Self::I64
            | Self::ISize
            | Self::Int
            | Self::F64
            | Self::Float => 64,
            _ => return None,
        })
    }

    /// Inclusive `(min, max)` bounds for integer scalar kinds.
    pub const fn int_bounds(self) -> Option<(i128, i128)> {
        Some(match self {
            Self::U8 => (0, u8::MAX as i128),
            Self::U16 => (0, u16::MAX as i128),
            Self::U32 => (0, u32::MAX as i128),
            Self::U64 | Self::USize => (0, u64::MAX as i128),
            Self::I8 => (i8::MIN as i128, i8::MAX as i128),
            Self::I16 => (i16::MIN as i128, i16::MAX as i128),
            Self::I32 => (i32::MIN as i128, i32::MAX as i128),
            Self::I64 | Self::ISize | Self::Int => (i64::MIN as i128, i64::MAX as i128),
            _ => return None,
        })
    }

    pub const fn fits_int(self, value: i128) -> bool {
        match self.int_bounds() {
            Some((lo, hi)) => value >= lo && value <= hi,
            None => false,
        }
    }

    /// Truncates/masks `bits` to this integer type's exact width and sign-extends signed types to 64 bits.
    pub const fn normalize_bits(self, bits: u64) -> u64 {
        match self {
            Self::U8 => (bits as u8) as u64,
            Self::U16 => (bits as u16) as u64,
            Self::U32 => (bits as u32) as u64,
            Self::U64 | Self::USize => bits,
            Self::I8 => (bits as i8) as i64 as u64,
            Self::I16 => (bits as i16) as i64 as u64,
            Self::I32 => (bits as i32) as i64 as u64,
            Self::I64 | Self::ISize | Self::Int => bits,
            _ => bits,
        }
    }

    /// Interprets normalized 64-bit representation as an exact mathematical `i128` value.
    pub const fn bits_to_i128(self, bits: u64) -> i128 {
        if self.is_unsigned_int() {
            self.normalize_bits(bits) as i128
        } else {
            (self.normalize_bits(bits) as i64) as i128
        }
    }

    /// Truncates a mathematical `i128` value to two's-complement normalized 64-bit representation.
    pub const fn i128_to_bits_trunc(self, value: i128) -> u64 {
        self.normalize_bits(value as u64)
    }

    /// Formats normalized bits as decimal string matching signedness.
    pub fn format_bits(self, bits: u64) -> String {
        if self.is_unsigned_int() {
            self.normalize_bits(bits).to_string()
        } else {
            (self.normalize_bits(bits) as i64).to_string()
        }
    }

    /// True if `self as target` is a valid RFC-0014 primitive cast.
    pub const fn can_cast_to(self, target: Self) -> bool {
        if self.equivalent_to(target) {
            return true;
        }
        if self.is_numeric() && target.is_numeric() {
            return true;
        }
        if matches!(self, Self::Char) && target.is_integer() {
            return true;
        }
        if matches!(self, Self::U8) && matches!(target, Self::Char) {
            return true;
        }
        if matches!(self, Self::Bool) && target.is_integer() {
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldDef {
    pub name: String,
    pub type_ref: TypeRef,
    pub directives: Vec<Directive>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
    pub directives: Vec<Directive>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaDef {
    pub types: Vec<TypeDef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructFieldDef {
    pub name: String,
    pub type_ref: TypeRef,
    pub optional: bool,
}

/// Compile-time contract derivation entry in `@sign(Debug, Display { field: "pos" })` (RFC-0011).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignAttr {
    pub contract: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<(String, Value)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sign_attrs: Vec<SignAttr>,
    pub fields: Vec<StructFieldDef>,
    /// True for `ref struct Name { ... }` (RFC-0009 scoped zero-copy view).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_ref: bool,
}

/// How a store field is written and retained (RFC-0007 A.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoreFieldKind {
    Plain,
    Const,
    Transient,
    Derive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreFieldDef {
    pub name: String,
    pub kind: StoreFieldKind,
    pub type_ref: TypeRef,
    /// Default for stored fields; the computed expression for derives.
    pub value: Value,
    /// Position of the field name. Absent for deserialized AST.
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

/// `const NAME = literal`. The name is referenced bare. The value is a scalar literal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstDef {
    pub name: String,
    pub value: Value,
}

/// One `theme` token. `dark` is the optional adaptive override.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeToken {
    pub name: String,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark: Option<Value>,
}

/// `theme Name { key: literal … dark { … } }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeDef {
    pub name: String,
    pub tokens: Vec<ThemeToken>,
}

/// Top-level `style Name { … }`, applied in an element body as `style Name`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedStyleDef {
    pub name: String,
    pub style: ViewStyle,
}

/// `state Name { ... }`: a typed, revisioned state store (RFC-0007 Part A).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreDef {
    pub name: String,
    pub lifetime: Option<String>,
    pub owner: Option<String>,
    pub fields: Vec<StoreFieldDef>,
}

/// 1-based line and column in the source a view element or prop was parsed from.
///
/// Not part of View IR. Catalog errors quote it as `--> line:column`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePos {
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub column: u32,
}

/// One `view Name(a: T, b: T = default)` parameter. Names are bare.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewParam {
    pub name: String,
    pub type_ref: TypeRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

/// `view Name(params) [on Store] { slot … Element }`: a declarative element tree
/// (RFC-0007 Parts C, D; params and slots adopted 2026-12-17).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewDef {
    pub name: String,
    pub store: Option<String>,
    /// Bare typed parameters. Empty when the view takes none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ViewParam>,
    /// `slot name` declarations. Each name is placed once by writing that bare name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<String>,
    pub root: ViewElement,
}

/// One element: a catalog primitive, a view reference, or `if` / `for` (C.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewElement {
    /// `name: Element` names the child; its node key uses the name.
    pub child_name: Option<String>,
    /// `"if"` / `"for"` for control-flow nodes; otherwise a prim or view name.
    pub kind: String,
    /// Position of the element name. Absent for deserialized AST.
    #[serde(skip)]
    pub span: Option<SourcePos>,
    /// Positional content: `Text("{$count}")`.
    pub content: Option<Value>,
    pub props: Vec<(String, Value)>,
    /// Position of each prop name, aligned with [`Self::props`].
    #[serde(skip)]
    pub prop_spans: Vec<SourcePos>,
    pub events: Vec<ViewEvent>,
    pub children: Vec<ViewElement>,
    /// `style { … }` on this element (RFC-0007 C.5). Absent when the body has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<ViewStyle>,
    /// `style Name` — a top-level named style. Inline [`Self::style`] keys override it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_ref: Option<String>,
    /// `if <cond> { … }` — condition expression when `kind == "if"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Value>,
    /// `else { … }` children of an `if`. Empty when there is no `else`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub else_children: Vec<ViewElement>,
    /// `for $item in <source> key <key> { … }` when `kind == "for"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<ViewFor>,
}

/// Bindings for a `for` view element (RFC-0007 C.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewFor {
    pub item: String,
    /// `for $item, $index in …` — optional index binding.
    pub index: Option<String>,
    pub source: Value,
    pub key: Value,
}

/// `style { width: fill, hover { fill: accent } }` (RFC-0007 C.5).
///
/// Items keep source order. A state block is not a property: `hover { … }`
/// is [`ViewStyleItem::State`], and `fill: hover` is a property whose value
/// is the symbol `hover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewStyle {
    pub items: Vec<ViewStyleItem>,
}

/// One item of a [`ViewStyle`], in source order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ViewStyleItem {
    /// `width: fill`.
    Prop(String, Value),
    /// `hover { fill: accent }`.
    State(ViewStyleState),
    /// `below(760) { … }`. The body holds props and interaction states, not another `below`.
    Below(ViewStyleBelow),
}

/// A responsive override inside `style`. `px` is the max width in pixels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewStyleBelow {
    pub px: i64,
    pub items: Vec<ViewStyleItem>,
}

/// An interaction-state block inside `style`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewStyleState {
    /// `hover`, `pressed`, `focused` or `disabled`.
    pub name: String,
    pub props: Vec<(String, Value)>,
}

/// `on click: Select(index: 3)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewEvent {
    pub event: String,
    pub target: String,
    pub args: Vec<(String, Value)>,
    /// Position of the `on <event>` binding. Absent for deserialized AST.
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnumVariantKind {
    Unit,
    Tuple(Vec<TypeRef>),
    Record(Vec<StructFieldDef>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumVariantDef {
    pub name: String,
    pub kind: EnumVariantKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sign_attrs: Vec<SignAttr>,
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<EnumVariantDef>,
}

impl EnumDef {
    /// True if this enum has only unit variants (backward-compatible string wire format).
    pub fn is_unit_only(&self) -> bool {
        self.variants.is_empty()
            || self
                .variants
                .iter()
                .all(|v| matches!(v.kind, EnumVariantKind::Unit))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTransitionDef {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateMachineDef {
    pub name: String,
    pub enum_name: String,
    pub terminals: Vec<String>,
    pub transitions: Vec<StateTransitionDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutableSignature {
    pub input: TypeRef,
    /// True when the receiver was written `on mut Type` (RFC-0011).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input_mut: bool,
    pub output: Option<TypeRef>,
    /// RFC-0009 `on param | ...` provenance anchors for returned references / `ref struct`s.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub return_on: Vec<String>,
}

// ── Module System ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OpKind {
    Query,
    Mutation,
}

/// A single operation declared inside a module
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpDef {
    pub kind: OpKind,
    pub name: String,
    pub args: Vec<(String, TypeRef)>,
    pub returns: TypeRef,
}

/// An AI-proposed module — submitted to the runtime for approval
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleProposal {
    pub name: String,
    pub ops: Vec<OpDef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportKind {
    Module,
    Types,
    Named,
}

/// One named binding in `import { Name [as Alias], ... } from "./path.gr"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    pub name: String,
    #[serde(default)]
    pub alias: Option<String>,
}

/// An import declaration:
/// - `import Foo from "grapheme/foo"` or `import loki from "./lib/loki.gr"` (`Module`)
/// - `import types Domain from "./domain.gr"` (`Types`)
/// - `import { Nav, SiteTheme, QueryLogs as FetchLogs } from "./site.gr"` (`Named`)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDecl {
    pub kind: ImportKind,
    pub alias: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ImportItem>,
}

// ── Selection Sets ────────────────────────────────────────────

/// What subset of AgentState the caller wants inspected
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StateSelector {
    Current,
    Diff,
    Errors,
    Pipeline,
    Proposed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SelectedField {
    Spread(String),                  // ...FragmentName
    State(Vec<StateSelector>),       // state { current errors }
    Aliased(String, Box<FieldCall>), // alias: field(...)
    Plain(FieldCall),
    Bare(String), // just a field name, no call
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionSet {
    pub fields: Vec<SelectedField>,
}

// ── Field Calls & Pipelines ───────────────────────────────────

/// A single step in a pipeline: [Module.]op(args) @directive { selection }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldCall {
    pub module: Option<String>, // Some("Database") or None
    pub name: String,
    pub args: Vec<(String, Value)>,
    pub directives: Vec<Directive>,
    pub selection: Option<SelectionSet>,
}

/// A direct fragment/call-target invocation step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallStep {
    pub target: String,
    pub args: Vec<(String, Value)>,
    pub directives: Vec<Directive>,
    pub selection: Option<SelectionSet>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructInitStep {
    pub type_name: String,
    pub fields: Vec<(String, Value)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UsingMutability {
    Const,
    Mutable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsingBinding {
    pub mutability: Option<UsingMutability>,
    pub handle: Option<String>,
    pub tag: String,
    pub fields: Vec<(String, Value)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsingStep {
    pub bindings: Vec<UsingBinding>,
    pub pipelines: Vec<Pipeline>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagDef {
    pub name: String,
    pub allow_list: Vec<String>,
    pub variables: Vec<VariableDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsingDecl {
    pub mutability: UsingMutability,
    pub handle: String,
    pub tag: String,
    pub fields: Vec<(String, Value)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PipelineStep {
    Field(FieldCall),
    Call(CallStep),
    StructInit(StructInitStep),
    Using(UsingStep),
}

/// A |>-chained sequence of executable steps.
/// AgentState threads through each step automatically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pipeline {
    pub steps: Vec<PipelineStep>,
}

// ── Top-Level Definitions ─────────────────────────────────────

/// Variable declared in the operation signature.
///
/// `bare` is false for the 0.11 spelling `$name`. Statement bodies declare
/// parameters without `$` and set `bare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariableDef {
    pub name: String,
    pub type_ref: TypeRef,
    pub default: Option<Value>,
    /// Written without `$`. Pipeline ops reject this; statement bodies require it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
    /// True for `mut name: T` exclusive mutable borrow parameter (RFC-0009).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_mut: bool,
}

/// Record-shaped error type. `message: String` is added when the source omits it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorDef {
    pub name: String,
    pub fields: Vec<StructFieldDef>,
}

/// A name read in a statement expression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SExpr {
    /// Literal, operator, list, object, or `$tag` path (the `$` is already stripped).
    Value(Value),
    /// Bare name: a `let`, a parameter, or a field of the `on` type.
    Name(String),
    Field {
        base: Box<SExpr>,
        field: String,
    },
    Call {
        module: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        type_args: Vec<TypeRef>,
        args: Vec<(String, SExpr)>,
    },
    Struct {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        type_args: Vec<TypeRef>,
        fields: Vec<(String, SExpr)>,
    },
    Match {
        scrutinee: Box<SExpr>,
        arms: Vec<MatchArm>,
    },
    If {
        cond: Box<SExpr>,
        then_expr: Box<SExpr>,
        else_expr: Box<SExpr>,
    },
    /// Postfix `?`.
    Question(Box<SExpr>),
    Unary(UnaryOp, Box<SExpr>),
    Binary(BinaryOp, Box<SExpr>, Box<SExpr>),
    /// Explicit type cast: `expr as Type` (RFC-0014).
    Cast {
        expr: Box<SExpr>,
        target_ty: TypeRef,
    },
    List(Vec<SExpr>),
    Tuple(Vec<SExpr>),
    TupleIndex {
        tuple: Box<SExpr>,
        index: usize,
    },
    VariantUnit {
        enum_name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        type_args: Vec<TypeRef>,
        variant: String,
    },
    VariantTuple {
        enum_name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        type_args: Vec<TypeRef>,
        variant: String,
        args: Vec<SExpr>,
    },
    Map {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_ty: Option<TypeRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        val_ty: Option<TypeRef>,
        entries: Vec<(SExpr, SExpr)>,
    },
    Set {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elem_ty: Option<TypeRef>,
        items: Vec<SExpr>,
    },
    MethodCall {
        receiver: Box<SExpr>,
        method: String,
        args: Vec<(Option<String>, SExpr)>,
    },
    Object(Vec<(String, SExpr)>),
    /// Explicit ownership transfer: `move expr` (RFC-0009).
    Move(Box<SExpr>),
    /// Scoped zero-copy read borrow: `ref expr` (RFC-0009).
    Ref(Box<SExpr>),
    /// Explicit call-site exclusive mutable borrow argument: `mut place` (RFC-0009).
    MutArg(Box<SExpr>),
    /// Value-threading pipe: `lhs |> Fn(...)`. Lowered to a call that supplies
    /// `lhs` as the callee's first parameter.
    Pipe {
        left: Box<SExpr>,
        right: Box<SExpr>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub expr: Option<SExpr>,
    pub block: Option<Vec<Stmt>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MatchPattern {
    Wildcard,
    /// `None` unit pattern matching optional absence.
    None,
    /// `Type(binding)`, an error or other named type test.
    Type {
        name: String,
        binding: String,
    },
    /// Enum unit variant: `Expr::Empty` or `BinOp::Add`.
    VariantUnit {
        enum_name: String,
        variant: String,
    },
    /// Enum tuple variant: `Expr::IntLit(n)` or `Expr::Pair(a, _)`.
    VariantTuple {
        enum_name: String,
        variant: String,
        bindings: Vec<String>,
    },
    /// Enum record variant: `Expr::Binary { op, left: l, right }`.
    VariantRecord {
        enum_name: String,
        variant: String,
        /// `(field_name, binding_name)` pairs.
        fields: Vec<(String, String)>,
    },
    /// Scalar literal pattern: `'+'`, `"let"`, `0`, `true` (RFC-0012).
    Literal(Value),
    /// Flat OR-pattern: `' ' | '\t' | '\n'` or `Tok::Plus | Tok::Minus` (RFC-0012).
    Or(Vec<MatchPattern>),
}

/// Binding form of a `for` loop header (RFC-0012).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ForBinding {
    /// `for item in xs`
    Single(String),
    /// `for ref item in xs` (zero-copy scoped borrow per element)
    Ref(String),
    /// `for item, idx in xs` (matches Grapheme view `for` syntax)
    Indexed { item: String, index: String },
    /// `for (k, v) in map` / `for (a, b) in pairs`
    Tuple(Vec<String>),
}

/// Iterable target of a `for` loop header (RFC-0012).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ForIterable {
    /// Collection expression: `[T]`, `Set<T>`, `Map<K, V>`, `String`, `Bytes`.
    Collection(SExpr),
    /// Integer range: `start..end` (`inclusive: false`) or `start..=end` (`inclusive: true`).
    Range {
        start: SExpr,
        end: SExpr,
        inclusive: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Cond {
    Expr(SExpr),
    Is {
        expr: SExpr,
        ty_name: String,
        binding: String,
    },
    /// `if expr is None` — narrows `T?` to `T` in the `else` (or fallthrough) branch.
    IsNone {
        expr: SExpr,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Stmt {
    Let {
        name: String,
        ty: Option<TypeRef>,
        expr: SExpr,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mutable: bool,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    LetTuple {
        names: Vec<String>,
        ty: Option<TypeRef>,
        expr: SExpr,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Assign {
        target: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<String>,
        expr: SExpr,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    While {
        cond: SExpr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<SExpr>,
        body: Vec<Stmt>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// `@max(n)? loop { ... }` (RFC-0012).
    Loop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<SExpr>,
        body: Vec<Stmt>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// `for <binding> in <iterable> { ... }` (RFC-0012).
    For {
        binding: ForBinding,
        iterable: ForIterable,
        body: Vec<Stmt>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// `break` exits the innermost enclosing loop (RFC-0012).
    Break {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// `continue` jumps to the next iteration of the innermost enclosing loop (RFC-0012).
    Continue {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Fail {
        name: String,
        fields: Vec<(String, SExpr)>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    If {
        cond: Cond,
        then_body: Vec<Stmt>,
        else_body: Option<Vec<Stmt>>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Match {
        scrutinee: SExpr,
        arms: Vec<MatchArm>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Return {
        expr: Option<SExpr>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// Inline assertion in a statement body: `assert cond[, "message"]`.
    Assert {
        cond: SExpr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    /// A call, a path, or `expr?`, used as a statement.
    Expr {
        expr: SExpr,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
}

fn unknown_span() -> SourcePos {
    SourcePos { line: 0, column: 0 }
}

// ── Tests & Proofs ────────────────────────────────────────────

/// Module or `module.op` reference used in `mock`, `deny`, `called`, `forbids`, `allows_only`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CapRef {
    pub module: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
}

impl CapRef {
    pub fn label(&self) -> String {
        match &self.op {
            Some(op) => format!("{}.{}", self.module, op),
            None => self.module.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestRunCall {
    /// Target executable/action name. When `None`, runs the test's `on Target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_args: Vec<TypeRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<(String, TestExpr)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TestExpr {
    Value(Value),
    Called(CapRef),
    Refused {
        action: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<(String, TestExpr)>,
    },
    Fails(Box<TestRunCall>),
    Throws {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_type: Option<String>,
        call: Box<TestRunCall>,
    },
    StructLit {
        name: String,
        fields: Vec<(String, TestExpr)>,
    },
    List(Vec<TestExpr>),
    Tuple(Vec<TestExpr>),
    TupleIndex {
        tuple: Box<TestExpr>,
        index: usize,
    },
    VariantTuple {
        enum_name: String,
        variant: String,
        args: Vec<TestExpr>,
    },
    VariantRecord {
        enum_name: String,
        variant: String,
        fields: Vec<(String, TestExpr)>,
    },
    Map(Vec<(TestExpr, TestExpr)>),
    Set(Vec<TestExpr>),
    MethodCall {
        receiver: Box<TestExpr>,
        method: String,
        args: Vec<TestExpr>,
    },
    Object(Vec<(String, TestExpr)>),
    Unary {
        op: UnaryOp,
        expr: Box<TestExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<TestExpr>,
        right: Box<TestExpr>,
    },
    Cast {
        expr: Box<TestExpr>,
        target_ty: TypeRef,
    },
    If {
        cond: Box<TestExpr>,
        then_expr: Box<TestExpr>,
        else_expr: Box<TestExpr>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TestMockOutcome {
    Return(TestExpr),
    Fail(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TestForallDomain {
    IntRange {
        start: Box<TestExpr>,
        end: Box<TestExpr>,
        inclusive: bool,
    },
    Bool,
    Enum(String),
    Values(Vec<TestExpr>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestForallBinding {
    pub name: String,
    pub domain: TestForallDomain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TestStmt {
    Mock {
        cap: CapRef,
        outcome: TestMockOutcome,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Deny {
        cap: CapRef,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Given {
        fields: Vec<(String, TestExpr)>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Let {
        name: String,
        run_call: Option<TestRunCall>,
        expr: Option<TestExpr>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Run {
        call: TestRunCall,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Assert {
        expr: TestExpr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        source: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Forall {
        bindings: Vec<TestForallBinding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cases: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed: Option<u64>,
        body: Vec<TestStmt>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Fuzz {
        steps: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed: Option<u64>,
        body: Vec<TestStmt>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub body: Vec<TestStmt>,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

/// Predicate expression inside `proof` clauses (`invariant`, `requires`, `ensures`).
/// Preserves explicit implication `a => b` and pre-state `old.field` / `old(expr)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProofExpr {
    Value(Value),
    /// Pre-state value (`old.field` or `old(expr)`), evaluated in the state
    /// immediately before a mutation or action step.
    Old(Box<ProofExpr>),
    Implies(Box<ProofExpr>, Box<ProofExpr>),
    Unary {
        op: UnaryOp,
        expr: Box<ProofExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<ProofExpr>,
        right: Box<ProofExpr>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProofClause {
    Invariant {
        expr: ProofExpr,
        source: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Requires {
        expr: ProofExpr,
        source: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Ensures {
        expr: ProofExpr,
        source: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Pure {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Forbids {
        caps: Vec<CapRef>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    AllowsOnly {
        caps: Vec<CapRef>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    NeverThrows {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    ThrowsOnly {
        errors: Vec<String>,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Terminates {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    Reachable {
        state: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    NeverTransition {
        from: String,
        to: String,
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    NoDeadStates {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
    AllTransitionsValid {
        #[serde(skip, default = "unknown_span")]
        span: SourcePos,
    },
}

impl ProofClause {
    pub fn span(&self) -> SourcePos {
        match self {
            Self::Invariant { span, .. }
            | Self::Requires { span, .. }
            | Self::Ensures { span, .. }
            | Self::Pure { span }
            | Self::Forbids { span, .. }
            | Self::AllowsOnly { span, .. }
            | Self::NeverThrows { span }
            | Self::ThrowsOnly { span, .. }
            | Self::Terminates { span }
            | Self::Reachable { span, .. }
            | Self::NeverTransition { span, .. }
            | Self::NoDeadStates { span }
            | Self::AllTransitionsValid { span } => *span,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofDef {
    pub name: String,
    pub target: String,
    pub clauses: Vec<ProofClause>,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    pub variables: Vec<VariableDef>,
    pub signature: Option<ExecutableSignature>,
    /// `throws E` or `throws A | B`. Empty when the op does not declare `throws`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    pub directives: Vec<Directive>,
    pub pipelines: Vec<Pipeline>,
    /// Statement body. Empty when the body is a 0.11 pipeline or expression.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<Stmt>,
    /// Declarative relational query body (`from ... select ...`, RFC-0018).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_query: Option<DataQueryBody>,
}

/// Glyph: a workflow composition root, or a UI app on a store (RFC-0007 Part H).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlyphDef {
    pub name: String,
    /// When set, this is a UI glyph: the body is [`root`], not [`pipelines`].
    pub store: Option<String>,
    /// `glyph Name on Store theme ThemeName`. The theme's tokens are in scope as `ThemeName.key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// `expose Name, …` — store executables and views reachable outside the tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<String>,
    /// Root element of a UI glyph (`on Store`). `None` for workflow glyphs.
    pub root: Option<ViewElement>,
    /// Pipelines of a workflow glyph. Empty for UI glyphs.
    pub pipelines: Vec<Pipeline>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutationDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    pub variables: Vec<VariableDef>,
    pub signature: Option<ExecutableSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    pub directives: Vec<Directive>,
    pub pipelines: Vec<Pipeline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<Stmt>,
    /// Declarative relational mutation body (`insert`/`update`/`delete`, RFC-0018).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_mutation: Option<DataMutationBody>,
}

// ── Database & Relational Data Bodies (RFC-0018) ──────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseDef {
    pub name: String,
    pub tables: Vec<DatabaseTableDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<DatabaseRelationDef>,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseTableDef {
    pub name: String,
    pub row_type: String,
    pub key_field: String,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseRelationDef {
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataJoinKind {
    Inner,
    Left,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataJoinClause {
    pub kind: DataJoinKind,
    pub alias: String,
    pub table: String,
    pub on: Value,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataSortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataOrderItem {
    pub expr: Value,
    pub dir: DataSortDir,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DataSelect {
    Value(Value),
    Struct {
        type_name: String,
        fields: Vec<(String, Value)>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataQueryBody {
    pub alias: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joins: Vec<DataJoinClause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_by: Vec<DataOrderItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take: Option<Value>,
    pub select: DataSelect,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataMutationKind {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataReturning {
    One,
    Many,
    Count,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataMutationBody {
    pub kind: DataMutationKind,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<(String, Value)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returning: Option<DataReturning>,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

/// Task: a store-bound effect workflow (RFC-0007 Part F).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    pub variables: Vec<VariableDef>,
    pub signature: Option<ExecutableSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    pub directives: Vec<Directive>,
    pub pipelines: Vec<Pipeline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<Stmt>,
}

/// Iterator: a named, reusable executable pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IteratorDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    pub variables: Vec<VariableDef>,
    /// Required for a pipeline body. A statement body may omit it (`Any`).
    pub signature: Option<ExecutableSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    pub directives: Vec<Directive>,
    pub pipelines: Vec<Pipeline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<Stmt>,
    /// Position of the iterator name. Absent for synthetic iterators.
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

/// Fragment: a named, reusable inline pipeline (non-executable in Phase A).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentDef {
    pub name: String,
    pub signature: ExecutableSignature,
    pub pipelines: Vec<Pipeline>,
}

/// Subscription: event-driven reactive loop
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    pub variables: Vec<VariableDef>,
    pub signature: Option<ExecutableSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    pub directives: Vec<Directive>,
    pub pipelines: Vec<Pipeline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<Stmt>,
}

// ── Contracts & Signs (RFC-0011) ─────────────────────────────

/// Reference to a contract with optional type arguments (`Display`, `Into<String>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContractRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<TypeRef>,
}

/// A proof obligation inside `contract C { proof { ... } }`.
/// When `target_method` is `None`, the clause applies to all methods of the contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractProofClause {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_method: Option<String>,
    pub clause: ProofClause,
}

/// Method declaration inside a `contract`, `sign`, or `on` block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractMethodDef {
    pub kind: OpKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<VariableDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<ExecutableSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directives: Vec<Directive>,
    /// `None` for required contract signatures; `Some(stmts)` for default bodies or implementations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Vec<Stmt>>,
}

/// `contract Name<Params>: Super1 + Super2 { methods... proof { ... }? }`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub super_contracts: Vec<ContractRef>,
    pub methods: Vec<ContractMethodDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proof_clauses: Vec<ContractProofClause>,
}

/// `sign<Params> Contract for Target { ... }`, `on<Params> Target { ... }`,
/// or `on<Params> Target sign C1, C2 { ... }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignDef {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<TypeParam>,
    /// Empty for inherent `on Target { ... }` blocks; 1 for `sign C for T`; 1+ for `on T sign C1, C2`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<ContractRef>,
    pub target: TypeRef,
    pub methods: Vec<ContractMethodDef>,
}

/// One header modifier on an [`ExtensionDef`] (e.g. `at "/v1"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionHeaderMod {
    pub keyword: String,
    pub value: Value,
    #[serde(skip)]
    pub span: Option<SourcePos>,
}

/// Generic declarative syntax extension envelope (`<kw> <Name> [on <Target>] [<mod>...] { ... }`, RFC-0021).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionDef {
    pub keyword: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<ExtensionHeaderMod>,
    /// Raw balanced body text including outer `{` and `}`.
    pub raw_body: String,
    /// 1-based position of the opening `{` of `raw_body`, used to compute exact
    /// file spans during schema-driven body parsing.
    #[serde(skip)]
    pub body_pos: Option<SourcePos>,
    #[serde(skip)]
    pub span: Option<SourcePos>,
    /// Visible local/imported/namespace symbol map captured during module linking
    /// (`modules::link_program`) so body references resolve across files.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub symbol_map: std::collections::BTreeMap<String, String>,
}

// ── Program Root ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Definition {
    Glyph(GlyphDef),
    Query(QueryDef),
    Mutation(MutationDef),
    Task(TaskDef),
    Iterator(IteratorDef),
    Fragment(FragmentDef),
    Subscription(SubscriptionDef),
    Test(TestDef),
    Proof(ProofDef),
    Contract(ContractDef),
    Sign(SignDef),
    Struct(StructDef),
    Error(ErrorDef),
    Enum(EnumDef),
    StateMachine(StateMachineDef),
    Store(StoreDef),
    Database(DatabaseDef),
    Const(ConstDef),
    Theme(ThemeDef),
    NamedStyle(NamedStyleDef),
    View(ViewDef),
    Tag(TagDef),
    Using(UsingDecl),
    Schema(SchemaDef),
    ModuleProposal(ModuleProposal),
    Extension(ExtensionDef),
}

/// The root of a parsed Grapheme program
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Program {
    pub imports: Vec<ImportDecl>,
    pub definitions: Vec<Definition>,
}
