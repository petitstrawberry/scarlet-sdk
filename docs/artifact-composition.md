# Artifact resolution and composition

`resolve` and `compose` are the SDK entry points for external build systems.
They use schema-2 manifests and bundles. Existing `build`, `image`, `run`, Cargo
layers and script layers keep their compatibility behavior, including their
existing Cargo caches. Neither new operation runs those compatibility builders.

## Responsibilities

The caller builds userspace artifacts and provides the kernel and tools.
`resolve` expands bundles, resolves sources, verifies archives, and records
materialized input identities. `compose` first resolves/verifies its inputs,
then passes only local inputs to image generation. It never builds the kernel,
executes a Cargo/script/app recipe, or runs a post-image hook.

Inputs remain in their source locations. `--work-dir` must not overlap the source
project (including its ancestors); staging, acquired-source caches, images, stamps and locks are written
there. Each work directory has an exclusive writer lock. No source-project lock or generated aggregation crate is created.
Image `output` paths are relative to this work directory and must remain inside
it. Inputs must not overlap outputs or staging. Select images with repeatable
`--image`; their declared dependencies are included before bundles are expanded.

A project containing only image declarations can omit the BSP/kernel sections
when `--target` supplies the target used for architecture/path templates.

## Local and externally built artifacts

```toml
schema_version = 2

[project]
name = "my-image"

[images.rootfs]
format = "newc"
output = "rootfs.cpio"

[[images.rootfs.layers]]
kind = "copy"
source = "input:hello"
to = "/bin/hello"
```

`input:hello` is an explicit external input identity. It is available only in
these artifact entry points. Supply its materialized location using `--bind`
or a versioned input file. Normal relative local copy paths remain supported.

```sh
cargo scarlet resolve \
  --project /src/my-image --work-dir /build/image \
  --target aarch64-unknown-none-elf --no-fetch \
  --bind input:hello=/artifacts/hello \
  --output /build/resolved-inputs.json

cargo scarlet compose \
  --project /src/my-image --work-dir /build/image \
  --target aarch64-unknown-none-elf \
  --inputs /build/resolved-inputs.json --frozen
```

The generated archive is `/build/image/rootfs.cpio`. A kernel is not required
for a standalone rootfs. For `limine-uefi`, pass explicit `--kernel-elf` and
`--limine-efi` files to both commands, and declare a `/boot/initramfs` file or
image layer. The plugin receives `no_fetch = true` and the EFI loader location;
it uses the provided loader instead of downloading or cloning Limine. Before
writing any images, artifact composition checks the plugin's `--capabilities`
response for artifact protocol 1 and the `resolved_efi`, `no_fetch`, and
`reproducible_fat` capabilities. The caller supplies the filesystem tools.

App layers accept validated, prebuilt `.app` directories. Source app recipes,
Cargo layers and script layers are rejected before staging. GPT inputs use
partition references; copy/archive layers are not silently ignored there.

## Remote sources and input identities

Without `--no-fetch`, resolution can acquire HTTP(S) copy/archive inputs and
Git bundles. Composition itself receives local paths after resolution completes.
Acquisition caches live under the work directory, not inside the source project.

`--no-fetch` requires each remote reference to have an explicit local binding;
a cache file alone is not a resolved binding. This avoids inferring identities
from whatever happens to be present in a cache. URLs can be bound directly:

```sh
cargo scarlet resolve \
  --project /src/my-image --work-dir /build/image \
  --target aarch64-unknown-none-elf --no-fetch \
  --bind https://example.org/runtime.tar.zst=/artifacts/runtime.tar.zst \
  --output /build/resolved-inputs.json
```

Archive layers still verify the manifest's ordinary SHA-256 of the archive bytes.
Git bundle bindings use `git:<url>#rev:<revision>`, `#branch:<branch>`, `#tag:<tag>`
or `#HEAD`, and carry an exact resolved commit in `revision`. A pinned full
manifest commit must match it. Externally acquired Git trees need not contain
`.git`; the external provider is responsible for associating the tree with the
recorded revision, and the SDK verifies the supplied tree digest. Binding Git
inputs through `--bind` requires the `git:<url>#rev:<full-commit>` identity,
so Nix callers can bind a pinned store tree directly. Branch/tag/HEAD bindings
need the input-file format with an explicit `revision`.

Input files are JSON with this structure (hashes below are placeholders):

```json
{
  "version": 1,
  "inputs": {
    "input:hello": {
      "path": "/artifacts/hello",
      "sha256": "sha256:<SDK-input-digest>"
    },
    "git:https://example.org/bundle.git#rev:<commit>": {
      "path": "/artifacts/bundle-source",
      "sha256": "sha256:<SDK-tree-digest>",
      "revision": "<full-commit>"
    }
  }
}
```

Local files use `file:<absolute-declaring-directory/path>` identities. Nested
bundle references resolve relative to their materialized bundle directory.
The source identity and materialized absolute path are separate, allowing URL,
Git or named inputs to refer to Nix store paths. Bindings can be regenerated
when a materialized tree moves and therefore changes its nested local identities.

