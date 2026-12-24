#!/usr/bin/env bash
# Builds the e2fsprogs programs that `propel-engine setup --backend hvf` brings to a Mac, and puts
# into OUT all that their release has:
#
#   e2fsprogs-<version>-<revision>-aarch64-apple-darwin.tar.gz   the programs, their notice and licences
#   e2fsprogs-<version>.tar.xz                                   the unmodified source
#   build.sh, pin.env, NOTICE                                    what builds the one from the other
#   SHA256SUMS                                                   of all of these
#
# Usage: [JOBS=N] build.sh OUT
#
# It needs a Mac with Apple silicon and Xcode or its command line tools, and nothing else. pin.env
# and NOTICE are taken from beside this script, the source from OUT if it is there already, else from
# the network. The archive's path is all that goes to stdout.
#
# - No configuration file is read. mke2fs would read /etc/mke2fs.conf, and e2fsck its own, and make
#   other images on one Mac than on another. They look in /var/empty, where macOS lets nobody put a
#   file, and go by the defaults compiled in, which are the very mke2fs.conf of the release.
# - No library is looked for at run time (dlopen: libarchive, libmagic, readline).
# - Nothing of Homebrew's or of the user's gets in: the environment is emptied, and the compiler is
#   Xcode's own rather than /usr/bin/clang, which looks in /usr/local/include first.
# - The same macOS with the same Xcode makes the same bytes: no path, no time and no umask gets in.
#   (Others may not: compiler, codesign, tar and gzip are theirs.)
#
# This file and pin.env control how programs under the GNU General Public License, version 2, are
# compiled. Besides Propel's own licence you may use, copy, change and distribute both files under
# that licence, version 2.
set -euo pipefail
umask 022

exec 3>&1 1>&2 # what configure, make and the checks print goes to stderr

die() {
  echo "build.sh: $*"
  exit 1
}

