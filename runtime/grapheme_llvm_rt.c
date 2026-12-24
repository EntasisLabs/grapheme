/*
 * Grapheme Unboxed Native LLVM Runtime Shim (RFC-0015 / Slices 1 & 2)
 *
 * Strict-C99 runtime linked alongside LLVM 18+ IR (.ll) emitted by
 * compiler/llvm.gr. Zero GrVal boxing: all functions accept/return native
 * unboxed ABI scalars and opaque pointers.
 */

#include <ctype.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* ── Panic & Guards ────────────────────────────────────────────────────── */

void gr_rt_panic(const char *msg) {
    fprintf(stderr, "grapheme runtime panic: %s\n", msg ? msg : "unknown error");
    exit(1);
}

void gr_rt_trap_max_loop(int64_t limit) {
    fprintf(stderr, "grapheme runtime error: @max(%lld) loop bound exceeded\n", (long long)limit);
    exit(2);
}

void gr_rt_assert_cond(bool cond, const char *msg) {
    if (!cond) {
        gr_rt_panic(msg ? msg : "assertion failed");
    }
}

/* ── Fast Bump-Slab Allocator (Recursive Boxes & COW Objects) ──────────── */

#define GR_LL_SLAB_SIZE (4u * 1024u * 1024u)

static unsigned char *gr_ll_slab_cur = NULL;
static size_t gr_ll_slab_rem = 0;

static void *gr_ll_alloc(size_t n) {
    if (n == 0) n = 1;
    size_t aligned = (n + 7u) & ~(size_t)7u;
    if (aligned <= 65536u) {
        if (aligned > gr_ll_slab_rem) {
            gr_ll_slab_cur = (unsigned char *)malloc(GR_LL_SLAB_SIZE);
            if (!gr_ll_slab_cur) gr_rt_panic("out of memory");
            gr_ll_slab_rem = GR_LL_SLAB_SIZE;
        }
        void *p = gr_ll_slab_cur;
        gr_ll_slab_cur += aligned;
        gr_ll_slab_rem -= aligned;
        return p;
    }
    void *p = malloc(aligned);
    if (!p) gr_rt_panic("out of memory");
    return p;
}

static void *gr_ll_calloc(size_t count, size_t size) {
    size_t total = count * size;
    if (total == 0) total = 1;
    void *p = gr_ll_alloc(total);
    memset(p, 0, total);
    return p;
}

void *gr_rt_box_alloc(int64_t bytes) {
    if (bytes <= 0) bytes = 8;
    return gr_ll_alloc((size_t)bytes);
}

/* ── UTF-8 Helpers ─────────────────────────────────────────────────────── */

static size_t gr_ll_utf8_decode_one(const char *s, size_t len, uint32_t *out_cp) {
    if (len == 0) {
        *out_cp = 0;
        return 0;
    }
    unsigned char b0 = (unsigned char)s[0];
    if (b0 < 0x80u) {
        *out_cp = b0;
        return 1;
    } else if ((b0 & 0xE0u) == 0xC0u && len >= 2) {
        *out_cp = ((uint32_t)(b0 & 0x1Fu) << 6) | (uint32_t)((unsigned char)s[1] & 0x3Fu);
        return 2;
    } else if ((b0 & 0xF0u) == 0xE0u && len >= 3) {
        *out_cp = ((uint32_t)(b0 & 0x0Fu) << 12) |
                  ((uint32_t)((unsigned char)s[1] & 0x3Fu) << 6) |
                  (uint32_t)((unsigned char)s[2] & 0x3Fu);
        return 3;
    } else if ((b0 & 0xF8u) == 0xF0u && len >= 4) {
        *out_cp = ((uint32_t)(b0 & 0x07u) << 18) |
                  ((uint32_t)((unsigned char)s[1] & 0x3Fu) << 12) |
                  ((uint32_t)((unsigned char)s[2] & 0x3Fu) << 6) |
                  (uint32_t)((unsigned char)s[3] & 0x3Fu);
        return 4;
    }
    *out_cp = b0;
    return 1;
}

static size_t gr_ll_utf8_encode_one(uint32_t cp, char out[4]) {
    if (cp < 0x80u) {
        out[0] = (char)cp;
        return 1;
    } else if (cp < 0x800u) {
        out[0] = (char)(0xC0u | (cp >> 6));
        out[1] = (char)(0x80u | (cp & 0x3Fu));
        return 2;
    } else if (cp < 0x10000u) {
        out[0] = (char)(0xE0u | (cp >> 12));
        out[1] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        out[2] = (char)(0x80u | (cp & 0x3Fu));
        return 3;
    } else {
        out[0] = (char)(0xF0u | (cp >> 18));
        out[1] = (char)(0x80u | ((cp >> 12) & 0x3Fu));
        out[2] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        out[3] = (char)(0x80u | (cp & 0x3Fu));
        return 4;
    }
}

