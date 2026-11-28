# scarlet-sdk

Build tools for [Scarlet](https://github.com/petitstrawberry/Scarlet).

Cargo and script build layers are deprecated and retain their existing build,
cache, and environment behavior during migration. Prefer externally built
artifacts. See the [redesign proposal](docs/sdk-redesign.md).

For external build systems, use [artifact resolution and composition](docs/artifact-composition.md):
`resolve` records local input bindings and `compose` generates images in a separate
work directory. The flake exports `lib.mkImage` for Nix callers.

For kernel derivations, [external kernel builds](docs/external-kernel.md) provide
`kernel resolve` / `kernel build` and `lib.mkKernel` with read-only source inputs.

## Installing

```bash
cargo install --git https://github.com/petitstrawberry/scarlet-sdk cargo-scarlet
cargo install --git https://github.com/petitstrawberry/scarlet-sdk cargo-scarlet-plugin-limine
```

Or from a local clone:

```bash
git clone https://github.com/petitstrawberry/scarlet-sdk.git
cd scarlet-sdk
cargo install --path cargo-scarlet
cargo install --path cargo-scarlet-plugin-limine
```

## Tools

| Package | Binary | Description |
|---------|--------|-------------|
| `cargo-scarlet` | `cargo-scarlet` | Build system CLI — reads `scarlet.toml`, builds kernel, composes images |
| `cargo-scarlet-plugin-limine` | `cargo-scarlet-plugin-limine` | Limine UEFI boot image plugin |

## Native C/C++ runtime

[`scarlet-libc`](scarlet-libc/README.md) owns the native C runtime, public C
headers, and C/C++ support sources. It is a standalone Cargo package, excluded
from the host-tool workspace. Its ABI and syscall crates are pinned dependencies
from Scarlet; the SDK does not duplicate the operating-system ABI definitions.

The AArch64 C/C++ runtime is provided as a separate Nix package:

```sh
nix build .#scarlet-native-runtime --no-link
```

It installs `libscarlet_c.a`, libc++, libc++abi, the C/C++ support archives,
headers, and `share/scarlet/cmake/aarch64-scarlet.cmake`. Nix owns its build
directory and store output. The CLI packages do not link the target runtime.
Engine-specific bridges and libraries remain with their consumers.
The runtime installation check links filesystem, strings, containers and
thread support into a real AArch64 ELF. Native Rust applications use the
Scarlet compiler for the final link and OSABI. This package does not yet
provide a standalone Native C/C++ compiler driver or establish guest execution.

## Host Dependencies

Image generation uses external filesystem and disk-image tools:

- `mke2fs`, `debugfs`, `truncate`, `du` for `format = "ext2"` and `format = "gpt-ext2"`
- `mformat`, `mmd`, and `mcopy` for `format = "limine-uefi"`

Use `format = "ext2"` and `format = "limine-uefi"` to build partition payload images, then `format = "gpt"` to compose those payloads into a GPT disk image. `format = "gpt-ext2"` remains available for simple one-partition root images. GPT partition tables are written through the Rust `gpt` crate.

For writable workloads such as Wine prefixes or package installation, reserve
additional capacity with `min-size-mib`:

```toml
[images.rootfs]
format = "ext2"
output = ".scarlet/images/rootfs.ext2"
min-size-mib = 8192
```

This positive integer sets a minimum filesystem size in MiB for `ext2` and
`gpt-ext2`. The content-based estimate still applies if it is larger; the result
is rounded up to a multiple of 16 MiB. Omitting the field preserves automatic
sizing. Changing it invalidates the image cache and regenerates the filesystem
from its layers, followed by any GPT image containing it. This does not resize
an existing guest filesystem in place or retain guest-created files.

To create an exact capacity instead, replace `min-size-mib` with `size-mib`:

```toml
[images.rootfs]
format = "ext2"
output = ".scarlet/images/rootfs.ext2"
size-mib = 8192
```

`size-mib` must be a positive integer. It does not round up to 16 MiB or grow
to fit the contents. If `mke2fs` cannot fit the filesystem and its files, image
generation fails. `size-mib` and `min-size-mib` cannot be combined. Both work
with `gpt-ext2` as well, where they specify the ext2 partition capacity, excluding
the surrounding GPT metadata and alignment padding. Changing either setting
regenerates the image.

### Limine boot files

`limine-uefi` supports an optional full `dtb` path for platforms that must replace the firmware device tree. Local `copy` layers on the boot image are also copied into the FAT image at their absolute `to` path:

```toml
[[images.boot.layers]]
kind = "copy"
source = ".scarlet/board.dtbo"
to = "/boot/board.dtbo"
```

The copy source must be a regular local file. The initramfs remains a dedicated Limine payload and is not copied a second time through this mechanism.

### Bundle layers

Bundle layers expand reusable `bundle.toml` layer lists recursively. Existing local paths remain supported:

```toml
[[images.rootfs.layers]]
kind = "bundle"
path = "bundles/desktop/bundle.toml"
```

Bundles can also be fetched from a Git repository. The checkout is cached under
`.scarlet/cache/git`; use a pinned revision for reproducible builds. `subdir` is
relative to the checkout root, and `bundle` defaults to `bundle.toml`.

```toml
[[images.rootfs.layers]]
kind = "bundle"
source = { git = "https://github.com/petitstrawberry/Scarlet", rev = "<commit-sha>" }
subdir = "bundles/desktop"
```

Cargo layers may likewise select a package directory below a Git checkout:

```toml
[[layers]]
kind = "cargo"
source = { git = "https://github.com/petitstrawberry/scarlet-ui" }
subdir = "examples/widget-factory"
package = "scarlet-ui-widget-factory"
bin = "scarlet-ui-widget-factory"
to = "/bin/widget-factory"
```

Cargo layers also build and install ELF shared libraries. Set `lib` to the
Cargo `[lib].name` (which must declare `crate-type = ["cdylib"]`), instead of
`bin`. The SDK runs `cargo build --lib` using the same userspace target,
configuration, package cache and profile as executable layers, then installs
`lib<name>.so`. The selector and artifact hash are recorded in `scarlet.lock`.

```toml
[[layers]]
kind = "cargo"
source = "../../userspace/example-driver"
package = "example-driver-plugin"
lib = "example_driver"
to = "/lib/sgfx/libexample_driver.so"
```

`bin` and `lib` cannot be combined. Omitting both retains the existing
package-name executable behavior. Driver metadata can be installed alongside
the library with a normal `copy` layer.

Set `architectures` when a Cargo layer is only available for selected target
architectures. The layer is omitted for other targets:

```toml
[[layers]]
kind = "cargo"
source = "../../user/scarlet-ld"
package = "scarlet-ld"
bin = "scarlet-ld"
architectures = ["aarch64", "riscv64"]
to = "/bin/scarlet-ld"
```

### Project-local caches

`cargo-scarlet` keeps build inputs and child Cargo state inside the project:

- `.scarlet/cache/git` contains Git bundle and package-source checkouts managed
  directly by `cargo-scarlet`.
- `.scarlet/cache/files` contains downloaded copy and archive layer inputs.
- `.scarlet/cache/target` contains Cargo build outputs, isolated by package
  source root.
- `.scarlet/cache/cargo-home` is the `CARGO_HOME` used by child Cargo commands
  for registry and transitive Git dependencies.

Child Cargo commands do not use the invoking user's `~/.cargo` cache.

Inspect and maintain these artifacts from the project directory, or select one
with `--project <path>`:

```bash
cargo scarlet cache list
cargo scarlet cache prune --max-age 30 --max-size 20GiB --dry-run
cargo scarlet cache prune --max-age 30 --max-size 20GiB
cargo scarlet clean --dry-run
cargo scarlet clean
```

`cache list` shows `.scarlet` entries by descending disk usage, with their
purpose, pruning eligibility, and last use. Package target caches record their
source directory and use time when Cargo runs. Older caches and other artifacts
use their newest recursive modification time as an estimate. Reading the list
does not refresh use times. On Unix, sizes count allocated blocks, not sparse
files' apparent lengths; hard links and filesystem sharing can affect the
space actually freed.

`cache prune` deletes only the isolated package-root directories under
`.scarlet/cache/target`. It requires `--max-age <days>` and/or `--max-size <size>`.
It removes targets older than the age limit, then evicts the least recently used
targets until their combined size fits the size limit. With both options, recent
targets can also be evicted to meet the size limit. Sizes accept integer bytes,
binary units such as `GiB`, and decimal units such as `GB`; `--max-size 0` removes
all eligible targets. This is explicit maintenance, not automatic eviction.
Source checkouts, downloaded inputs, Cargo's registry cache, images, and
unrecognized target entries are retained and excluded from the size limit.
Package-root isolation is preserved when deleted targets are rebuilt.

`clean` removes **all of `.scarlet`**, including caches, generated module
configuration, images, and any guest-created data in those images. It works even
when the manifest is invalid, provided `scarlet.toml` exists. Keep configuration
that needs to survive cleaning outside `.scarlet`, for example in the
`[userspace].cargo-config` file described below. Project sources, `scarlet.lock`,
and Cargo outputs outside `.scarlet` (such as `bsp/target`) are retained.

Both deletion commands support `--dry-run`, reject Git-tracked files in the
enclosing working tree, and never follow symlinks during traversal. A symlink
at `.scarlet` itself is rejected. SDK project commands hold shared locks in the
persistent `.scarlet-operation.lock` file beside `scarlet.toml`; deletion takes
an exclusive lock and fails while another SDK command is active, including a
foreground runner. Builds may still run concurrently with other builds.
The lock stays after cleaning so another process cannot bypass it. New project
scaffolds ignore this file; add `.scarlet-operation.lock` to existing projects'
`.gitignore`. Listing and dry runs can create this coordination file but do not
change `.scarlet`. Older SDK versions, directly invoked Cargo, detached runners,
and other external tools do not participate in this lock; finish those processes
before maintenance.

### Network access

`cargo-scarlet` does not offer an `--offline` mode. The former option only
restricted SDK-managed source downloads; it did not prevent child Cargo
commands, image plugins, scripts, hooks, or runners from accessing the network.
Caches are still reused, and missing inputs are fetched as needed.

`--locked` remains a project-lock option, not a network restriction or a promise
to forward every Cargo flag. See the [tooling contract](docs/1.0-contract.md)
for its scope and the distinction between `scarlet.lock` and Cargo lockfiles.

### Composing a disk image

```toml
[images.disk]
format = "gpt"
output = ".scarlet/images/disk.img"
deps = ["boot", "rootfs"]

[[images.disk.partitions]]
source = "boot"
name = "SCARLET_BOOT"
type = "efi-system"

[[images.disk.partitions]]
source = "rootfs"
name = "SCARLET_ROOT"
type = "linux-filesystem"
```

## Quick Start: Creating a Project

```bash
# Scaffold a new project with a local kernel source
cargo scarlet new --project my-board --target riscv64gc-unknown-none-elf --kernel-path /path/to/kernel

# Or with a git source (defaults to github.com/petitstrawberry/Scarlet)
cargo scarlet new --project my-board --target riscv64gc-unknown-none-elf
cargo scarlet new --project my-board --target riscv64gc-unknown-none-elf --kernel-rev v0.17.0
```

This generates:

```
my-board/
├── Cargo.toml
├── build.rs
├── scarlet.toml
├── src/main.rs                           # TODO: implement arch_start_kernel
├── lds/                                  # TODO: add linker script
├── .cargo/config.toml                    # TODO: set target, build-std, runner, rustflags
└── .scarlet/scarlet-modules/             # auto-generated by cargo-scarlet — do not edit
    ├── Cargo.toml
    ├── src/lib.rs
    └── .cargo/config.toml                # initialized once; configure deliberately
```

After scaffolding, you need to:

1. Edit `.cargo/config.toml` — set the actual `build.target` JSON path (including `.json`), `unstable.build-std`, `runner`, and `rustflags` (linker script path)
2. Add a linker script to `lds/`
3. Implement the boot entry in `src/main.rs` (e.g. call `scarlet::arch::riscv64::boot::limine::limine_entry()`)

The scaffold uses the legacy `[kernel]` form with the BSP at the project root;
it does not create a preconfigured board or a `bsp/` subdirectory. Define image
layers and `[runner]` before using the image/run commands below.

Aggregation source/manifest files under `.scarlet/` are generated: change the
source manifest instead. Its `.cargo/config.toml` is initialized only when
absent, so project-specific settings are retained.

For a project with userspace packages in several source directories, declare a
checked-in Cargo config in `scarlet.toml`:

```toml
[userspace]
cargo-config = ".cargo/userspace.toml"
```

`cargo scarlet image` passes this file with `cargo --config` to every userspace
package build. Put userspace patches or target flags there; BSP kernel target,
linker, and `build-std` settings stay in the BSP's own `.cargo/config.toml`.
BSP configurations may use built-in Rust targets such as
`aarch64-apple-darwin` or a path to a custom JSON target. Runtime kernel
symbol injection applies to ELF executables. Native Mach-O BSPs can use
an image manifest and its runner with the standard `image` and `run` commands.

Then build and run:

```bash
cargo scarlet image --project my-board
cargo scarlet run --project my-board --release
```

## Quick Start: Creating a Loadable Scarlet Module (LSM)

```bash
cargo scarlet new --lsm my-module
```

This generates a loadable scarlet module with `Cargo.toml`, `module.toml`, `build.rs`, and `src/lib.rs`.

```bash
# Build the LSM
cargo scarlet build --lsm my-module --target /path/to/kernel/targets/riscv64gc-unknown-none-elf.json
```

For LSM builds, `--target` takes a target JSON file path.

## Commands

```bash
cargo scarlet build --project <path>              # Build kernel binary
cargo scarlet check --project <path>              # Type-check without building
cargo scarlet clippy --project <path>             # Run clippy
cargo scarlet image --project <path>              # Build kernel + compose images
cargo scarlet run --project <path> --release      # Build images and launch runner
cargo scarlet update --project <path>             # Resolve git/URL sources, write lock
cargo scarlet new --project <name> --target <triple>  # Scaffold new project
cargo scarlet new --lsm <name>                       # Scaffold new loadable scarlet module
cargo scarlet cache list --project <path>         # Inspect project artifacts by size
cargo scarlet cache prune --max-size 20GiB        # Bound isolated targets in this project
cargo scarlet clean                              # Remove this project's entire .scarlet
```

## Documentation

The [tooling contract](docs/1.0-contract.md) records the current CLI, manifest,
layer, lock, plugin, and execution boundaries for the coordinated 1.0 release.

See the [Scarlet build-system guide](https://github.com/petitstrawberry/Scarlet/blob/dev/docs/build-system/README.md)
for reference-project integration and [userspace development](https://github.com/petitstrawberry/Scarlet/blob/dev/docs/userspace/README.md)
for the distinction between the SDK, normal Rust std applications, and legacy
native user libraries.

## Native app directories

`cargo scarlet app build --source <source-or-app.toml-or-prebuilt.app>
--target aarch64-unknown-scarlet --release --output dist/<slug>.app` produces a
finished native application. Output must be new. The source `app.toml` generates
one `<stable-app-id>.desktop`; recipes stay in the source tree. An image layer
`kind = "app"`, `source = "path/to/app.toml"` (or a prebuilt `.app`) and
`to = "/applications/<slug>.app"` shares the same validation. `bundle` continues
to group image layers. See Scarlet's `docs/build-system/applications.md` for
recipe fields, script/Cargo/prebuilt workflows and explicit stemd reload.
