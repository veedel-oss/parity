#!/usr/bin/env bash
#
# Usage: scenario.sh a|b|remove
#
# Builds /scenario on a VM and adds sensitive files to /etc and /root/.ssh,
# run as root: the same on both sides, apart from one of each kind of
# difference a report shows. src/reports.rs compares the reports of
# /scenario/main, /scenario/mtime, /scenario/hash and /scenario/patterns with
# the files in expected/. Sensitive files hold SECRET, which no output of
# parity may show. remove takes the scenario away again.

set -euo pipefail

side=$1
top=/scenario
dir=${top}/main

if [[ ${side} == remove ]]; then
    rm -rf "${top}" /etc/ssh/ssh_host_scenario_key /root/.ssh/id_scenario \
        /etc/ssl/private/scenario.key
    dpkg --purge parity-scenario parity-scenario-app parity-scenario-conf \
        parity-scenario-rc parity-scenario-hold parity-scenario-half >/dev/null 2>&1
    # dpkg keeps its database from before the purge, with the scenario's
    # packages, in status-old.
    cp /var/lib/dpkg/status /var/lib/dpkg/status-old
    exit 0
fi

umask 022
rm -rf "${top}"
mkdir -p "${dir}/etc/app"
cd "${dir}"

printf 'listen 80\n' >etc/app/same.conf

if [[ ${side} == b ]]; then
    printf 'listen 80\nworkers 8\nlog info\n' >etc/app/app.conf
else
    printf 'listen 80\nworkers 4\nlog info\n' >etc/app/app.conf
fi

printf 'welcome\n' >etc/motd
if [[ ${side} == b ]]; then
    chmod 0600 etc/motd
fi

# A directory with a change of its own and differences below it.
if [[ ${side} == b ]]; then
    chmod 0750 etc
fi

printf 'data\n' >owned
if [[ ${side} == b ]]; then
    chown 1000:1000 owned
fi

if [[ ${side} == b ]]; then
    ln -s etc/motd link
else
    ln -s etc/app/app.conf link
fi

if [[ ${side} == b ]]; then
    printf '\0\1\3' >blob.bin
else
    printf '\0\1\2' >blob.bin
fi

# Larger than the --max-diff-size of src/reports.rs.
if [[ ${side} == b ]]; then
    seq 2 601 >big.log
else
    seq 1 600 >big.log
fi

# Sensitive in src/reports.rs: only its type, mode, owner and group are
# compared.
printf 'SECRET-%s\n' "${side}" >secret.key
chmod 0600 secret.key
if [[ ${side} == b ]]; then
    chmod 0640 secret.key
fi

if [[ ${side} == b ]]; then
    mkdir thing
else
    printf 'file\n' >thing
fi

# A symlink against a directory with a file below it.
if [[ ${side} == b ]]; then
    mkdir symlink-or-dir
    printf 'dir\n' >symlink-or-dir/file
else
    ln -s etc symlink-or-dir
fi

if [[ ${side} == b ]]; then
    printf 'new\n' >'new file.conf'
else
    mkdir old
    printf 'one\n' >old/one
    printf 'two\n' >old/two
fi

