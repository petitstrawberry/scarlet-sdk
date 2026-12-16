# Kernel builds for external build systems

`kernel resolve` and `kernel build` are independent of the legacy `build`,
`check`, `clippy`, `image` and `run` commands. They do not call the compatibility
Cargo command factory, refresh BSP dependencies, compose images, expand userspace
bundles or execute image hooks. Legacy commands keep their existing behavior.

## Read-only sources and writable output

The new commands read schema-2 project manifests, BSP sources, kernel/module
sources, Cargo locks and target specifications without writing into those inputs.
`--work-dir` must not overlap the source project. It has an exclusive writer lock.

The SDK copies BSP files into `kernel-build/bsp` below the work directory,
generates `kernel-build/.scarlet/scarlet-modules`, and sends Cargo outputs to
`kernel-build/target`. Kernel/module sources remain read-only path dependencies.
BSP path dependencies are rebased to their declaring source directory; the
aggregation dependency is replaced with the generated crate. Local path-crate
dependencies are inventoried recursively. Directory symlinks must be materialized
beforehand; regular file symlinks are resolved to their pinned contents.

Generated `target`, `.git` and `.scarlet` directories are excluded from local
source inventories and BSP copying. This avoids copying or hashing development
Cargo caches. Whole-tree external/Git bindings use the existing SDK tree digest,
so external providers should supply clean source trees without build caches.

BSP packages must be standalone Cargo packages. Workspace inheritance and
multi-package BSP workspaces are rejected rather than silently rewritten.
Source includes and build-script assets needed by the BSP must be within its
source tree, or use externally supplied absolute paths. Parent-directory Cargo
configuration is not implicitly reproduced; pass shared configuration explicitly.

## CLI

```sh
cargo scarlet kernel resolve \
  --project /src/board --work-dir /build/kernel \
  --no-fetch --output /build/kernel-inputs.json

RUSTC=/tools/bin/rustc cargo scarlet kernel build \
  --project /src/board --work-dir /build/kernel \
  --inputs /build/kernel-inputs.json --frozen \
  --cargo /tools/bin/cargo --toolchain-bin /tools/bin --release --symbols required
```

The target normally comes from the BSP's `.cargo/config.toml` (or legacy
`[kernel].target_json`). `--target` overrides it with a built-in target triple,
an explicit JSON specification or a bound `input:` identity. Relative explicit
target/config/lock paths are relative to the CLI working directory; manifest
kernel/module paths remain relative to the project manifest. JSON target paths
are resolved before staging, so moving the BSP does not break relative target
specifications. Relative BSP linker-script paths continue to resolve inside the
staged BSP tree.

`--cargo` defaults to Cargo on the invoking process's `PATH`. The new command
inherits `CARGO_HOME`, `RUSTC`, `RUSTDOC`, Rust flags and tool configuration from
the caller. It explicitly sets `CARGO_TARGET_DIR` to its writable target directory.
The Nix SDK wrapper retains its legacy tool `PATH`; choose `--cargo` and `RUSTC`
explicitly when providing a different toolchain through that wrapper.
`--toolchain-bin` prepends the supplied directory to the child commands' `PATH`,
so linker and related tools can also come from the external toolchain without
changing the legacy wrapper or the SDK process environment.

`--no-fetch` forbids SDK source acquisition and passes Cargo `--offline` and
`CARGO_NET_OFFLINE=true`. `--frozen` also enables this offline behavior and
requires a binding for every consumed SDK input. Cargo's registry/Git dependencies,
compiler/sysroot, workspace-provided transitive dependencies and build environment
still belong to the caller; use a pinned
vendor configuration or prepared Cargo home. These flags are not a network
sandbox for arbitrary build scripts.

`--cargo-config` passes a caller-supplied Cargo configuration to both metadata
and build commands, for example to select an absolute Nix vendor directory.
`--cargo-lock` supplies a lock for the staged dependency graph; otherwise the
source BSP's lock is copied when present. `--locked` prevents Cargo from changing
that staged lock. Input freezing and Cargo lock enforcement are separate options.
The original lock is never updated. The generated aggregation package remains
`scarlet-modules` version `0.1.0`, as in the compatibility generator.

