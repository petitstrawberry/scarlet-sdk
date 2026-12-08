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
  # Generation epoch of every timestamp not declared by a layer. Nixpkgs builds
  # default SOURCE_DATE_EPOCH to 1980-01-01 UTC, which matches the SDK default.
  sourceDateEpoch ? null,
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
pkgs.runCommand name ({ nativeBuildInputs = [ sdk ] ++ imageTools; }
  // lib.optionalAttrs (sourceDateEpoch != null) { SOURCE_DATE_EPOCH = toString sourceDateEpoch; }) ''
  work="$TMPDIR/scarlet-work"
  resolved="$TMPDIR/scarlet-inputs.json"
  cargo-scarlet resolve ${common} ${resolveArgs} --work-dir "$work" --output "$resolved"
  cargo-scarlet compose ${common} --work-dir "$work" --inputs "$resolved" --frozen
  # Only derivation-local intermediate trees are removed; source/store inputs are read-only.
  # Staging copies keep the store's read-only modes, so make them removable first.
  for state in "$work/.scarlet/staging" "$work/.scarlet/cache" "$work/.scarlet/image-stamps"; do
    if [ -e "$state" ]; then chmod -R u+w "$state"; fi
  done
  rm -rf "$work/.scarlet/staging" "$work/.scarlet/cache" "$work/.scarlet/image-stamps"
  rm -f "$work/.scarlet-operation.lock"
  # Leave no directories that held only that state; images may live below .scarlet.
  find "$work/.scarlet" -depth -type d -empty -delete 2>/dev/null || true
  mkdir -p "$out"
  cp -R "$work/." "$out/"
''
