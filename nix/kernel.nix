# Caller-owned toolchain/dependencies, SDK-owned kernel configuration/build steps.
{
  pkgs,
  sdk,
  toolchain,
  project,
  target,
  name ? "scarlet-kernel",
  bindings ? { },
  inputs ? null,
  cargoConfig ? null,
  cargoLock ? null,
  release ? true,
  bin ? "scarlet",
  symbols ? "auto",
}:
let
  inherit (pkgs) lib;
  # Keep a custom target's basename: Rust/Cargo use it as the target name.
  # Interpolating a standalone path directly would prefix that basename with a store hash.
  targetArg = if builtins.isPath target then
    "${pkgs.writeTextDir (builtins.baseNameOf target) (builtins.readFile target)}/${builtins.baseNameOf target}"
    else target;
  common = lib.escapeShellArgs (
    [ "--project" "${project}" "--target" targetArg "--no-fetch" ]
    ++ lib.optionals (cargoConfig != null) [ "--cargo-config" "${cargoConfig}" ]
    ++ lib.optionals (cargoLock != null) [ "--cargo-lock" "${cargoLock}" ]
  );
  resolveArgs = lib.escapeShellArgs (
    lib.optionals (inputs != null) [ "--inputs" "${inputs}" ]
    ++ lib.concatLists (lib.mapAttrsToList (identity: path: [ "--bind" "${identity}=${path}" ]) bindings)
  );
  buildArgs = lib.escapeShellArgs (
    [ "--cargo" "${toolchain}/bin/cargo" "--toolchain-bin" "${toolchain}/bin" "--bin" bin "--symbols" symbols ]
    ++ lib.optional release "--release"
    ++ lib.optional (cargoLock != null) "--locked"
  );
in
pkgs.runCommand name {
  nativeBuildInputs = [ sdk toolchain pkgs.stdenv.cc ];
  RUSTC = "${toolchain}/bin/rustc";
  RUSTDOC = "${toolchain}/bin/rustdoc";
} ''
  work="$TMPDIR/scarlet-kernel-work"
  resolved="$TMPDIR/scarlet-kernel-inputs.json"
  export CARGO_HOME="$TMPDIR/cargo-home"
  mkdir -p "$CARGO_HOME"
  cargo-scarlet kernel resolve ${common} ${resolveArgs} --work-dir "$work" --output "$resolved"
  cargo-scarlet kernel build ${common} ${buildArgs} --work-dir "$work" --inputs "$resolved" --frozen
  mkdir -p "$out"
  cp "$work/kernel.elf" "$work/kernel.json" "$out/"
''
