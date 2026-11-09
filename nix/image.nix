# Artifact composition adapter; dependency/package builds belong to the caller.
{
  pkgs,
  sdk,
  project,
  target,
  name ? "scarlet-image",
  bindings ? { },
  inputs ? null,
  kernel ? null,
  limineEfi ? null,
  images ? [ ],
  imageTools ? [ pkgs.e2fsprogs pkgs.mtools ],
}:
let
  inherit (pkgs) lib;
  common = lib.escapeShellArgs (
    [ "--project" "${project}" "--target" target "--no-fetch" ]
    ++ lib.optionals (kernel != null) [ "--kernel-elf" "${kernel}" ]
    ++ lib.optionals (limineEfi != null) [ "--limine-efi" "${limineEfi}" ]
    ++ lib.concatMap (image: [ "--image" image ]) images
  );
  resolveArgs = lib.escapeShellArgs (
    lib.optionals (inputs != null) [ "--inputs" "${inputs}" ]
    ++ lib.concatLists (lib.mapAttrsToList (identity: path: [ "--bind" "${identity}=${path}" ]) bindings)
  );
in
pkgs.runCommand name { nativeBuildInputs = [ sdk ] ++ imageTools; } ''
  work="$TMPDIR/scarlet-work"
  resolved="$TMPDIR/scarlet-inputs.json"
  cargo-scarlet resolve ${common} ${resolveArgs} --work-dir "$work" --output "$resolved"
  cargo-scarlet compose ${common} --work-dir "$work" --inputs "$resolved" --frozen
  # Only derivation-local intermediate trees are removed; source/store inputs are read-only.
  rm -rf "$work/.scarlet/staging" "$work/.scarlet/cache" "$work/.scarlet/image-stamps"
  rm -f "$work/.scarlet-operation.lock"
  mkdir -p "$out"
  cp -R "$work/." "$out/"
''