# install_package NAME VERSION FILE CONTENT [POSTINST]
#
# Builds and installs a package of our own, so its version is the same on
# every OS. FILE is an absolute path; below ${dir}/conf it is a conffile.
install_package() {
    local name=$1 version=$2 file=$3 content=$4 postinst=${5:-} pkg
    pkg=$(mktemp -d)
    # The package's root directory: never 0700 as from mktemp.
    chmod 0755 "${pkg}"
    mkdir -p "${pkg}/DEBIAN" "${pkg}${file%/*}"
    printf '%s\n' "${content}" >"${pkg}${file}"
    cat >"${pkg}/DEBIAN/control" <<EOS
Package: ${name}
Version: ${version}
Architecture: all
Maintainer: Parity e2e tests <tests@example.com>
Description: package of the e2e scenario
EOS
    if [[ ${file} == "${dir}"/conf/* ]]; then
        printf '%s\n' "${file}" >"${pkg}/DEBIAN/conffiles"
    fi
    if [[ -n ${postinst} ]]; then
        printf '#!/bin/sh\n%s\n' "${postinst}" >"${pkg}/DEBIAN/postinst"
        chmod 0755 "${pkg}/DEBIAN/postinst"
    fi
    dpkg-deb --build "${pkg}" "${pkg}.deb" >/dev/null
    if [[ -n ${postinst} ]]; then
        # A postinst that fails on purpose leaves the package half-configured.
        dpkg -i "${pkg}.deb" >/dev/null 2>&1 || true
    else
        dpkg -i "${pkg}.deb" >/dev/null
    fi
    rm -r "${pkg}" "${pkg}.deb"
}

# Installed on one side, and in another version on each side.
if [[ ${side} == b ]]; then
    install_package parity-scenario 1.0 "${dir}/pkg/installed.conf" 'from the package'
    install_package parity-scenario-app 1.1 "${dir}/app/app.conf" 'version 1.1'
else
    install_package parity-scenario-app 1.0 "${dir}/app/app.conf" 'version 1.0'
fi

# The same version on both sides, with its conffile changed by hand on one.
install_package parity-scenario-conf 1.0 "${dir}/conf/parity-scenario-conf" 'MODE=default'
if [[ ${side} == b ]]; then
    printf 'MODE=custom\n' >"${dir}/conf/parity-scenario-conf"
fi

# Removed on one side, which keeps its conffile: state config-files (rc).
install_package parity-scenario-rc 1.0 "${dir}/conf/parity-scenario-rc" 'KEPT=yes'
if [[ ${side} == b ]]; then
    dpkg --remove parity-scenario-rc >/dev/null
fi

# On hold on one side, and half-configured by a failing postinst on one side.
install_package parity-scenario-hold 1.0 "${dir}/pkg-hold/file" 'hold'
if [[ ${side} == b ]]; then
    echo 'parity-scenario-hold hold' | dpkg --set-selections
    install_package parity-scenario-half 1.0 "${dir}/pkg-half/file" 'half' 'exit 1'
else
    install_package parity-scenario-half 1.0 "${dir}/pkg-half/file" 'half'
fi

# Sensitive by the built-in list, with a different content and size on each
# side. The hard link in ${dir} is sensitive too, though src/reports.rs
# excludes /etc in the reports of ${dir}.
if [[ ${side} == b ]]; then
    printf 'SECRET-b-longer\n' >/etc/ssh/ssh_host_scenario_key
else
    printf 'SECRET-a\n' >/etc/ssh/ssh_host_scenario_key
fi
chmod 0600 /etc/ssh/ssh_host_scenario_key
ln /etc/ssh/ssh_host_scenario_key hardlink.key
printf 'SECRET-%s\n' "${side}" >/root/.ssh/id_scenario
mkdir -p /etc/ssl/private
if [[ ${side} == b ]]; then
    printf 'SECRET-%s\n' "${side}" >/etc/ssl/private/scenario.key
fi

# Contents that are hard to diff: no newline at the end, CRLF against LF,
# empty against not, Latin-1 against UTF-8, and a NUL far into a text.
mkdir text
if [[ ${side} == b ]]; then
    printf 'one\ntwo\nthree' >text/no-final-newline
    printf 'listen 80\nlog info\n' >text/crlf
    printf 'now with content\n' >text/empty
    printf 'caf\303\251\n' >text/encoding
    { seq 1 100; printf '\0'; } >text/nul
else
    printf 'one\ntwo\nthree\n' >text/no-final-newline
    printf 'listen 80\r\nlog info\r\n' >text/crlf
    : >text/empty
    printf 'caf\351\n' >text/encoding
    seq 1 100 >text/nul
fi

# Special files, none of which may be opened or followed: opening a FIFO
# blocks, following link-to-root would walk the whole file system, and
# link-to-shadow points to a secret.
mkdir special
mkfifo special/fifo
ln -s / special/link-to-root
ln -s /etc/shadow special/link-to-shadow
ln -s loop special/loop
if [[ ${side} == b ]]; then
    printf 'file\n' >special/fifo-or-file
    mknod special/device c 1 5
    ln -s /nowhere/else special/broken
    python3 -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' special/socket
    mkdir -m 0777 special/sticky
    mkdir -m 0755 special/setgid
    printf 'x\n' >special/setuid
    chmod 0755 special/setuid
else
    mkfifo special/fifo-or-file
    mknod special/device c 1 3
    ln -s /nowhere special/broken
    mkdir -m 1777 special/sticky
    mkdir -m 2755 special/setgid
    printf 'x\n' >special/setuid
    chmod 4755 special/setuid
fi

# Names that are hard to show: a newline, a tab, a byte that is not UTF-8,
# an escape sequence, a leading - and a leading space. On both sides with a
# different content, so each also gets a diff header.
mkdir names
for name in $'new\nline' $'tab\there' $'latin\xe9' $'esc\e[31mred' -dash ' space'; do
    printf '%s\n' "${side}" >"names/${name}"
done

# Compared with --with-mtime in src/reports.rs: fixed times, one of them
# different.
cd "${top}"
mkdir mtime
printf 'same\n' >mtime/same
printf 'touched\n' >mtime/touched
ln -s same mtime/link
touch -h -d '2020-01-01 00:00:00 UTC' mtime/same mtime/touched mtime/link
if [[ ${side} == b ]]; then
    touch -d '2021-06-15 12:30:00.5 UTC' mtime/touched
fi

# Compared with --max-hash-size 100 in src/reports.rs: files above it differ
# only by their metadata.
mkdir hash
head -c 200 /dev/zero | tr '\0' "${side}" >hash/same-size
head -c 200 /dev/zero | tr '\0' x >hash/mode
printf '%s\n' "${side}" >hash/small
if [[ ${side} == b ]]; then
    head -c 300 /dev/zero | tr '\0' x >hash/other-size
    chmod 0600 hash/mode
else
    head -c 200 /dev/zero | tr '\0' x >hash/other-size
fi

# Compared with --exclude and --sensitive patterns in src/reports.rs:
# everything differs, so only what the patterns leave out or hide is missing.
mkdir -p patterns/one/cache patterns/one/two/cache patterns/secrets/sub
for f in a.tmp keep one/cache/state one/two/cache/state log-2020-old log-2020-new; do
    printf '%s\n' "${side}" >"patterns/${f}"
done
for f in secrets/key secrets/sub/key cert.pem; do
    printf 'SECRET-%s\n' "${side}" >"patterns/${f}"
done
if [[ ${side} == b ]]; then
    chmod 0600 patterns/secrets/sub/key patterns/cert.pem
fi

# The directories above mtime, as the walk starts at /.
touch -d '2020-01-01 00:00:00 UTC' mtime "${top}" /