[ $# -eq 1 ] || die "usage: build.sh OUT"
[ "$(uname -s) $(uname -m)" = "Darwin arm64" ] || die "needs a Mac with Apple silicon"
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
mkdir -p "$1"
out=$(cd "$1" && pwd -P)

# shellcheck source=third_party/e2fsprogs/pin.env
. "$here/pin.env"
release=e2fsprogs-$VERSION-$REVISION
source=e2fsprogs-$VERSION.tar.xz
archive=$release-aarch64-apple-darwin.tar.gz
for name in "e2fsprogs $VERSION," "$source" "/$release"; do
  grep -qF "$name" "$here/NOTICE" || die "NOTICE doesn't name \"$name\""
done

work=$(mktemp -d "${TMPDIR:-/tmp}/propel-e2fsprogs.XXXXXX")
trap 'rm -rf "$work"' EXIT

sha256() { /usr/bin/shasum -a 256 "$1" | cut -d ' ' -f 1; }

if [ ! -f "$out/$source" ]; then
  for url in $URLS; do
    /usr/bin/curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$work/$source" "$url" && break
    rm -f "$work/$source"
  done
  [ -f "$work/$source" ] || die "$source could not be downloaded"
  [ "$(sha256 "$work/$source")" = "$SHA256" ] || die "what was downloaded isn't the pinned $source"
  mv "$work/$source" "$out/$source"
fi
[ "$(sha256 "$out/$source")" = "$SHA256" ] || die "$out/$source isn't the pinned one"

clean() {
  /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C TZ=UTC \
    MACOSX_DEPLOYMENT_TARGET="$MACOS" COPYFILE_DISABLE=1 "$@"
}
cc="$(clean xcrun -f clang) -isysroot $(clean xcrun --show-sdk-path)"

echo "== $release with $cc"
mkdir "$work/src" "$work/obj" "$work/$release"
clean tar --strip-components 1 -xJf "$out/$source" -C "$work/src"
cd "$work/obj"
# By a relative path: the source's own would be in the programs. The warnings are upstream's.
clean ../src/configure --quiet \
  --sysconfdir=/var/empty --disable-nls --disable-tdb --disable-fuse2fs --disable-uuidd \
  --disable-imager --disable-defrag --without-libarchive \
  ac_cv_lib_dl_dlopen=no ac_cv_func_dlopen=no \
  "CC=$cc" "CFLAGS=-Os -w" "LDFLAGS=-Wl,-dead_strip"
jobs=${JOBS:-$(sysctl -n hw.ncpu)}
clean make -s -j "$jobs" libs

bin=$work/$release
programs=(mke2fs debugfs e2fsck resize2fs dumpe2fs)
for at in misc/mke2fs debugfs/debugfs e2fsck/e2fsck resize/resize2fs misc/dumpe2fs; do
  name=${at#*/}
  clean make -s -j "$jobs" -C "${at%/*}" "$name"
  cp "$at" "$bin/$name"
  clean strip "$bin/$name"
  # macOS runs nothing on Apple silicon that isn't signed. No certificate is behind it.
  clean codesign --force --sign - "$bin/$name"
  chmod 755 "$bin/$name"
done
{
  cat "$here/NOTICE"
  for of in NOTICE debian/copyright; do
    line=$(printf '=%.0s' {1..78})
    printf '\n%s\n%s of e2fsprogs %s\n%s\n\n' "$line" "$of" "$VERSION" "$line"
    cat "$work/src/$of"
  done
} > "$bin/NOTICE"
chmod 644 "$bin/NOTICE"

echo "== checks"
for name in "${programs[@]}"; do
  p=$bin/$name
  needs=$(clean otool -L "$p" | sed -n '2,$s/^[[:space:]]*\(.*\) (.*$/\1/p')
  [ "$needs" = /usr/lib/libSystem.B.dylib ] || die "$name needs more than macOS' own library: $needs"
  [ "$(clean lipo -archs "$p")" = arm64 ] || die "$name isn't for arm64"
  [ "$(clean otool -l "$p" | awk '$1 == "minos" { print $2 }')" = "$MACOS" ] || die "$name isn't for macOS $MACOS"
  clean codesign --verify --strict "$p"
  # Read to the end, not `grep -q`: strings would die of a closed pipe.
  text=$(clean strings -a "$p")
  grep -F "$VERSION" <<< "$text" > /dev/null || die "$name isn't of e2fsprogs $VERSION"
  if grep -E '/Users/|/homebrew|/usr/local|/Applications/|propel-e2fsprogs' <<< "$text"; then
    die "$name has a path of the machine it was built on"
  fi
done
grep -qF "GNU GENERAL PUBLIC LICENSE" "$bin/NOTICE" || die "the licence isn't in the notice"

# Each of them once, for real.
mkdir "$work/tree"
echo hello > "$work/tree/hello"
img=$work/img
clean "$bin/mke2fs" -q -F -t ext4 -d "$work/tree" "$img" 16M
clean "$bin/resize2fs" "$img" 32M
clean "$bin/e2fsck" -fn "$img"
header=$(clean "$bin/dumpe2fs" -h "$img")
grep -F metadata_csum <<< "$header" > /dev/null || die "dumpe2fs -h says: $header"
[ "$(clean "$bin/debugfs" -R "cat /hello" "$img" 2> /dev/null)" = hello ] || die "debugfs reads something else"

echo "== $archive"
cd "$work"
# The time is the source's own; nobody's name, and nothing of macOS' (attributes), is in it.
touch -r "$work/src/version.h" "$release"/* "$release"
clean tar --format ustar --uid 0 --gid 0 --uname '' --gname '' --no-xattrs --no-mac-metadata \
  -n -cf "$work/archive.tar" "$release" "${programs[@]/#/$release/}" "$release/NOTICE"
clean gzip -n -9 < "$work/archive.tar" > "$out/$archive"

for f in build.sh pin.env NOTICE; do
  [ "$here/$f" -ef "$out/$f" ] || cp "$here/$f" "$out/$f"
done
cd "$out"
/usr/bin/shasum -a 256 "$archive" "$source" build.sh pin.env NOTICE | tee SHA256SUMS
echo "$out/$archive" >&3
