#ifndef GRAPHEME_RT_H
#define GRAPHEME_RT_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef enum {
    GR_NONE = 0,
    GR_VOID = 1,
    GR_BOOL = 2,
    GR_INT = 3,
    GR_FLOAT = 4,
    GR_CHAR = 5,
    GR_STR = 6,
    GR_LIST = 7,
    GR_MAP = 8,
    GR_SET = 9,
    GR_OBJ = 10,
    GR_U8 = 11,
    GR_U16 = 12,
    GR_U32 = 13,
    GR_U64 = 14,
    GR_USIZE = 15,
    GR_I8 = 16,
    GR_I16 = 17,
    GR_I32 = 18,
    GR_ISIZE = 19,
    GR_F32 = 20
} GrTag;

typedef struct GrStr GrStr;
typedef struct GrList GrList;
typedef struct GrMap GrMap;
typedef struct GrObj GrObj;

typedef struct {
    GrTag tag;
    union {
        bool b;
        int64_t i;
        uint64_t u;
        double f;
        float f32;
        uint32_t ch;
        GrStr *str;
        GrList *list;
        GrMap *map;
        GrObj *obj;
    } as;
} GrVal;

struct GrStr {
    uint64_t rc;
    size_t byte_len;
    size_t char_len;
    bool is_ascii;
    char *data;
};

struct GrList {
    uint64_t rc;
    size_t len;
    size_t cap;
    GrVal *items;
};

typedef struct {
    GrVal key;
    GrVal val;
    bool occupied;
} GrMapEntry;

struct GrMap {
    uint64_t rc;
    size_t len;
    size_t entry_len;
    size_t entry_cap;
    GrMapEntry *entries;
    /* Open-addressing hash index into `entries` (+1 stored; 0 = empty, -1 = tombstone). */
    size_t bucket_cap;
    int64_t *buckets;
};

struct GrObj {
    uint64_t rc;
    const char *variant_tag; /* NULL for plain struct, "$tuple" for tuple, "Enum::Var" for enum */
    size_t field_count;
    const char **field_names; /* NULL for tuple/tuple-variant */
    GrVal *fields;
};

/* ── Constructors ──────────────────────────────────────────────────────── */

static inline GrVal gr_none(void) {
    GrVal v;
    v.tag = GR_NONE;
    v.as.i = 0;
    return v;
}

static inline GrVal gr_void(void) {
    GrVal v;
    v.tag = GR_VOID;
    v.as.i = 0;
    return v;
}

static inline GrVal gr_bool(bool b) {
    GrVal v;
    v.tag = GR_BOOL;
    v.as.b = b;
    return v;
}

static inline GrVal gr_int(int64_t i) {
    GrVal v;
    v.tag = GR_INT;
    v.as.i = i;
    return v;
}

static inline GrVal gr_float(double f) {
    GrVal v;
    v.tag = GR_FLOAT;
    v.as.f = f;
    return v;
}

static inline GrVal gr_f32(float f) {
    GrVal v;
    v.tag = GR_F32;
    v.as.f32 = f;
    return v;
}

static inline GrVal gr_char(uint32_t ch) {
    GrVal v;
    v.tag = GR_CHAR;
    v.as.ch = ch;
    return v;
}

GrVal gr_sized_int(GrTag tag, uint64_t bits);
GrVal gr_coerce_sized(GrVal v, GrTag target);
GrVal gr_cast(GrVal v, GrTag target);

GrVal gr_retain(GrVal v);
void gr_dec_rc(GrVal v);

/* ── Strings & Chars ───────────────────────────────────────────────────── */

GrVal gr_str_new(const char *cstr);
GrVal gr_str_from_len(const char *ptr, size_t byte_len);
GrVal gr_str_concat(GrVal a, GrVal b);
GrVal gr_str_len(GrVal s);
GrVal gr_str_byte_len(GrVal s);
GrVal gr_str_is_empty(GrVal s);
GrVal gr_str_char_at(GrVal s, GrVal idx);
GrVal gr_str_byte_at(GrVal s, GrVal idx);
GrVal gr_str_char_at_byte(GrVal s, GrVal idx);
GrVal gr_str_next_char_offset(GrVal s, GrVal idx);
GrVal gr_str_slice_bytes(GrVal s, GrVal start, GrVal end);
GrVal gr_str_slice_chars(GrVal s, GrVal start, GrVal end);
GrVal gr_str_slice_ref(GrVal s, GrVal start, GrVal end);
GrVal gr_str_contains(GrVal s, GrVal needle);
GrVal gr_str_starts_with(GrVal s, GrVal prefix);
GrVal gr_str_ends_with(GrVal s, GrVal suffix);
GrVal gr_str_trim(GrVal s);
GrVal gr_str_chars(GrVal s);
GrVal gr_str_split(GrVal s, GrVal sep);
GrVal gr_str_lines(GrVal s);

GrVal gr_char_is_ascii_digit(GrVal c);
GrVal gr_char_is_ascii_alpha(GrVal c);
GrVal gr_char_is_ascii_alnum(GrVal c);
GrVal gr_char_is_whitespace(GrVal c);
GrVal gr_char_from_int(GrVal n);
GrVal gr_char_to_int(GrVal c);
GrVal gr_to_string(GrVal v);

