/*
 * Grapheme Unboxed Native LLVM Runtime Shim (RFC-0015 / Slice 1)
 *
 * Minimal strict-C99 runtime support linked alongside LLVM IR (.ll) emitted by
 * compiler/llvm.gr. No GrVal boxing — all functions accept native unboxed ABI
 * scalars and opaque pointers.
 */

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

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
    char out[5];
    size_t n = 0;
    if (cp < 0x80u) {
        out[0] = (char)cp;
        n = 1;
    } else if (cp < 0x800u) {
        out[0] = (char)(0xC0u | (cp >> 6));
        out[1] = (char)(0x80u | (cp & 0x3Fu));
        n = 2;
    } else if (cp < 0x10000u) {
        out[0] = (char)(0xE0u | (cp >> 12));
        out[1] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        out[2] = (char)(0x80u | (cp & 0x3Fu));
        n = 3;
    } else {
        out[0] = (char)(0xF0u | (cp >> 18));
        out[1] = (char)(0x80u | ((cp >> 12) & 0x3Fu));
        out[2] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
        out[3] = (char)(0x80u | (cp & 0x3Fu));
        n = 4;
    }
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
