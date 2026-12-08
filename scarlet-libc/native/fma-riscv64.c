#include <math.h>

#if !defined(__riscv) || __riscv_flen < 64
#error "The native Scarlet FMA runtime requires RISC-V with the D extension"
#endif

/* One hardware operation preserves fused rounding under the dynamic rounding
 * mode and fflags. Keeping the instruction explicit also prevents a builtin
 * lowering from recursively calling the C ABI function being defined here. */
double fma(double x, double y, double z)
{
    double result;
    __asm__ volatile("fmadd.d %0, %1, %2, %3"
        : "=f"(result) : "f"(x), "f"(y), "f"(z) : "memory");
    return result;
}

float fmaf(float x, float y, float z)
{
    float result;
    __asm__ volatile("fmadd.s %0, %1, %2, %3"
        : "=f"(result) : "f"(x), "f"(y), "f"(z) : "memory");
    return result;
}
