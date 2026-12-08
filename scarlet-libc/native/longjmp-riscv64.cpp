//===-- Implementation of longjmp for RISC-V 64 ---------------------------===//
//
// Part of the LLVM Project, under the Apache License v2.0 with LLVM Exceptions.
// See https://llvm.org/LICENSE.txt for license information.
// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//
//===----------------------------------------------------------------------===//

// Adaptation of LLVM libc's src/setjmp/riscv/longjmp.cpp: public Scarlet C ABI,
// using its existing LLVM-compatible jmp_buf, written as one naked function so
// that no epilogue overwrites the restored registers.
#include <setjmp.h>
#include <stddef.h>
#if !defined(__riscv) || __riscv_xlen != 64 || !__riscv_float_abi_double
#error "This implementation requires Scarlet RISC-V 64 with the lp64d ABI."
#endif
static_assert(offsetof(__jmp_buf, __pc) == 0);
static_assert(offsetof(__jmp_buf, __regs) == 8);
static_assert(offsetof(__jmp_buf, __sp) == 104);
static_assert(offsetof(__jmp_buf, __fpregs) == 112);
static_assert(sizeof(__jmp_buf) == 208);

extern "C" {

[[gnu::naked, noreturn]] void longjmp([[maybe_unused]] jmp_buf buf,
                                    [[maybe_unused]] int val) {
  asm(
      // The return address, the callee-saved GPRs s0-s11 and the stack pointer.
      R"(
        ld ra,    0(a0)
        ld s0,    8(a0)
        ld s1,   16(a0)
        ld s2,   24(a0)
        ld s3,   32(a0)
        ld s4,   40(a0)
        ld s5,   48(a0)
        ld s6,   56(a0)
        ld s7,   64(a0)
        ld s8,   72(a0)
        ld s9,   80(a0)
        ld s10,  88(a0)
        ld s11,  96(a0)
        ld sp,  104(a0)
      )"
      // The callee-saved FP registers fs0-fs11.
      R"(
        fld fs0,  112(a0)
        fld fs1,  120(a0)
        fld fs2,  128(a0)
        fld fs3,  136(a0)
        fld fs4,  144(a0)
        fld fs5,  152(a0)
        fld fs6,  160(a0)
        fld fs7,  168(a0)
        fld fs8,  176(a0)
        fld fs9,  184(a0)
        fld fs10, 192(a0)
        fld fs11, 200(a0)
      )"
      // setjmp returns val, or 1 for 0. val is a C int, so its sign-extended
      // 32-bit value is compared.
      R"(
        sext.w a1, a1
        seqz a0, a1
        add a0, a0, a1
        ret
      )");
}

} // extern "C"
