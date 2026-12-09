{
  description = "Scarlet SDK build tools and native C/C++ runtime";

  nixConfig = {
    extra-substituters = [ "https://scarlet-rust-toolchain.cachix.org" ];
    extra-trusted-public-keys = [
      "scarlet-rust-toolchain.cachix.org-1:p+coBExi0nNTIvWF/oM9H9/1/GhwFtqGZ2Vs+4pYl6o="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    scarlet-rust-toolchain.url = "github:petitstrawberry/scarlet-rust-nix/3c23906c35053e28d56f3aa9b1d29142535ffab7";
    llvm-src = {
      url = "github:petitstrawberry/llvm-project/5733bea91affcb26db1f9f4d7459b22c79756c13";
      flake = false;
    };
    scarlet-abi-src = {
      url = "github:petitstrawberry/Scarlet/c6a831d2120c49e3d68c2839e20374d412afd015";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      scarlet-rust-toolchain,
      llvm-src,
      scarlet-abi-src,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f system);
      mkSystem =
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          rustToolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              let
                name = baseNameOf path;
              in
              !(type == "directory" && (name == ".git" || name == "target"));
          };
          imageTools = [
            pkgs.coreutils
            pkgs.e2fsprogs
            pkgs.mtools
          ];
          cargo-scarlet-plugin-limine = rustPlatform.buildRustPackage {
            pname = "cargo-scarlet-plugin-limine";
            version = "0.1.0";
            inherit src;
            buildAndTestSubdir = "cargo-scarlet-plugin-limine";
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postInstall = ''
              wrapProgram "$out/bin/cargo-scarlet-plugin-limine" \
                --prefix PATH : ${pkgs.lib.makeBinPath ([ pkgs.git ] ++ imageTools)}
            '';
          };
          cargoScarletRuntimeTools = [
            rustToolchain
            cargo-scarlet-plugin-limine
            pkgs.git
            pkgs.pkg-config
            pkgs.curl
          ]
          ++ imageTools;
          cargo-scarlet = rustPlatform.buildRustPackage {
            pname = "cargo-scarlet";
            version = "0.1.0";
            inherit src;
            buildAndTestSubdir = "cargo-scarlet";
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.makeWrapper ];
            nativeCheckInputs = imageTools ++ [ pkgs.curl pkgs.git ];
            postInstall = ''
              wrapProgram "$out/bin/cargo-scarlet" \
                --prefix PATH : ${pkgs.lib.makeBinPath cargoScarletRuntimeTools} \
                --set CARGO_NET_GIT_FETCH_WITH_CLI true \
                --set SCARLET_CACHED_RUST_TOOLCHAIN ${rustToolchain} \
                --set SCARLET_RUST_TOOLCHAIN ${rustToolchain}
            '';
          };
        in
        {
          packages = {
            inherit cargo-scarlet cargo-scarlet-plugin-limine;
            scarlet-native-runtime = import ./scarlet-libc/native/default.nix {
              inherit pkgs rustToolchain;
              llvmSource = llvm-src;
              scarletAbiHash = scarlet-abi-src.narHash;
            };
            scarlet-native-runtime-riscv64 = import ./scarlet-libc/native/default.nix {
              inherit pkgs rustToolchain;
              llvmSource = llvm-src;
              scarletAbiHash = scarlet-abi-src.narHash;
              arch = "riscv64";
            };
            default = cargo-scarlet;
          };
          devShell = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.git
              pkgs.pkg-config
              cargo-scarlet
              cargo-scarlet-plugin-limine
            ]
            ++ imageTools;
          };
        };
    in
    {
      lib.mkImage = import ./nix/image.nix;
      lib.mkImages = import ./nix/images.nix;
      lib.mkKernel = import ./nix/kernel.nix;
      packages = forAllSystems (system: (mkSystem system).packages);
      checks = forAllSystems (system: {
        external-kernel =
          let pkgs = import nixpkgs { inherit system; };
          in import ./nix/kernel.nix {
            inherit pkgs;
            sdk = (mkSystem system).packages.cargo-scarlet;
            toolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;
            project = ./nix/tests/kernel-project;
            target = pkgs.stdenv.hostPlatform.rust.rustcTarget;
          };
        # The kernel does not depend on where it is built: the work directory
        # is a fresh temporary one in most builds.
        external-kernel-reproducible =
          let
            pkgs = import nixpkgs { inherit system; };
            toolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;
            project = ./nix/tests/kernel-project;
            target = pkgs.stdenv.hostPlatform.rust.rustcTarget;
          in
          pkgs.runCommand "scarlet-kernel-reproducible" {
            nativeBuildInputs = [ (mkSystem system).packages.cargo-scarlet toolchain pkgs.stdenv.cc ];
            RUSTC = "${toolchain}/bin/rustc";
          } ''
            export CARGO_HOME="$TMPDIR/cargo-home"
            build() {
              cargo-scarlet kernel resolve --project ${project} --target ${target} --no-fetch \
                --work-dir "$1" --output "$1.json"
              cargo-scarlet kernel build --project ${project} --target ${target} --no-fetch \
                --work-dir "$1" --inputs "$1.json" --frozen --release \
                --cargo ${toolchain}/bin/cargo --toolchain-bin ${toolchain}/bin
            }
            build "$TMPDIR/first"
            build "$TMPDIR/second/elsewhere"
            cmp "$TMPDIR/first/kernel.elf" "$TMPDIR/second/elsewhere/kernel.elf"
            touch "$out"
          '';
        artifact-image = import ./nix/image.nix {
          pkgs = import nixpkgs { inherit system; };
          sdk = (mkSystem system).packages.cargo-scarlet;
          project = ./nix/tests/project;
          target = "aarch64-unknown-none-elf";
          bindings."input:hello" = (import nixpkgs { inherit system; }).writeText "hello" "Scarlet artifact composition\n";
          images = [ "rootfs" ];
          imageTools = [ ];
        };
        # Images given as Nix values compose to the bytes of the same manifest.
        images-from-nix =
          let
            pkgs = import nixpkgs { inherit system; };
            sdk = (mkSystem system).packages.cargo-scarlet;
            hello = pkgs.writeText "hello" "Scarlet artifact composition\n";
            kernel = pkgs.writeText "fixture-kernel" "kernel payload\n";
            limineEfi = pkgs.writeText "fixture-efi" "EFI payload\n";
            target = "aarch64-unknown-none-elf";
            etc = [ { kind = "copy"; source = hello; to = "/etc/hello"; } ];
            fromManifest = import ./nix/image.nix {
              inherit pkgs sdk target kernel limineEfi;
              project = ./nix/tests/project;
              bindings."input:hello" = hello;
              bindings."https://example.invalid/owned.tar" = ./nix/tests/owned.tar;
            };
            fromNix = import ./nix/images.nix {
              inherit pkgs sdk target kernel limineEfi;
              images = {
                rootfs = { format = "newc"; output = "rootfs.cpio"; layers = [ etc ]; };
                ext2 = {
                  format = "ext2";
                  output = "rootfs.ext2";
                  size-mib = 16;
                  console-root = true;
                  users = [ { name = "alice"; uid = 1000; } ];
                  layers = [
                    etc
                    [
                      {
                        kind = "archive";
                        url = "https://example.invalid/owned.tar";
                        src = ./nix/tests/owned.tar;
                        sha256 = "5a1e0ff8385437cc89394ba993e18aac9a721bdba3a2f57ca0076513f69c8387";
                        format = "tar";
                        to = "/";
                      }
                    ]
                  ];
                };
                gpt-ext2 = { format = "gpt-ext2"; output = "rootfs.gpt"; size-mib = 16; layers = etc; };
                boot = {
                  format = "limine-uefi";
                  output = "boot.fat";
                  deps = [ "rootfs" ];
                  layers = [ { kind = "image"; source = "rootfs"; to = "/boot/initramfs"; } ];
                };
                disk = {
                  format = "gpt";
                  output = "disk.img";
                  deps = [ "boot" "ext2" ];
                  partitions = [
                    { name = "EFI"; type = "efi"; source = "boot"; }
                    { name = "root"; type = "linux"; source = "ext2"; }
                  ];
                };
              };
            };
          in
          pkgs.runCommand "scarlet-images-from-nix" { } ''
            for image in rootfs.cpio rootfs.ext2 rootfs.gpt boot.fat disk.img; do
              cmp "${fromManifest}/$image" "${fromNix}/$image"
            done
            touch "$out"
          '';
        # The store has no write bits; copies from it get the owner's back.
        store-copy-modes =
          let
            pkgs = import nixpkgs { inherit system; };
            tree = pkgs.runCommand "store-copy-tree" { } ''
              mkdir -p "$out/dir"
              echo data > "$out/dir/file"
              printf '#!/bin/sh\n' > "$out/dir/tool"
              chmod +x "$out/dir/tool"
            '';
            image = import ./nix/images.nix {
              inherit pkgs;
              sdk = (mkSystem system).packages.cargo-scarlet;
              target = "aarch64-unknown-none-elf";
              kernel = null;
              images.rootfs = {
                format = "ext2";
                output = "rootfs.ext2";
                size-mib = 16;
                layers = [ { kind = "copy"; source = tree; to = "/tree"; } ];
              };
            };
          in
          pkgs.runCommand "scarlet-store-copy-modes" { nativeBuildInputs = [ pkgs.e2fsprogs ]; } ''
            expect() {
              stat=$(debugfs -R "stat $1" "${image}/rootfs.ext2" 2>/dev/null)
              echo "$stat" | grep -q "Mode: *$2 " || { echo "$1: want mode $2"; echo "$stat"; exit 1; }
            }
            expect /tree/dir 0755
            expect /tree/dir/file 0644
            expect /tree/dir/tool 0755
            touch "$out"
          '';
        artifact-image-reproducibility =
          let
            pkgs = import nixpkgs { inherit system; };
            buildImage = name: sourceDateEpoch: import ./nix/image.nix {
              inherit name pkgs sourceDateEpoch;
              sdk = (mkSystem system).packages.cargo-scarlet;
              project = ./nix/tests/project;
              target = "aarch64-unknown-none-elf";
              bindings."input:hello" = pkgs.writeText "hello" "Scarlet artifact composition\n";
              bindings."https://example.invalid/owned.tar" = ./nix/tests/owned.tar;
              kernel = pkgs.writeText "fixture-kernel" "kernel payload\n";
              limineEfi = pkgs.writeText "fixture-efi" "EFI payload\n";
            };
            first = buildImage "scarlet-image-reproducibility-first" null;
            second = buildImage "scarlet-image-reproducibility-second" null;
            dated = buildImage "scarlet-image-reproducibility-dated" 1700000000;
          in
          pkgs.runCommand "scarlet-image-reproducibility" { nativeBuildInputs = [ pkgs.e2fsprogs ]; } ''
            for image in rootfs.cpio rootfs.ext2 rootfs.gpt boot.fat disk.img; do
              cmp "${first}/$image" "${second}/$image"
            done
            # Accounts and archive metadata survive the reproducible ext2 path.
            expect() {
              stat=$(debugfs -R "stat $1" "${first}/rootfs.ext2" 2>/dev/null)
              for field in "User: *$2 " "Group: *$3 " "Mode: *$4 "; do
                echo "$stat" | grep -q "$field" || { echo "$1: want $field"; echo "$stat"; exit 1; }
              done
            }
            expect /etc 0 0 0755
            expect /etc/hello 0 0 0444
            expect /etc/scarlet-users 0 0 0600
            expect /home 0 0 0755
            expect /home/alice 1000 1000 0700
            expect /home/alice/data 1000 1000 0640
            expect /opt/tool 1234 1235 0750
            debugfs -R "ea_list /opt/tool" "${first}/rootfs.ext2" 2>/dev/null | grep -q user.scarlet
            # Undeclared timestamps follow SOURCE_DATE_EPOCH; archive mtimes stay.
            mtime() { debugfs -R "stat $2" "$1/rootfs.ext2" 2>/dev/null | sed -n 's/^ *mtime: 0x\([0-9a-f]*\).*/\1/p'; }
            for check in "${first} /etc/hello 12cea600" "${first} /opt 12cea600" \
                "${first} /opt/tool 00000000" "${dated} /etc/hello 6553f100" \
                "${dated} /opt 6553f100" "${dated} /home/alice 6553f100"; do
              set -- $check
              [ "$(mtime "$1" "$2")" = "$3" ] || { echo "$2 in $1: mtime $(mtime "$1" "$2"), want $3"; exit 1; }
            done
            ! cmp -s "${first}/boot.fat" "${dated}/boot.fat" || { echo "FAT ignores SOURCE_DATE_EPOCH"; exit 1; }
            ! cmp -s "${first}/rootfs.cpio" "${dated}/rootfs.cpio" || { echo "newc ignores SOURCE_DATE_EPOCH"; exit 1; }
            inode() { debugfs -R "stat $1" "${first}/rootfs.ext2" 2>/dev/null | sed -n 's/^Inode: *\([0-9]*\).*/\1/p'; }
            [ -n "$(inode /opt/tool)" ] && [ "$(inode /opt/tool)" = "$(inode /opt/tool-link)" ] \
              || { echo "archive hardlink not preserved"; exit 1; }
            touch "$out"
          '';
        scarlet-libc = (mkSystem system).packages.scarlet-native-runtime.tests.libc;
      });
      devShells = forAllSystems (system: {
        default = (mkSystem system).devShell;
      });
    };
}
