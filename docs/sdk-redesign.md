# Scarlet SDK architecture redesign

Draft v0.2 — 2026-11-09. Design proposal, not an implemented CLI contract.
The [current tooling contract](1.0-contract.md) describes existing behavior.
This draft incorporates a deprecated host-Cargo compatibility path. The SDK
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

## Proposed CLI

These spellings are proposals and are not available yet.

| Operation | Responsibility |
| --- | --- |
| `resolve` | Resolve and verify sources, including nested bundles |
| `kernel build` | Configure BSP/modules and build kernel artifacts |
| `image build` | Compose images from resolved, prebuilt inputs |
| `run` | Launch existing images through the selected runner |

`image build` does not implicitly build a kernel or userspace packages. Require
an explicit kernel artifact when the selected image needs one. Define how legacy
command forms coexist with the new subcommands before changing the parser.

`--no-fetch` forbids SDK-managed acquisition and fails if required inputs are
not already materialized. A separate frozen-input mode requires complete,
matching input identities and does not modify the lock. These controls are not
a host network sandbox: Cargo, plugins, hooks, and runners need their own
constraints. Nix validation must exercise the actual sandboxed build path.

## Deprecated host-Cargo compatibility

Retain `kind = "cargo"` in legacy manifests and bundles during migration.
The compatibility adapter builds these layers before passing local artifacts
to composition; the composition core never calls this adapter.

- Warn when a Cargo build layer is executed, identify the declaring layer, and
  explain how to replace it with a prebuilt artifact.
- Use the host-provided Cargo and preserve the caller's toolchain environment,
  `CARGO_HOME`, `CARGO_TARGET_DIR`, and normal Cargo configuration precedence.
  “Host Cargo” identifies the build tool, not the output target: retain Scarlet
  cross-compilation targets and existing package/bin/lib/feature selectors.
- Stop assigning SDK-owned Cargo homes and package-root target caches once the
  adapter is migrated. With no caller override, let Cargo choose its normal
  workspace target directory. Discover outputs from Cargo's artifact messages
  rather than assuming a directory or filename.
- Continue honoring explicit userspace Cargo configuration during migration.
  Changing cache ownership must not silently select a different target runtime.
- Keep the new `image build` path strict. Legacy build layers receive an
  actionable error there, even if the deprecated adapter remains installed.
- Cargo may acquire dependencies; SDK `--no-fetch` alone does not make this
  compatibility path offline or reproducible.

Deprecation does not imply immediate removal. Decide the removal release after
reference projects and external BSP repositories have a working migration.
Keeping this thin adapter longer is acceptable; it does not restore SDK-managed
generic dependency resolution or build caches.

`kind = "script"` remains only as needed to preserve legacy behavior during the
transition and is scheduled for removal after migration. The host-Cargo exception
does not establish a new arbitrary build-command interface.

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
   Migrate Cargo execution to the deprecated host-Cargo adapter and verify caller
   environment inheritance and artifact discovery with a fake Cargo executable.
   Verify strict composition rejects build layers before side effects.
3. **Integrate Nix.** Provide separate kernel, userspace, and image derivations;
   migrate reference bundles and projects. Verify read-only source inputs,
   network-free builds, and unchanged kernel derivations for userspace-only edits.
4. **Retire legacy machinery.** After compatibility checks and project migration,
   remove script builds and obsolete SDK-owned Cargo cache management. Decide
   whether the deprecated host-Cargo adapter still needs to ship separately.

Acceptance requires ordinary CLI image creation from local/URL/Git/bundle inputs,
the same composition API usable offline from Nix, preserved kernel/module
configuration, an artifact-only path with no generic userspace builds, and
byte-identical images from identical resolved inputs and a fixed generation
environment. Verify determinism using fresh output directories, not cache hits.

## First implementation slice

The current `cargo-scarlet/src/main.rs` combines bundle expansion, source
acquisition, kernel generation, package installation, and image generation.
`project_cargo_command` overrides `CARGO_HOME`; `install_package` overrides
`CARGO_TARGET_DIR` and reconstructs output paths. Merely removing those overrides
would break artifact discovery and may lose the existing package-root isolation.

Start by separating shared manifest/resolved-input types and the orchestration
boundaries while keeping legacy behavior. Follow with the host-Cargo adapter's
artifact discovery and environment tests before changing cache ownership.
Do not mark the new command or reproducibility guarantees implemented until
their corresponding checks pass.

## Implementation status on this branch

The first implementation slice separates shared types (`model`), resolution
(`source`), kernel generation/build (`kernel`), image orchestration (`image`),
filesystem generation (`composition`), and deprecated host Cargo (`compat_cargo`).
Kernel-only operations no longer expand image bundles. Recursive bundle expansion
now rejects cycles and excessive nesting while allowing repeated noncyclic includes.

Cargo layers issue deprecation warnings, inherit the caller's Cargo/Rust
configuration, and discover binary/shared-library outputs through JSON artifact
messages. SDK-owned Cargo home overrides and userspace target overrides have been
removed. Old cache maintenance remains available for migration.

The current image entry point still coordinates acquisition, legacy build layers,
plugins, and hooks. Strict `image build`, resolved-input bindings, frozen/no-fetch
modes, read-only source builds, separate Nix kernel/image derivations, and
bitwise image reproducibility remain subsequent implementation work. The
composition module is an extraction boundary, not yet a network-free API.

Validation for this slice: `cargo test --workspace --locked` passes 113 tests
(98 CLI unit tests, 8 integration tests, 7 plugin tests).
`cargo clippy --workspace --all-targets --locked -- -D warnings` and
`cargo fmt --all -- --check` pass. Host-Cargo integration tests use a fake
executable to verify environment inheritance, reported binary/cdylib discovery,
and rejection of failed builds or missing artifact reports. No board boot or
Nix kernel/image derivation validation is claimed by this slice.