Kernel sources accept local paths, `input:` directory bindings, or Git sources.
Git sources select the declared kernel/module package by name inside the resolved
repository, so repositories with a nested `kernel/Cargo.toml` are supported.
Ambiguous or missing package names fail; external bindings may also point
directly at the desired crate directory.
Enabled modules accept the existing source selectors and feature controls. Local
and Git module inputs are resolved to directories; registry module dependencies
are left to the caller's Cargo environment. Disabled modules are omitted. The
metadata graph is checked for a single selected kernel package and explicitly
disabled kernel features before compilation. Modules and the kernel must refer
to the same kernel source; the SDK does not patch dependency manifests in
read-only source trees to reconcile inconsistent provider inputs.
A feature the linked image needs (see `link-features` in the
[contract](1.0-contract.md#project-and-bundle-manifests)) is reported as an error
instead of being added, because the resolved inputs are frozen.

`kernel resolve` invokes neither Cargo nor the compiler. It generates the same
version-1 input-file format described in [artifact composition](artifact-composition.md).
Named or pinned Git directory bindings can be supplied with repeatable `--bind`.
Frozen mode detects source-file additions/removals, content/permission changes
and changed kernel/module inputs before clearing a previous build workspace.
The source manifest is pinned as a whole; Nix callers should supply a kernel-only
project/input closure if unrelated userspace edits must not invalidate the kernel
derivation. The adapter does not automatically filter a complete OS repository.

After a successful build, the SDK selects the BSP executable from Cargo's JSON
artifact messages, verifies that it belongs to the selected BSP and target
directory, and publishes:

- `kernel.elf`: the selected kernel binary (`--bin scarlet` by default).
- `kernel.json`: version, target, profile, binary name, postprocessing SHA-256 and
  a `symbols` report (mode, status, format, entry count, payload and capacity bytes),
  with a relative artifact path so temporary build paths are not published.

A failed build or symbol-processing step does not replace the last published
kernel or metadata. The original Cargo artifact is left unchanged.

## Runtime symbols

The new path populates the BSP's reserved `.scarlet_ksyms` section before
publishing the kernel. `--symbols` selects the policy:

- `auto` (default): process kernels with the reservation; skip non-ELF artifacts
  and ELF files without the section. Malformed ELF or an invalid reservation fails.
- `required`: require a usable reservation and symbol table. Use this for Scarlet
  kernel derivations so missing symbols cannot silently pass.
- `off`: publish the original executable bytes without symbol processing.

The SDK reads ELF symbols directly; no external `nm` or `objcopy` is required.
It supports little-endian ELF32/ELF64 fixed-address executables (`ET_EXEC`) with
ordinary section/symbol numbering. Defined global and weak function, object and
untyped symbols in allocated sections, plus absolute symbols, are sorted by name
and deduplicated. Conflicting addresses for one name fail. Process before stripping
`.symtab`; PIE and extended ELF numbering are not supported.

The reservation must be allocated, file-backed, eight-byte aligned and fully
mapped by a readable `PT_LOAD`. `__SCARLET_KSYMS_START` and
`__SCARLET_KSYMS_END` must exactly bound it. The SDK writes the format consumed by
Scarlet's module loader: little-endian u64 count, then u64 address, u64 UTF-8 name
length and name bytes per entry. Unused reservation bytes are zeroed. ELF headers,
load addresses, section layout and file size remain unchanged. If the table does
not fit, enlarge the BSP reservation and relink; the SDK never grows sections.

This policy applies only to `kernel build` and `lib.mkKernel`. The legacy
symbol-injection step and compatibility commands retain their existing behavior.

## Nix

The flake exports `lib.mkKernel` alongside `lib.mkImage`:

```nix
kernel = scarlet-sdk.lib.mkKernel {
  inherit pkgs;
  sdk = scarlet-sdk.packages.${pkgs.stdenv.hostPlatform.system}.cargo-scarlet;
  toolchain = scarletToolchain;
  symbols = "required"; # Defaults to "auto"; also accepts "off".
  project = ./kernel-project;
  target = ./targets/aarch64-unknown-none-elf.json;
  # Built-in Rust target triples can instead be provided as strings.
  # cargoConfig = vendorConfig;
  # cargoLock = ./Cargo.lock;
};

image = scarlet-sdk.lib.mkImage {
  inherit pkgs;
  sdk = scarlet-sdk.packages.${pkgs.stdenv.hostPlatform.system}.cargo-scarlet;
  project = ./image-project;
  target = "aarch64-unknown-none-elf";
  kernel = "${kernel}/kernel.elf";
  bindings."input:hello" = "${helloPackage}/bin/hello";
  limineEfi = "${liminePackage}/BOOTAA64.EFI";
};
```

For a literal Nix target-file path, `mkKernel` preserves the JSON filename in
a directory output instead of using a store-hash-prefixed filename. If supplying
a generated target as a string, use a directory output with a stable filename.

`mkKernel` creates a writable Cargo home and uses the explicit toolchain's Cargo,
Rustc and Rustdoc. It runs resolution without fetching, then a frozen kernel
build. Supply a vendor config when dependencies are needed. An explicit
`cargoLock` also enables Cargo `--locked`. Only `kernel.elf` and `kernel.json`
are published; staged sources, target directories and temporary bindings remain
inside the derivation. The image derivation depends on kernel and userspace;
the kernel derivation has no dependency on the userspace derivation.

The `external-kernel` flake check builds a small native-host BSP, no_std kernel
and static module from read-only store inputs using real Cargo. It validates
the build interface and module linkage, not a bootable Scarlet kernel or board.

An AArch64 Scarlet kernel built with required symbol processing was also booted
in QEMU through the artifact composition route; see the
[boot validation record](validation/kernel-symbols-qemu.md).
