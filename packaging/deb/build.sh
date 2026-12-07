#!/usr/bin/env bash
#
# packaging/deb/build.sh BINARY COPYRIGHT OUTDIR
#
# Builds <package>_<version>_amd64.deb in OUTDIR from the static BINARY, parity or parity-collect, with the copyright file COPYRIGHT
# that packaging/deb/copyright.sh made for it, and prints its path: docs/maintaining.md, Debian packages.

set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 BINARY COPYRIGHT OUTDIR" >&2
    exit 2
fi
bin=$1
copyright=$2
out=$3
root=$(cd "$(dirname "$0")/../.." && pwd)

reported=$("${bin}" --version)
read -r package version <<<"${reported}"
case ${package} in
    parity) changelog=CHANGELOG.md ;;
    parity-collect) changelog=crates/parity-collect/CHANGELOG.md ;;
    *)
        echo "$0: ${bin} is neither parity nor parity-collect" >&2
        exit 1
        ;;
esac
if ! [[ ${version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "$0: ${bin} reports no version '${package} X.Y.Z'" >&2
    exit 1
fi
if ! grep -q "^Comment: /usr/bin/${package} is linked statically\." "${copyright}"; then
    echo "$0: ${copyright} is not the copyright file of ${package}" >&2
    exit 1
fi
if [[ -z "${SOURCE_DATE_EPOCH:-}" ]]; then
    SOURCE_DATE_EPOCH=$(git -C "${root}" log -1 --format=%ct)
fi
# dpkg-deb takes it for the times in the ar archive.
export SOURCE_DATE_EPOCH

tree=$(mktemp -d)
trap 'rm -rf "$tree"' EXIT
umask 022
chmod 0755 "${tree}"

install -D -m 0755 "${bin}" "${tree}/usr/bin/${package}"
doc=${tree}/usr/share/doc/${package}
install -d "${doc}"
gzip -9n <"${root}/${changelog}" >"${doc}/changelog.gz"
install -m 0644 "${copyright}" "${doc}/copyright"

install -d "${tree}/DEBIAN"
(cd "${tree}" && find usr -type f -print0 | sort -z | xargs -0 md5sum) >"${tree}/DEBIAN/md5sums"
# Why no Debian revision: docs/maintaining.md, Debian packages.
sed "s/@VERSION@/${version}/" "${root}/packaging/deb/${package}/control" >"${tree}/DEBIAN/control"
find "${tree}" -exec touch --no-dereference --date="@${SOURCE_DATE_EPOCH}" {} +

# xz, because dpkg before 1.21.18 (Debian 10 and 11) cannot unpack zstd.
mkdir -p "${out}"
deb=${out}/${package}_${version}_amd64.deb
dpkg-deb --root-owner-group -Zxz --build "${tree}" "${deb}" >/dev/null
echo "${deb}"
