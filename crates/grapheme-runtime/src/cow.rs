//! Physical COW storage, reference counting, uniqueness tracking, and zero-copy borrowed views (RFC-0009).
//!
//! This module provides the physical memory semantics underlying Grapheme's ownership model:
//! - **COW value semantics by default:** Copying a heap-backed value (`CowString`, `CowBytes`,
//!   `CowList`, `CowRecord`) increments its [`Arc`] strong count ($O(1)$, zero buffer allocation).
//! - **Move vs. Uniqueness:** Moving transfers the handle without bumping the reference count,
//!   but does **not** guarantee unique backing storage (`strong_count == 1`). Uniqueness is
//!   checked dynamically via [`Arc::strong_count`] before mutating in place vs. COW-detaching.
//! - **Zero-copy borrowed views:** [`StrSlice`] and [`BytesSlice`] hold `(Arc<Backing>, start, end)`
//!   and serve `&str` / `&[u8]` directly from the source buffer with zero heap allocation until
//!   explicit `.to_owned()`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value as JsonValue};

/// Whether a COW mutation mutated its backing allocation in place (`RC == 1`)
/// or had to detach/clone a shared buffer (`RC > 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowMutationKind {
    /// Backing storage was unique (`strong_count == 1`) and mutated in place.
    InPlace,
    /// Backing storage was shared (`strong_count > 1`) and cloned (COW detach).
    Detached,
}

/// Physical ownership & COW telemetry counters (thread-local for deterministic per-test assertions).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CowMetrics {
    pub cow_copies: u64,
    pub moves: u64,
    pub zero_copy_slices: u64,
    pub materialized_to_owned: u64,
    pub in_place_mutations: u64,
    pub cow_detaches: u64,
    pub drops: u64,
}

thread_local! {
    static COW_METRICS: Cell<CowMetrics> = const { Cell::new(CowMetrics {
        cow_copies: 0,
        moves: 0,
        zero_copy_slices: 0,
        materialized_to_owned: 0,
        in_place_mutations: 0,
        cow_detaches: 0,
        drops: 0,
    }) };
}

fn bump_metric(f: impl FnOnce(&mut CowMetrics)) {
    COW_METRICS.with(|cell| {
        let mut m = cell.get();
        f(&mut m);
        cell.set(m);
    });
}

/// Reset thread-local COW ownership metrics to zero.
pub fn reset_cow_metrics() {
    COW_METRICS.with(|cell| cell.set(CowMetrics::default()));
}

/// Read current thread-local COW ownership metrics.
pub fn snapshot_cow_metrics() -> CowMetrics {
    COW_METRICS.with(Cell::get)
}

/// Record a physical `move` (ownership transfer with zero RC bump).
pub fn record_move() {
    bump_metric(|m| m.moves += 1);
}

/// Record a physical `drop` (deterministic slot release).
pub fn record_drop() {
    bump_metric(|m| m.drops += 1);
}

// ── CowString & StrSlice ──────────────────────────────────────

/// Reference-counted, copy-on-write UTF-8 string.
#[derive(Debug)]
pub struct CowString {
    inner: Arc<String>,
}