/* ── Unboxed Printing & Saturating Float->Int Helpers ──────────────────── */

void gr_rt_print_i64(int64_t v) {
    printf("%lld\n", (long long)v);
}

void gr_rt_print_u64(uint64_t v) {
    printf("%llu\n", (unsigned long long)v);
}

void gr_rt_print_f64(double v) {
    printf("%g\n", v);
}

void gr_rt_print_bool(bool v) {
    puts(v ? "true" : "false");
}

void gr_rt_print_char(uint32_t cp) {
    char out[4];
    size_t n = gr_ll_utf8_encode_one(cp, out);
    fwrite(out, 1, n, stdout);
    fputc('\n', stdout);
}

void gr_rt_print_none(void) {
    puts("None");
}

void gr_rt_print_void(void) {
    /* intentional no-op */
}

uint64_t gr_rt_f64_to_u64_sat(double d, uint32_t width) {
    if (d != d || d <= 0.0) return 0ULL;
    if (width >= 64u) {
        if (d >= 18446744073709551616.0) return UINT64_MAX;
        return (uint64_t)d;
    }
    uint64_t max_u = (1ULL << width) - 1ULL;
    if (d >= (double)max_u) return max_u;
    return (uint64_t)d;
}

int64_t gr_rt_f64_to_i64_sat(double d, uint32_t width) {
    if (d != d) return 0;
    if (width >= 64u) {
        if (d <= -9223372036854775808.0) return INT64_MIN;
        if (d >= 9223372036854775808.0) return INT64_MAX;
        return (int64_t)d;
    }
    int64_t min_v = -(int64_t)(1ULL << (width - 1u));
    int64_t max_v = (int64_t)((1ULL << (width - 1u)) - 1ULL);
    if (d <= (double)min_v) return min_v;
    if (d >= (double)max_v) return max_v;
    return (int64_t)d;
}

/* ── Unboxed String (Immutable / Refcounted UTF-8) ─────────────────────── */

typedef struct {
    uint64_t rc;
    size_t byte_len;
    size_t char_len;
    bool is_ascii;
    char *data;
} GrLlStr;

typedef struct {
    uint64_t rc;
    size_t elem_size;
    size_t len;
    size_t cap;
    uint8_t *data;
} GrLlList;

GrLlList *gr_rt_list_new(int64_t elem_size, int64_t count, const void *init_buf);
GrLlList *gr_rt_list_push(GrLlList *list, const void *elem_ptr);

GrLlStr *gr_rt_str_from_len(const char *ptr, int64_t byte_len) {
    if (byte_len < 0) byte_len = 0;
    size_t blen = (size_t)byte_len;
    GrLlStr *s = (GrLlStr *)gr_ll_alloc(sizeof(GrLlStr));
    s->rc = 1;
    s->byte_len = blen;
    s->data = (char *)gr_ll_alloc(blen + 1);
    if (blen > 0 && ptr) {
        memcpy(s->data, ptr, blen);
    }
    s->data[blen] = '\0';

    bool ascii = true;
    size_t chars = 0;
    size_t i = 0;
    while (i < blen) {
        unsigned char b = (unsigned char)s->data[i];
        if (b < 0x80u) {
            i += 1;
            chars += 1;
        } else {
            ascii = false;
            uint32_t cp = 0;
            size_t step = gr_ll_utf8_decode_one(s->data + i, blen - i, &cp);
            i += (step > 0 ? step : 1);
            chars += 1;
        }
    }
    s->is_ascii = ascii;
    s->char_len = chars;
    return s;
}

GrLlStr *gr_rt_str_new(const char *cstr) {
    if (!cstr) return gr_rt_str_from_len("", 0);
    return gr_rt_str_from_len(cstr, (int64_t)strlen(cstr));
}

void gr_rt_print_str(const GrLlStr *s) {
    if (s && s->byte_len > 0) {
        fwrite(s->data, 1, s->byte_len, stdout);
    }
    fputc('\n', stdout);
}

GrLlStr *gr_rt_str_concat(const GrLlStr *a, const GrLlStr *b) {
    if (!a) a = gr_rt_str_from_len("", 0);
    if (!b) b = gr_rt_str_from_len("", 0);
    size_t al = a->byte_len;
    size_t bl = b->byte_len;
    GrLlStr *s = (GrLlStr *)gr_ll_alloc(sizeof(GrLlStr));
    s->rc = 1;
    s->byte_len = al + bl;
    s->char_len = a->char_len + b->char_len;
    s->is_ascii = a->is_ascii && b->is_ascii;
    s->data = (char *)gr_ll_alloc(s->byte_len + 1);
    if (al > 0) memcpy(s->data, a->data, al);
    if (bl > 0) memcpy(s->data + al, b->data, bl);
    s->data[s->byte_len] = '\0';
    return s;
}

