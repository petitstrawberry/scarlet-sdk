#include <limits.h>
#include <math.h>

#if !defined(__riscv) || __riscv_xlen != 64 || __riscv_flen < 64
#error "The native Scarlet lrint runtime requires RV64 with the D extension"
#endif
_Static_assert(CHAR_BIT == 8 && sizeof(long) == 8,
    "The native Scarlet lrint runtime requires LP64");

/* FCVT.L with the dynamic rounding mode rounds as frm says and records
 * inexact, or invalid for NaN and out-of-range values, in fflags. */
long lrint(double value)
{
    long result;
    __asm__ volatile("fcvt.l.d %0, %1, dyn" : "=r"(result) : "f"(value));
    return result;
}

long lrintf(float value)
{
    long result;
    __asm__ volatile("fcvt.l.s %0, %1, dyn" : "=r"(result) : "f"(value));
    return result;
}
