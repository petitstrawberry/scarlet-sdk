//===-- Implementation of setjmp for RISC-V 64 ----------------------------===//
//
// Part of the LLVM Project, under the Apache License v2.0 with LLVM Exceptions.
// See https://llvm.org/LICENSE.txt for license information.
// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//
//===----------------------------------------------------------------------===//

// Adaptation of LLVM libc's src/setjmp/riscv/setjmp.cpp: public Scarlet C ABI,
// using its existing LLVM-compatible jmp_buf, written as one naked function so
// that no prologue touches the registers being saved.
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

[[gnu::naked, gnu::returns_twice]] int setjmp([[maybe_unused]] jmp_buf buf) {
  asm(
      // The return address, the callee-saved GPRs s0-s11 and the stack pointer.
      R"(
        sd ra,    0(a0)
        sd s0,    8(a0)
        sd s1,   16(a0)
        sd s2,   24(a0)
        sd s3,   32(a0)
        sd s4,   40(a0)
        sd s5,   48(a0)
        sd s6,   56(a0)
        sd s7,   64(a0)
        sd s8,   72(a0)
        sd s9,   80(a0)
        sd s10,  88(a0)
        sd s11,  96(a0)
        sd sp,  104(a0)
      )"
      // The callee-saved FP registers fs0-fs11.
      R"(
        fsd fs0,  112(a0)
        fsd fs1,  120(a0)
        fsd fs2,  128(a0)
        fsd fs3,  136(a0)
        fsd fs4,  144(a0)
        fsd fs5,  152(a0)
        fsd fs6,  160(a0)
        fsd fs7,  168(a0)
        fsd fs8,  176(a0)
        fsd fs9,  184(a0)
        fsd fs10, 192(a0)
        fsd fs11, 200(a0)
      )"
      R"(
        li a0, 0
        ret
      )");
}

} // extern "C"