SDK input digests include file types, permission bits, contents, directory entry
names/order and symlink targets; timestamps and physical source locations are
excluded. They are not ordinary file checksums or Nix NAR hashes. Generate them
with `resolve --bind` instead of substituting a Nix store hash. A nested symlink
is hashed as a link and copied as a link; its external target is not followed.
Version 1 uses the host's permission representation, so generated input sets
are intended for the same build platform. Unknown input-file versions fail.

`--frozen` requires `--inputs`, forbids additional `--bind` overrides, and
requires a binding for every consumed input, including project manifests,
local overrides, target configuration when used, and explicit boot artifacts.
Hashes are checked before staging. Missing bindings, missing files, changes to
content or permissions, and mismatched archive hashes/revisions fail. Frozen
composition does not change `scarlet.lock` or the supplied input file. Staging,
image files and image stamps remain writable under the work directory.
The input file is currently separate from the legacy `scarlet.lock` schema.

Use a process sandbox to enforce network isolation for external tools.

## Image reproducibility

With identical resolved inputs and a fixed generation environment, `compose`
generates byte-identical `newc`, `ext2`, `gpt-ext2`, `limine-uefi`, and
`gpt` images across fresh work directories. It streams the ext2 tree in sorted
order with preserved hardlinks. Files are root-owned except below configured
image account homes, which belong to that account. Owners, modes, mtimes and
xattrs declared by archive layers are inputs and are applied to the sealed
filesystem. Filesystem UUIDs, directory hash seeds, GPT GUIDs, and FAT serials
derive from the image inputs.

Every other timestamp uses one generation epoch: `newc` entries, ext2 files and
filesystem records, FAT entries, implied parent directories, and the mtimes and
owners that local copy layers read from the builder's filesystem (which become
root). The epoch is `SOURCE_DATE_EPOCH` when set and 1980-01-01 UTC otherwise.
It must lie within 1980-01-01..2107-12-31 UTC, the range FAT can store, and it
is part of each image's identity. Legacy `cargo scarlet image` output is not
affected.

Pin the image tool binaries and their configuration. The ext2 path requires
`mke2fs` with libarchive and tar input on stdin. The FAT path requires mtools
with `SOURCE_DATE_EPOCH` support. The flake supplies e2fsprogs 1.47.4 and
mtools 4.0.49. `compose` regenerates images on every invocation, so the caller's
current tools always produce the output. Nix can reuse the image derivation.

## Nix adapter

The flake exports `lib.mkImage`. Kernel and userspace derivations are supplied
by the caller and only the image derivation depends on both:

```nix
scarlet-sdk.lib.mkImage {
  inherit pkgs;
  sdk = scarlet-sdk.packages.${pkgs.stdenv.hostPlatform.system}.cargo-scarlet;
  project = ./image-project;
  target = "aarch64-unknown-none-elf";
  bindings."input:hello" = "${helloPackage}/bin/hello";
  # For a manifest with a Limine boot image:
  # kernel = "${kernelPackage}/scarlet.elf";
  # limineEfi = "${liminePackage}/BOOTAA64.EFI";
}
```

The adapter runs `resolve --no-fetch` followed by `compose --frozen`, preserves
manifest output paths below `$out`, and removes derivation-local staging/cache
state and image stamps (which contain temporary paths) before publishing. Optional `inputs`, `images` and `imageTools` arguments
support external bindings, selected images and pinned filesystem tools.
`sourceDateEpoch` sets the generation epoch; Nixpkgs already defaults
`SOURCE_DATE_EPOCH` to 1980-01-01 UTC. It does
not build packages, manage the Nix store or implement a kernel derivation.

### Images as Nix values

`lib.mkImages` takes the image sections themselves instead of a project
manifest. A layer's source is a store path, so nothing names an identity and
there are no bindings to keep in step with a manifest:

```nix
scarlet-sdk.lib.mkImages {
  inherit pkgs sdk;
  target = "aarch64-unknown-none-elf";
  images.rootfs = {
    format = "ext2";
    layers = [
      base # a bundle: a list of layers
      { kind = "copy"; source = "${helloPackage}/bin/hello"; to = "/bin/hello"; }
      { kind = "archive"; url = "https://..."; sha256 = "<hex>"; format = "tar-zst"; to = "/"; }
    ];
  };
}
```

A bundle is a list of layers. Lists nest and flatten in order, so a project
shares bundles as ordinary Nix values, for example as flake outputs, and a
later layer still overwrites an earlier one. An archive layer is fetched from
its `url` and `sha256`, or taken from `src`; it stays an archive until
`compose` unpacks it, because a store path cannot hold the owners, modes and
device nodes an archive declares. Every other image key is passed through as
in a manifest. `select` names the images to build, and the remaining arguments
are those of `lib.mkImage`, which composes the generated manifest.

`nix build .#checks.aarch64-darwin.images-from-nix` compares all five image
formats, byte for byte, with the same images composed from a manifest.

`nix build .#checks.aarch64-darwin.artifact-image` (use the matching host system)
exercises read-only store inputs and an independently built userspace artifact.
`nix build --option sandbox true .#checks.aarch64-darwin.artifact-image-reproducibility`
compares all five image formats across two independent `lib.mkImage` derivations
and checks that a different `sourceDateEpoch` reaches ext2, FAT and `newc`.
