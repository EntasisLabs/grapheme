//! Native & WASM memory layout, recursive ADT boxing, and deterministic drop-glue planner (RFC-0009 Hardening).
//!
//! Computes deterministic byte sizes, alignments, field offsets, borrowed-view pointer layouts,
//! optional null-pointer niches, recursive ADT boxing edges, and LIFO destruction schedules
//! parameterized by [`TargetAbi`] (`Native64` / `Wasm32`).

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::ast::{EnumVariantKind, ScalarKind, TypeRef};
use crate::error::GraphemeError;
use crate::hir::{HirEnumDef, HirErrorDef, HirProgram, HirStructDef};

/// Target pointer/alignment ABI for native or WebAssembly code generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetAbi {
    /// 64-bit native targets (`x86_64`, `aarch64`): 8-byte pointers and word alignment.
    Native64,
    /// 32-bit WebAssembly (`wasm32`): 4-byte pointers and 4-byte pointer alignment.
    Wasm32,
}

impl TargetAbi {
    pub const fn ptr_size(self) -> u64 {
        match self {
            Self::Native64 => 8,
            Self::Wasm32 => 4,
        }
    }

    pub const fn ptr_align(self) -> u64 {
        match self {
            Self::Native64 => 8,
            Self::Wasm32 => 4,
        }
    }
}

pub const fn align_up(offset: u64, align: u64) -> u64 {
    if align <= 1 {
        return offset;
    }
    let rem = offset % align;
    if rem == 0 {
        offset
    } else {
        offset + (align - rem)
    }
}

