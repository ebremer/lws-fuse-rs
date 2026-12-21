#!/bin/bash
# Makes a package for Debian and Ubuntu of what is in the archive for Linux, beside it, and its checksum:
# scripts/deb.sh target/dist/lws-fuse-<version>-x86_64-linux.tar.gz. release.sh does that, too.
# It needs dpkg-deb, which Debian and Ubuntu have.
set -euo pipefail
archive=$(realpath "$1")
name=$(basename "$archive" .tar.gz)
version=$(sed -n 's/^lws-fuse-\(.*\)-x86_64-linux$/\1/p' <<< "$name")
[ -n "$version" ] || { echo "$1 is not an archive for Linux that release.sh has made." >&2 && exit 1; }
package=lws-fuse_${version}_amd64.deb
cd "$(dirname "$archive")"
rm -f "$package" "$package.sha256" # or an old one would stay if something fails
# In memory, as the directory for temporary files can be on a disk of Windows, where all files have the mode 777.
stage=$(mktemp -d -p /dev/shm)
umask 022
trap 'rm -rf "$stage"' EXIT
tar -C "$stage" -xzf "$archive"
from=$stage/$name root=$stage/root
maintainer="Erich Bremer <ebremer@users.noreply.github.com>"
# When the program was built, so that the package is the same each time it is made of the same archive.
SOURCE_DATE_EPOCH=$(stat -c %Y "$from/lws-fuse")
export SOURCE_DATE_EPOCH
documents=$root/usr/share/doc/lws-fuse
install -d -m 755 "$root/DEBIAN" "$root/usr/bin" "$documents/docs"
install -m 755 "$from/lws-fuse" "$root/usr/bin/"
install -m 644 "$from/README.md" "$from/THIRD-PARTY-LICENSES.txt" "$from/RUST-LIBRARY-LICENSES.html" "$documents/"
install -m 644 "$from"/docs/*.md "$documents/docs/"
{
    cat "$from/LICENSE"
    echo
    echo "The program also has the software of others in it. Their licences are in THIRD-PARTY-LICENSES.txt and"
    echo "RUST-LIBRARY-LICENSES.html, in this directory."
} > "$documents/copyright"
gzip -9n > "$documents/changelog.gz" <<END
lws-fuse ($version) stable; urgency=medium

  * What is new: https://github.com/ebremer/lws-fuse-rs/releases/tag/v$version

 -- $maintainer  $(LC_ALL=C date -u -R -d "@$SOURCE_DATE_EPOCH")
END
size=$(du -k -s --apparent-size "$root/usr" | cut -f1)
(cd "$root" && find usr -type f -print0 | sort -z | xargs -0 md5sum) > "$root/DEBIAN/md5sums"
# It is linked statically, so it needs no library, but fusermount3 to mount, and the certificates of the system: it
# does not start without any.
cat > "$root/DEBIAN/control" <<END
Package: lws-fuse
Version: $version
Architecture: amd64
Maintainer: $maintainer
Installed-Size: $size
Depends: ca-certificates, fuse3
Section: net
Priority: optional
Homepage: https://ebremer.github.io/lws-fuse-rs/
Description: mounts a W3C Linked Web Storage as a local drive
 With lws-fuse, any program can use the files in a W3C Linked Web Storage
 (LWS), such as a file manager, an editor or git. Files are uploaded when they
 are closed, and what cannot be uploaded is kept on this computer.
 .
 It signs in with an access token, an OpenID account, a key of your own or a
 SAML assertion.
END
chmod 644 "$documents/copyright" "$documents/changelog.gz" "$root/DEBIAN/control" "$root/DEBIAN/md5sums"
# With xz, which older systems can read, too.
dpkg-deb --root-owner-group -Zxz --build "$root" "$package" > /dev/null
sha256sum "$package" > "$package.sha256"
echo "$PWD/$package"
