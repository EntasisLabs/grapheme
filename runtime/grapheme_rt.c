#include "grapheme_rt.h"

#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* ── Allocation & Panic Helpers ────────────────────────────────────────── */

void gr_panic(const char *msg) {
    fprintf(stderr, "grapheme runtime panic: %s\n", msg ? msg : "unknown error");
    exit(1);
}

/* Fast 4MB bump slab allocator for small immutable/COW runtime objects. */
#define GR_SLAB_SIZE (4u * 1024u * 1024u)

static unsigned char *gr_slab_cur = NULL;
static size_t gr_slab_rem = 0;

static void *gr_xmalloc(size_t n) {
    if (n == 0) n = 1;
    size_t aligned = (n + 7u) & ~(size_t)7u;
    if (aligned <= 65536u) {
        if (aligned > gr_slab_rem) {
            gr_slab_cur = (unsigned char *)malloc(GR_SLAB_SIZE);
            if (!gr_slab_cur) gr_panic("out of memory");
            gr_slab_rem = GR_SLAB_SIZE;
        }
        void *p = gr_slab_cur;
        gr_slab_cur += aligned;
        gr_slab_rem -= aligned;
        return p;
    }
    void *p = malloc(aligned);
    if (!p) {
        gr_panic("out of memory");
    }
    return p;
}

static void *gr_xcalloc(size_t count, size_t size) {
    size_t total = count * size;
    if (total == 0) total = 1;
    void *p = gr_xmalloc(total);
    memset(p, 0, total);
    return p;
}

static void *gr_xrealloc_grow(void *ptr, size_t old_bytes, size_t new_bytes) {
    void *p = gr_xmalloc(new_bytes);
    if (ptr && old_bytes > 0) {
        memcpy(p, ptr, old_bytes < new_bytes ? old_bytes : new_bytes);
    }
    return p;
}

GrVal gr_retain(GrVal v) {
    switch (v.tag) {
        case GR_STR:
            if (v.as.str) v.as.str->rc++;
            break;
        case GR_LIST:
            if (v.as.list) v.as.list->rc++;
            break;
        case GR_MAP:
        case GR_SET:
            if (v.as.map) v.as.map->rc++;
            break;
        case GR_OBJ:
            if (v.as.obj) v.as.obj->rc++;
            break;
        default:
            break;
    }
    return v;
}

void gr_dec_rc(GrVal v) {
    switch (v.tag) {
        case GR_STR:
            if (v.as.str && v.as.str->rc > 1) v.as.str->rc--;
            break;
        case GR_LIST:
            if (v.as.list && v.as.list->rc > 1) v.as.list->rc--;
            break;
        case GR_MAP:
        case GR_SET:
            if (v.as.map && v.as.map->rc > 1) v.as.map->rc--;
            break;
        case GR_OBJ:
            if (v.as.obj && v.as.obj->rc > 1) v.as.obj->rc--;
            break;
        default:
            break;
    }
}

/* ── Sized Primitives & Casts (RFC-0014) ───────────────────────────────── */

static bool gr_is_sized_int_tag(GrTag t) {
    return t >= GR_U8 && t <= GR_ISIZE;
}

static bool gr_is_any_int_tag(GrTag t) {
    return t == GR_INT || gr_is_sized_int_tag(t);
}

static bool gr_is_unsigned_tag(GrTag t) {
    return t >= GR_U8 && t <= GR_USIZE;
}

static unsigned gr_int_width(GrTag t) {
    switch (t) {
        case GR_U8:
        case GR_I8:
            return 8u;
        case GR_U16:
        case GR_I16:
            return 16u;
        case GR_U32:
        case GR_I32:
            return 32u;
        case GR_U64:
        case GR_INT:
            return 64u;
        case GR_USIZE:
        case GR_ISIZE:
            return (unsigned)(sizeof(size_t) * 8u);
        default:
            return 64u;
    }
}

static uint64_t gr_int_mask(unsigned width) {
    if (width >= 64u) return ~0ULL;
    return (1ULL << width) - 1ULL;
}

GrVal gr_sized_int(GrTag tag, uint64_t bits) {
    if (tag == GR_INT) {
        return gr_int((int64_t)bits);
    }
    GrVal v;
    v.tag = tag;
    v.as.u = bits & gr_int_mask(gr_int_width(tag));
    return v;
}

static uint64_t gr_int_raw_bits(GrVal v) {
    if (v.tag == GR_INT) return (uint64_t)v.as.i;
    return v.as.u & gr_int_mask(gr_int_width(v.tag));
}

static int64_t gr_int_to_i64(GrVal v) {
    if (v.tag == GR_INT) return v.as.i;
    unsigned w = gr_int_width(v.tag);
    uint64_t bits = v.as.u & gr_int_mask(w);
    if (gr_is_unsigned_tag(v.tag) || w >= 64u) {
        return (int64_t)bits;
    }
    uint64_t sign_bit = 1ULL << (w - 1u);
    if (bits & sign_bit) {
        bits |= ~gr_int_mask(w);
    }
    return (int64_t)bits;
}

GrVal gr_coerce_sized(GrVal v, GrTag target) {
    if (v.tag == GR_NONE || v.tag == target) return v;
    if (target == GR_F32) {
        if (v.tag == GR_FLOAT) return gr_f32((float)v.as.f);
        if (v.tag == GR_F32) return v;
        return v;
    }
    if (target == GR_FLOAT) {
        if (v.tag == GR_F32) return gr_float((double)v.as.f32);
        return v;
    }
    if (gr_is_sized_int_tag(target) && v.tag == GR_INT) {
        unsigned w = gr_int_width(target);
        int64_t iv = v.as.i;
        if (gr_is_unsigned_tag(target)) {
            if (w < 64u) {
                if (iv < 0 || (uint64_t)iv > gr_int_mask(w)) {
                    gr_panic("integer literal out of range for unsigned type");
                }
            }
            return gr_sized_int(target, (uint64_t)iv);
        } else {
            if (w < 64u) {
                int64_t min_v = -(int64_t)(1ULL << (w - 1u));
                int64_t max_v = (int64_t)((1ULL << (w - 1u)) - 1ULL);
                if (iv < min_v || iv > max_v) {
                    gr_panic("integer literal out of range for signed type");
                }
            }
            return gr_sized_int(target, (uint64_t)iv);
        }
    }
    return v;
}

static uint64_t gr_double_to_u64_sat(double d, unsigned width) {
    if (d != d || d <= 0.0) return 0ULL;
    if (width >= 64u) {
        if (d >= 18446744073709551616.0) return UINT64_MAX;
        return (uint64_t)d;
    }
    uint64_t max_u = gr_int_mask(width);
    if (d >= (double)max_u) return max_u;
    return (uint64_t)d;
}