impl CowString {
    pub fn new(s: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(s.into()),
        }
    }

    pub fn as_str(&self) -> &str {
        self.inner.as_str()
    }

    pub fn len_bytes(&self) -> usize {
        self.inner.len()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// True iff this handle is the sole owner of its backing buffer (`RC == 1`).
    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn backing_ptr(&self) -> *const u8 {
        self.inner.as_ptr()
    }

    /// Shallow COW copy: increments strong count with zero buffer allocation.
    pub fn cow_copy(&self) -> Self {
        bump_metric(|m| m.cow_copies += 1);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Create a zero-copy borrowed slice over `[start..end]` byte offsets.
    /// Allocates **0** bytes on the heap; only bumps the backing `Arc` refcount.
    pub fn borrow_slice(&self, start: usize, end: usize) -> Option<StrSlice> {
        if start > end || end > self.inner.len() {
            return None;
        }
        if !self.inner.is_char_boundary(start) || !self.inner.is_char_boundary(end) {
            return None;
        }
        bump_metric(|m| m.zero_copy_slices += 1);
        Some(StrSlice {
            backing: Arc::clone(&self.inner),
            start,
            end,
        })
    }

    /// Borrow the entire string as a zero-copy [`StrSlice`].
    pub fn as_slice(&self) -> StrSlice {
        bump_metric(|m| m.zero_copy_slices += 1);
        StrSlice {
            backing: Arc::clone(&self.inner),
            start: 0,
            end: self.inner.len(),
        }
    }

    /// Append `suffix`, mutating in place if `is_unique()`, or COW-detaching if shared.
    pub fn push_str_cow(&mut self, suffix: &str) -> CowMutationKind {
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        Arc::make_mut(&mut self.inner).push_str(suffix);
        kind
    }
}

impl Clone for CowString {
    fn clone(&self) -> Self {
        self.cow_copy()
    }
}

impl PartialEq for CowString {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CowString {}

/// Zero-copy borrowed UTF-8 view backed by an [`Arc<String>`] plus `(start, end)` byte range.
#[derive(Debug, Clone)]
pub struct StrSlice {
    backing: Arc<String>,
    start: usize,
    end: usize,
}

impl StrSlice {
    pub fn as_str(&self) -> &str {
        &self.backing[self.start..self.end]
    }

    pub fn len_bytes(&self) -> usize {
        self.end - self.start
    }

    pub fn backing_ptr(&self) -> *const u8 {
        self.backing.as_ptr()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.backing)
    }

    /// Re-slice this view into a narrower zero-copy [`StrSlice`] sharing the exact same backing buffer.
    pub fn slice_ref(&self, rel_start: usize, rel_end: usize) -> Option<StrSlice> {
        let len = self.len_bytes();
        if rel_start > rel_end || rel_end > len {
            return None;
        }
        let abs_start = self.start + rel_start;
        let abs_end = self.start + rel_end;
        if !self.backing.is_char_boundary(abs_start) || !self.backing.is_char_boundary(abs_end) {
            return None;
        }
        bump_metric(|m| m.zero_copy_slices += 1);
        Some(StrSlice {
            backing: Arc::clone(&self.backing),
            start: abs_start,
            end: abs_end,
        })
    }

    /// Explicitly materialize a freshly owned [`CowString`] copy (`.to_owned()`).
    pub fn to_owned_cow(&self) -> CowString {
        bump_metric(|m| m.materialized_to_owned += 1);
        CowString::new(self.as_str().to_owned())
    }
}

impl PartialEq for StrSlice {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for StrSlice {}

// ── CowBytes & BytesSlice ─────────────────────────────────────

/// Reference-counted, copy-on-write byte buffer.
#[derive(Debug)]
pub struct CowBytes {
    inner: Arc<Vec<u8>>,
}

impl CowBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(bytes),
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn backing_ptr(&self) -> *const u8 {
        self.inner.as_ptr()
    }

    pub fn cow_copy(&self) -> Self {
        bump_metric(|m| m.cow_copies += 1);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn borrow_slice(&self, start: usize, end: usize) -> Option<BytesSlice> {
        if start > end || end > self.inner.len() {
            return None;
        }
        bump_metric(|m| m.zero_copy_slices += 1);
        Some(BytesSlice {
            backing: Arc::clone(&self.inner),
            start,
            end,
        })
    }

    pub fn extend_cow(&mut self, extra: &[u8]) -> CowMutationKind {
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        Arc::make_mut(&mut self.inner).extend_from_slice(extra);
        kind
    }
}

impl Clone for CowBytes {
    fn clone(&self) -> Self {
        self.cow_copy()
    }
}

impl PartialEq for CowBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for CowBytes {}

/// Zero-copy borrowed byte slice backed by `Arc<Vec<u8>>`.
#[derive(Debug, Clone)]
pub struct BytesSlice {
    backing: Arc<Vec<u8>>,
    start: usize,
    end: usize,
}

impl BytesSlice {
    pub fn as_slice(&self) -> &[u8] {
        &self.backing[self.start..self.end]
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn backing_ptr(&self) -> *const u8 {
        self.backing.as_ptr()
    }

    pub fn slice_ref(&self, rel_start: usize, rel_end: usize) -> Option<BytesSlice> {
        if rel_start > rel_end || rel_end > self.len() {
            return None;
        }
        bump_metric(|m| m.zero_copy_slices += 1);
        Some(BytesSlice {
            backing: Arc::clone(&self.backing),
            start: self.start + rel_start,
            end: self.start + rel_end,
        })
    }

    pub fn to_owned_cow(&self) -> CowBytes {
        bump_metric(|m| m.materialized_to_owned += 1);
        CowBytes::new(self.as_slice().to_vec())
    }
}

impl PartialEq for BytesSlice {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for BytesSlice {}

// ── CowList & CowRecord ───────────────────────────────────────

/// Reference-counted, copy-on-write list.
#[derive(Debug)]
pub struct CowList<T: Clone> {
    inner: Arc<Vec<T>>,
}

impl<T: Clone> CowList<T> {
    pub fn new(items: Vec<T>) -> Self {
        Self {
            inner: Arc::new(items),
        }
    }

    pub fn as_slice(&self) -> &[T] {
        self.inner.as_slice()
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn backing_ptr(&self) -> usize {
        self.inner.as_ptr() as usize
    }

    pub fn cow_copy(&self) -> Self {
        bump_metric(|m| m.cow_copies += 1);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn push_cow(&mut self, item: T) -> CowMutationKind {
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        Arc::make_mut(&mut self.inner).push(item);
        kind
    }

    pub fn set_cow(&mut self, index: usize, item: T) -> Result<CowMutationKind, String> {
        if index >= self.inner.len() {
            return Err(format!(
                "index {index} out of bounds for list of length {}",
                self.inner.len()
            ));
        }
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        Arc::make_mut(&mut self.inner)[index] = item;
        Ok(kind)
    }
}

impl<T: Clone> Clone for CowList<T> {
    fn clone(&self) -> Self {
        self.cow_copy()
    }
}

impl<T: Clone + PartialEq> PartialEq for CowList<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// Reference-counted, copy-on-write struct/record storage.
#[derive(Debug)]
pub struct CowRecord {
    inner: Arc<BTreeMap<String, CowValue>>,
}

impl CowRecord {
    pub fn new(fields: BTreeMap<String, CowValue>) -> Self {
        Self {
            inner: Arc::new(fields),
        }
    }

    pub fn get(&self, field: &str) -> Option<&CowValue> {
        self.inner.get(field)
    }

    pub fn fields(&self) -> &BTreeMap<String, CowValue> {
        &self.inner
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn backing_ptr(&self) -> usize {
        Arc::as_ptr(&self.inner) as usize
    }

    pub fn cow_copy(&self) -> Self {
        bump_metric(|m| m.cow_copies += 1);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Mutate a field in place when `RC == 1`, or COW-detach when shared (`RC > 1`).
    pub fn set_field_cow(&mut self, field: &str, value: CowValue) -> CowMutationKind {
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        let map = Arc::make_mut(&mut self.inner);
        if let Some(slot) = map.get_mut(field) {
            *slot = value;
        } else {
            map.insert(field.to_string(), value);
        }
        kind
    }

    /// Mutate a nested field path (e.g. `["inner", "x"]`), detaching only shared ancestors.
    pub fn set_path_cow(
        &mut self,
        path: &[String],
        value: CowValue,
    ) -> Result<CowMutationKind, String> {
        let Some((first, rest)) = path.split_first() else {
            return Err("empty field path".to_string());
        };
        if rest.is_empty() {
            return Ok(self.set_field_cow(first, value));
        }
        let kind = if self.is_unique() {
            bump_metric(|m| m.in_place_mutations += 1);
            CowMutationKind::InPlace
        } else {
            bump_metric(|m| m.cow_detaches += 1);
            CowMutationKind::Detached
        };
        let map = Arc::make_mut(&mut self.inner);
        let Some(child) = map.get_mut(first) else {
            return Err(format!("missing field '{first}'"));
        };
        let CowValue::Record(rec) = child else {
            return Err(format!("field '{first}' is not a struct/record"));
        };
        rec.set_path_cow(rest, value)?;
        Ok(kind)
    }
}

impl Clone for CowRecord {
    fn clone(&self) -> Self {
        self.cow_copy()
    }
}

impl PartialEq for CowRecord {
    fn eq(&self, other: &Self) -> bool {
        self.inner.as_ref() == other.inner.as_ref()
    }
}

// ── CowValue ──────────────────────────────────────────────────

/// Fixed-width integer type tag for [`CowValue::SizedInt`] (RFC-0014).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SizedIntKind {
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
}

impl SizedIntKind {
    pub const fn as_str(self) -> &'static str {
        match self {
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
        }
    }

    pub const fn is_unsigned(self) -> bool {
        matches!(
            self,
            Self::U8 | Self::U16 | Self::U32 | Self::U64 | Self::USize
        )
    }

    pub const fn bit_width(self) -> u32 {
        match self {
            Self::U8 | Self::I8 => 8,
            Self::U16 | Self::I16 => 16,
            Self::U32 | Self::I32 => 32,
            Self::U64 | Self::USize | Self::I64 | Self::ISize => 64,
        }
    }

    pub const fn bounds(self) -> (i128, i128) {
        match self {
            Self::U8 => (0, u8::MAX as i128),
            Self::U16 => (0, u16::MAX as i128),
            Self::U32 => (0, u32::MAX as i128),
            Self::U64 | Self::USize => (0, u64::MAX as i128),
            Self::I8 => (i8::MIN as i128, i8::MAX as i128),
            Self::I16 => (i16::MIN as i128, i16::MAX as i128),
            Self::I32 => (i32::MIN as i128, i32::MAX as i128),
            Self::I64 | Self::ISize => (i64::MIN as i128, i64::MAX as i128),
        }
    }

    pub const fn normalize_bits(self, bits: u64) -> u64 {
        match self {
            Self::U8 => (bits as u8) as u64,
            Self::U16 => (bits as u16) as u64,
            Self::U32 => (bits as u32) as u64,
            Self::U64 | Self::USize => bits,
            Self::I8 => (bits as i8) as i64 as u64,
            Self::I16 => (bits as i16) as i64 as u64,
            Self::I32 => (bits as i32) as i64 as u64,
            Self::I64 | Self::ISize => bits,
        }
    }

    pub const fn to_i128(self, bits: u64) -> i128 {
        if self.is_unsigned() {
            self.normalize_bits(bits) as i128
        } else {
            (self.normalize_bits(bits) as i64) as i128
        }
    }

    pub const fn from_i128_trunc(self, v: i128) -> u64 {
        self.normalize_bits(v as u64)
    }

    pub fn format_bits(self, bits: u64) -> String {
        if self.is_unsigned() {
            self.normalize_bits(bits).to_string()
        } else {
            (self.normalize_bits(bits) as i64).to_string()
        }
    }
}

/// Physical runtime value supporting COW sharing, uniqueness tracking, and zero-copy slices.
#[derive(Debug, Clone)]
pub enum CowValue {
    None,
    Bool(bool),
    Int(i64),
    SizedInt { kind: SizedIntKind, bits: u64 },
    Float(f64),
    F32(f32),
    Char(char),
    String(CowString),
    StrSlice(StrSlice),
    Bytes(CowBytes),
    BytesSlice(BytesSlice),
    List(CowList<CowValue>),
    Tuple(Arc<Vec<CowValue>>),
    Record(CowRecord),
    Map(Arc<Vec<(CowValue, CowValue)>>),
    Set(Arc<Vec<CowValue>>),
}

impl CowValue {
    pub fn strong_count(&self) -> Option<usize> {
        match self {
            Self::String(s) => Some(s.strong_count()),
            Self::StrSlice(s) => Some(s.strong_count()),
            Self::Bytes(b) => Some(b.strong_count()),
            Self::BytesSlice(b) => Some(Arc::strong_count(&b.backing)),
            Self::List(l) => Some(l.strong_count()),
            Self::Tuple(t) => Some(Arc::strong_count(t)),
            Self::Record(r) => Some(r.strong_count()),
            Self::Map(m) => Some(Arc::strong_count(m)),
            Self::Set(s) => Some(Arc::strong_count(s)),
            _ => None,
        }
    }

    pub fn is_unique(&self) -> Option<bool> {
        self.strong_count().map(|rc| rc == 1)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            Self::StrSlice(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i128(&self) -> Option<i128> {
        match self {
            Self::Int(i) => Some(*i as i128),
            Self::SizedInt { kind, bits } => Some(kind.to_i128(*bits)),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::F32(f) => Some(*f as f64),
            Self::Int(i) => Some(*i as f64),
            Self::SizedInt { kind, bits } => Some(kind.to_i128(*bits) as f64),
            _ => None,
        }
    }

    /// Explicitly materialize a borrowed view into an owned value (`.to_owned()`).
    pub fn to_owned_value(&self) -> CowValue {
        match self {
            Self::StrSlice(s) => Self::String(s.to_owned_cow()),
            Self::BytesSlice(b) => Self::Bytes(b.to_owned_cow()),
            other => {
                bump_metric(|m| m.materialized_to_owned += 1);
                other.clone()
            }
        }
    }

    /// Zero-copy UTF-8 slice for `String` or `StrSlice`.
    pub fn slice_ref(&self, start: usize, end: usize) -> Option<CowValue> {
        match self {
            Self::String(s) => s.borrow_slice(start, end).map(Self::StrSlice),
            Self::StrSlice(s) => s.slice_ref(start, end).map(Self::StrSlice),
            _ => None,
        }
    }

    /// Borrow `self` as a zero-copy view (`ref expr`).
    pub fn borrow_ref(&self) -> CowValue {
        match self {
            Self::String(s) => Self::StrSlice(s.as_slice()),
            Self::Bytes(b) => Self::BytesSlice(
                b.borrow_slice(0, b.len())
                    .expect("full byte slice always valid"),
            ),
            other => other.clone(),
        }
    }

    pub fn from_json(value: &JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::None,
            JsonValue::Bool(b) => Self::Bool(*b),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Self::SizedInt {
                        kind: SizedIntKind::U64,
                        bits: u,
                    }
                } else {
                    Self::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            JsonValue::String(s) => Self::String(CowString::new(s.clone())),
            JsonValue::Array(items) => {
                Self::List(CowList::new(items.iter().map(Self::from_json).collect()))
            }
            JsonValue::Object(map) => {
                let mut fields = BTreeMap::new();
                for (k, v) in map {
                    fields.insert(k.clone(), Self::from_json(v));
                }
                Self::Record(CowRecord::new(fields))
            }
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::None => JsonValue::Null,
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Int(i) => JsonValue::from(*i),
            Self::SizedInt { kind, bits } => {
                if kind.is_unsigned() {
                    JsonValue::from(kind.normalize_bits(*bits))
                } else {
                    JsonValue::from(kind.normalize_bits(*bits) as i64)
                }
            }
            Self::Float(f) => JsonValue::from(*f),
            Self::F32(f) => JsonValue::from(*f as f64),
            Self::Char(c) => JsonValue::String(c.to_string()),
            Self::String(s) => JsonValue::String(s.as_str().to_string()),
            Self::StrSlice(s) => JsonValue::String(s.as_str().to_string()),
            Self::Bytes(b) => serde_json::json!({ "$bytes": b.as_slice() }),
            Self::BytesSlice(b) => serde_json::json!({ "$bytes": b.as_slice() }),
            Self::List(l) => JsonValue::Array(l.as_slice().iter().map(Self::to_json).collect()),
            Self::Tuple(t) => JsonValue::Array(t.iter().map(Self::to_json).collect()),
            Self::Record(r) => {
                let mut out = Map::new();
                for (k, v) in r.fields() {
                    out.insert(k.clone(), v.to_json());
                }
                JsonValue::Object(out)
            }
            Self::Map(entries) => {
                if entries.iter().all(|(k, _)| k.as_str().is_some()) {
                    let mut out = Map::new();
                    for (k, v) in entries.iter() {
                        out.insert(k.as_str().unwrap().to_string(), v.to_json());
                    }
                    JsonValue::Object(out)
                } else {
                    let pairs: Vec<JsonValue> = entries
                        .iter()
                        .map(|(k, v)| JsonValue::Array(vec![k.to_json(), v.to_json()]))
                        .collect();
                    serde_json::json!({ "$map": pairs })
                }
            }
            Self::Set(items) => JsonValue::Array(items.iter().map(Self::to_json).collect()),
        }
    }
}

impl PartialEq for CowValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(_) | Self::SizedInt { .. }, Self::Int(_) | Self::SizedInt { .. }) => {
                self.as_i128() == other.as_i128()
            }
            (Self::F32(a), Self::F32(b)) => (a - b).abs() < f32::EPSILON,
            (
                Self::Float(_) | Self::F32(_) | Self::Int(_) | Self::SizedInt { .. },
                Self::Float(_) | Self::F32(_) | Self::Int(_) | Self::SizedInt { .. },
            ) => match (self.as_f64(), other.as_f64()) {
                (Some(a), Some(b)) => (a - b).abs() < f64::EPSILON,
                _ => false,
            },
            (Self::Char(a), Self::Char(b)) => a == b,
            (Self::Char(c), other) | (other, Self::Char(c)) if other.as_str().is_some() => {
                let mut chars = other.as_str().unwrap().chars();
                chars.next() == Some(*c) && chars.next().is_none()
            }
            (Self::String(a), Self::String(b)) => a == b,
            (Self::StrSlice(a), Self::StrSlice(b)) => a == b,
            (Self::String(a), Self::StrSlice(b)) | (Self::StrSlice(b), Self::String(a)) => {
                a.as_str() == b.as_str()
            }
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::BytesSlice(a), Self::BytesSlice(b)) => a == b,
            (Self::Bytes(a), Self::BytesSlice(b)) | (Self::BytesSlice(b), Self::Bytes(a)) => {
                a.as_slice() == b.as_slice()
            }
            (Self::List(a), Self::List(b)) => a == b,
            (Self::Tuple(a), Self::Tuple(b)) => a == b,
            (Self::Record(a), Self::Record(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => a == b,
            (Self::Set(a), Self::Set(b)) => a == b,
            _ => false,
        }
    }
}