/// Physical ABI representation of a Grapheme type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeLayout {
    pub size: u64,
    pub align: u64,
    pub needs_drop: bool,
    /// True when the all-zero bit pattern is invalid and can represent `None` in `T?`.
    pub has_null_niche: bool,
    pub repr: LayoutRepr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutRepr {
    /// Zero-sized type (`None`, empty tuple, 0/1-variant unit enum).
    Zst,
    /// Fixed-width scalar (`Bool`, `Char`, `Int`, `Float`).
    Scalar {
        kind: ScalarKind,
    },
    /// Single non-null RC pointer to a heap-allocated COW buffer or boxed recursive ADT node.
    CowHandle {
        pointee: String,
    },
    /// Two-word fat pointer `(ptr, len)` for `ref String`, `ref Bytes`, and `ref [T]`.
    FatRefView {
        elem: String,
    },
    /// One-word thin pointer `(ptr)` for `ref T` (sized types).
    ThinRef {
        target: String,
    },
    /// Niche-optimized `T?` storing `None` as a null pointer (`size == inner.size`).
    OptionalNiche {
        inner: Box<TypeLayout>,
    },
    /// Tagged `T?` storing `{ tag: u8, pad, payload: T }`.
    OptionalTagged {
        payload_offset: u64,
        inner: Box<TypeLayout>,
    },
    Tuple(TupleLayout),
    Struct(StructLayout),
    UnitEnum {
        name: String,
        discriminant_size: u64,
        variant_count: usize,
    },
    TaggedEnum(EnumLayout),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldLayout {
    pub name: String,
    pub offset: u64,
    pub size: u64,
    pub align: u64,
    pub needs_drop: bool,
    /// True when this field breaks a recursive ADT cycle via an RC `CowHandle` box.
    pub boxed: bool,
    pub type_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TupleLayout {
    pub fields: Vec<FieldLayout>,
    /// Indices of fields requiring drop, in strict LIFO (reverse declaration) order.
    pub drop_order: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructLayout {
    pub name: String,
    pub is_ref: bool,
    pub fields: Vec<FieldLayout>,
    /// Field names requiring drop, in strict LIFO (reverse declaration) order.
    pub drop_order: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantLayout {
    pub name: String,
    pub discriminant: u32,
    pub payload_size: u64,
    pub payload_align: u64,
    pub fields: Vec<FieldLayout>,
    /// Field names requiring drop within this variant, in strict LIFO order.
    pub drop_order: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxedRecursiveEdge {
    pub enum_name: String,
    pub variant_name: String,
    pub field_name: String,
    pub target_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumLayout {
    pub name: String,
    pub tag_size: u64,
    pub tag_align: u64,
    pub payload_offset: u64,
    pub variants: Vec<VariantLayout>,
    pub boxed_recursive_edges: Vec<BoxedRecursiveEdge>,
}

/// Destruction action kind for a single field in a [`DropPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DropKind {
    CowRelease,
    StructDrop(String),
    EnumDrop(String),
    TupleDrop,
    OptionalDrop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropStep {
    pub field_name: String,
    pub offset: u64,
    pub kind: DropKind,
}

/// Deterministic LIFO drop-glue schedule for a named struct, error, or enum type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropPlan {
    pub type_name: String,
    pub needs_drop: bool,
    /// For structs/errors: fields to drop in reverse declaration order (LIFO).
    pub steps: Vec<DropStep>,
    /// For tagged enums: `(variant_name, discriminant, lifo_field_drops)`.
    pub variant_plans: Vec<(String, u32, Vec<DropStep>)>,
}

/// Computed layouts for all user-defined types in a compiled [`HirProgram`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramLayout {
    pub abi: TargetAbi,
    pub structs: BTreeMap<String, TypeLayout>,
    pub enums: BTreeMap<String, TypeLayout>,
    pub errors: BTreeMap<String, TypeLayout>,
}

/// Target-parameterized layout and drop-glue planner over a verified [`HirProgram`].
pub struct LayoutEngine<'a> {
    abi: TargetAbi,
    structs: HashMap<&'a str, &'a HirStructDef>,
    enums: HashMap<&'a str, &'a HirEnumDef>,
    errors: HashMap<&'a str, &'a HirErrorDef>,
}

impl<'a> LayoutEngine<'a> {
    pub fn new(hir: &'a HirProgram, abi: TargetAbi) -> Self {
        Self {
            abi,
            structs: hir
                .struct_defs
                .iter()
                .map(|s| (s.name.as_str(), s))
                .collect(),
            enums: hir.enum_defs.iter().map(|e| (e.name.as_str(), e)).collect(),
            errors: hir
                .error_defs
                .iter()
                .map(|e| (e.name.as_str(), e))
                .collect(),
        }
    }

    pub fn abi(&self) -> TargetAbi {
        self.abi
    }

    pub fn layout_all(&self) -> Result<ProgramLayout, GraphemeError> {
        let mut structs = BTreeMap::new();
        for &name in self.structs.keys() {
            structs.insert(name.to_string(), self.layout_named(name)?);
        }
        let mut enums = BTreeMap::new();
        for &name in self.enums.keys() {
            enums.insert(name.to_string(), self.layout_named(name)?);
        }
        let mut errors = BTreeMap::new();
        for &name in self.errors.keys() {
            errors.insert(name.to_string(), self.layout_named(name)?);
        }
        Ok(ProgramLayout {
            abi: self.abi,
            structs,
            enums,
            errors,
        })
    }

    pub fn layout_named(&self, name: &str) -> Result<TypeLayout, GraphemeError> {
        let mut stack = Vec::new();
        self.layout_type_ref(&TypeRef::Named(name.to_string()), &mut stack, false)
    }

    pub fn layout_type(&self, type_ref: &TypeRef) -> Result<TypeLayout, GraphemeError> {
        let mut stack = Vec::new();
        self.layout_type_ref(type_ref, &mut stack, false)
    }

    /// Generate the deterministic LIFO drop-glue plan for a named struct, error, or enum.
    pub fn plan_drop_glue(&self, name: &str) -> Result<DropPlan, GraphemeError> {
        let layout = self.layout_named(name)?;
        if !layout.needs_drop {
            return Ok(DropPlan {
                type_name: name.to_string(),
                needs_drop: false,
                steps: Vec::new(),
                variant_plans: Vec::new(),
            });
        }

        match &layout.repr {
            LayoutRepr::Struct(s) => {
                let mut steps = Vec::new();
                for field in s.fields.iter().rev() {
                    if field.needs_drop {
                        steps.push(DropStep {
                            field_name: field.name.clone(),
                            offset: field.offset,
                            kind: self.classify_drop_kind(&field.type_label, field.boxed),
                        });
                    }
                }
                Ok(DropPlan {
                    type_name: name.to_string(),
                    needs_drop: !steps.is_empty(),
                    steps,
                    variant_plans: Vec::new(),
                })
            }
            LayoutRepr::TaggedEnum(e) => {
                let mut variant_plans = Vec::new();
                for v in &e.variants {
                    let mut v_steps = Vec::new();
                    for field in v.fields.iter().rev() {
                        if field.needs_drop {
                            v_steps.push(DropStep {
                                field_name: field.name.clone(),
                                offset: e.payload_offset + field.offset,
                                kind: self.classify_drop_kind(&field.type_label, field.boxed),
                            });
                        }
                    }
                    variant_plans.push((v.name.clone(), v.discriminant, v_steps));
                }
                Ok(DropPlan {
                    type_name: name.to_string(),
                    needs_drop: true,
                    steps: Vec::new(),
                    variant_plans,
                })
            }
            _ => Ok(DropPlan {
                type_name: name.to_string(),
                needs_drop: layout.needs_drop,
                steps: Vec::new(),
                variant_plans: Vec::new(),
            }),
        }
    }

    fn classify_drop_kind(&self, type_label: &str, boxed: bool) -> DropKind {
        if boxed {
            return DropKind::CowRelease;
        }
        if type_label.ends_with('?') {
            return DropKind::OptionalDrop;
        }
        if type_label.starts_with('(') {
            return DropKind::TupleDrop;
        }
        if self.structs.contains_key(type_label) || self.errors.contains_key(type_label) {
            return DropKind::StructDrop(type_label.to_string());
        }
        if self.enums.contains_key(type_label) {
            return DropKind::EnumDrop(type_label.to_string());
        }
        DropKind::CowRelease
    }

    fn cow_handle(&self, pointee: impl Into<String>) -> TypeLayout {
        TypeLayout {
            size: self.abi.ptr_size(),
            align: self.abi.ptr_align(),
            needs_drop: true,
            has_null_niche: true,
            repr: LayoutRepr::CowHandle {
                pointee: pointee.into(),
            },
        }
    }

    fn layout_type_ref(
        &self,
        type_ref: &TypeRef,
        stack: &mut Vec<String>,
        in_enum_variant: bool,
    ) -> Result<TypeLayout, GraphemeError> {
        let (layout, _) = self.layout_type_ref_tracked(type_ref, stack, in_enum_variant)?;
        Ok(layout)
    }

    /// Returns `(TypeLayout, boxed_due_to_recursion)`.
    fn layout_type_ref_tracked(
        &self,
        type_ref: &TypeRef,
        stack: &mut Vec<String>,
        in_enum_variant: bool,
    ) -> Result<(TypeLayout, bool), GraphemeError> {
        match type_ref {
            TypeRef::Scalar(kind) => {
                let layout = match kind {
                    ScalarKind::None => TypeLayout {
                        size: 0,
                        align: 1,
                        needs_drop: false,
                        has_null_niche: false,
                        repr: LayoutRepr::Zst,
                    },
                    ScalarKind::Bool | ScalarKind::U8 | ScalarKind::I8 => TypeLayout {
                        size: 1,
                        align: 1,
                        needs_drop: false,
                        has_null_niche: false,
                        repr: LayoutRepr::Scalar { kind: *kind },
                    },
                    ScalarKind::U16 | ScalarKind::I16 => TypeLayout {
                        size: 2,
                        align: 2,
                        needs_drop: false,
                        has_null_niche: false,
                        repr: LayoutRepr::Scalar { kind: *kind },
                    },
                    ScalarKind::Char | ScalarKind::U32 | ScalarKind::I32 | ScalarKind::F32 => {
                        TypeLayout {
                            size: 4,
                            align: 4,
                            needs_drop: false,
                            has_null_niche: false,
                            repr: LayoutRepr::Scalar { kind: *kind },
                        }
                    }
                    ScalarKind::Int
                    | ScalarKind::Float
                    | ScalarKind::U64
                    | ScalarKind::I64
                    | ScalarKind::F64 => TypeLayout {
                        size: 8,
                        align: 8,
                        needs_drop: false,
                        has_null_niche: false,
                        repr: LayoutRepr::Scalar { kind: *kind },
                    },
                    ScalarKind::USize | ScalarKind::ISize => TypeLayout {
                        size: self.abi.ptr_size(),
                        align: self.abi.ptr_align(),
                        needs_drop: false,
                        has_null_niche: false,
                        repr: LayoutRepr::Scalar { kind: *kind },
                    },
                    ScalarKind::String => self.cow_handle("String"),
                    ScalarKind::Bytes => self.cow_handle("Bytes"),
                    ScalarKind::Any => self.cow_handle("Any"),
                    ScalarKind::Json => self.cow_handle("Json"),
                };
                Ok((layout, false))
            }
            TypeRef::List(elem) => Ok((
                self.cow_handle(format!("[{}]", crate::types::type_ref_label(elem))),
                false,
            )),
            TypeRef::Map(k, v) => Ok((
                self.cow_handle(format!(
                    "Map<{}, {}>",
                    crate::types::type_ref_label(k),
                    crate::types::type_ref_label(v)
                )),
                false,
            )),
            TypeRef::Set(elem) => Ok((
                self.cow_handle(format!("Set<{}>", crate::types::type_ref_label(elem))),
                false,
            )),
            TypeRef::Id(_) => Ok((self.cow_handle("String".to_string()), false)),
            TypeRef::Ref(inner) => {
                let is_fat_slice = matches!(
                    inner.as_ref(),
                    TypeRef::Scalar(ScalarKind::String | ScalarKind::Bytes) | TypeRef::List(_)
                );
                let label = crate::types::type_ref_label(inner);
                let layout = if is_fat_slice {
                    TypeLayout {
                        size: self.abi.ptr_size() * 2,
                        align: self.abi.ptr_align(),
                        needs_drop: false,
                        has_null_niche: true,
                        repr: LayoutRepr::FatRefView { elem: label },
                    }
                } else {
                    TypeLayout {
                        size: self.abi.ptr_size(),
                        align: self.abi.ptr_align(),
                        needs_drop: false,
                        has_null_niche: true,
                        repr: LayoutRepr::ThinRef { target: label },
                    }
                };
                Ok((layout, false))
            }
            TypeRef::Optional(inner) => {
                let (inner_layout, boxed) =
                    self.layout_type_ref_tracked(inner, stack, in_enum_variant)?;
                let layout = if inner_layout.has_null_niche {
                    TypeLayout {
                        size: inner_layout.size,
                        align: inner_layout.align,
                        needs_drop: inner_layout.needs_drop,
                        has_null_niche: false,
                        repr: LayoutRepr::OptionalNiche {
                            inner: Box::new(inner_layout),
                        },
                    }
                } else {
                    let payload_offset = align_up(1, inner_layout.align);
                    let align = inner_layout.align.max(1);
                    let size = align_up(payload_offset + inner_layout.size, align);
                    let needs_drop = inner_layout.needs_drop;
                    TypeLayout {
                        size,
                        align,
                        needs_drop,
                        has_null_niche: false,
                        repr: LayoutRepr::OptionalTagged {
                            payload_offset,
                            inner: Box::new(inner_layout),
                        },
                    }
                };
                Ok((layout, boxed))
            }
            TypeRef::Tuple(elems) => {
                if elems.is_empty() {
                    return Ok((
                        TypeLayout {
                            size: 0,
                            align: 1,
                            needs_drop: false,
                            has_null_niche: false,
                            repr: LayoutRepr::Zst,
                        },
                        false,
                    ));
                }
                let mut cursor = 0u64;
                let mut max_align = 1u64;
                let mut fields = Vec::with_capacity(elems.len());
                let mut any_drop = false;
                let mut any_boxed = false;
                for (i, elem) in elems.iter().enumerate() {
                    let (fl, boxed) = self.layout_type_ref_tracked(elem, stack, in_enum_variant)?;
                    let offset = align_up(cursor, fl.align);
                    cursor = offset + fl.size;
                    max_align = max_align.max(fl.align);
                    any_drop |= fl.needs_drop;
                    any_boxed |= boxed;
                    fields.push(FieldLayout {
                        name: i.to_string(),
                        offset,
                        size: fl.size,
                        align: fl.align,
                        needs_drop: fl.needs_drop,
                        boxed,
                        type_label: crate::types::type_ref_label(elem),
                    });
                }
                let size = align_up(cursor, max_align);
                let drop_order: Vec<usize> = fields
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(_, f)| f.needs_drop)
                    .map(|(i, _)| i)
                    .collect();
                Ok((
                    TypeLayout {
                        size,
                        align: max_align,
                        needs_drop: any_drop,
                        has_null_niche: false,
                        repr: LayoutRepr::Tuple(TupleLayout { fields, drop_order }),
                    },
                    any_boxed,
                ))
            }
            TypeRef::Generic { name, args } => {
                let label = crate::types::type_ref_label(&TypeRef::Generic {
                    name: name.clone(),
                    args: args.clone(),
                });
                Ok((self.cow_handle(label), false))
            }
            TypeRef::Named(name) => {
                // Break recursive ADT cycles by boxing the recursive edge behind a 1-word RC CowHandle.
                if stack.iter().any(|active| active == name) {
                    if in_enum_variant || self.enums.contains_key(name.as_str()) {
                        return Ok((self.cow_handle(name.as_str()), true));
                    }
                    return Err(GraphemeError::type_error(format!(
                        "infinite size cycle detected while computing native layout for struct '{}'",
                        name
                    )));
                }

                if let Some(s) = self.structs.get(name.as_str()) {
                    stack.push(name.clone());
                    let res = self.layout_struct(s, stack, in_enum_variant);
                    stack.pop();
                    return res.map(|l| (l, false));
                }
                if let Some(e) = self.enums.get(name.as_str()) {
                    stack.push(name.clone());
                    let res = self.layout_enum(e, stack);
                    stack.pop();
                    return res.map(|l| (l, false));
                }
                if let Some(err) = self.errors.get(name.as_str()) {
                    stack.push(name.clone());
                    let res = self.layout_error(err, stack, in_enum_variant);
                    stack.pop();
                    return res.map(|l| (l, false));
                }

                // External / opaque named type defaults to an RC handle.
                Ok((self.cow_handle(name.as_str()), false))
            }
        }
    }

    fn layout_struct(
        &self,
        def: &HirStructDef,
        stack: &mut Vec<String>,
        in_enum_variant: bool,
    ) -> Result<TypeLayout, GraphemeError> {
        let (fields, size, align, any_drop) =
            self.layout_field_list(&def.fields, stack, in_enum_variant)?;
        let drop_order: Vec<String> = fields
            .iter()
            .rev()
            .filter(|f| f.needs_drop)
            .map(|f| f.name.clone())
            .collect();
        Ok(TypeLayout {
            size,
            align,
            needs_drop: any_drop,
            has_null_niche: false,
            repr: LayoutRepr::Struct(StructLayout {
                name: def.name.clone(),
                is_ref: def.is_ref,
                fields,
                drop_order,
            }),
        })
    }

    fn layout_error(
        &self,
        def: &HirErrorDef,
        stack: &mut Vec<String>,
        in_enum_variant: bool,
    ) -> Result<TypeLayout, GraphemeError> {
        let (fields, size, align, any_drop) =
            self.layout_field_list(&def.fields, stack, in_enum_variant)?;
        let drop_order: Vec<String> = fields
            .iter()
            .rev()
            .filter(|f| f.needs_drop)
            .map(|f| f.name.clone())
            .collect();
        Ok(TypeLayout {
            size,
            align,
            needs_drop: any_drop,
            has_null_niche: false,
            repr: LayoutRepr::Struct(StructLayout {
                name: def.name.clone(),
                is_ref: false,
                fields,
                drop_order,
            }),
        })
    }

    fn layout_field_list(
        &self,
        hir_fields: &[crate::hir::HirStructField],
        stack: &mut Vec<String>,
        in_enum_variant: bool,
    ) -> Result<(Vec<FieldLayout>, u64, u64, bool), GraphemeError> {
        let mut cursor = 0u64;
        let mut max_align = 1u64;
        let mut fields = Vec::with_capacity(hir_fields.len());
        let mut any_drop = false;
        for f in hir_fields {
            let effective_type = if f.optional && !matches!(f.type_ref, TypeRef::Optional(_)) {
                TypeRef::Optional(Box::new(f.type_ref.clone()))
            } else {
                f.type_ref.clone()
            };
            let (fl, boxed) =
                self.layout_type_ref_tracked(&effective_type, stack, in_enum_variant)?;
            let offset = align_up(cursor, fl.align);
            cursor = offset + fl.size;
            max_align = max_align.max(fl.align);
            any_drop |= fl.needs_drop;
            fields.push(FieldLayout {
                name: f.name.clone(),
                offset,
                size: fl.size,
                align: fl.align,
                needs_drop: fl.needs_drop,
                boxed,
                type_label: crate::types::type_ref_label(&effective_type),
            });
        }
        let size = align_up(cursor, max_align);
        Ok((fields, size, max_align, any_drop))
    }

    fn layout_enum(
        &self,
        def: &HirEnumDef,
        stack: &mut Vec<String>,
    ) -> Result<TypeLayout, GraphemeError> {
        let variant_count = if def.variants.is_empty() {
            def.members.len()
        } else {
            def.variants.len()
        };
        let (tag_size, tag_align) = discriminant_layout(variant_count);

        if def.is_unit_only() {
            return Ok(TypeLayout {
                size: tag_size,
                align: tag_align,
                needs_drop: false,
                has_null_niche: false,
                repr: if tag_size == 0 {
                    LayoutRepr::Zst
                } else {
                    LayoutRepr::UnitEnum {
                        name: def.name.clone(),
                        discriminant_size: tag_size,
                        variant_count,
                    }
                },
            });
        }

        let mut variants = Vec::with_capacity(def.variants.len());
        let mut boxed_edges = Vec::new();
        let mut max_payload_size = 0u64;
        let mut max_payload_align = 1u64;
        let mut any_drop = false;

        for (disc, variant) in def.variants.iter().enumerate() {
            let mut fields = Vec::new();
            let mut cursor = 0u64;
            let mut v_align = 1u64;

            match &variant.kind {
                EnumVariantKind::Unit => {}
                EnumVariantKind::Tuple(elems) => {
                    for (i, elem) in elems.iter().enumerate() {
                        let (fl, boxed) = self.layout_type_ref_tracked(elem, stack, true)?;
                        let offset = align_up(cursor, fl.align);
                        cursor = offset + fl.size;
                        v_align = v_align.max(fl.align);
                        any_drop |= fl.needs_drop;
                        let field_name = i.to_string();
                        let type_label = crate::types::type_ref_label(elem);
                        if boxed {
                            boxed_edges.push(BoxedRecursiveEdge {
                                enum_name: def.name.clone(),
                                variant_name: variant.name.clone(),
                                field_name: field_name.clone(),
                                target_type: type_label.clone(),
                            });
                        }
                        fields.push(FieldLayout {
                            name: field_name,
                            offset,
                            size: fl.size,
                            align: fl.align,
                            needs_drop: fl.needs_drop,
                            boxed,
                            type_label,
                        });
                    }
                }
                EnumVariantKind::Record(rec_fields) => {
                    for rf in rec_fields {
                        let effective =
                            if rf.optional && !matches!(rf.type_ref, TypeRef::Optional(_)) {
                                TypeRef::Optional(Box::new(rf.type_ref.clone()))
                            } else {
                                rf.type_ref.clone()
                            };
                        let (fl, boxed) = self.layout_type_ref_tracked(&effective, stack, true)?;
                        let offset = align_up(cursor, fl.align);
                        cursor = offset + fl.size;
                        v_align = v_align.max(fl.align);
                        any_drop |= fl.needs_drop;
                        let type_label = crate::types::type_ref_label(&effective);
                        if boxed {
                            boxed_edges.push(BoxedRecursiveEdge {
                                enum_name: def.name.clone(),
                                variant_name: variant.name.clone(),
                                field_name: rf.name.clone(),
                                target_type: type_label.clone(),
                            });
                        }
                        fields.push(FieldLayout {
                            name: rf.name.clone(),
                            offset,
                            size: fl.size,
                            align: fl.align,
                            needs_drop: fl.needs_drop,
                            boxed,
                            type_label,
                        });
                    }
                }
            }

            let payload_size = align_up(cursor, v_align);
            max_payload_size = max_payload_size.max(payload_size);
            max_payload_align = max_payload_align.max(v_align);
            let drop_order: Vec<String> = fields
                .iter()
                .rev()
                .filter(|f| f.needs_drop)
                .map(|f| f.name.clone())
                .collect();
            variants.push(VariantLayout {
                name: variant.name.clone(),
                discriminant: disc as u32,
                payload_size,
                payload_align: v_align,
                fields,
                drop_order,
            });
        }

        let payload_offset = align_up(tag_size, max_payload_align);
        let total_align = tag_align.max(max_payload_align);
        let total_size = align_up(payload_offset + max_payload_size, total_align);

        Ok(TypeLayout {
            size: total_size,
            align: total_align,
            needs_drop: any_drop,
            has_null_niche: false,
            repr: LayoutRepr::TaggedEnum(EnumLayout {
                name: def.name.clone(),
                tag_size,
                tag_align,
                payload_offset,
                variants,
                boxed_recursive_edges: boxed_edges,
            }),
        })
    }
}

const fn discriminant_layout(variant_count: usize) -> (u64, u64) {
    if variant_count <= 1 {
        (0, 1)
    } else if variant_count <= 256 {
        (1, 1)
    } else if variant_count <= 65_536 {
        (2, 2)
    } else {
        (4, 4)
    }
}