static int64_t gr_double_to_i64_sat(double d, unsigned width) {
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

GrVal gr_cast(GrVal v, GrTag target) {
    if (v.tag == target) return v;

    /* Integer -> Integer */
    if (gr_is_any_int_tag(v.tag) && gr_is_any_int_tag(target)) {
        uint64_t ext;
        if (gr_is_unsigned_tag(v.tag)) {
            ext = gr_int_raw_bits(v);
        } else {
            ext = (uint64_t)gr_int_to_i64(v);
        }
        return gr_sized_int(target, ext);
    }

    /* Integer -> Float */
    if (gr_is_any_int_tag(v.tag) && (target == GR_FLOAT || target == GR_F32)) {
        double d = gr_is_unsigned_tag(v.tag)
            ? (double)gr_int_raw_bits(v)
            : (double)gr_int_to_i64(v);
        return target == GR_F32 ? gr_f32((float)d) : gr_float(d);
    }

    /* Float -> Float */
    if ((v.tag == GR_FLOAT || v.tag == GR_F32) && (target == GR_FLOAT || target == GR_F32)) {
        double d = (v.tag == GR_F32) ? (double)v.as.f32 : v.as.f;
        return target == GR_F32 ? gr_f32((float)d) : gr_float(d);
    }

    /* Float -> Integer (saturating) */
    if ((v.tag == GR_FLOAT || v.tag == GR_F32) && gr_is_any_int_tag(target)) {
        double d = (v.tag == GR_F32) ? (double)v.as.f32 : v.as.f;
        unsigned w = gr_int_width(target);
        if (gr_is_unsigned_tag(target)) {
            return gr_sized_int(target, gr_double_to_u64_sat(d, w));
        }
        return gr_sized_int(target, (uint64_t)gr_double_to_i64_sat(d, w));
    }

    /* Bool -> Integer */
    if (v.tag == GR_BOOL && gr_is_any_int_tag(target)) {
        return gr_sized_int(target, v.as.b ? 1ULL : 0ULL);
    }

    /* Char -> Integer */
    if (v.tag == GR_CHAR && gr_is_any_int_tag(target)) {
        return gr_sized_int(target, (uint64_t)v.as.ch);
    }

    /* u8 -> Char */
    if (v.tag == GR_U8 && target == GR_CHAR) {
        return gr_char((uint32_t)(v.as.u & 0xFFu));
    }

    gr_panic("invalid runtime cast");
    return gr_none();
}

/* ── UTF-8 Helpers ─────────────────────────────────────────────────────── */

static size_t utf8_decode_one(const char *s, size_t len, uint32_t *out_cp) {
    if (len == 0) {
        *out_cp = 0;
        return 0;
    }
    unsigned char b0 = (unsigned char)s[0];
    if (b0 < 0x80) {
        *out_cp = b0;
        return 1;
    } else if ((b0 & 0xE0) == 0xC0 && len >= 2) {
        *out_cp = ((uint32_t)(b0 & 0x1F) << 6) | (uint32_t)((unsigned char)s[1] & 0x3F);
        return 2;
    } else if ((b0 & 0xF0) == 0xE0 && len >= 3) {
        *out_cp = ((uint32_t)(b0 & 0x0F) << 12) |
                  ((uint32_t)((unsigned char)s[1] & 0x3F) << 6) |
                  (uint32_t)((unsigned char)s[2] & 0x3F);
        return 3;
    } else if ((b0 & 0xF8) == 0xF0 && len >= 4) {
        *out_cp = ((uint32_t)(b0 & 0x07) << 18) |
                  ((uint32_t)((unsigned char)s[1] & 0x3F) << 12) |
                  ((uint32_t)((unsigned char)s[2] & 0x3F) << 6) |
                  (uint32_t)((unsigned char)s[3] & 0x3F);
        return 4;
    }
    *out_cp = b0;
    return 1;
}

static size_t utf8_encode_one(uint32_t cp, char out[4]) {
    if (cp < 0x80) {
        out[0] = (char)cp;
        return 1;
    } else if (cp < 0x800) {
        out[0] = (char)(0xC0 | (cp >> 6));
        out[1] = (char)(0x80 | (cp & 0x3F));
        return 2;
    } else if (cp < 0x10000) {
        out[0] = (char)(0xE0 | (cp >> 12));
        out[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        out[2] = (char)(0x80 | (cp & 0x3F));
        return 3;
    } else {
        out[0] = (char)(0xF0 | (cp >> 18));
        out[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
        out[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
        out[3] = (char)(0x80 | (cp & 0x3F));
        return 4;
    }
}

/* ── Strings & Chars ───────────────────────────────────────────────────── */

GrVal gr_str_from_len(const char *ptr, size_t byte_len) {
    GrStr *s = (GrStr *)gr_xmalloc(sizeof(GrStr));
    s->rc = 1;
    s->byte_len = byte_len;
    s->data = (char *)gr_xmalloc(byte_len + 1);
    if (byte_len > 0 && ptr) {
        memcpy(s->data, ptr, byte_len);
    }
    s->data[byte_len] = '\0';

    bool ascii = true;
    size_t chars = 0;
    size_t i = 0;
    while (i < byte_len) {
        unsigned char b = (unsigned char)s->data[i];
        if (b < 0x80) {
            i += 1;
            chars += 1;
        } else {
            ascii = false;
            uint32_t cp = 0;
            size_t step = utf8_decode_one(s->data + i, byte_len - i, &cp);
            i += (step > 0 ? step : 1);
            chars += 1;
        }
    }
    s->is_ascii = ascii;
    s->char_len = chars;

    GrVal v;
    v.tag = GR_STR;
    v.as.str = s;
    return v;
}

GrVal gr_str_new(const char *cstr) {
    if (!cstr) {
        return gr_str_from_len("", 0);
    }
    return gr_str_from_len(cstr, strlen(cstr));
}

GrVal gr_str_concat(GrVal a, GrVal b) {
    if (a.tag != GR_STR || b.tag != GR_STR) {
        gr_panic("gr_str_concat expects String operands");
    }
    size_t al = a.as.str->byte_len;
    size_t bl = b.as.str->byte_len;
    if (al == 0) return gr_retain(b);
    if (bl == 0) return gr_retain(a);

    GrStr *s = (GrStr *)gr_xmalloc(sizeof(GrStr));
    s->rc = 1;
    s->byte_len = al + bl;
    s->char_len = a.as.str->char_len + b.as.str->char_len;
    s->is_ascii = a.as.str->is_ascii && b.as.str->is_ascii;
    s->data = (char *)gr_xmalloc(s->byte_len + 1);
    memcpy(s->data, a.as.str->data, al);
    memcpy(s->data + al, b.as.str->data, bl);
    s->data[s->byte_len] = '\0';

    GrVal v;
    v.tag = GR_STR;
    v.as.str = s;
    return v;
}

GrVal gr_str_len(GrVal s) {
    if (s.tag != GR_STR) gr_panic("gr_str_len expects String");
    return gr_int((int64_t)s.as.str->char_len);
}

GrVal gr_str_byte_len(GrVal s) {
    if (s.tag != GR_STR) gr_panic("gr_str_byte_len expects String");
    return gr_int((int64_t)s.as.str->byte_len);
}

GrVal gr_str_is_empty(GrVal s) {
    if (s.tag != GR_STR) gr_panic("gr_str_is_empty expects String");
    return gr_bool(s.as.str->byte_len == 0);
}

GrVal gr_str_char_at(GrVal s, GrVal idx) {
    if (s.tag != GR_STR || idx.tag != GR_INT) return gr_none();
    if (idx.as.i < 0) return gr_none();
    size_t target = (size_t)idx.as.i;
    GrStr *gs = s.as.str;
    if (target >= gs->char_len) return gr_none();
    if (gs->is_ascii) {
        return gr_char((uint32_t)(unsigned char)gs->data[target]);
    }
    size_t i = 0;
    size_t c = 0;
    while (i < gs->byte_len) {
        uint32_t cp = 0;
        size_t step = utf8_decode_one(gs->data + i, gs->byte_len - i, &cp);
        if (c == target) {
            return gr_char(cp);
        }
        i += (step > 0 ? step : 1);
        c += 1;
    }
    return gr_none();
}

GrVal gr_str_byte_at(GrVal s, GrVal idx) {
    if (s.tag != GR_STR || idx.tag != GR_INT) return gr_none();
    if (idx.as.i < 0 || (size_t)idx.as.i >= s.as.str->byte_len) return gr_none();
    return gr_int((int64_t)(unsigned char)s.as.str->data[(size_t)idx.as.i]);
}

GrVal gr_str_char_at_byte(GrVal s, GrVal idx) {
    if (s.tag != GR_STR || idx.tag != GR_INT) return gr_none();
    if (idx.as.i < 0) return gr_none();
    size_t off = (size_t)idx.as.i;
    GrStr *gs = s.as.str;
    if (off >= gs->byte_len) return gr_none();
    unsigned char b = (unsigned char)gs->data[off];
    if ((b & 0xC0) == 0x80) return gr_none();
    uint32_t cp = 0;
    utf8_decode_one(gs->data + off, gs->byte_len - off, &cp);
    return gr_char(cp);
}

GrVal gr_str_next_char_offset(GrVal s, GrVal idx) {
    if (s.tag != GR_STR || idx.tag != GR_INT) return gr_none();
    if (idx.as.i < 0) return gr_none();
    size_t off = (size_t)idx.as.i;
    GrStr *gs = s.as.str;
    if (off >= gs->byte_len) return gr_none();
    unsigned char b = (unsigned char)gs->data[off];
    if ((b & 0xC0) == 0x80) return gr_none();
    uint32_t cp = 0;
    size_t step = utf8_decode_one(gs->data + off, gs->byte_len - off, &cp);
    return gr_int((int64_t)(off + (step > 0 ? step : 1)));
}

GrVal gr_str_slice_bytes(GrVal s, GrVal start, GrVal end) {
    if (s.tag != GR_STR || start.tag != GR_INT || end.tag != GR_INT) return gr_none();
    int64_t st = start.as.i;
    int64_t en = end.as.i;
    int64_t bl = (int64_t)s.as.str->byte_len;
    if (st < 0 || en < st || en > bl) return gr_none();
    return gr_str_from_len(s.as.str->data + st, (size_t)(en - st));
}

GrVal gr_str_slice_chars(GrVal s, GrVal start, GrVal end) {
    if (s.tag != GR_STR || start.tag != GR_INT || end.tag != GR_INT) {
        return gr_str_new("");
    }
    int64_t st = start.as.i < 0 ? 0 : start.as.i;
    int64_t en = end.as.i < 0 ? 0 : end.as.i;
    if (st >= en) return gr_str_new("");
    GrStr *gs = s.as.str;
    if (gs->is_ascii) {
        size_t s0 = (size_t)st;
        size_t e0 = (size_t)en;
        if (s0 >= gs->byte_len) return gr_str_new("");
        if (e0 > gs->byte_len) e0 = gs->byte_len;
        return gr_str_from_len(gs->data + s0, e0 - s0);
    }
    size_t i = 0;
    size_t c = 0;
    size_t byte_start = gs->byte_len;
    size_t byte_end = gs->byte_len;
    while (i < gs->byte_len) {
        if (c == (size_t)st) byte_start = i;
        if (c == (size_t)en) {
            byte_end = i;
            break;
        }
        uint32_t cp = 0;
        size_t step = utf8_decode_one(gs->data + i, gs->byte_len - i, &cp);
        i += (step > 0 ? step : 1);
        c += 1;
    }
    if (byte_start >= byte_end) return gr_str_new("");
    return gr_str_from_len(gs->data + byte_start, byte_end - byte_start);
}

GrVal gr_str_slice_ref(GrVal s, GrVal start, GrVal end) {
    GrVal res = gr_str_slice_bytes(s, start, end);
    if (res.tag == GR_NONE) return gr_str_new("");
    return res;
}

GrVal gr_str_contains(GrVal s, GrVal needle) {
    if (s.tag != GR_STR || needle.tag != GR_STR) return gr_bool(false);
    return gr_bool(strstr(s.as.str->data, needle.as.str->data) != NULL);
}

GrVal gr_str_starts_with(GrVal s, GrVal prefix) {
    if (s.tag != GR_STR || prefix.tag != GR_STR) return gr_bool(false);
    size_t pl = prefix.as.str->byte_len;
    if (pl > s.as.str->byte_len) return gr_bool(false);
    return gr_bool(memcmp(s.as.str->data, prefix.as.str->data, pl) == 0);
}

GrVal gr_str_ends_with(GrVal s, GrVal suffix) {
    if (s.tag != GR_STR || suffix.tag != GR_STR) return gr_bool(false);
    size_t sl = suffix.as.str->byte_len;
    size_t bl = s.as.str->byte_len;
    if (sl > bl) return gr_bool(false);
    return gr_bool(memcmp(s.as.str->data + (bl - sl), suffix.as.str->data, sl) == 0);
}

GrVal gr_str_trim(GrVal s) {
    if (s.tag != GR_STR) return gr_str_new("");
    const char *d = s.as.str->data;
    size_t start = 0;
    size_t end = s.as.str->byte_len;
    while (start < end && isspace((unsigned char)d[start])) start++;
    while (end > start && isspace((unsigned char)d[end - 1])) end--;
    return gr_str_from_len(d + start, end - start);
}

GrVal gr_str_chars(GrVal s) {
    GrVal out = gr_list_new(0, NULL);
    if (s.tag != GR_STR) return out;
    GrStr *gs = s.as.str;
    size_t i = 0;
    while (i < gs->byte_len) {
        uint32_t cp = 0;
        size_t step = utf8_decode_one(gs->data + i, gs->byte_len - i, &cp);
        out = gr_list_push(out, gr_char(cp));
        i += (step > 0 ? step : 1);
    }
    return out;
}

GrVal gr_str_split(GrVal s, GrVal sep) {
    GrVal out = gr_list_new(0, NULL);
    if (s.tag != GR_STR || sep.tag != GR_STR) return out;
    const char *hay = s.as.str->data;
    const char *ndl = sep.as.str->data;
    size_t nlen = sep.as.str->byte_len;
    if (nlen == 0) {
        return gr_list_push(out, gr_retain(s));
    }
    const char *cur = hay;
    const char *found = NULL;
    while ((found = strstr(cur, ndl)) != NULL) {
        out = gr_list_push(out, gr_str_from_len(cur, (size_t)(found - cur)));
        cur = found + nlen;
    }
    out = gr_list_push(out, gr_str_new(cur));
    return out;
}

GrVal gr_str_lines(GrVal s) {
    return gr_str_split(s, gr_str_new("\n"));
}

GrVal gr_char_is_ascii_digit(GrVal c) {
    if (c.tag != GR_CHAR) return gr_bool(false);
    uint32_t ch = c.as.ch;
    return gr_bool(ch >= '0' && ch <= '9');
}

GrVal gr_char_is_ascii_alpha(GrVal c) {
    if (c.tag != GR_CHAR) return gr_bool(false);
    uint32_t ch = c.as.ch;
    return gr_bool((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z'));
}

GrVal gr_char_is_ascii_alnum(GrVal c) {
    if (c.tag != GR_CHAR) return gr_bool(false);
    uint32_t ch = c.as.ch;
    return gr_bool((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') ||
                   (ch >= '0' && ch <= '9'));
}

GrVal gr_char_is_whitespace(GrVal c) {
    if (c.tag != GR_CHAR) return gr_bool(false);
    uint32_t ch = c.as.ch;
    return gr_bool(ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\f' || ch == '\v');
}

static bool gr_is_unicode_scalar(int64_t n) {
    if (n < 0 || n > 0x10FFFF) return false;
    if (n >= 0xD800 && n <= 0xDFFF) return false;
    return true;
}

GrVal gr_char_from_int(GrVal n) {
    int64_t v = 0;
    if (n.tag == GR_INT) v = n.as.i;
    else if (gr_is_any_int_tag(n.tag)) v = (int64_t)n.as.u;
    else return gr_none();
    if (!gr_is_unicode_scalar(v)) return gr_none();
    return gr_char((uint32_t)v);
}

GrVal gr_char_to_int(GrVal c) {
    if (c.tag != GR_CHAR) return gr_int(0);
    return gr_int((int64_t)c.as.ch);
}

GrVal gr_to_string(GrVal v) {
    char buf[64];
    switch (v.tag) {
        case GR_STR:
            return gr_retain(v);
        case GR_CHAR: {
            char tmp[4];
            size_t n = utf8_encode_one(v.as.ch, tmp);
            return gr_str_from_len(tmp, n);
        }
        case GR_INT:
            snprintf(buf, sizeof(buf), "%lld", (long long)v.as.i);
            return gr_str_new(buf);
        case GR_U8:
        case GR_U16:
        case GR_U32:
        case GR_U64:
        case GR_USIZE:
            snprintf(buf, sizeof(buf), "%llu", (unsigned long long)gr_int_raw_bits(v));
            return gr_str_new(buf);
        case GR_I8:
        case GR_I16:
        case GR_I32:
        case GR_ISIZE:
            snprintf(buf, sizeof(buf), "%lld", (long long)gr_int_to_i64(v));
            return gr_str_new(buf);
        case GR_FLOAT:
            snprintf(buf, sizeof(buf), "%g", v.as.f);
            return gr_str_new(buf);
        case GR_F32:
            snprintf(buf, sizeof(buf), "%g", (double)v.as.f32);
            return gr_str_new(buf);
        case GR_BOOL:
            return gr_str_new(v.as.b ? "true" : "false");
        case GR_NONE:
            return gr_str_new("None");
        default:
            return gr_str_new("<value>");
    }
}

/* ── Lists (COW) ───────────────────────────────────────────────────────── */

static GrList *gr_list_clone(const GrList *src, size_t min_cap) {
    size_t cap = src->cap > min_cap ? src->cap : min_cap;
    if (cap < 4) cap = 4;
    GrList *dst = (GrList *)gr_xmalloc(sizeof(GrList));
    dst->rc = 1;
    dst->len = src->len;
    dst->cap = cap;
    dst->items = (GrVal *)gr_xmalloc(sizeof(GrVal) * cap);
    for (size_t i = 0; i < src->len; i++) {
        dst->items[i] = gr_retain(src->items[i]);
    }
    return dst;
}

GrVal gr_list_new(size_t count, const GrVal *items) {
    size_t cap = count > 4 ? count : 4;
    GrList *l = (GrList *)gr_xmalloc(sizeof(GrList));
    l->rc = 1;
    l->len = count;
    l->cap = cap;
    l->items = (GrVal *)gr_xmalloc(sizeof(GrVal) * cap);
    for (size_t i = 0; i < count; i++) {
        l->items[i] = gr_retain(items[i]);
    }
    GrVal v;
    v.tag = GR_LIST;
    v.as.list = l;
    return v;
}

GrVal gr_list_len(GrVal list) {
    if (list.tag != GR_LIST) gr_panic("gr_list_len expects List");
    return gr_int((int64_t)list.as.list->len);
}

GrVal gr_list_is_empty(GrVal list) {
    if (list.tag != GR_LIST) gr_panic("gr_list_is_empty expects List");
    return gr_bool(list.as.list->len == 0);
}

GrVal gr_list_get(GrVal list, GrVal idx) {
    if (list.tag != GR_LIST || idx.tag != GR_INT) return gr_none();
    if (idx.as.i < 0) return gr_none();
    size_t i = (size_t)idx.as.i;
    if (i >= list.as.list->len) return gr_none();
    return gr_retain(list.as.list->items[i]);
}

GrVal gr_list_first(GrVal list) {
    if (list.tag != GR_LIST || list.as.list->len == 0) return gr_none();
    return gr_retain(list.as.list->items[0]);
}

GrVal gr_list_last(GrVal list) {
    if (list.tag != GR_LIST || list.as.list->len == 0) return gr_none();
    return gr_retain(list.as.list->items[list.as.list->len - 1]);
}

GrVal gr_list_push(GrVal list, GrVal item) {
    if (list.tag != GR_LIST) gr_panic("gr_list_push expects List");
    GrList *l = list.as.list;
    if (l->rc > 1) {
        size_t need = l->len + 1;
        size_t cap = l->cap;
        while (cap < need) cap *= 2;
        GrList *copy = gr_list_clone(l, cap);
        l->rc--;
        l = copy;
    } else if (l->len >= l->cap) {
        size_t old_cap = l->cap;
        size_t new_cap = old_cap == 0 ? 4 : old_cap * 2;
        l->items = (GrVal *)gr_xrealloc_grow(l->items, sizeof(GrVal) * old_cap, sizeof(GrVal) * new_cap);
        l->cap = new_cap;
    }
    l->items[l->len++] = gr_retain(item);
    GrVal out;
    out.tag = GR_LIST;
    out.as.list = l;
    return out;
}

GrVal gr_list_set(GrVal list, GrVal idx, GrVal item) {
    if (list.tag != GR_LIST || idx.tag != GR_INT) gr_panic("gr_list_set invalid args");
    if (idx.as.i < 0 || (size_t)idx.as.i >= list.as.list->len) {
        gr_panic("List.set index out of bounds");
    }
    GrList *l = list.as.list;
    if (l->rc > 1) {
        GrList *copy = gr_list_clone(l, l->cap);
        l->rc--;
        l = copy;
    }
    l->items[(size_t)idx.as.i] = gr_retain(item);
    GrVal out;
    out.tag = GR_LIST;
    out.as.list = l;
    return out;
}

/* ── Value Hashing & Equality ──────────────────────────────────────────── */

static uint64_t gr_val_hash(GrVal v) {
    uint64_t h = 1469598103934665603ULL ^ (uint64_t)v.tag;
    switch (v.tag) {
        case GR_NONE:
        case GR_VOID:
            return h;
        case GR_BOOL:
            return (h ^ (uint64_t)v.as.b) * 1099511628211ULL;
        case GR_INT:
            return (h ^ (uint64_t)v.as.i) * 1099511628211ULL;
        case GR_U8:
        case GR_U16:
        case GR_U32:
        case GR_U64:
        case GR_USIZE:
        case GR_I8:
        case GR_I16:
        case GR_I32:
        case GR_ISIZE:
            return (h ^ v.as.u) * 1099511628211ULL;
        case GR_CHAR:
            return (h ^ (uint64_t)v.as.ch) * 1099511628211ULL;
        case GR_FLOAT: {
            uint64_t bits = 0;
            memcpy(&bits, &v.as.f, sizeof(bits));
            return (h ^ bits) * 1099511628211ULL;
        }
        case GR_F32: {
            uint32_t bits = 0;
            memcpy(&bits, &v.as.f32, sizeof(bits));
            return (h ^ (uint64_t)bits) * 1099511628211ULL;
        }
        case GR_STR: {
            const unsigned char *p = (const unsigned char *)v.as.str->data;
            for (size_t i = 0; i < v.as.str->byte_len; i++) {
                h ^= p[i];
                h *= 1099511628211ULL;
            }
            return h;
        }
        case GR_OBJ: {
            if (v.as.obj->variant_tag) {
                const unsigned char *p = (const unsigned char *)v.as.obj->variant_tag;
                while (*p) {
                    h ^= *p++;
                    h *= 1099511628211ULL;
                }
            }
            for (size_t i = 0; i < v.as.obj->field_count; i++) {
                h ^= gr_val_hash(v.as.obj->fields[i]);
                h *= 1099511628211ULL;
            }
            return h;
        }
        default:
            return h;
    }
}

bool gr_val_eq(GrVal a, GrVal b) {
    if (a.tag != b.tag) return false;
    switch (a.tag) {
        case GR_NONE:
        case GR_VOID:
            return true;
        case GR_BOOL:
            return a.as.b == b.as.b;
        case GR_INT:
            return a.as.i == b.as.i;
        case GR_U8:
        case GR_U16:
        case GR_U32:
        case GR_U64:
        case GR_USIZE:
        case GR_I8:
        case GR_I16:
        case GR_I32:
        case GR_ISIZE:
            return a.as.u == b.as.u;
        case GR_FLOAT:
            return a.as.f == b.as.f;
        case GR_F32:
            return a.as.f32 == b.as.f32;
        case GR_CHAR:
            return a.as.ch == b.as.ch;
        case GR_STR:
            if (a.as.str == b.as.str) return true;
            if (a.as.str->byte_len != b.as.str->byte_len) return false;
            return memcmp(a.as.str->data, b.as.str->data, a.as.str->byte_len) == 0;
        case GR_LIST: {
            if (a.as.list == b.as.list) return true;
            if (a.as.list->len != b.as.list->len) return false;
            for (size_t i = 0; i < a.as.list->len; i++) {
                if (!gr_val_eq(a.as.list->items[i], b.as.list->items[i])) return false;
            }
            return true;
        }
        case GR_MAP:
        case GR_SET: {
            if (a.as.map == b.as.map) return true;
            if (a.as.map->len != b.as.map->len) return false;
            for (size_t i = 0; i < a.as.map->entry_len; i++) {
                if (!a.as.map->entries[i].occupied) continue;
                GrVal k = a.as.map->entries[i].key;
                if (!gr_truthy(gr_map_has(b, k))) return false;
                if (a.tag == GR_MAP && !gr_val_eq(a.as.map->entries[i].val, gr_map_get(b, k))) {
                    return false;
                }
            }
            return true;
        }
        case GR_OBJ: {
            GrObj *oa = a.as.obj;
            GrObj *ob = b.as.obj;
            if (oa == ob) return true;
            if ((oa->variant_tag == NULL) != (ob->variant_tag == NULL)) return false;
            if (oa->variant_tag && strcmp(oa->variant_tag, ob->variant_tag) != 0) return false;
            if (oa->field_count != ob->field_count) return false;
            for (size_t i = 0; i < oa->field_count; i++) {
                if (!gr_val_eq(oa->fields[i], ob->fields[i])) return false;
            }
            return true;
        }
        default:
            return false;
    }
}

/* ── Maps & Sets (COW, O(1) Hash-Indexed, Deterministic Order) ─────────── */

static void gr_map_rehash(GrMap *m, size_t new_bucket_cap) {
    if (new_bucket_cap < 8) new_bucket_cap = 8;
    int64_t *buckets = (int64_t *)gr_xcalloc(new_bucket_cap, sizeof(int64_t));
    size_t mask = new_bucket_cap - 1;
    for (size_t i = 0; i < m->entry_len; i++) {
        if (!m->entries[i].occupied) continue;
        size_t pos = (size_t)gr_val_hash(m->entries[i].key) & mask;
        while (buckets[pos] != 0) {
            pos = (pos + 1) & mask;
        }
        buckets[pos] = (int64_t)(i + 1);
    }
    m->buckets = buckets;
    m->bucket_cap = new_bucket_cap;
}

static GrMap *gr_map_alloc_empty(void) {
    GrMap *m = (GrMap *)gr_xmalloc(sizeof(GrMap));
    m->rc = 1;
    m->len = 0;
    m->entry_len = 0;
    m->entry_cap = 0;
    m->entries = NULL;
    m->bucket_cap = 8;
    m->buckets = (int64_t *)gr_xcalloc(m->bucket_cap, sizeof(int64_t));
    return m;
}

static GrMap *gr_map_clone(const GrMap *src) {
    GrMap *dst = gr_map_alloc_empty();
    if (src->len == 0) return dst;
    size_t needed_buckets = 8;
    while (needed_buckets < src->len * 2) needed_buckets *= 2;
    size_t ecap = src->len * 2;
    if (ecap < 8) ecap = 8;
    dst->entry_cap = ecap;
    dst->entries = (GrMapEntry *)gr_xmalloc(sizeof(GrMapEntry) * dst->entry_cap);
    size_t idx = 0;
    for (size_t i = 0; i < src->entry_len; i++) {
        if (!src->entries[i].occupied) continue;
        dst->entries[idx].key = gr_retain(src->entries[i].key);
        dst->entries[idx].val = gr_retain(src->entries[i].val);
        dst->entries[idx].occupied = true;
        idx++;
    }
    dst->entry_len = idx;
    dst->len = idx;
    gr_map_rehash(dst, needed_buckets);
    return dst;
}

static int64_t gr_map_find_entry(const GrMap *m, GrVal key) {
    if (m->len == 0 || m->bucket_cap == 0) return -1;
    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_val_hash(key) & mask;
    for (size_t probe = 0; probe < m->bucket_cap; probe++) {
        int64_t b = m->buckets[pos];
        if (b == 0) return -1;
        if (b > 0) {
            size_t eidx = (size_t)(b - 1);
            if (m->entries[eidx].occupied && gr_val_eq(m->entries[eidx].key, key)) {
                return (int64_t)eidx;
            }
        }
        pos = (pos + 1) & mask;
    }
    return -1;
}

static GrMap *gr_map_insert_mut(GrMap *m, GrVal key, GrVal val) {
    if (m->rc > 1) {
        GrMap *copy = gr_map_clone(m);
        m->rc--;
        m = copy;
    }
    int64_t existing = gr_map_find_entry(m, key);
    if (existing >= 0) {
        m->entries[existing].val = gr_retain(val);
        return m;
    }
    if ((m->len + 1) * 2 >= m->bucket_cap) {
        gr_map_rehash(m, m->bucket_cap * 2);
    }
    if (m->entry_len >= m->entry_cap) {
        size_t old_cap = m->entry_cap;
        size_t new_cap = old_cap == 0 ? 8 : old_cap * 2;
        m->entries = (GrMapEntry *)gr_xrealloc_grow(
            m->entries,
            sizeof(GrMapEntry) * old_cap,
            sizeof(GrMapEntry) * new_cap
        );
        m->entry_cap = new_cap;
    }
    size_t eidx = m->entry_len;
    m->entries[eidx].key = gr_retain(key);
    m->entries[eidx].val = gr_retain(val);
    m->entries[eidx].occupied = true;
    m->entry_len = eidx + 1;
    m->len += 1;

    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_val_hash(key) & mask;
    while (m->buckets[pos] > 0) {
        pos = (pos + 1) & mask;
    }
    m->buckets[pos] = (int64_t)(eidx + 1);
    return m;
}

static GrMap *gr_map_remove_mut(GrMap *m, GrVal key) {
    int64_t existing = gr_map_find_entry(m, key);
    if (existing < 0) return m;
    if (m->rc > 1) {
        GrMap *copy = gr_map_clone(m);
        m->rc--;
        m = copy;
        existing = gr_map_find_entry(m, key);
        if (existing < 0) return m;
    }
    size_t mask = m->bucket_cap - 1;
    size_t pos = (size_t)gr_val_hash(key) & mask;
    for (size_t probe = 0; probe < m->bucket_cap; probe++) {
        int64_t b = m->buckets[pos];
        if (b == 0) break;
        if (b == existing + 1) {
            m->buckets[pos] = -1;
            break;
        }
        pos = (pos + 1) & mask;
    }
    m->entries[existing].occupied = false;
    m->len -= 1;
    return m;
}

GrVal gr_map_new(size_t count, const GrVal *keys, const GrVal *vals) {
    GrMap *m = gr_map_alloc_empty();
    for (size_t i = 0; i < count; i++) {
        m = gr_map_insert_mut(m, keys[i], vals[i]);
    }
    GrVal v;
    v.tag = GR_MAP;
    v.as.map = m;
    return v;
}

GrVal gr_map_get(GrVal map, GrVal key) {
    if (map.tag != GR_MAP && map.tag != GR_SET) return gr_none();
    int64_t idx = gr_map_find_entry(map.as.map, key);
    if (idx < 0) return gr_none();
    return gr_retain(map.as.map->entries[idx].val);
}

GrVal gr_map_has(GrVal map, GrVal key) {
    if (map.tag != GR_MAP && map.tag != GR_SET) return gr_bool(false);
    return gr_bool(gr_map_find_entry(map.as.map, key) >= 0);
}

GrVal gr_map_set(GrVal map, GrVal key, GrVal val) {
    if (map.tag != GR_MAP) gr_panic("gr_map_set expects Map");
    GrVal out;
    out.tag = GR_MAP;
    out.as.map = gr_map_insert_mut(map.as.map, key, val);
    return out;
}

GrVal gr_map_remove(GrVal map, GrVal key) {
    if (map.tag != GR_MAP) gr_panic("gr_map_remove expects Map");
    GrVal out;
    out.tag = GR_MAP;
    out.as.map = gr_map_remove_mut(map.as.map, key);
    return out;
}

GrVal gr_map_keys(GrVal map) {
    if (map.tag != GR_MAP && map.tag != GR_SET) gr_panic("gr_map_keys expects Map/Set");
    GrMap *m = map.as.map;
    GrVal out = gr_list_new(0, NULL);
    for (size_t i = 0; i < m->entry_len; i++) {
        if (m->entries[i].occupied) {
            out = gr_list_push(out, m->entries[i].key);
        }
    }
    return out;
}

GrVal gr_map_values(GrVal map) {
    if (map.tag != GR_MAP) gr_panic("gr_map_values expects Map");
    GrMap *m = map.as.map;
    GrVal out = gr_list_new(0, NULL);
    for (size_t i = 0; i < m->entry_len; i++) {
        if (m->entries[i].occupied) {
            out = gr_list_push(out, m->entries[i].val);
        }
    }
    return out;
}

GrVal gr_map_len(GrVal map) {
    if (map.tag != GR_MAP && map.tag != GR_SET) gr_panic("gr_map_len expects Map/Set");
    return gr_int((int64_t)map.as.map->len);
}

GrVal gr_map_is_empty(GrVal map) {
    if (map.tag != GR_MAP && map.tag != GR_SET) gr_panic("gr_map_is_empty expects Map/Set");
    return gr_bool(map.as.map->len == 0);
}

GrVal gr_set_new(size_t count, const GrVal *items) {
    GrMap *m = gr_map_alloc_empty();
    for (size_t i = 0; i < count; i++) {
        m = gr_map_insert_mut(m, items[i], gr_bool(true));
    }
    GrVal v;
    v.tag = GR_SET;
    v.as.map = m;
    return v;
}

GrVal gr_set_has(GrVal set, GrVal item) {
    return gr_map_has(set, item);
}

GrVal gr_set_insert(GrVal set, GrVal item) {
    if (set.tag != GR_SET) gr_panic("gr_set_insert expects Set");
    GrVal out;
    out.tag = GR_SET;
    out.as.map = gr_map_insert_mut(set.as.map, item, gr_bool(true));
    return out;
}

GrVal gr_set_remove(GrVal set, GrVal item) {
    if (set.tag != GR_SET) gr_panic("gr_set_remove expects Set");
    GrVal out;
    out.tag = GR_SET;
    out.as.map = gr_map_remove_mut(set.as.map, item);
    return out;
}

GrVal gr_set_to_list(GrVal set) {
    return gr_map_keys(set);
}

GrVal gr_set_len(GrVal set) {
    return gr_map_len(set);
}

GrVal gr_set_is_empty(GrVal set) {
    return gr_map_is_empty(set);
}

GrVal gr_set_union(GrVal a, GrVal b) {
    GrVal out = gr_retain(a);
    if (b.tag != GR_SET) return out;
    for (size_t i = 0; i < b.as.map->entry_len; i++) {
        if (b.as.map->entries[i].occupied) {
            out = gr_set_insert(out, b.as.map->entries[i].key);
        }
    }
    return out;
}

GrVal gr_set_intersect(GrVal a, GrVal b) {
    GrVal out = gr_set_new(0, NULL);
    if (a.tag != GR_SET || b.tag != GR_SET) return out;
    for (size_t i = 0; i < a.as.map->entry_len; i++) {
        if (a.as.map->entries[i].occupied && gr_truthy(gr_set_has(b, a.as.map->entries[i].key))) {
            out = gr_set_insert(out, a.as.map->entries[i].key);
        }
    }
    return out;
}

GrVal gr_set_diff(GrVal a, GrVal b) {
    GrVal out = gr_set_new(0, NULL);
    if (a.tag != GR_SET || b.tag != GR_SET) return out;
    for (size_t i = 0; i < a.as.map->entry_len; i++) {
        if (a.as.map->entries[i].occupied && !gr_truthy(gr_set_has(b, a.as.map->entries[i].key))) {
            out = gr_set_insert(out, a.as.map->entries[i].key);
        }
    }
    return out;
}

/* ── Structs, Tuples & Tagged Enum Variants (COW) ──────────────────────── */

static GrObj *gr_obj_clone(const GrObj *src) {
    GrObj *dst = (GrObj *)gr_xmalloc(sizeof(GrObj));
    dst->rc = 1;
    dst->variant_tag = src->variant_tag;
    dst->field_count = src->field_count;
    if (src->field_names && src->field_count > 0) {
        dst->field_names = (const char **)gr_xmalloc(sizeof(const char *) * src->field_count);
        memcpy(dst->field_names, src->field_names, sizeof(const char *) * src->field_count);
    } else {
        dst->field_names = NULL;
    }
    if (src->field_count > 0) {
        dst->fields = (GrVal *)gr_xmalloc(sizeof(GrVal) * src->field_count);
        for (size_t i = 0; i < src->field_count; i++) {
            dst->fields[i] = gr_retain(src->fields[i]);
        }
    } else {
        dst->fields = NULL;
    }
    return dst;
}

static GrVal gr_obj_make(const char *tag, size_t count, const char **names, const GrVal *vals) {
    GrObj *o = (GrObj *)gr_xmalloc(sizeof(GrObj));
    o->rc = 1;
    o->variant_tag = tag;
    o->field_count = count;
    if (names && count > 0) {
        o->field_names = (const char **)gr_xmalloc(sizeof(const char *) * count);
        memcpy(o->field_names, names, sizeof(const char *) * count);
    } else {
        o->field_names = NULL;
    }
    if (count > 0) {
        o->fields = (GrVal *)gr_xmalloc(sizeof(GrVal) * count);
        for (size_t i = 0; i < count; i++) {
            o->fields[i] = vals[i];
        }
    } else {
        o->fields = NULL;
    }
    GrVal v;
    v.tag = GR_OBJ;
    v.as.obj = o;
    return v;
}

GrVal gr_struct_new(size_t count, const char **names, const GrVal *vals) {
    return gr_obj_make(NULL, count, names, vals);
}

GrVal gr_tuple_new(size_t count, const GrVal *vals) {
    return gr_obj_make("$tuple", count, NULL, vals);
}

GrVal gr_variant_unit(const char *tag) {
    return gr_obj_make(tag, 0, NULL, NULL);
}

GrVal gr_variant_tuple(const char *tag, size_t count, const GrVal *vals) {
    return gr_obj_make(tag, count, NULL, vals);
}

GrVal gr_variant_record(const char *tag, size_t count, const char **names, const GrVal *vals) {
    return gr_obj_make(tag, count, names, vals);
}

bool gr_is_variant(GrVal v, const char *tag) {
    if (v.tag != GR_OBJ || !v.as.obj->variant_tag || !tag) return false;
    return strcmp(v.as.obj->variant_tag, tag) == 0;
}

static const char *gr_error_tag(const char *name) {
    /* Tags are interned as static strings from codegen (`error:Name`). */
    return name;
}

GrVal gr_error_new(const char *name, size_t count, const char **names, const GrVal *vals) {
    return gr_obj_make(gr_error_tag(name), count, names, vals);
}

bool gr_is_error(GrVal v) {
    if (v.tag != GR_OBJ || !v.as.obj->variant_tag) return false;
    return strncmp(v.as.obj->variant_tag, "error:", 6) == 0;
}

bool gr_is_error_named(GrVal v, const char *name) {
    if (!gr_is_error(v) || !name) return false;
    return strcmp(v.as.obj->variant_tag, name) == 0;
}

void gr_panic_error(GrVal err) {
    if (gr_is_error(err)) {
        const char *text = "";
        GrVal msg = gr_none();
        if (err.as.obj->field_names) {
            msg = gr_field_get(err, "message");
            if (msg.tag == GR_STR && msg.as.str && msg.as.str->data) {
                text = msg.as.str->data;
            }
        }
        fprintf(stderr, "grapheme unhandled error %s: %s\n", err.as.obj->variant_tag, text);
        gr_dec_rc(msg);
        gr_dec_rc(err);
    } else {
        fprintf(stderr, "grapheme unhandled error\n");
        gr_dec_rc(err);
    }
    exit(1);
}

GrVal gr_field_get(GrVal obj, const char *name) {
    if (obj.tag != GR_OBJ || !obj.as.obj->field_names) {
        gr_panic("gr_field_get on non-record value");
    }
    GrObj *o = obj.as.obj;
    for (size_t i = 0; i < o->field_count; i++) {
        if (strcmp(o->field_names[i], name) == 0) {
            return gr_retain(o->fields[i]);
        }
    }
    fprintf(stderr, "missing field '%s'\n", name);
    gr_panic("missing struct/variant field");
    return gr_none();
}

GrVal gr_field_set(GrVal obj, const char *name, GrVal val) {
    return gr_field_set_owned(obj, name, gr_retain(val));
}

GrVal gr_field_set_owned(GrVal obj, const char *name, GrVal val) {
    if (obj.tag != GR_OBJ || !obj.as.obj->field_names) {
        gr_panic("gr_field_set on non-record value");
    }
    GrObj *o = obj.as.obj;
    if (o->rc > 1) {
        GrObj *copy = gr_obj_clone(o);
        o->rc--;
        o = copy;
    }
    for (size_t i = 0; i < o->field_count; i++) {
        if (strcmp(o->field_names[i], name) == 0) {
            o->fields[i] = val;
            GrVal out;
            out.tag = GR_OBJ;
            out.as.obj = o;
            return out;
        }
    }
    fprintf(stderr, "missing field '%s' in set\n", name);
    gr_panic("missing struct field in set");
    return obj;
}

GrVal gr_field_take(GrVal *obj_ptr, const char *name) {
    if (!obj_ptr || obj_ptr->tag != GR_OBJ || !obj_ptr->as.obj->field_names) {
        gr_panic("gr_field_take on non-record value");
    }
    GrObj *o = obj_ptr->as.obj;
    if (o->rc > 1) {
        GrObj *copy = gr_obj_clone(o);
        o->rc--;
        o = copy;
        obj_ptr->as.obj = o;
    }
    for (size_t i = 0; i < o->field_count; i++) {
        if (strcmp(o->field_names[i], name) == 0) {
            GrVal taken = o->fields[i];
            o->fields[i] = gr_none();
            return taken;
        }
    }
    fprintf(stderr, "missing field '%s' in take\n", name);
    gr_panic("missing struct field in take");
    return gr_none();
}

GrVal gr_tuple_get(GrVal obj, size_t idx) {
    if (obj.tag != GR_OBJ || idx >= obj.as.obj->field_count) {
        gr_panic("tuple index out of bounds");
    }
    return gr_retain(obj.as.obj->fields[idx]);
}

/* ── Operators & Guards ────────────────────────────────────────────────── */

static bool gr_align_int_pair(GrVal *a, GrVal *b, GrTag *out_tag) {
    if (a->tag == b->tag && gr_is_any_int_tag(a->tag)) {
        *out_tag = a->tag;
        return true;
    }
    if (gr_is_sized_int_tag(a->tag) && b->tag == GR_INT) {
        *b = gr_coerce_sized(*b, a->tag);
        *out_tag = a->tag;
        return true;
    }
    if (a->tag == GR_INT && gr_is_sized_int_tag(b->tag)) {
        *a = gr_coerce_sized(*a, b->tag);
        *out_tag = b->tag;
        return true;
    }
    return false;
}

static bool gr_align_f32_pair(GrVal *a, GrVal *b) {
    if (a->tag == GR_F32 && b->tag == GR_F32) return true;
    if (a->tag == GR_F32 && b->tag == GR_FLOAT) {
        *b = gr_f32((float)b->as.f);
        return true;
    }
    if (a->tag == GR_FLOAT && b->tag == GR_F32) {
        *a = gr_f32((float)a->as.f);
        return true;
    }
    return false;
}

static int64_t gr_signed_min(unsigned width) {
    if (width >= 64u) return INT64_MIN;
    return -(int64_t)(1ULL << (width - 1u));
}

static int64_t gr_signed_max(unsigned width) {
    if (width >= 64u) return INT64_MAX;
    return (int64_t)((1ULL << (width - 1u)) - 1ULL);
}

static GrVal gr_int_checked_add(GrTag tag, GrVal a, GrVal b, bool *overflow) {
    unsigned w = gr_int_width(tag);
    *overflow = false;
    if (gr_is_unsigned_tag(tag)) {
        uint64_t ua = gr_int_raw_bits(a);
        uint64_t ub = gr_int_raw_bits(b);
        uint64_t sum = ua + ub;
        if (w >= 64u ? (sum < ua) : (sum > gr_int_mask(w))) {
            *overflow = true;
        }
        return gr_sized_int(tag, sum);
    }
    int64_t sa = gr_int_to_i64(a);
    int64_t sb = gr_int_to_i64(b);
    if (w < 64u) {
        int64_t s = sa + sb;
        if (s < gr_signed_min(w) || s > gr_signed_max(w)) *overflow = true;
        return gr_sized_int(tag, (uint64_t)s);
    }
    if ((sb > 0 && sa > INT64_MAX - sb) || (sb < 0 && sa < INT64_MIN - sb)) {
        *overflow = true;
    }
    return gr_sized_int(tag, (uint64_t)sa + (uint64_t)sb);
}

static GrVal gr_int_checked_sub(GrTag tag, GrVal a, GrVal b, bool *overflow) {
    unsigned w = gr_int_width(tag);
    *overflow = false;
    if (gr_is_unsigned_tag(tag)) {
        uint64_t ua = gr_int_raw_bits(a);
        uint64_t ub = gr_int_raw_bits(b);
        if (ua < ub) *overflow = true;
        return gr_sized_int(tag, ua - ub);
    }
    int64_t sa = gr_int_to_i64(a);
    int64_t sb = gr_int_to_i64(b);
    if (w < 64u) {
        int64_t d = sa - sb;
        if (d < gr_signed_min(w) || d > gr_signed_max(w)) *overflow = true;
        return gr_sized_int(tag, (uint64_t)d);
    }
    if ((sb < 0 && sa > INT64_MAX + sb) || (sb > 0 && sa < INT64_MIN + sb)) {
        *overflow = true;
    }
    return gr_sized_int(tag, (uint64_t)sa - (uint64_t)sb);
}

static GrVal gr_int_checked_mul(GrTag tag, GrVal a, GrVal b, bool *overflow) {
    unsigned w = gr_int_width(tag);
    *overflow = false;
    if (gr_is_unsigned_tag(tag)) {
        uint64_t ua = gr_int_raw_bits(a);
        uint64_t ub = gr_int_raw_bits(b);
        uint64_t mask = gr_int_mask(w);
        if (ua != 0 && ub != 0 && ua > mask / ub) {
            *overflow = true;
        }
        return gr_sized_int(tag, ua * ub);
    }
    int64_t sa = gr_int_to_i64(a);
    int64_t sb = gr_int_to_i64(b);
    if (w < 64u) {
        int64_t p = sa * sb;
        if (p < gr_signed_min(w) || p > gr_signed_max(w)) *overflow = true;
        return gr_sized_int(tag, (uint64_t)p);
    }
    if (sa == 0 || sb == 0) return gr_sized_int(tag, 0ULL);
    if ((sa == INT64_MIN && sb == -1) || (sb == INT64_MIN && sa == -1)) {
        *overflow = true;
        return gr_sized_int(tag, (uint64_t)INT64_MIN);
    }
    uint64_t ua = sa < 0 ? (0ULL - (uint64_t)sa) : (uint64_t)sa;
    uint64_t ub = sb < 0 ? (0ULL - (uint64_t)sb) : (uint64_t)sb;
    bool neg = (sa < 0) != (sb < 0);
    uint64_t limit = neg ? ((uint64_t)INT64_MAX + 1ULL) : (uint64_t)INT64_MAX;
    if (ua > limit / ub) {
        *overflow = true;
    }
    uint64_t up = ua * ub;
    uint64_t res = neg ? (0ULL - up) : up;
    return gr_sized_int(tag, res);
}

static int gr_int_cmp(GrTag tag, GrVal a, GrVal b) {
    if (gr_is_unsigned_tag(tag)) {
        uint64_t ua = gr_int_raw_bits(a);
        uint64_t ub = gr_int_raw_bits(b);
        return (ua < ub) ? -1 : ((ua > ub) ? 1 : 0);
    }
    int64_t sa = gr_int_to_i64(a);
    int64_t sb = gr_int_to_i64(b);
    return (sa < sb) ? -1 : ((sa > sb) ? 1 : 0);
}

GrVal gr_eq(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        return gr_bool(gr_int_raw_bits(a) == gr_int_raw_bits(b));
    }
    if (gr_align_f32_pair(&a, &b)) {
        return gr_bool(a.as.f32 == b.as.f32);
    }
    return gr_bool(gr_val_eq(a, b));
}

GrVal gr_ne(GrVal a, GrVal b) {
    return gr_bool(!gr_truthy(gr_eq(a, b)));
}

GrVal gr_add(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        bool ovf = false;
        GrVal r = gr_int_checked_add(itag, a, b, &ovf);
        if (ovf) gr_panic("integer overflow in '+'");
        return r;
    }
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_float(a.as.f + b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_f32(a.as.f32 + b.as.f32);
    if (a.tag == GR_STR && b.tag == GR_STR) return gr_str_concat(a, b);
    gr_panic("invalid operands for '+'");
    return gr_none();
}

GrVal gr_sub(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        bool ovf = false;
        GrVal r = gr_int_checked_sub(itag, a, b, &ovf);
        if (ovf) gr_panic("integer overflow in '-'");
        return r;
    }
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_float(a.as.f - b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_f32(a.as.f32 - b.as.f32);
    gr_panic("invalid operands for '-'");
    return gr_none();
}

GrVal gr_mul(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        bool ovf = false;
        GrVal r = gr_int_checked_mul(itag, a, b, &ovf);
        if (ovf) gr_panic("integer overflow in '*'");
        return r;
    }
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_float(a.as.f * b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_f32(a.as.f32 * b.as.f32);
    gr_panic("invalid operands for '*'");
    return gr_none();
}

GrVal gr_div(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        if (gr_is_unsigned_tag(itag)) {
            uint64_t ua = gr_int_raw_bits(a);
            uint64_t ub = gr_int_raw_bits(b);
            if (ub == 0) gr_panic("division by zero");
            return gr_sized_int(itag, ua / ub);
        }
        int64_t sa = gr_int_to_i64(a);
        int64_t sb = gr_int_to_i64(b);
        if (sb == 0) gr_panic("division by zero");
        if (sa == gr_signed_min(gr_int_width(itag)) && sb == -1) {
            gr_panic("integer overflow in '/'");
        }
        return gr_sized_int(itag, (uint64_t)(sa / sb));
    }
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) {
        if (b.as.f == 0.0) gr_panic("division by zero");
        return gr_float(a.as.f / b.as.f);
    }
    if (gr_align_f32_pair(&a, &b)) {
        if (b.as.f32 == 0.0f) gr_panic("division by zero");
        return gr_f32(a.as.f32 / b.as.f32);
    }
    gr_panic("invalid operands for '/'");
    return gr_none();
}

GrVal gr_rem(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) {
        if (gr_is_unsigned_tag(itag)) {
            uint64_t ua = gr_int_raw_bits(a);
            uint64_t ub = gr_int_raw_bits(b);
            if (ub == 0) gr_panic("modulo by zero");
            return gr_sized_int(itag, ua % ub);
        }
        int64_t sa = gr_int_to_i64(a);
        int64_t sb = gr_int_to_i64(b);
        if (sb == 0) gr_panic("modulo by zero");
        if (sa == gr_signed_min(gr_int_width(itag)) && sb == -1) {
            gr_panic("integer overflow in '%'");
        }
        return gr_sized_int(itag, (uint64_t)(sa % sb));
    }
    gr_panic("invalid operands for '%'");
    return gr_none();
}

GrVal gr_lt(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) return gr_bool(gr_int_cmp(itag, a, b) < 0);
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_bool(a.as.f < b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_bool(a.as.f32 < b.as.f32);
    if (a.tag == GR_CHAR && b.tag == GR_CHAR) return gr_bool(a.as.ch < b.as.ch);
    if (a.tag == GR_STR && b.tag == GR_STR) return gr_bool(strcmp(a.as.str->data, b.as.str->data) < 0);
    gr_panic("invalid operands for '<'");
    return gr_bool(false);
}

GrVal gr_le(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) return gr_bool(gr_int_cmp(itag, a, b) <= 0);
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_bool(a.as.f <= b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_bool(a.as.f32 <= b.as.f32);
    if (a.tag == GR_CHAR && b.tag == GR_CHAR) return gr_bool(a.as.ch <= b.as.ch);
    if (a.tag == GR_STR && b.tag == GR_STR) return gr_bool(strcmp(a.as.str->data, b.as.str->data) <= 0);
    gr_panic("invalid operands for '<='");
    return gr_bool(false);
}

GrVal gr_gt(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) return gr_bool(gr_int_cmp(itag, a, b) > 0);
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_bool(a.as.f > b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_bool(a.as.f32 > b.as.f32);
    if (a.tag == GR_CHAR && b.tag == GR_CHAR) return gr_bool(a.as.ch > b.as.ch);
    if (a.tag == GR_STR && b.tag == GR_STR) return gr_bool(strcmp(a.as.str->data, b.as.str->data) > 0);
    gr_panic("invalid operands for '>'");
    return gr_bool(false);
}

GrVal gr_ge(GrVal a, GrVal b) {
    GrTag itag;
    if (gr_align_int_pair(&a, &b, &itag)) return gr_bool(gr_int_cmp(itag, a, b) >= 0);
    if (a.tag == GR_FLOAT && b.tag == GR_FLOAT) return gr_bool(a.as.f >= b.as.f);
    if (gr_align_f32_pair(&a, &b)) return gr_bool(a.as.f32 >= b.as.f32);
    if (a.tag == GR_CHAR && b.tag == GR_CHAR) return gr_bool(a.as.ch >= b.as.ch);
    if (a.tag == GR_STR && b.tag == GR_STR) return gr_bool(strcmp(a.as.str->data, b.as.str->data) >= 0);
    gr_panic("invalid operands for '>='");
    return gr_bool(false);
}

GrVal gr_not(GrVal a) {
    if (a.tag != GR_BOOL) gr_panic("invalid operand for '!'");
    return gr_bool(!a.as.b);
}

GrVal gr_neg(GrVal a) {
    if (gr_is_any_int_tag(a.tag)) {
        if (gr_is_unsigned_tag(a.tag)) gr_panic("cannot negate unsigned integer");
        int64_t sa = gr_int_to_i64(a);
        if (sa == gr_signed_min(gr_int_width(a.tag))) {
            gr_panic("integer overflow in unary '-'");
        }
        return gr_sized_int(a.tag, (uint64_t)(-sa));
    }
    if (a.tag == GR_FLOAT) return gr_float(-a.as.f);
    if (a.tag == GR_F32) return gr_f32(-a.as.f32);
    gr_panic("invalid operand for unary '-'");
    return gr_none();
}

GrVal gr_bit_not(GrVal a) {
    if (!gr_is_any_int_tag(a.tag)) gr_panic("invalid operand for '~'");
    return gr_sized_int(a.tag, ~gr_int_raw_bits(a));
}

GrVal gr_bit_and(GrVal a, GrVal b) {
    GrTag itag;
    if (!gr_align_int_pair(&a, &b, &itag)) gr_panic("invalid operands for '&'");
    return gr_sized_int(itag, gr_int_raw_bits(a) & gr_int_raw_bits(b));
}

GrVal gr_bit_or(GrVal a, GrVal b) {
    GrTag itag;
    if (!gr_align_int_pair(&a, &b, &itag)) gr_panic("invalid operands for '|'");
    return gr_sized_int(itag, gr_int_raw_bits(a) | gr_int_raw_bits(b));
}

GrVal gr_bit_xor(GrVal a, GrVal b) {
    GrTag itag;
    if (!gr_align_int_pair(&a, &b, &itag)) gr_panic("invalid operands for '^'");
    return gr_sized_int(itag, gr_int_raw_bits(a) ^ gr_int_raw_bits(b));
}

static unsigned gr_extract_shift_amount(GrVal b, unsigned width) {
    if (!gr_is_any_int_tag(b.tag)) gr_panic("shift amount must be an integer");
    if (gr_is_unsigned_tag(b.tag)) {
        uint64_t u = gr_int_raw_bits(b);
        if (u >= (uint64_t)width) gr_panic("shift count out of range");
        return (unsigned)u;
    }
    int64_t s = gr_int_to_i64(b);
    if (s < 0 || s >= (int64_t)width) gr_panic("shift count out of range");
    return (unsigned)s;
}

GrVal gr_shl(GrVal a, GrVal b) {
    if (!gr_is_any_int_tag(a.tag)) gr_panic("invalid left operand for '<<'");
    unsigned w = gr_int_width(a.tag);
    unsigned sh = gr_extract_shift_amount(b, w);
    uint64_t bits = gr_int_raw_bits(a);
    return gr_sized_int(a.tag, bits << sh);
}

GrVal gr_shr(GrVal a, GrVal b) {
    if (!gr_is_any_int_tag(a.tag)) gr_panic("invalid left operand for '>>'");
    unsigned w = gr_int_width(a.tag);
    unsigned sh = gr_extract_shift_amount(b, w);
    if (gr_is_unsigned_tag(a.tag)) {
        uint64_t bits = gr_int_raw_bits(a);
        return gr_sized_int(a.tag, bits >> sh);
    }
    int64_t sv = gr_int_to_i64(a);
    uint64_t u = (uint64_t)sv;
    uint64_t shifted = u >> sh;
    if (sv < 0 && sh > 0) {
        shifted |= (~0ULL << (64u - sh));
    }
    return gr_sized_int(a.tag, shifted);
}

void gr_assert_cond(GrVal cond, const char *msg) {
    if (!gr_truthy(cond)) {
        gr_panic(msg ? msg : "assertion failed");
    }
}

void gr_trap_max_loop(int64_t limit) {
    fprintf(stderr, "grapheme runtime error: @max(%lld) loop bound exceeded\n", (long long)limit);
    exit(2);
}

/* ── Generic Builtin Method Dispatch ───────────────────────────────────── */

GrVal gr_builtin_method0(GrVal recv, const char *method) {
    if (strcmp(method, "to_string") == 0) return gr_to_string(recv);
    if (strcmp(method, "to_owned") == 0) return gr_retain(recv);
    switch (recv.tag) {
        case GR_STR:
            if (strcmp(method, "len") == 0 || strcmp(method, "char_len") == 0) return gr_str_len(recv);
            if (strcmp(method, "byte_len") == 0 || strcmp(method, "len_bytes") == 0) return gr_str_byte_len(recv);
            if (strcmp(method, "is_empty") == 0) return gr_str_is_empty(recv);
            if (strcmp(method, "trim") == 0) return gr_str_trim(recv);
            if (strcmp(method, "chars") == 0) return gr_str_chars(recv);
            if (strcmp(method, "lines") == 0) return gr_str_lines(recv);
            break;
        case GR_CHAR:
            if (strcmp(method, "is_ascii_digit") == 0) return gr_char_is_ascii_digit(recv);
            if (strcmp(method, "is_ascii_alpha") == 0) return gr_char_is_ascii_alpha(recv);
            if (strcmp(method, "is_ascii_alnum") == 0) return gr_char_is_ascii_alnum(recv);
            if (strcmp(method, "is_whitespace") == 0) return gr_char_is_whitespace(recv);
            if (strcmp(method, "to_int") == 0) return gr_char_to_int(recv);
            break;
        case GR_LIST:
            if (strcmp(method, "len") == 0) return gr_list_len(recv);
            if (strcmp(method, "is_empty") == 0) return gr_list_is_empty(recv);
            if (strcmp(method, "first") == 0) return gr_list_first(recv);
            if (strcmp(method, "last") == 0) return gr_list_last(recv);
            break;
        case GR_MAP:
            if (strcmp(method, "len") == 0) return gr_map_len(recv);
            if (strcmp(method, "is_empty") == 0) return gr_map_is_empty(recv);
            if (strcmp(method, "keys") == 0) return gr_map_keys(recv);
            if (strcmp(method, "values") == 0) return gr_map_values(recv);
            break;
        case GR_SET:
            if (strcmp(method, "len") == 0) return gr_set_len(recv);
            if (strcmp(method, "is_empty") == 0) return gr_set_is_empty(recv);
            if (strcmp(method, "to_list") == 0) return gr_set_to_list(recv);
            break;
        default:
            break;
    }
    fprintf(stderr, "unknown 0-arg builtin method '%s' on tag %d\n", method, (int)recv.tag);
    gr_panic("unknown builtin method");
    return gr_none();
}

static GrVal gr_int_overflow_method(GrVal recv, const char *method, GrVal rhs) {
    GrTag tag = recv.tag;
    if (rhs.tag != tag && rhs.tag == GR_INT) {
        rhs = gr_coerce_sized(rhs, tag);
    }
    if (rhs.tag != tag) gr_panic("mismatched integer types in overflow method");
    unsigned w = gr_int_width(tag);
    uint64_t ua = gr_int_raw_bits(recv);
    uint64_t ub = gr_int_raw_bits(rhs);

    if (strcmp(method, "wrapping_add") == 0) return gr_sized_int(tag, ua + ub);
    if (strcmp(method, "wrapping_sub") == 0) return gr_sized_int(tag, ua - ub);
    if (strcmp(method, "wrapping_mul") == 0) return gr_sized_int(tag, ua * ub);

    if (strcmp(method, "checked_add") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_add(tag, recv, rhs, &ovf);
        return ovf ? gr_none() : r;
    }
    if (strcmp(method, "checked_sub") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_sub(tag, recv, rhs, &ovf);
        return ovf ? gr_none() : r;
    }
    if (strcmp(method, "checked_mul") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_mul(tag, recv, rhs, &ovf);
        return ovf ? gr_none() : r;
    }
    if (strcmp(method, "saturating_add") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_add(tag, recv, rhs, &ovf);
        if (!ovf) return r;
        if (gr_is_unsigned_tag(tag)) return gr_sized_int(tag, gr_int_mask(w));
        return gr_sized_int(tag, (uint64_t)(gr_int_to_i64(rhs) >= 0 ? gr_signed_max(w) : gr_signed_min(w)));
    }
    if (strcmp(method, "saturating_sub") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_sub(tag, recv, rhs, &ovf);
        if (!ovf) return r;
        if (gr_is_unsigned_tag(tag)) return gr_sized_int(tag, 0ULL);
        return gr_sized_int(tag, (uint64_t)(gr_int_to_i64(rhs) < 0 ? gr_signed_max(w) : gr_signed_min(w)));
    }
    if (strcmp(method, "saturating_mul") == 0) {
        bool ovf = false;
        GrVal r = gr_int_checked_mul(tag, recv, rhs, &ovf);
        if (!ovf) return r;
        if (gr_is_unsigned_tag(tag)) return gr_sized_int(tag, gr_int_mask(w));
        bool same_sign = (gr_int_to_i64(recv) < 0) == (gr_int_to_i64(rhs) < 0);
        return gr_sized_int(tag, (uint64_t)(same_sign ? gr_signed_max(w) : gr_signed_min(w)));
    }
    fprintf(stderr, "unknown 1-arg integer builtin method '%s'\n", method);
    gr_panic("unknown builtin method");
    return gr_none();
}

GrVal gr_builtin_method1(GrVal recv, const char *method, GrVal a0) {
    if (gr_is_any_int_tag(recv.tag)) {
        return gr_int_overflow_method(recv, method, a0);
    }
    switch (recv.tag) {
        case GR_STR:
            if (strcmp(method, "char_at") == 0) return gr_str_char_at(recv, a0);
            if (strcmp(method, "byte_at") == 0) return gr_str_byte_at(recv, a0);
            if (strcmp(method, "char_at_byte") == 0) return gr_str_char_at_byte(recv, a0);
            if (strcmp(method, "next_char_offset") == 0) return gr_str_next_char_offset(recv, a0);
            if (strcmp(method, "contains") == 0) return gr_str_contains(recv, a0);
            if (strcmp(method, "starts_with") == 0) return gr_str_starts_with(recv, a0);
            if (strcmp(method, "ends_with") == 0) return gr_str_ends_with(recv, a0);
            if (strcmp(method, "split") == 0) return gr_str_split(recv, a0);
            break;
        case GR_LIST:
            if (strcmp(method, "get") == 0) return gr_list_get(recv, a0);
            if (strcmp(method, "push") == 0) return gr_list_push(recv, a0);
            break;
        case GR_MAP:
            if (strcmp(method, "get") == 0) return gr_map_get(recv, a0);
            if (strcmp(method, "has") == 0 || strcmp(method, "contains_key") == 0) {
                return gr_map_has(recv, a0);
            }
            if (strcmp(method, "remove") == 0) return gr_map_remove(recv, a0);
            break;
        case GR_SET:
            if (strcmp(method, "has") == 0 || strcmp(method, "contains") == 0) {
                return gr_set_has(recv, a0);
            }
            if (strcmp(method, "insert") == 0) return gr_set_insert(recv, a0);
            if (strcmp(method, "remove") == 0) return gr_set_remove(recv, a0);
            if (strcmp(method, "union") == 0) return gr_set_union(recv, a0);
            if (strcmp(method, "intersect") == 0) return gr_set_intersect(recv, a0);
            if (strcmp(method, "diff") == 0) return gr_set_diff(recv, a0);
            break;
        default:
            break;
    }
    fprintf(stderr, "unknown 1-arg builtin method '%s' on tag %d\n", method, (int)recv.tag);
    gr_panic("unknown builtin method");
    return gr_none();
}

GrVal gr_builtin_method2(GrVal recv, const char *method, GrVal a0, GrVal a1) {
    switch (recv.tag) {
        case GR_STR:
            if (strcmp(method, "slice_bytes") == 0) return gr_str_slice_bytes(recv, a0, a1);
            if (strcmp(method, "slice_chars") == 0) return gr_str_slice_chars(recv, a0, a1);
            if (strcmp(method, "slice_ref") == 0) return gr_str_slice_ref(recv, a0, a1);
            break;
        case GR_LIST:
            if (strcmp(method, "set") == 0) return gr_list_set(recv, a0, a1);
            break;
        case GR_MAP:
            if (strcmp(method, "set") == 0 || strcmp(method, "insert") == 0) {
                return gr_map_set(recv, a0, a1);
            }
            break;
        default:
            break;
    }
    fprintf(stderr, "unknown 2-arg builtin method '%s' on tag %d\n", method, (int)recv.tag);
    gr_panic("unknown builtin method");
    return gr_none();
}

/* ── For-Loop Iterable Adapter ─────────────────────────────────────────── */

GrVal gr_iter_to_list(GrVal iterable) {
    switch (iterable.tag) {
        case GR_LIST:
            return gr_retain(iterable);
        case GR_SET:
            return gr_set_to_list(iterable);
        case GR_STR:
            return gr_str_chars(iterable);
        case GR_MAP: {
            GrMap *m = iterable.as.map;
            GrVal out = gr_list_new(0, NULL);
            for (size_t i = 0; i < m->entry_len; i++) {
                if (m->entries[i].occupied) {
                    GrVal pair[2];
                    pair[0] = m->entries[i].key;
                    pair[1] = m->entries[i].val;
                    out = gr_list_push(out, gr_tuple_new(2, pair));
                }
            }
            return out;
        }
        default:
            gr_panic("cannot iterate over non-collection value");
            return gr_list_new(0, NULL);
    }
}

/* ── Native Host I/O Helpers ───────────────────────────────────────────── */

GrVal gr_read_file(const char *path) {
    FILE *fp = fopen(path, "rb");
    if (!fp) {
        fprintf(stderr, "failed to open input file: %s\n", path);
        exit(1);
    }
    if (fseek(fp, 0, SEEK_END) != 0) {
        fclose(fp);
        gr_panic("fseek failed");
    }
    long sz = ftell(fp);
    if (sz < 0) {
        fclose(fp);
        gr_panic("ftell failed");
    }
    rewind(fp);
    char *buf = (char *)malloc((size_t)sz + 1);
    if (!buf) {
        fclose(fp);
        gr_panic("out of memory");
    }
    size_t got = fread(buf, 1, (size_t)sz, fp);
    fclose(fp);
    buf[got] = '\0';
    GrVal res = gr_str_from_len(buf, got);
    free(buf);
    return res;
}

bool gr_write_file(const char *path, GrVal content) {
    if (content.tag != GR_STR) return false;
    FILE *fp = fopen(path, "wb");
    if (!fp) return false;
    size_t wrote = fwrite(content.as.str->data, 1, content.as.str->byte_len, fp);
    fclose(fp);
    return wrote == content.as.str->byte_len;
}

void gr_print_val(GrVal v) {
    GrVal s = gr_to_string(v);
    fwrite(s.as.str->data, 1, s.as.str->byte_len, stdout);
    fputc('\n', stdout);
}