bool gr_rt_str_eq(const GrLlStr *a, const GrLlStr *b) {
    if (a == b) return true;
    if (!a || !b) return false;
    if (a->byte_len != b->byte_len) return false;
    return memcmp(a->data, b->data, a->byte_len) == 0;
}

int32_t gr_rt_str_cmp(const GrLlStr *a, const GrLlStr *b) {
    if (a == b) return 0;
    if (!a) return -1;
    if (!b) return 1;
    int c = strcmp(a->data, b->data);
    return c < 0 ? -1 : (c > 0 ? 1 : 0);
}

int64_t gr_rt_str_len(const GrLlStr *s) {
    return s ? (int64_t)s->char_len : 0;
}

int64_t gr_rt_str_byte_len(const GrLlStr *s) {
    return s ? (int64_t)s->byte_len : 0;
}

bool gr_rt_str_is_empty(const GrLlStr *s) {
    return !s || s->byte_len == 0;
}

bool gr_rt_str_char_at(const GrLlStr *s, int64_t idx, uint32_t *out_cp) {
    if (!s || idx < 0) return false;
    size_t target = (size_t)idx;
    if (target >= s->char_len) return false;
    if (s->is_ascii) {
        *out_cp = (uint32_t)(unsigned char)s->data[target];
        return true;
    }
    size_t i = 0;
    size_t c = 0;
    while (i < s->byte_len) {
        uint32_t cp = 0;
        size_t step = gr_ll_utf8_decode_one(s->data + i, s->byte_len - i, &cp);
        if (c == target) {
            *out_cp = cp;
            return true;
        }
        i += (step > 0 ? step : 1);
        c += 1;
    }
    return false;
}

bool gr_rt_str_byte_at(const GrLlStr *s, int64_t idx, int64_t *out_byte) {
    if (!s || idx < 0 || (size_t)idx >= s->byte_len) return false;
    *out_byte = (int64_t)(unsigned char)s->data[(size_t)idx];
    return true;
}

bool gr_rt_str_char_at_byte(const GrLlStr *s, int64_t idx, uint32_t *out_cp) {
    if (!s || idx < 0 || (size_t)idx >= s->byte_len) return false;
    size_t off = (size_t)idx;
    unsigned char b = (unsigned char)s->data[off];
    if ((b & 0xC0u) == 0x80u) return false;
    gr_ll_utf8_decode_one(s->data + off, s->byte_len - off, out_cp);
    return true;
}

bool gr_rt_str_next_char_offset(const GrLlStr *s, int64_t idx, int64_t *out_off) {
    if (!s || idx < 0 || (size_t)idx >= s->byte_len) return false;
    size_t off = (size_t)idx;
    unsigned char b = (unsigned char)s->data[off];
    if ((b & 0xC0u) == 0x80u) return false;
    uint32_t cp = 0;
    size_t step = gr_ll_utf8_decode_one(s->data + off, s->byte_len - off, &cp);
    *out_off = (int64_t)(off + (step > 0 ? step : 1));
    return true;
}

GrLlStr *gr_rt_str_slice_chars(const GrLlStr *s, int64_t start, int64_t end) {
    if (!s) return gr_rt_str_from_len("", 0);
    if (start < 0) start = 0;
    if (end < 0) end = 0;
    if (start >= end) return gr_rt_str_from_len("", 0);
    if (s->is_ascii) {
        size_t s0 = (size_t)start;
        size_t e0 = (size_t)end;
        if (s0 >= s->byte_len) return gr_rt_str_from_len("", 0);
        if (e0 > s->byte_len) e0 = s->byte_len;
        return gr_rt_str_from_len(s->data + s0, (int64_t)(e0 - s0));
    }
    size_t i = 0;
    size_t c = 0;
    size_t bs = s->byte_len;
    size_t be = s->byte_len;
    while (i < s->byte_len) {
        if (c == (size_t)start) bs = i;
        if (c == (size_t)end) {
            be = i;
            break;
        }
        uint32_t cp = 0;
        size_t step = gr_ll_utf8_decode_one(s->data + i, s->byte_len - i, &cp);
        i += (step > 0 ? step : 1);
        c += 1;
    }
    if (bs >= be) return gr_rt_str_from_len("", 0);
    return gr_rt_str_from_len(s->data + bs, (int64_t)(be - bs));
}

bool gr_rt_str_slice_bytes(const GrLlStr *s, int64_t start, int64_t end, GrLlStr **out_str) {
    if (!s || start < 0 || end < start || (size_t)end > s->byte_len) return false;
    *out_str = gr_rt_str_from_len(s->data + start, end - start);
    return true;
}

GrLlStr *gr_rt_str_slice_ref(const GrLlStr *s, int64_t start, int64_t end) {
    GrLlStr *res = NULL;
    if (!gr_rt_str_slice_bytes(s, start, end, &res)) {
        return gr_rt_str_from_len("", 0);
    }
    return res;
}

