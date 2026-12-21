#!/bin/bash
# Builds the files of a release for the system it runs on, in target/dist: an archive and its checksum.
# On Windows it runs in Git Bash. On Linux it needs the target x86_64-unknown-linux-musl (`rustup target
# add`) and musl-gcc (the package musl-tools), and also makes a package for Debian and Ubuntu, with dpkg-deb.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Of its own, as cargo would not build again what is written in C when only its options have changed.
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target/dist-build}
# The messages of the program are not to name the directories of whoever has built it.
sources=$PWD
case "$(uname -s)" in
    MINGW* | MSYS*)
        system=windows program=lws-fuse.exe target=x86_64-pc-windows-msvc
        # The same for what is written in C, whose compiler is given the short name if there are spaces.
        export CL="-d1trimfile:\"$(cygpath -w "$cargo_home")\\\\\" -d1trimfile:\"$(cygpath -d "$cargo_home")\\\\\""
        cargo_home=$(cygpath -w "$cargo_home") sources=$(cygpath -w "$PWD")
        # So that it needs no Visual C++ runtime.
        flags=(-C target-feature=+crt-static)
        ;;
    Linux)
        # Linked statically, so that it runs on every distribution.
        system=linux program=lws-fuse target=x86_64-unknown-linux-musl
        export CC_x86_64_unknown_linux_musl=musl-gcc
        flags=()
        # In memory, as the directory for temporary files can be on a disk of Windows, where all files have the mode 777.
        export TMPDIR=/dev/shm
        ;;
    *) echo "There are no releases for $(uname -s)." >&2 && exit 1 ;;
esac
flags+=("--remap-path-prefix=$cargo_home=cargo" "--remap-path-prefix=$sources=lws-fuse-rs")
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f' && echo "${flags[*]}")
export CARGO_ENCODED_RUSTFLAGS
cargo build --release --locked --package lws-fuse --target "$target"

name=lws-fuse-$version-x86_64-$system
dist=$PWD/target/dist
mkdir -p "$dist"
rm -f "$dist/$name".* # or an old one would stay if something fails
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
install -d -m 755 "$stage/$name" "$stage/$name/docs"
install -m 755 "$CARGO_TARGET_DIR/$target/release/$program" "$stage/$name/"
install -m 644 README.md LICENSE "$stage/$name/"
# Without what is only for the site: the lines between "---" at the beginning, and the classes in "{: }".
for page in docs/*.md; do
    sed -E '1,/^---\r?$/d; s/\{:[^}]*\}//g' "$page" > "$stage/$name/$page"
    chmod 644 "$stage/$name/$page"
done
scripts/licenses.sh "$target" > "$stage/$name/THIRD-PARTY-LICENSES.txt"
install -m 644 "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$stage/$name/RUST-LIBRARY-LICENSES.html"

if [ $system = windows ]; then
    archive=$name.zip
    # The tar of Windows, which can write zip files.
    (cd "$stage" && "$SYSTEMROOT/System32/tar.exe" -a -cf "$archive" "$name" && mv "$archive" "$dist/")
else
    archive=$name.tar.gz
    tar -C "$stage" --owner=0 --group=0 -czf "$dist/$archive" "$name"
fi
(cd "$dist" && sha256sum "$archive" > "$archive.sha256")
echo "$dist/$archive"
[ $system = windows ] || scripts/deb.sh "$dist/$archive"
