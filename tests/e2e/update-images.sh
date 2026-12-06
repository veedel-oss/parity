#!/usr/bin/env bash
#
# tests/e2e/update-images.sh
#
# Pins each image in images.txt to the newest build of its OS, with its SHA512: docs/maintaining.md, Cloud images.

set -euo pipefail

list=$(dirname "$0")/images.txt

fetch() {
    curl -fsSL --connect-timeout 10 --retry 5 --retry-delay 5 --retry-all-errors --speed-limit 10000 --speed-time 30 "$1"
}

# debian OS URL: the URL and SHA512 of the newest dated build of the release of URL on cloud.debian.org.
debian() {
    local os=$1 url=$2 base=https://cloud.debian.org/images/cloud
    local release index version file sums sha
    release=${url#"${base}/"}
    release=${release%%/*}
    index=$(fetch "${base}/${release}/")
    version=$(grep -o 'href="[0-9]\{8\}-[0-9]*/"' <<<"${index}" | tr -dc '0-9\n-' | sort | tail -n 1)
    if [[ -z "${version}" ]]; then
        echo "error: no dated build in ${base}/${release}/" >&2
        return 1
    fi
    file=${os}-genericcloud-amd64-${version}.qcow2
    sums=$(fetch "${base}/${release}/${version}/SHA512SUMS")
    sha=$(awk -v file="${file}" '$2 == file { print $1 }' <<<"${sums}")
    echo "${base}/${release}/${version}/${file} ${sha}"
}

updated=$(mktemp)
trap 'rm -f "${updated}"' EXIT

while IFS= read -r line; do
    if [[ -z "${line}" || "${line}" == '#'* ]]; then
        printf '%s\n' "${line}"
        continue
    fi
    read -r os url _ <<<"${line}"
    case "${os}" in
        debian-*) newest=$(debian "${os}" "${url}") ;;
        *)
            echo "error: no way to find a newer image of ${os}" >&2
            exit 1
            ;;
    esac
    read -r url sha <<<"${newest}"
    if [[ ! "${sha:-}" =~ ^[0-9a-f]{128}$ ]]; then
        echo "error: no SHA512 for ${url}" >&2
        exit 1
    fi
    printf '%s %s %s\n' "${os}" "${url}" "${sha}"
done <"${list}" >"${updated}"

cat "${updated}" >"${list}"
