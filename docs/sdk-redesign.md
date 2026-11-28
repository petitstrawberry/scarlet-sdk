# Scarlet SDK architecture redesign

Draft v0.2 — 2026-11-09. Design proposal, not an implemented CLI contract.
The [current tooling contract](1.0-contract.md) describes existing behavior.
This draft retains deprecated Cargo and script compatibility paths. The SDK
release version and manifest schema version will be selected separately.

## Purpose and ownership

The SDK owns Scarlet system configuration and image generation. External build
systems own general-purpose package builds, build dependencies, toolchains, and
build-output caches. Nix is the recommended integration, but is not required.

| Responsibility | Owner |
| --- | --- |
| Kernel source acquisition | SDK resolver or external system |
| BSP configuration, kernel/module aggregation, kernel build procedure | SDK |
| Compiler, Cargo, dependencies, build environment | Caller |
| General-purpose userspace package builds | External system; deprecated Cargo compatibility adapter during migration |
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

Image plugins obey the same boundary. Audit the Limine plugin's boot-file
acquisition and require resolved boot assets. Legacy post-image hooks belong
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

`scarlet.lock` records resolved identities, including bundle references, URL
hashes, and exact Git commits. Frozen execution must fail on missing or changed
inputs. Specify local-directory hashing, symlink treatment, and path rebinding
before claiming that local trees are frozen.

The SDK guarantees input verification and deterministic composition under a
fixed generation environment. Source-build reproducibility belongs to whoever
supplies the toolchain and dependencies. Image reproducibility additionally
requires normalized ordering, timestamps, ownership, filesystem IDs, partition
GUIDs, and fixed image-tool behavior; input hashes alone are insufficient.

Retain acquisition caches. Do not introduce a general-purpose build-output
cache. Image reuse is permitted only with keys covering resolved inputs,
composition settings, and the relevant generation environment. Existing Cargo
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

## Implementation status on this branch

Shared types (`model`), resolution (`source`), kernel generation/build (`kernel`),
image orchestration (`image`), and filesystem generation (`composition`) are
separated. Kernel-only operations no longer expand image bundles. Bundle
expansion rejects cycles and excessive nesting while allowing repeated includes.

Cargo and script builds issue deprecation warnings and preserve their original
execution, environment, artifact lookup, output reuse, and cache behavior.
The attempted host-environment/artifact-discovery rewrite has been reverted.

Artifact-based operations now use `resolve` and `compose`; the proposed
`image build` spelling has not been introduced. See the
[implemented interface](artifact-composition.md). Resolved inputs are recorded
in a separate versioned JSON file. Both operations accept external bindings and
a work directory outside read-only project sources. Frozen/no-fetch modes,
local archive composition, prebuilt app inputs, and supplied Limine EFI loaders
are supported. `lib.mkImage` integrates this flow with an external Nix package.

Kernel build isolation is available through `kernel resolve` / `kernel build`
and `lib.mkKernel`; see [external kernel builds](external-kernel.md). Source BSPs,
kernels and modules remain read-only while Cargo and generated files live in a
separate work directory. The caller supplies the toolchain, lock and dependencies.
The new build path populates the reserved runtime symbol table without changing
ELF layout; [AArch64 QEMU boot validation](validation/kernel-symbols-qemu.md)
confirms runtime registration and startup through the artifact composition route.

Artifact composition generates reproducible `newc`, ext2, FAT, and GPT images
with fixed image tools. The flake checks byte equality across two independent
image derivations. See the [tool requirements and check](artifact-composition.md#image-reproducibility).

Separate reference-project kernel/userspace derivations and distribution-wide
bundle migration remain later work. The legacy CLI and its Cargo/script behavior
remain available during migration.
