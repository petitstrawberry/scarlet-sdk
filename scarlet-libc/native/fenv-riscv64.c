#include <fenv.h>
#if !defined(__riscv) || __riscv_xlen != 64
#error "This native fenv adapter requires RISC-V 64"
#endif
/* FE_* values are the frm encodings, so the dynamic rounding mode is read and
 * written as it is. */
int fegetround(void) {
    unsigned long frm;
    __asm__ volatile("frrm %0" : "=r"(frm));
    return (int)frm;
}
int fesetround(int rounding) {
    if (rounding != FE_TONEAREST && rounding != FE_UPWARD &&
        rounding != FE_DOWNWARD && rounding != FE_TOWARDZERO)
        return -1;
    __asm__ volatile("fsrm %0" : : "r"((unsigned long)rounding) : "memory");
    return 0;
}