bool gr_rt_str_contains(const GrLlStr *s, const GrLlStr *needle) {
    if (!s || !needle) return false;
    return strstr(s->data, needle->data) != NULL;
}

bool gr_rt_str_starts_with(const GrLlStr *s, const GrLlStr *prefix) {
    if (!s || !prefix) return false;
    if (prefix->byte_len > s->byte_len) return false;
    return memcmp(s->data, prefix->data, prefix->byte_len) == 0;
}

bool gr_rt_str_ends_with(const GrLlStr *s, const GrLlStr *suffix) {
    if (!s || !suffix) return false;
    if (suffix->byte_len > s->byte_len) return false;
    return memcmp(s->data + (s->byte_len - suffix->byte_len), suffix->data, suffix->byte_len) == 0;
}

GrLlStr *gr_rt_str_trim(const GrLlStr *s) {
    if (!s) return gr_rt_str_from_len("", 0);
    size_t st = 0;
    size_t en = s->byte_len;
    while (st < en && isspace((unsigned char)s->data[st])) st++;
    while (en > st && isspace((unsigned char)s->data[en - 1])) en--;
    return gr_rt_str_from_len(s->data + st, (int64_t)(en - st));
}

GrLlList *gr_rt_str_chars(const GrLlStr *s) {
    GrLlList *out = gr_rt_list_new((int64_t)sizeof(uint32_t), 0, NULL);
    if (!s) return out;
    size_t i = 0;
    while (i < s->byte_len) {
        uint32_t cp = 0;
        size_t step = gr_ll_utf8_decode_one(s->data + i, s->byte_len - i, &cp);
        out = gr_rt_list_push(out, &cp);
        i += (step > 0 ? step : 1);
    }
    return out;
}

GrLlList *gr_rt_str_split(const GrLlStr *s, const GrLlStr *sep) {
    GrLlList *out = gr_rt_list_new((int64_t)sizeof(GrLlStr *), 0, NULL);
    if (!s || !sep) return out;
    if (sep->byte_len == 0) {
        return gr_rt_list_push(out, &s);
    }
    const char *cur = s->data;
    const char *found = NULL;
    while ((found = strstr(cur, sep->data)) != NULL) {
        GrLlStr *part = gr_rt_str_from_len(cur, (int64_t)(found - cur));
        out = gr_rt_list_push(out, &part);
        cur = found + sep->byte_len;
    }
    GrLlStr *tail = gr_rt_str_new(cur);
    return gr_rt_list_push(out, &tail);
}

GrLlList *gr_rt_str_lines(const GrLlStr *s) {
    GrLlStr *nl = gr_rt_str_from_len("\n", 1);
    return gr_rt_str_split(s, nl);
}

/* ── Primitive to_string & Char Predicates ─────────────────────────────── */

GrLlStr *gr_rt_i64_to_str(int64_t v) {
    char buf[64];
    snprintf(buf, sizeof(buf), "%lld", (long long)v);
    return gr_rt_str_new(buf);
}

GrLlStr *gr_rt_u64_to_str(uint64_t v) {
    char buf[64];
    snprintf(buf, sizeof(buf), "%llu", (unsigned long long)v);
    return gr_rt_str_new(buf);
}

GrLlStr *gr_rt_f64_to_str(double v) {
    char buf[64];
    snprintf(buf, sizeof(buf), "%g", v);
    return gr_rt_str_new(buf);
}

GrLlStr *gr_rt_bool_to_str(bool v) {
    return gr_rt_str_new(v ? "true" : "false");
}

GrLlStr *gr_rt_char_to_str(uint32_t cp) {
    char tmp[4];
    size_t n = gr_ll_utf8_encode_one(cp, tmp);
    return gr_rt_str_from_len(tmp, (int64_t)n);
}

bool gr_rt_char_is_ascii_digit(uint32_t ch) {
    return ch >= '0' && ch <= '9';
}

bool gr_rt_char_is_ascii_alpha(uint32_t ch) {
    return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z');
}

bool gr_rt_char_is_ascii_alnum(uint32_t ch) {
    return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9');
}

bool gr_rt_char_is_whitespace(uint32_t ch) {
    return ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\f' || ch == '\v';
}

/* ── Unboxed Contiguous COW List<T> ────────────────────────────────────── */

static GrLlList *gr_ll_list_clone(const GrLlList *src, size_t min_cap) {
    size_t cap = src->cap > min_cap ? src->cap : min_cap;
    if (cap < 4) cap = 4;
    GrLlList *dst = (GrLlList *)gr_ll_alloc(sizeof(GrLlList));
    dst->rc = 1;
    dst->elem_size = src->elem_size;
    dst->len = src->len;
    dst->cap = cap;
    dst->data = (uint8_t *)gr_ll_alloc(cap * src->elem_size);
    if (src->len > 0) {
        memcpy(dst->data, src->data, src->len * src->elem_size);
    }
    return dst;
}

