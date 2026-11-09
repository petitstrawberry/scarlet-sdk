# New kernel path: runtime symbols and QEMU boot

Validated on 2026-11-10 on aarch64-darwin, using the existing Scarlet
`projects/aarch64-limine-full` BSP and kernel sources. No Scarlet source changes
or compatibility build/image commands were used.

## Build and composition

The caller provided the prepared Cargo home and Scarlet Rust toolchain
(`scarlet-rust-toolchain-9f9ef5a48648`). The build used a temporary work directory
outside the read-only source project:

```sh
export CARGO_HOME="$project/.scarlet/cache/cargo-home"
export RUSTC="$toolchain/bin/rustc"
cargo-scarlet kernel build \
  --project "$project" --work-dir "$work/kernel" \
  --cargo "$toolchain/bin/cargo" --toolchain-bin "$toolchain/bin" \
  --no-fetch --locked --release --symbols required

cargo-scarlet compose \
  --project "$work/image-project" --work-dir "$work/image" \
  --target aarch64-unknown-none-elf \
  --kernel-elf "$work/kernel/kernel.elf" --limine-efi "$loader" \
  --no-fetch --bind "input:initramfs=$initramfs"
```

The image project declared a `limine-uefi` boot image and a copy layer for
`input:initramfs`. Its command line was
`console=ttyS0 root=/dev/vblk1 rootfstype=ext2`. The existing prebuilt initramfs,
rootfs and EFI loader from that Scarlet project were reused; userspace was not
rebuilt. The EFI loader was extracted from the existing ESP without modifying it.

## Artifact checks

| Check | Result |
| --- | --- |
| Kernel SHA-256 | `25902d15661858b06d56d043ad36042c2249dfc48579ef5a957290baf9a4f31f` |
| Runtime symbol entries | 2,637 |
| Encoded payload / reserved capacity | 314,143 / 524,288 bytes |
| Differences from original Cargo executable | Confined to `.scarlet_ksyms` |
| ELF size, headers and bytes outside reservation | Unchanged |
| Unused reservation bytes | Zero |
| Kernel extracted from new boot image | Byte-identical to published `kernel.elf` |

The table was decoded independently from the final ELF and checked against the
metadata count, payload length and SHA-256.

## Runtime checks

QEMU 11.1.0 used `virt,gic-version=3,acpi=off,virtualization=on`, `-cpu max`,
TCG, 2 CPUs, 2 GiB RAM and its bundled AArch64 EDK2 firmware. The new boot image
and existing rootfs were attached as virtio PCI block devices. `-snapshot`
protected the disk inputs and `-net none` disabled networking. Firmware variables
used a temporary copy. No graphical desktop validation was attempted.

Kernel messages use the framebuffer console on this BSP. The kernel log ring
was therefore read through QMP/HMP `memsave` at the local `log::BUF`, `HEAD` and
`TAIL` addresses from the ELF symbol table, with the VM briefly stopped. It showed:

```text
[lsm] symbol table: 2637 symbol(s) registered (0 errors)
```

The UART log confirmed the userspace boot milestones:

```text
init: starting /bin/stemd in the default Environment
Login successful for user: root
Welcome to Scarlet Shell!
stemd: All services launched
stemd: Loaded 26 applications
```

Both runtime symbol registration and the shell/service milestones were asserted
in the validation driver. QEMU was then shut down. This validates boot and
runtime table ingestion; dynamic module loading was not exercised separately.

Local evidence is retained under
`target/validation/kernel-symbols-qemu-20261110/`: `kernel.elf`, `kernel.json`,
`validation.json`, build/composition logs, UART and kernel log captures, the image
manifest and QEMU arguments. Paths in captured arguments identify the temporary
validation directory, which was removed after preserving results. No dependency
caches or temporary build checkouts were retained there.
