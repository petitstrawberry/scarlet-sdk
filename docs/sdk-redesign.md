# Scarlet SDK architecture redesign

Design record, v0.3 — updated 2026-11-29 to match `main`.
Steps 1 and 2 of the [migration plan](#migration-and-validation) are
implemented, and step 3 is partly done; see the
[implementation status](#implementation-status). The interface contracts are
[artifact composition](artifact-composition.md),
[external kernel builds](external-kernel.md) and the
[1.0 tooling contract](1.0-contract.md). This document records the boundaries
those contracts follow. The deprecated Cargo and script compatibility paths
stay. The SDK release version is chosen separately.

## Purpose and ownership

The SDK owns Scarlet system configuration and image generation. External build
systems own general-purpose package builds, build dependencies, toolchains, and
build-output caches. Nix is the recommended integration, but is not required.

Whoever owns a source owns its build; consumers see only its outputs. Callers
such as Nix invoke the SDK, as `lib.mkKernel` and `lib.mkImage` do; the SDK
neither runs Nix nor builds userspace. A Scarlet image therefore combines:

- the toolchain (the Rust fork and scarlet-rust-nix), which owns the Scarlet
  targets, their standard library, link behavior such as imports from the
  resident `/bin/scarlet-ld`, and `lib.buildRustPackage` for building Cargo
  packages for those targets offline;
- each project, which builds its own userspace software with that toolchain
  and publishes the outputs, for example as a flake package; the consuming
  project receives them as `input:` artifacts and need not know how they are
  built;
- the SDK, which builds the kernel, packages prebuilt executables as `.app`
  directories and composes images from all of these outputs.

| Responsibility | Owner |
| --- | --- |
| Kernel source acquisition | SDK resolver or external system |
| BSP configuration, kernel/module aggregation, kernel build procedure | SDK |
| Compiler, Cargo, dependencies, build environment | Caller |
| General-purpose userspace package builds | The project that owns the source, with the toolchain's builder; deprecated Cargo compatibility adapter during migration |
| Scarlet target definition and link behavior | Toolchain |
| `.app` packaging of prebuilt executables | SDK |
| Arbitrary script builds | External system after migration |
| Bundle acquisition, expansion, cycle detection, composition | SDK |
| File/library placement, rootfs and boot-image generation | SDK |
| Source acquisition cache | SDK resolver or external system |
| General-purpose build-output caches | Cargo, Nix, or another caller-managed system |

Kernel compilation remains an SDK operation because BSP configuration and
module aggregation are Scarlet-specific. It uses the caller-provided tools.
The existing `scarlet-libc` sources and separate native-runtime Nix package are
not removed by this change; package ownership and CLI build orchestration are
separate concerns.

## Processing boundaries

### Source resolution

Resolve local paths, URLs, Git references, and recursively included bundles.
Verify content hashes and revisions, and retain both the source identity and
the resolved local location. A Nix store path is a location, not a substitute
for the original input identity.

Accept externally resolved inputs through the same core API used by the CLI.
The binding format must identify each reference unambiguously, including nested
bundles and their declaring directories. Validate supplied bindings against the
selected identities before accepting them.

Bundle expansion detects cycles and preserves declared layer order. Keep the
existing later-layer replacement behavior explicit; report invalid destination
collisions rather than allowing accidental traversal or ambiguous placement.

### Kernel configuration and build

Consume resolved BSP, kernel, and module sources; generate aggregation files;
run the caller's toolchain; emit kernel artifacts for image composition.
Keep static-module and loadable-module support. Separate source/configuration
identity from compiler and build-environment identity.

Nix store inputs are read-only. Generated crates, staging files, Cargo outputs,
and temporary state must live in a writable build directory, not beside inputs.
Kernel configuration must not resolve unrelated userspace bundles or depend on
userspace outputs.

### Image composition

Consume local resolved files, expanded bundles, explicit kernel artifacts, and
image-generation settings. Do not fetch inputs, invoke Cargo, or run arbitrary
package-build scripts. Reject unresolved references and legacy build layers
before writing output images.

Image plugins obey the same boundary. Artifact composition passes the Limine
plugin a resolved EFI loader with `no_fetch`. Before writing any images, it
checks that the plugin's capabilities include the artifact protocol, resolved
boot assets, reproducible FAT output and the generation epoch. Legacy post-image hooks belong
to compatibility orchestration, not the composition API. Runners remain an
explicit operation on generated images.

## Manifest and bundle model

Manifests describe what to combine: BSP/kernel settings, modules, files,
directories, archives, bundles, image formats, and generation parameters.
Bundles remain reusable `bundle.toml` files containing placement rules and
nested bundle references. General-purpose build recipes move outside this model.

Local, URL, and Git inputs remain available to ordinary CLI users. An online
resolution step can prepare these inputs before composition without Nix.
External build systems can supply local artifacts through resolved bindings.

## CLI boundaries

The artifact-based operations are now available alongside the compatibility CLI.

| Operation | Responsibility |
| --- | --- |
| `resolve` | Resolve and verify image inputs, including nested bundles |
| `kernel resolve` | Pin BSP/kernel/module source inputs without invoking Cargo |
| `kernel build` | Configure BSP/modules and build in a separate work directory |
| `compose` | Compose images from resolved, prebuilt inputs |

`compose` implements the proposed artifact-only `image build` boundary without
changing the legacy `image` command. It does not implicitly build a kernel or
userspace packages, and requires explicit kernel artifacts when needed.
The existing `run` command retains compatibility orchestration; a separate
artifact-only runner operation remains future work.

`--no-fetch` forbids SDK-managed acquisition and fails if required inputs are
not already materialized. A separate frozen-input mode requires complete,
matching input identities and does not modify the lock. These controls are not
a host network sandbox: Cargo, plugins, hooks, and runners need their own
constraints. Nix validation must exercise the actual sandboxed build path.

## Deprecated build compatibility

Retain both `kind = "cargo"` and `kind = "script"` during migration, with
warnings directing users to externally built artifacts. Compatibility means
preserving the current behavior: Cargo invocation and selectors, SDK-owned
`CARGO_HOME`, package-root `CARGO_TARGET_DIR` isolation, userspace configuration,
artifact path lookup, script arguments, output reuse, and cache maintenance.
Deprecation itself changes none of these semantics. App script recipes are also
deprecated while retaining their behavior.

New artifact-only entry points must not invoke these compatibility paths.
Removal is a separate decision after project migration; it does not justify
rewriting the legacy implementation now. Kernel Cargo behavior also stays as-is.

## Reproducibility and caches

`scarlet.lock` records the legacy CLI's resolved identities: bundle references,
URL hashes and exact Git commits. The artifact entry points record their inputs
in a separate versioned JSON file instead. That file specifies how local
directories are hashed, how symlinks are treated and how paths are rebound; see
[remote sources and input identities](artifact-composition.md#remote-sources-and-input-identities).
Frozen execution fails on missing or changed inputs.

The SDK guarantees input verification and deterministic composition under a
fixed generation environment. Source-build reproducibility belongs to whoever
supplies the toolchain and dependencies. Image reproducibility additionally
requires normalized ordering, timestamps, ownership, filesystem IDs, partition
GUIDs, and fixed image-tool behavior; input hashes alone are insufficient.
Every timestamp the inputs do not declare comes from one generation epoch:
`SOURCE_DATE_EPOCH`, or 1980-01-01 UTC when it is unset. The epoch is part of
each image's identity.

Retain acquisition caches. Do not introduce a general-purpose build-output
cache. Image reuse is permitted only with keys covering resolved inputs,
composition settings, and the relevant generation environment. `compose`
regenerates its images on every run, and a caller such as Nix may reuse them. Existing Cargo
caches are not automatically deleted during migration; cleanup tools must not
remove caller-owned Cargo directories.

## Nix integration

Keep kernel, userspace packages, and rootfs/boot images in separate derivations.
Nix acquires sources, provides dependencies and pinned tools, and supplies local
inputs to the SDK. Image derivations depend on kernel and userspace artifacts;
kernel derivations must not depend on userspace changes.

Pin external image tools such as `mke2fs` as well as compilers. Invoke the same
SDK operations used without Nix, with no SDK-specific Nix store or garbage
collection logic. Validate read-only inputs and network-free execution.

## Migration and validation

1. **Separate the core.** Extract source/manifest types, resolution and bundle
   expansion, kernel configuration/build, and image composition from the current
   CLI. Preserve legacy entry points and behavior through orchestration adapters.
   Cover bundle cycles, ordering, source identities, module aggregation, and
   existing image formats with regression checks.
2. **Introduce artifact-based entry points.** Add resolved input bindings and
   explicit kernel artifacts, then strict composition and frozen/no-fetch modes.
   Retain existing Cargo/script behavior through deprecated compatibility paths.
   Verify strict composition rejects build layers before side effects.
3. **Integrate Nix.** Provide separate kernel, userspace, and image derivations;
   migrate reference bundles and projects. Verify read-only source inputs,
   network-free builds, and unchanged kernel derivations for userspace-only edits.
4. **Retire legacy machinery.** After compatibility checks and project migration,
   decide when to retire deprecated builds and their SDK-owned cache management.
   Preserve those caches and execution rules while compatibility remains supported.

Acceptance requires ordinary CLI image creation from local/URL/Git/bundle inputs,
the same composition API usable offline from Nix, preserved kernel/module
configuration, an artifact-only path with no generic userspace builds, and
byte-identical images from identical resolved inputs and a fixed generation
environment. Verify determinism using fresh output directories, not cache hits.

## Implementation status

As of 2026-11-29 on `main`:

1. **Core separation — done.** Shared types (`model`), resolution (`source`),
   kernel generation and build (`kernel`), image orchestration (`image`) and
   filesystem generation (`composition`, `metadata`, `users`) are separate
   modules. Kernel-only operations no longer expand image bundles. Bundle
   expansion rejects cycles and excessive nesting but allows repeated includes.
   Cargo and script builds issue deprecation warnings and otherwise behave as
   before: same execution, environment, artifact lookup, output reuse and
   caches.
2. **Artifact entry points — done.** `resolve` and `compose` implement the
   artifact-only boundary. The proposed `image build` spelling was not
   introduced. Both commands accept external bindings, a versioned input file,
   a work directory outside the sources, and the `--no-fetch` and `--frozen`
   modes. Composition rejects Cargo, script and source-app layers before
   staging. It accepts local archives, prebuilt `.app` inputs and supplied
   Limine EFI loaders; see [artifact composition](artifact-composition.md).
   `kernel resolve` and `kernel build` build the kernel in a separate work
   directory with a toolchain the caller supplies. They also populate the
   runtime symbol table without changing the ELF layout; see
   [external kernel builds](external-kernel.md). The
   [AArch64 QEMU validation](validation/kernel-symbols-qemu.md) boots through
   this route.
3. **Reproducible composition — done.** `newc`, ext2, `gpt-ext2`, FAT/`gpt`
   and `limine-uefi` images are byte-identical across fresh work directories:
   - ext2 trees are streamed in sorted order and keep hardlinks.
   - Owners, modes, mtimes and xattrs declared by archive layers are applied.
   - Image console accounts own their homes, and every other file is owned by
     root.
   - Filesystem UUIDs, GPT GUIDs and FAT serials are derived from the inputs.
   - One `SOURCE_DATE_EPOCH` generation epoch covers every timestamp the
     inputs do not declare.
4. **Nix integration — partial.** `lib.mkKernel` and `lib.mkImage` run the
   same CLI operations offline on read-only store inputs, with pinned
   e2fsprogs and mtools. The flake checks cover read-only inputs, an
   independently built userspace artifact, byte equality across derivations,
   and the effect of `sourceDateEpoch`. Still to do: separate kernel and
   userspace derivations for the reference projects, and migrating the
   distribution's bundles.
5. **Legacy retirement — not started.** The legacy `build`, `image` and `run`
   commands, and their Cargo and script behavior, remain available.

Known gaps:

- `password-hash-file` for image accounts is read from the project directory,
  and frozen composition does not cover it with an input identity.
- Archive layers reject tar entries whose uid or gid field is blank, instead of
  treating them as root.
- There is no artifact-only runner. `run` keeps the compatibility
  orchestration.