GrLlList *gr_rt_list_new(int64_t elem_size, int64_t count, const void *init_buf) {
    size_t esz = elem_size > 0 ? (size_t)elem_size : 1;
    size_t cnt = count > 0 ? (size_t)count : 0;
    size_t cap = cnt > 4 ? cnt : 4;
    GrLlList *l = (GrLlList *)gr_ll_alloc(sizeof(GrLlList));
    l->rc = 1;
    l->elem_size = esz;
    l->len = cnt;
    l->cap = cap;
    l->data = (uint8_t *)gr_ll_alloc(cap * esz);
    if (cnt > 0 && init_buf) {
        memcpy(l->data, init_buf, cnt * esz);
    }
    return l;
}

GrLlList *gr_rt_list_retain(GrLlList *list) {
    if (list) list->rc++;
    return list;
}

void gr_rt_list_release(GrLlList *list) {
    if (list && list->rc > 1) list->rc--;
}

int64_t gr_rt_list_len(const GrLlList *list) {
    return list ? (int64_t)list->len : 0;
}

bool gr_rt_list_is_empty(const GrLlList *list) {
    return !list || list->len == 0;
}

const void *gr_rt_list_get_ptr(const GrLlList *list, int64_t idx) {
    if (!list || idx < 0 || (size_t)idx >= list->len) return NULL;
    return list->data + ((size_t)idx * list->elem_size);
}

const void *gr_rt_list_first_ptr(const GrLlList *list) {
    if (!list || list->len == 0) return NULL;
    return list->data;
}

const void *gr_rt_list_last_ptr(const GrLlList *list) {
    if (!list || list->len == 0) return NULL;
    return list->data + ((list->len - 1) * list->elem_size);
}

GrLlList *gr_rt_list_push(GrLlList *list, const void *elem_ptr) {
    if (!list) gr_rt_panic("gr_rt_list_push on null list");
    if (list->rc > 1) {
        size_t need = list->len + 1;
        size_t cap = list->cap;
        while (cap < need) cap *= 2;
        GrLlList *copy = gr_ll_list_clone(list, cap);
        list->rc--;
        list = copy;
    } else if (list->len >= list->cap) {
        size_t new_cap = list->cap == 0 ? 4 : list->cap * 2;
        uint8_t *nd = (uint8_t *)gr_ll_alloc(new_cap * list->elem_size);
        if (list->len > 0) {
            memcpy(nd, list->data, list->len * list->elem_size);
        }
        list->data = nd;
        list->cap = new_cap;
    }
    memcpy(list->data + (list->len * list->elem_size), elem_ptr, list->elem_size);
    list->len += 1;
    return list;
}

GrLlList *gr_rt_list_set(GrLlList *list, int64_t idx, const void *elem_ptr) {
    if (!list || idx < 0 || (size_t)idx >= list->len) {
        gr_rt_panic("List.set index out of bounds");
    }
    if (list->rc > 1) {
        GrLlList *copy = gr_ll_list_clone(list, list->cap);
        list->rc--;
        list = copy;
    }
    memcpy(list->data + ((size_t)idx * list->elem_size), elem_ptr, list->elem_size);
    return list;
}

/* ── Unboxed Deterministic COW Map<K, V> & Set<K> ──────────────────────── */

/*
 * key_kind:
 *   0 = raw fixed-size bytes (integers, Bool, Char, value structs)
 *   1 = GrLlStr* (pointer to string stored in the 8-byte key slot)
 */
typedef struct {
    uint64_t rc;
    size_t key_size;
    size_t val_size;
    int32_t key_kind;
    size_t len;
    size_t entry_len;
    size_t entry_cap;
    uint8_t *keys;
    uint8_t *vals;
    uint8_t *occupied;
    size_t bucket_cap;
    int64_t *buckets; /* +1 stored; 0 = empty, -1 = tombstone */
} GrLlMap;