/* ── Lists (COW) ───────────────────────────────────────────────────────── */

GrVal gr_list_new(size_t count, const GrVal *items);
GrVal gr_list_len(GrVal list);
GrVal gr_list_is_empty(GrVal list);
GrVal gr_list_get(GrVal list, GrVal idx);
GrVal gr_list_first(GrVal list);
GrVal gr_list_last(GrVal list);
GrVal gr_list_push(GrVal list, GrVal item);
GrVal gr_list_set(GrVal list, GrVal idx, GrVal item);

/* ── Maps & Sets (COW, Deterministic Order, O(1) Lookup) ───────────────── */

GrVal gr_map_new(size_t count, const GrVal *keys, const GrVal *vals);
GrVal gr_map_get(GrVal map, GrVal key);
GrVal gr_map_has(GrVal map, GrVal key);
GrVal gr_map_set(GrVal map, GrVal key, GrVal val);
GrVal gr_map_remove(GrVal map, GrVal key);
GrVal gr_map_keys(GrVal map);
GrVal gr_map_values(GrVal map);
GrVal gr_map_len(GrVal map);
GrVal gr_map_is_empty(GrVal map);

GrVal gr_set_new(size_t count, const GrVal *items);
GrVal gr_set_has(GrVal set, GrVal item);
GrVal gr_set_insert(GrVal set, GrVal item);
GrVal gr_set_remove(GrVal set, GrVal item);
GrVal gr_set_to_list(GrVal set);
GrVal gr_set_len(GrVal set);
GrVal gr_set_is_empty(GrVal set);
GrVal gr_set_union(GrVal a, GrVal b);
GrVal gr_set_intersect(GrVal a, GrVal b);
GrVal gr_set_diff(GrVal a, GrVal b);

/* ── Structs, Tuples & Tagged Enum Variants (COW) ──────────────────────── */

GrVal gr_struct_new(size_t count, const char **names, const GrVal *vals);
GrVal gr_tuple_new(size_t count, const GrVal *vals);
GrVal gr_variant_unit(const char *tag);
GrVal gr_variant_tuple(const char *tag, size_t count, const GrVal *vals);
GrVal gr_variant_record(const char *tag, size_t count, const char **names, const GrVal *vals);

bool gr_is_variant(GrVal v, const char *tag);
GrVal gr_error_new(const char *name, size_t count, const char **names, const GrVal *vals);
bool gr_is_error(GrVal v);
bool gr_is_error_named(GrVal v, const char *name);
void gr_panic_error(GrVal err);
GrVal gr_field_get(GrVal obj, const char *name);
GrVal gr_field_set(GrVal obj, const char *name, GrVal val);
GrVal gr_field_set_owned(GrVal obj, const char *name, GrVal val);
GrVal gr_field_take(GrVal *obj_ptr, const char *name);
GrVal gr_tuple_get(GrVal obj, size_t idx);

/* ── Operators & Runtime Guards ────────────────────────────────────────── */

bool gr_val_eq(GrVal a, GrVal b);
GrVal gr_eq(GrVal a, GrVal b);
GrVal gr_ne(GrVal a, GrVal b);
GrVal gr_add(GrVal a, GrVal b);
GrVal gr_sub(GrVal a, GrVal b);
GrVal gr_mul(GrVal a, GrVal b);
GrVal gr_div(GrVal a, GrVal b);
GrVal gr_rem(GrVal a, GrVal b);
GrVal gr_lt(GrVal a, GrVal b);
GrVal gr_le(GrVal a, GrVal b);
GrVal gr_gt(GrVal a, GrVal b);
GrVal gr_ge(GrVal a, GrVal b);
GrVal gr_not(GrVal a);
GrVal gr_neg(GrVal a);
GrVal gr_bit_not(GrVal a);
GrVal gr_bit_and(GrVal a, GrVal b);
GrVal gr_bit_or(GrVal a, GrVal b);
GrVal gr_bit_xor(GrVal a, GrVal b);
GrVal gr_shl(GrVal a, GrVal b);
GrVal gr_shr(GrVal a, GrVal b);

static inline bool gr_truthy(GrVal v) {
    return v.tag == GR_BOOL && v.as.b;
}

static inline bool gr_is_none(GrVal v) {
    return v.tag == GR_NONE;
}

void gr_assert_cond(GrVal cond, const char *msg);
void gr_trap_max_loop(int64_t limit);
void gr_panic(const char *msg);

/* ── Generic Builtin Method Dispatch ───────────────────────────────────── */

GrVal gr_builtin_method0(GrVal recv, const char *method);
GrVal gr_builtin_method1(GrVal recv, const char *method, GrVal a0);
GrVal gr_builtin_method2(GrVal recv, const char *method, GrVal a0, GrVal a1);

/* ── For-Loop Iterable Adapter ─────────────────────────────────────────── */

GrVal gr_iter_to_list(GrVal iterable);

/* ── Native Host I/O Helpers (for Standalone CLI Binaries) ─────────────── */

GrVal gr_read_file(const char *path);
bool gr_write_file(const char *path, GrVal content);
void gr_print_val(GrVal v);

#endif /* GRAPHEME_RT_H */
