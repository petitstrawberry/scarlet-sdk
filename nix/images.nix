# Images described as Nix values instead of a project manifest.
#
# `images` maps an image name to the manifest's image section, except that a
# layer's source is a store path rather than an identity to bind:
#
#   images.rootfs = {
#     format = "ext2";
#     layers = [
#       base                                              # a bundle: a list of layers
#       { kind = "copy"; source = "${tool}/bin/tool"; to = "/bin/tool"; }
#       { kind = "archive"; url = "..."; sha256 = "<hex>"; format = "tar-zst"; to = "/"; }
#       { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
#     ];
#   };
#
# A bundle is a list of layers, nested to any depth; lists flatten in order,
# so a later layer still overwrites an earlier one. An archive is fetched here
# from its `url` and `sha256`, or taken from `src` when the caller already has
# it. Archives stay archives: cargo-scarlet unpacks them while composing, which
# keeps the owners, modes and device nodes a store path cannot hold.
#
# The manifest cargo-scarlet composes is generated; nothing names an identity.
{
  pkgs,
  sdk,
  target,
  images,
  name ? "scarlet-image",
  # Images to build; all of them when empty.
  select ? [ ],
  kernel ? null,
  limineEfi ? null,
  imageTools ? [ pkgs.e2fsprogs pkgs.mtools ],
  sourceDateEpoch ? null,
}:
let
  inherit (pkgs) lib;

  layersOf = image: lib.flatten (image.layers or [ ]);
  allLayers = lib.concatMap layersOf (lib.attrValues images);

  # One identity per distinct copied path, in a stable order. Attribute names
  # carry no store references, so the paths are kept beside them.
  key = layer: builtins.unsafeDiscardStringContext "${layer.source}";
  copied = lib.foldl' (
    seen: layer: if seen ? ${key layer} then seen else seen // { ${key layer} = "${layer.source}"; }
  ) { } (lib.filter (layer: layer.kind == "copy") allLayers);
  identity = lib.listToAttrs (
    lib.imap0 (index: path: lib.nameValuePair path "input:nix/${toString index}") (lib.attrNames copied)
  );

  hex = sha256: lib.removePrefix "sha256:" sha256;
  archive =
    layer:
    layer.src or (pkgs.fetchurl {
      inherit (layer) url;
      sha256 = hex layer.sha256;
    });
  archives = lib.listToAttrs (
    map (layer: lib.nameValuePair layer.url (archive layer)) (lib.filter (layer: layer.kind == "archive") allLayers)
  );

  manifestLayer =
    layer:
    if layer.kind == "copy" then
      layer // { source = identity.${key layer}; }
    else if layer.kind == "archive" then
      removeAttrs layer [ "src" ] // { sha256 = "sha256:${hex layer.sha256}"; }
    else if layer.kind == "image" then
      layer
    else
      throw "${name}: layer kind ${layer.kind} is not composable; build it with Nix and copy the result";

  manifestImage =
    image:
    image
    // lib.optionalAttrs (image ? layers) { layers = map manifestLayer (layersOf image); }
    // lib.optionalAttrs (image ? users) {
      users = map (
        user: user // lib.optionalAttrs (user ? password-hash-file) { password-hash-file = "${user.password-hash-file}"; }
      ) image.users;
    };

  manifest = (pkgs.formats.toml { }).generate "scarlet.toml" {
    schema_version = 2;
    project.name = name;
    images = lib.mapAttrs (_: manifestImage) images;
  };
  project = pkgs.runCommand "${name}-project" { } ''
    mkdir -p $out
    cp ${manifest} $out/scarlet.toml
  '';
in
import ./image.nix {
  inherit pkgs sdk target name kernel limineEfi imageTools sourceDateEpoch project;
  images = select;
  bindings = lib.mapAttrs' (path: id: lib.nameValuePair id copied.${path}) identity // archives;
}