static uint64_t gr_ll_hash_key(const GrLlMap *m, const void *key_ptr) {
    uint64_t h = 1469598103934665603ULL;
    if (m->key_kind == 1) {
        const GrLlStr *s = NULL;
        memcpy(&s, key_ptr, sizeof(s));
        if (s) {
            const unsigned char *p = (const unsigned char *)s->data;
            for (size_t i = 0; i < s->byte_len; i++) {
                h ^= p[i];
                h *= 1099511628211ULL;
            }
        }
        return h;
    }
    const unsigned char *p = (const unsigned char *)key_ptr;
    for (size_t i = 0; i < m->key_size; i++) {
        h ^= p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static bool gr_ll_key_eq(const GrLlMap *m, const void *a, const void *b) {
    if (m->key_kind == 1) {
        const GrLlStr *sa = NULL;
        const GrLlStr *sb = NULL;
        memcpy(&sa, a, sizeof(sa));
        memcpy(&sb, b, sizeof(sb));
        return gr_rt_str_eq(sa, sb);
    }
    return memcmp(a, b, m->key_size) == 0;
}

static void gr_ll_map_rehash(GrLlMap *m, size_t new_bcap) {
    if (new_bcap < 8) new_bcap = 8;
    int64_t *buckets = (int64_t *)gr_ll_calloc(new_bcap, sizeof(int64_t));
    size_t mask = new_bcap - 1;
    for (size_t i = 0; i < m->entry_len; i++) {
        if (!m->occupied[i]) continue;
        size_t pos = (size_t)gr_ll_hash_key(m, m->keys + i * m->key_size) & mask;
        while (buckets[pos] != 0) {
            pos = (pos + 1) & mask;
        }
        buckets[pos] = (int64_t)(i + 1);
    }
    m->buckets = buckets;
    m->bucket_cap = new_bcap;
}

GrLlMap *gr_rt_map_new(int64_t key_size, int64_t val_size, int32_t key_kind) {
    GrLlMap *m = (GrLlMap *)gr_ll_alloc(sizeof(GrLlMap));
    m->rc = 1;
    m->key_size = key_size > 0 ? (size_t)key_size : 1;
    m->val_size = val_size > 0 ? (size_t)val_size : 1;
    m->key_kind = key_kind;
    m->len = 0;
    m->entry_len = 0;
    m->entry_cap = 0;
    m->keys = NULL;
    m->vals = NULL;
    m->occupied = NULL;
    m->bucket_cap = 8;
    m->buckets = (int64_t *)gr_ll_calloc(m->bucket_cap, sizeof(int64_t));
    return m;
}

static GrLlMap *gr_ll_map_clone(const GrLlMap *src) {
    GrLlMap *dst = gr_rt_map_new((int64_t)src->key_size, (int64_t)src->val_size, src->key_kind);
    if (src->len == 0) return dst;
    size_t bcap = 8;
    while (bcap < src->len * 2) bcap *= 2;
    size_t ecap = src->len * 2;
    if (ecap < 8) ecap = 8;
    dst->entry_cap = ecap;
    dst->keys = (uint8_t *)gr_ll_alloc(ecap * dst->key_size);
    dst->vals = (uint8_t *)gr_ll_alloc(ecap * dst->val_size);
    dst->occupied = (uint8_t *)gr_ll_calloc(ecap, 1);
    size_t idx = 0;
    for (size_t i = 0; i < src->entry_len; i++) {
        if (!src->occupied[i]) continue;
        memcpy(dst->keys + idx * dst->key_size, src->keys + i * src->key_size, dst->key_size);
        memcpy(dst->vals + idx * dst->val_size, src->vals + i * src->val_size, dst->val_size);
        dst->occupied[idx] = 1;
        idx++;
    }
    dst->entry_len = idx;
    dst->len = idx;
    gr_ll_map_rehash(dst, bcap);
    return dst;
}

static int64_t gr_ll_map_find(const GrLlMap *m, const void *key_ptr) {
    if (!m || m->len == 0 || m->bucket_cap == 0) return -1;
    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_ll_hash_key(m, key_ptr) & mask;
    for (size_t probe = 0; probe < m->bucket_cap; probe++) {
        int64_t b = m->buckets[pos];
        if (b == 0) return -1;
        if (b > 0) {
            size_t eidx = (size_t)(b - 1);
            if (m->occupied[eidx] && gr_ll_key_eq(m, m->keys + eidx * m->key_size, key_ptr)) {
                return (int64_t)eidx;
            }
        }
        pos = (pos + 1) & mask;
    }
    return -1;
}

GrLlMap *gr_rt_map_retain(GrLlMap *m) {
    if (m) m->rc++;
    return m;
}

void gr_rt_map_release(GrLlMap *m) {
    if (m && m->rc > 1) m->rc--;
}

int64_t gr_rt_map_len(const GrLlMap *m) {
    return m ? (int64_t)m->len : 0;
}

bool gr_rt_map_is_empty(const GrLlMap *m) {
    return !m || m->len == 0;
}

bool gr_rt_map_has(const GrLlMap *m, const void *key_ptr) {
    return gr_ll_map_find(m, key_ptr) >= 0;
}

const void *gr_rt_map_get_ptr(const GrLlMap *m, const void *key_ptr) {
    int64_t idx = gr_ll_map_find(m, key_ptr);
    if (idx < 0) return NULL;
    return m->vals + ((size_t)idx * m->val_size);
}

GrLlMap *gr_rt_map_set(GrLlMap *m, const void *key_ptr, const void *val_ptr) {
    if (!m) gr_rt_panic("gr_rt_map_set on null map");
    if (m->rc > 1) {
        GrLlMap *copy = gr_ll_map_clone(m);
        m->rc--;
        m = copy;
    }
    int64_t existing = gr_ll_map_find(m, key_ptr);
    if (existing >= 0) {
        if (val_ptr) {
            memcpy(m->vals + ((size_t)existing * m->val_size), val_ptr, m->val_size);
        }
        return m;
    }
    if ((m->len + 1) * 2 >= m->bucket_cap) {
        gr_ll_map_rehash(m, m->bucket_cap * 2);
    }
    if (m->entry_len >= m->entry_cap) {
        size_t new_cap = m->entry_cap == 0 ? 8 : m->entry_cap * 2;
        uint8_t *nk = (uint8_t *)gr_ll_alloc(new_cap * m->key_size);
        uint8_t *nv = (uint8_t *)gr_ll_alloc(new_cap * m->val_size);
        uint8_t *no = (uint8_t *)gr_ll_calloc(new_cap, 1);
        if (m->entry_len > 0) {
            memcpy(nk, m->keys, m->entry_len * m->key_size);
            memcpy(nv, m->vals, m->entry_len * m->val_size);
            memcpy(no, m->occupied, m->entry_len);
        }
        m->keys = nk;
        m->vals = nv;
        m->occupied = no;
        m->entry_cap = new_cap;
    }
    size_t eidx = m->entry_len;
    memcpy(m->keys + eidx * m->key_size, key_ptr, m->key_size);
    if (val_ptr) {
        memcpy(m->vals + eidx * m->val_size, val_ptr, m->val_size);
    } else {
        memset(m->vals + eidx * m->val_size, 1, m->val_size);
    }
    m->occupied[eidx] = 1;
    m->entry_len = eidx + 1;
    m->len += 1;

    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_ll_hash_key(m, key_ptr) & mask;
    while (m->buckets[pos] > 0) {
        pos = (pos + 1) & mask;
    }
    m->buckets[pos] = (int64_t)(eidx + 1);
    return m;
}

GrLlMap *gr_rt_map_remove(GrLlMap *m, const void *key_ptr) {
    if (!m) return NULL;
    int64_t existing = gr_ll_map_find(m, key_ptr);
    if (existing < 0) return m;
    if (m->rc > 1) {
        GrLlMap *copy = gr_ll_map_clone(m);
        m->rc--;
        m = copy;
        existing = gr_ll_map_find(m, key_ptr);
        if (existing < 0) return m;
    }
    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_ll_hash_key(m, key_ptr) & mask;
    for (size_t probe = 0; probe < m->bucket_cap; probe++) {
        int64_t b = m->buckets[pos];
        if (b == 0) break;
        if (b == existing + 1) {
            m->buckets[pos] = -1;
            break;
        }
        pos = (pos + 1) & mask;
    }
    m->occupied[existing] = 0;
    m->len -= 1;
    return m;
}

GrLlList *gr_rt_map_keys(const GrLlMap *m) {
    if (!m) return gr_rt_list_new(1, 0, NULL);
    GrLlList *out = gr_rt_list_new((int64_t)m->key_size, 0, NULL);
    for (size_t i = 0; i < m->entry_len; i++) {
        if (m->occupied[i]) {
            out = gr_rt_list_push(out, m->keys + i * m->key_size);
        }
    }
    return out;
}

GrLlList *gr_rt_map_values(const GrLlMap *m) {
    if (!m) return gr_rt_list_new(1, 0, NULL);
    GrLlList *out = gr_rt_list_new((int64_t)m->val_size, 0, NULL);
    for (size_t i = 0; i < m->entry_len; i++) {
        if (m->occupied[i]) {
            out = gr_rt_list_push(out, m->vals + i * m->val_size);
        }
    }
    return out;
}

GrLlMap *gr_rt_set_union(GrLlMap *a, const GrLlMap *b) {
    GrLlMap *out = gr_ll_map_clone(a);
    if (!b) return out;
    for (size_t i = 0; i < b->entry_len; i++) {
        if (b->occupied[i]) {
            out = gr_rt_map_set(out, b->keys + i * b->key_size, NULL);
        }
    }
    return out;
}

GrLlMap *gr_rt_set_intersect(const GrLlMap *a, const GrLlMap *b) {
    GrLlMap *out = gr_rt_map_new((int64_t)a->key_size, (int64_t)a->val_size, a->key_kind);
    if (!a || !b) return out;
    for (size_t i = 0; i < a->entry_len; i++) {
        if (a->occupied[i] && gr_rt_map_has(b, a->keys + i * a->key_size)) {
            out = gr_rt_map_set(out, a->keys + i * a->key_size, NULL);
        }
    }
    return out;
}

GrLlMap *gr_rt_set_diff(const GrLlMap *a, const GrLlMap *b) {
    GrLlMap *out = gr_rt_map_new((int64_t)a->key_size, (int64_t)a->val_size, a->key_kind);
    if (!a) return out;
    for (size_t i = 0; i < a->entry_len; i++) {
        if (a->occupied[i] && (!b || !gr_rt_map_has(b, a->keys + i * a->key_size))) {
            out = gr_rt_map_set(out, a->keys + i * a->key_size, NULL);
        }
    }
    return out;
}

/* ── Native Host File I/O (for Slice 3 Self-Hosting CLI) ───────────────── */

GrLlStr *gr_rt_read_file(const char *path) {
    FILE *fp = fopen(path, "rb");
    if (!fp) {
        fprintf(stderr, "failed to open input file: %s\n", path);
        exit(1);
    }
    if (fseek(fp, 0, SEEK_END) != 0) {
        fclose(fp);
        gr_rt_panic("fseek failed");
    }
    long sz = ftell(fp);
    if (sz < 0) {
        fclose(fp);
        gr_rt_panic("ftell failed");
    }
    rewind(fp);
    char *buf = (char *)malloc((size_t)sz + 1);
    if (!buf) {
        fclose(fp);
        gr_rt_panic("out of memory");
    }
    size_t got = fread(buf, 1, (size_t)sz, fp);
    fclose(fp);
    buf[got] = '\0';
    GrLlStr *res = gr_rt_str_from_len(buf, (int64_t)got);
    free(buf);
    return res;
}

bool gr_rt_write_file(const char *path, const GrLlStr *content) {
    if (!content) return false;
    FILE *fp = fopen(path, "wb");
    if (!fp) return false;
    size_t wrote = fwrite(content->data, 1, content->byte_len, fp);
    fclose(fp);
    return wrote == content->byte_len;
}

typedef void (*GrLlEmitLlvmFn)(GrLlList *sources, GrLlStr *mode, GrLlStr **out_ir, int64_t *out_err_count);
typedef void (*GrLlEmitMirFn)(GrLlList *sources, GrLlStr **out_json, int64_t *out_err_count);

int gr_rt_run_compiler_cli(
    int argc,
    char **argv,
    GrLlEmitLlvmFn emit_llvm_cb,
    GrLlEmitMirFn emit_mir_cb
) {
    if (argc < 4) {
        fprintf(stderr, "usage: %s <emit-llvm|emit-llvm-run:<Fn>|emit-mir> <out-file> <input1.gr> [input2.gr ...]\n",
                argc > 0 ? argv[0] : "grapheme-llvm");
        return 1;
    }
    const char *mode = argv[1];
    const char *out_path = argv[2];
    GrLlList *sources = gr_rt_list_new((int64_t)sizeof(GrLlStr *), 0, NULL);
    for (int i = 3; i < argc; i++) {
        GrLlStr *src = gr_rt_read_file(argv[i]);
        sources = gr_rt_list_push(sources, &src);
    }
    if (strcmp(mode, "emit-llvm") == 0 || strncmp(mode, "emit-llvm-run:", 14) == 0) {
        if (!emit_llvm_cb) {
            fprintf(stderr, "emit-llvm callback unavailable\n");
            return 1;
        }
        GrLlStr *main_mode = NULL;
        if (strcmp(mode, "emit-llvm") == 0) {
            main_mode = gr_rt_str_from_len("compiler_cli", 12);
        } else {
            const char *fn_name = mode + 14;
            size_t fn_len = strlen(fn_name);
            char *buf = (char *)malloc(4 + fn_len + 1);
            if (!buf) gr_rt_panic("out of memory");
            memcpy(buf, "run:", 4);
            memcpy(buf + 4, fn_name, fn_len + 1);
            main_mode = gr_rt_str_from_len(buf, (int64_t)(4 + fn_len));
            free(buf);
        }
        GrLlStr *ir = NULL;
        int64_t errs = 0;
        emit_llvm_cb(sources, main_mode, &ir, &errs);
        if (errs > 0) {
            fprintf(stderr, "llvm compile failed with %lld error(s)\n", (long long)errs);
            return 1;
        }
        if (!gr_rt_write_file(out_path, ir)) {
            fprintf(stderr, "failed to write %s\n", out_path);
            return 1;
        }
        return 0;
    }
    if (strcmp(mode, "emit-mir") == 0) {
        if (!emit_mir_cb) {
            fprintf(stderr, "emit-mir callback unavailable\n");
            return 1;
        }
        GrLlStr *mir_json = NULL;
        int64_t errs = 0;
        emit_mir_cb(sources, &mir_json, &errs);
        if (errs > 0) {
            fprintf(stderr, "mir compile failed with %lld error(s)\n", (long long)errs);
            return 1;
        }
        if (!gr_rt_write_file(out_path, mir_json)) {
            fprintf(stderr, "failed to write %s\n", out_path);
            return 1;
        }
        return 0;
    }
    fprintf(stderr, "unknown compiler_cli mode: %s\n", mode);
    return 1;
}

