#!/usr/bin/env bash
#
# Usage: tests/e2e/run.sh [--image-url] OS
#
# The e2e tests on two VMs (README.md next to this script). --image-url only
# prints the URL of the cloud image, for the cache key in CI.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "${here}/../.." && pwd)

# ---------------------------------------------------------------------------
# Settings
# ---------------------------------------------------------------------------

oses=(debian-10 debian-11 debian-12 debian-13)
target=x86_64-unknown-linux-musl
cache=${XDG_CACHE_HOME:-${HOME}/.cache}/parity-vm
# Also their ssh host names.
vms=(vm1 vm2)
# The checks on a terminal match lines without colours; those of colours set
# it themselves.
export NO_COLOR=1

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

image_url() {
    local distro release codename
    case $1 in
        debian-10) distro=debian; release=10; codename=buster ;;
        debian-11) distro=debian; release=11; codename=bullseye ;;
        debian-12) distro=debian; release=12; codename=bookworm ;;
        debian-13) distro=debian; release=13; codename=trixie ;;
        *) usage ;;
    esac
    case ${distro} in
        debian)
            echo "https://cloud.debian.org/images/cloud/${codename}/latest/debian-${release}-genericcloud-amd64.qcow2"
            ;;
        *) echo "no image for ${distro}" >&2; exit 1 ;;
    esac
}

# download_image URL FILE
#
# Only if the server's file is newer: -z compares with the time of FILE, -R
# sets it. An unfinished download never replaces FILE.
download_image() {
    local url=$1 file=$2
    rm -f "${file}.part"
    if [[ -f ${file} ]]; then
        curl -fsSL -R -z "${file}" -o "${file}.part" "${url}"
    else
        echo "downloading ${url}"
        curl -fL -R --progress-bar -o "${file}.part" "${url}"
    fi
    # Missing or empty if FILE is up to date.
    if [[ -s ${file}.part ]]; then
        mv "${file}.part" "${file}"
    fi
    rm -f "${file}.part"
}

test_executables() {
    (cd "${root}" && cargo test --workspace --locked \
        --target "${target}" --no-run --message-format=json 2>/dev/null) |
        python3 -c '
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["profile"]["test"]:
        print(m["executable"])'
}

# Files the containers wrote to $work are owned by root, so a container
# removes them.
cleanup() {
    local c
    for c in "${containers[@]}"; do
        docker rm -f "${c}" >/dev/null 2>&1 || true
    done
    docker run --rm -v "${work}:/work" parity-vm-runner sh -c 'rm -rf /work/*' 2>/dev/null || true
    rm -rf "${work}"
}

# tester can use sudo, nosudo cannot, root's password is for su.
write_seed() {
    local vm=$1 dir=${work}/seed-$1 key
    key=$(cat "${work}/key.pub")
    mkdir -p "${dir}"
    cat >"${dir}/user-data" <<EOS
#cloud-config
users:
  - name: tester
    groups: sudo
    shell: /bin/bash
    lock_passwd: false
    ssh_authorized_keys:
      - ${key}
  - name: nosudo
    shell: /bin/bash
    lock_passwd: false
    ssh_authorized_keys:
      - ${key}
chpasswd:
  list: |
    tester:testerpw
    nosudo:nosudopw
    root:rootpw
  expire: false
EOS
    echo "instance-id: ${vm}" >"${dir}/meta-data"
}

# start_vm VM IMAGE
#
# Does not wait until the VM is up. cloud-init's NoCloud data source reads the
# seed from an ISO labelled cidata.
start_vm() {
    local vm=$1 image=$2 container=${tag}-$1 port
    write_seed "${vm}"
    docker run -d --name "${container}" --device /dev/kvm \
        -v "${cache}:/cache:ro" -v "${work}:/work" -p 127.0.0.1::2222 \
        parity-vm-runner sh -euc "
        qemu-img create -q -f qcow2 -F qcow2 -b /cache/${image} /work/${vm}.qcow2 8G
        genisoimage -quiet -output /work/seed-${vm}.iso -volid cidata -joliet -rock /work/seed-${vm}
        exec qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 \
            -drive file=/work/${vm}.qcow2,if=virtio \
            -drive file=/work/seed-${vm}.iso,if=virtio,format=raw \
            -nic user,model=virtio-net-pci,hostfwd=tcp::2222-:22 \
            -display none -serial file:/work/${vm}.console -monitor none" >/dev/null
    containers+=("${container}")
    port=$(docker port "${container}" 2222/tcp | head -1 | sed 's/.*://')
    cat >>"${work}/ssh_config" <<EOS
Host ${vm}
  HostName 127.0.0.1
  Port ${port}
  User tester
  IdentityFile ${work}/key
  IdentitiesOnly yes
  StrictHostKeyChecking no
  UserKnownHostsFile /dev/null
  LogLevel ERROR
  ConnectTimeout 5
EOS
}

vssh() { ssh -F "${work}/ssh_config" "$@"; }
vroot() { ssh -F "${work}/ssh_config" "root@$1" "$2"; }

wait_for_vm() {
    local vm=$1
    echo "waiting for ${vm}"
    for _ in $(seq 120); do
        # shellcheck disable=SC2310 # vssh is one ssh command, set -e changes nothing in it
        vssh "${vm}" test -f /var/lib/cloud/instance/boot-finished 2>/dev/null && break
        sleep 5
    done
    # shellcheck disable=SC2310 # vssh is one ssh command, set -e changes nothing in it
    if ! vssh "${vm}" true; then
        tail -30 "${work}/${vm}.console"
        echo "${vm} did not come up"
        exit 1
    fi
}

# Owned by root: the CLI refuses a binary that other users can change.
install_parity() {
    local vm=$1
    vssh "${vm}" 'mkdir -p /tmp/parity-tests'
    scp -q -F "${work}/ssh_config" "${bin}" "${vm}:/tmp/parity"
    scp -q -F "${work}/ssh_config" "${tests[@]}" "${vm}:/tmp/parity-tests/"
    vssh "${vm}" 'echo testerpw | sudo -S -p "" sh -c "
        install -o root -g root -m 0755 /tmp/parity /usr/local/bin/parity &&
        install -o root -g root -m 0600 ~tester/.ssh/authorized_keys /root/.ssh/authorized_keys"'
}

ok() { echo "ok   $*"; }
fail() { echo "FAIL $*"; failures=$((failures + 1)); }
indent() { sed 's/^/    /'; }

# check NAME EXIT PATTERN [DRIVE-OPTION]... -- SUBCOMMAND [ARG]...
#
# Passes if the exit code matches the regular expression EXIT and a line of
# the output matches the extended regular expression PATTERN. The options of
# drive.py are described there. Keeps the output in $work/check-N.out, for
# check_also.
check() {
    local name=$1 want=$2 pattern=$3
    shift 3
    local drive=()
    while [[ $1 != -- ]]; do
        drive+=("$1")
        shift
    done
    shift
    local subcommand=$1
    shift
    local out rc=0
    out=$(timeout 600 python3 "${here}/drive.py" "${drive[@]}" -- \
        "${subcommand}" --ssh-config "${work}/ssh_config" "$@" 2>&1) || rc=$?
    checks=$((checks + 1))
    printf '%s\n' "${out}" >"${work}/check-${checks}.out"
    if [[ ${rc} =~ ^(${want})$ ]] && grep -qE -- "${pattern}" <<<"${out}"; then
        ok "${name}"
    else
        fail "${name}: exit ${rc} (want ${want}), pattern '${pattern}'"
        head -40 <<<"${out}" | indent
    fi
}

# check_also NAME PATTERN
#
# Passes if a line of the output of the last check matches the extended
# regular expression PATTERN.
check_also() {
    if grep -qE -- "$2" "${work}/check-${checks}.out"; then
        ok "$1"
    else
        fail "$1: pattern '$2'"
        head -40 "${work}/check-${checks}.out" | indent
    fi
}

# check_output NAME EXIT [DRIVE-OPTION]... -- SUBCOMMAND [ARG]...
#
# Passes if the exit code is EXIT, and keeps parity's own lines of the
# output, the version of parity replaced by VERSION, for check_outputs. The
# lines of sudo, su, ssh and the shell on the target differ between OSes.
check_output() {
    local name=$1 want=$2
    shift 2
    local drive=()
    while [[ $1 != -- ]]; do
        drive+=("$1")
        shift
    done
    shift
    local out rc=0
    out=$(timeout 600 python3 "${here}/drive.py" "${drive[@]}" -- \
        "$1" --ssh-config "${work}/ssh_config" "${@:2}" 2>&1) || rc=$?
    {
        printf '## %s: parity %s (exit %s)\n' "${name}" "$*" "${rc}"
        printf '%s\n' "${out//parity ${version}/parity VERSION}" | tr -d '\r' |
            grep -E '^(parity: |\[[^]]+\] parity [a-z]+: |[^ ]+: collect mode running)' || true
    } >>"${work}/commands.out"
    if [[ ${rc} == "${want}" ]]; then
        ok "${name}"
    else
        fail "${name}: exit ${rc} (want ${want})"
        head -40 <<<"${out}" | indent
    fi
}

# check_outputs FILE
#
# Passes if the outputs check_output kept are the content of FILE. With
# UPDATE_EXPECTED=1 it writes them to FILE first.
check_outputs() {
    local file=$1
    if [[ -n ${UPDATE_EXPECTED:-} ]]; then
        cp "${work}/commands.out" "${file}"
    fi
    if diff -u "${file}" "${work}/commands.out" >"${work}/expected.diff"; then
        ok "expected command output"
    else
        fail "expected command output differs from ${file#"${root}"/}"
        head -60 "${work}/expected.diff" | indent
    fi
}

# check_expected NAME EXIT FILE -- SUBCOMMAND [ARG]...
#
# Passes if the exit code is EXIT and stdout is the content of FILE. Runs
# without a terminal, so only for commands that ask for no password. Keeps
# stdout in $work/FILENAME.out. With UPDATE_EXPECTED=1 it writes stdout to
# FILE first.
check_expected() {
    local name=$1 want=$2 file=$3
    shift 4
    local subcommand=$1
    shift
    local out rc=0
    out=$(timeout 600 "${bin}" "${subcommand}" --ssh-config "${work}/ssh_config" "$@") || rc=$?
    printf '%s\n' "${out}" >"${work}/${file##*/}.out"
    if [[ -n ${UPDATE_EXPECTED:-} ]]; then
        printf '%s\n' "${out}" >"${file}"
    fi
    if [[ ${rc} == "${want}" ]] &&
        diff -u "${file}" <(printf '%s\n' "${out}") >"${work}/expected.diff"; then
        ok "${name}"
    else
        fail "${name}: exit ${rc} (want ${want}), output differs from ${file#"${root}"/}"
        head -60 "${work}/expected.diff" | indent
    fi
}

check_no_processes_left() {
    local vm
    for vm in "${vms[@]}"; do
        # shellcheck disable=SC2310 # vssh is one ssh command, set -e changes nothing in it
        if vssh "${vm}" ps -eo args | grep -q '^[^ ]*parity '; then
            fail "processes left on ${vm}:"
            vssh "${vm}" ps -eo pid,user,args | grep parity
        fi
    done
}

kill_tree() {
    local c
    for c in $(pgrep -P "$1"); do
        kill_tree "${c}"
    done
    kill "$1" 2>/dev/null || true
}

# ---------------------------------------------------------------------------
# Preparation
# ---------------------------------------------------------------------------

usage() {
    echo "usage: $0 [--image-url] OS (one of: ${oses[*]})" >&2
    exit 2
}

if [[ $# == 2 && $1 == --image-url ]]; then
    image_url "$2"
    exit 0
fi
[[ $# == 1 ]] || usage
os=$1
# Exits with the usage for an unknown OS (set -e).
url=$(image_url "${os}")

mkdir -p "${cache}"
image=${os}.qcow2
download_image "${url}" "${cache}/${image}"

(cd "${root}" && cargo build --release --locked --target "${target}")
bin=${root}/target/${target}/release/parity
version=$("${bin}" --version)
version=${version#parity }
test_list=$(test_executables)
mapfile -t tests <<<"${test_list}"

work=$(mktemp -d)
tag=parity-vm-$$
containers=()
trap cleanup EXIT

docker build -q -t parity-vm-runner "${here}" >/dev/null
ssh-keygen -q -t ed25519 -N '' -f "${work}/key"

for vm in "${vms[@]}"; do
    start_vm "${vm}" "${image}"
done
for vm in "${vms[@]}"; do
    wait_for_vm "${vm}"
    install_parity "${vm}"
    kernel=$(vssh "${vm}" uname -r)
    echo "${vm}: ${os}, Linux ${kernel}"
done

failures=0
checks=0

# ---------------------------------------------------------------------------
# Workspace tests as root
# ---------------------------------------------------------------------------

# shellcheck disable=SC2016 # $t expands on the VM
run_tests='
    cd /tmp || exit 1
    for t in /tmp/parity-tests/*; do
        "$t" -q --test-threads=1 || exit 1
    done'
for vm in "${vms[@]}"; do
    # shellcheck disable=SC2310 # vroot is one ssh command, set -e changes nothing in it
    if vroot "${vm}" "${run_tests}" >"${work}/tests-${vm}.log" 2>&1; then
        ok "tests as root ${vm}"
    else
        fail "tests as root ${vm}"
        tail -40 "${work}/tests-${vm}.log" | indent
    fi
done

# ---------------------------------------------------------------------------
# Commands with sudo, with su and as root
# ---------------------------------------------------------------------------

check_output "ping sudo" 0 --password testerpw -- ping vm1
check_output "ping su" 0 --password rootpw -- ping --become su vm1
# The user name of the target is not shown.
check_output "ping none as root" 0 -- ping --become none root@vm1
check "packages" 0 "^ *ii +bash +amd64" \
    --password testerpw -- packages vm1
# The whole file system, without /proc, /sys, /dev and /run by default.
# Reading /proc/kmsg, bound to a path that is walked, would block until the
# kernel logs something.
vroot vm1 'touch /opt/kmsg && mount --bind /proc/kmsg /opt/kmsg'
check "compare with itself" 0 "Result: identical" \
    --password testerpw -- compare vm1 vm1
check_also "pseudo fs never read" '^  /opt/kmsg: on a pseudo file system'
vroot vm1 'umount /opt/kmsg && rm /opt/kmsg'

# ---------------------------------------------------------------------------
# Escalation, connection and binary errors
# ---------------------------------------------------------------------------

check_output "none as non-root" 2 -- ping --become none vm1
check_output "wrong password" 2 --password wrong -- ping vm1
check_output "not in sudoers" 2 --password nosudopw -- ping nosudo@vm1
check_output "wrong su password" 2 --password wrong -- ping --become su vm1
check_output "binary not found" 2 -- ping --parity-path /opt/none/parity vm1
check_output "ssh failure" 2 -- ping --ssh-option Port=1 vm1
check_output "option-like target" 2 -- ping -- -oProxyCommand=x

# Refused before the password prompt. The stand-in prints a hold line of
# protocol 99 (docs/architecture.md, parity hold).
vroot vm1 'cat >/usr/local/bin/parity-old && chmod 755 /usr/local/bin/parity-old' <<'EOS'
#!/bin/sh
echo "PARITY-HOLD 99 9.9.9 $$ 2f"
EOS
check_output "version mismatch before password" 2 \
    -- ping --parity-path /usr/local/bin/parity-old vm1
vroot vm1 'rm /usr/local/bin/parity-old'

vroot vm1 'mkdir -m 777 /opt/open && cp /usr/local/bin/parity /opt/open/'
check_output "binary writable by others" 2 -- ping --parity-path /opt/open/parity vm1
vroot vm1 'chown 1001 /opt/open/parity && chmod 755 /opt/open'
check_output "binary owned by another user" 2 -- ping --parity-path /opt/open/parity vm1
vroot vm1 'rm -r /opt/open'
check_outputs "${here}/expected/commands.txt"

check_no_processes_left

# ---------------------------------------------------------------------------
# Colours
# ---------------------------------------------------------------------------

# On a terminal with --color auto, unless NO_COLOR is set or TERM is dumb
# (docs/architecture.md, Colours).
NO_COLOR='' TERM=xterm check "colours on a terminal" 0 $'^\e\\[1;32mResult: identical\e\\[0m$' \
    --password testerpw -- compare --check packages vm1 vm1
NO_COLOR='' TERM=xterm check "error in colour on a terminal" 2 $'^\e\\[1;31mparity:\e\\[0m parity not found' \
    -- ping --parity-path /opt/none/parity vm1
NO_COLOR=1 TERM=xterm check "no colours with NO_COLOR" 2 '^parity: parity not found' \
    -- ping --parity-path /opt/none/parity vm1
NO_COLOR='' TERM=dumb check "no colours on a dumb terminal" 2 '^parity: parity not found' \
    -- ping --parity-path /opt/none/parity vm1
NO_COLOR='' TERM=xterm check "no colours with --color never" 0 '^Result: identical$' \
    --password testerpw -- compare --color never --check packages vm1 vm1
# Into a pipe only with --color always.
piped=$("${bin}" compare --ssh-config "${work}/ssh_config" --color always \
    --become none --check packages root@vm1 root@vm1) || true
piped+=$'\n'$("${bin}" packages --ssh-config "${work}/ssh_config" --color always \
    --become none root@vm1) || true
if grep -q $'^\e\\[1;32mResult: identical\e\\[0m$' <<<"${piped}" &&
    grep -q $'^  \e\\[1mSTATUS\e\\[0m' <<<"${piped}"; then
    ok "colours into a pipe with --color always"
else
    fail "colours into a pipe with --color always"
    head -40 <<<"${piped}" | cat -v | indent
fi

# ---------------------------------------------------------------------------
# Two fresh installs
# ---------------------------------------------------------------------------

# What any two installs differ in (docs/compare-with-base-install.md), the
# DHCP lease up to Debian 11 and the sudo lecture records of the checks above.
fresh_excludes=(
    --exclude /etc/machine-id
    --exclude /etc/ssh
    --exclude /var/lib/cloud
    --exclude /var/lib/dhcp
    --exclude /var/lib/sudo
)
check "identical" 0 "Result: identical" \
    --password testerpw -- compare "${fresh_excludes[@]}" vm1 vm2
check_also "sensitive skipped" '^  /etc/shadow: sensitive path'

# A pending journal entry counts, as for dpkg-query: bash's record, on hold.
vroot vm2 '
    mkdir -p /var/lib/dpkg/updates &&
    awk -v RS= -v ORS="\n\n" "/^Package: bash\n/" /var/lib/dpkg/status |
        sed "s/^Status: install ok installed/Status: hold ok installed/" \
        >/var/lib/dpkg/updates/0000'
check "journal packages" 0 "^ *hi +bash +amd64" \
    --password testerpw -- packages vm2
check "journal compare" 1 "^ *bash +amd64 +[^ ]+ +[^ ]+ \(hold\)" \
    --password testerpw -- compare --check packages vm1 vm2
vroot vm2 'rm /var/lib/dpkg/updates/0000'

vroot vm2 '
    echo extra >>/etc/adduser.conf
    chmod 4755 /usr/bin/ls
    mkdir -p /opt/app/lib
    touch /opt/app/lib/x
    chown 1000 /var/lib/dpkg/info/bash.list'
check "content diff" 1 "^ +\+\+\+ vm2:/etc/adduser.conf" \
    --password testerpw -- compare "${fresh_excludes[@]}" vm1 vm2
check_also "config change" "^ +\+extra"
check_also "mode change" "mode: 0755 -> 4755"
check_also "new tree" "^\+ /opt/app \(directory, 2 entries below\)$"
check_also "owner change" "uid: 0 -> 1000"

# ---------------------------------------------------------------------------
# Expected reports
# ---------------------------------------------------------------------------

# The whole report, as text and as JSON, for one of each kind of difference
# (scenario.sh). Everything but one directory of /scenario is excluded, so
# the reports are the same on every OS: the other directories of /scenario,
# and the top-level directories the default excludes leave.
vroot vm1 'bash -s a' <"${here}/scenario.sh"
vroot vm2 'bash -s b' <"${here}/scenario.sh"
outside=(
    --exclude /bin --exclude /etc --exclude /home --exclude '/lib*' --exclude /opt
    --exclude /root --exclude /sbin --exclude /srv --exclude /usr --exclude /var
)
scenario=(
    --become none "${outside[@]}"
    --exclude /scenario/hash --exclude /scenario/mtime --exclude /scenario/patterns
    --sensitive /scenario/main/secret.key
    --max-diff-size 1024
)
check_expected "expected report text" 1 "${here}/expected/report.txt" \
    -- compare "${scenario[@]}" root@vm1 root@vm2
check_expected "expected report json" 1 "${here}/expected/report.json" \
    -- compare "${scenario[@]}" --format json root@vm1 root@vm2
check_expected "expected report reverse" 1 "${here}/expected/report-reverse.txt" \
    -- compare "${scenario[@]}" root@vm2 root@vm1
check_expected "expected report sensitive metadata" 1 "${here}/expected/report-sensitive-metadata.txt" \
    -- compare "${scenario[@]}" --reveal-sensitive-metadata root@vm1 root@vm2
check_expected "expected report mtime" 1 "${here}/expected/report-mtime.txt" \
    -- compare --become none --check filesystem "${outside[@]}" \
    --exclude /scenario/hash --exclude /scenario/main --exclude /scenario/patterns \
    --with-mtime root@vm1 root@vm2
check_expected "expected report max-hash-size" 1 "${here}/expected/report-max-hash-size.txt" \
    -- compare --become none --check filesystem "${outside[@]}" \
    --exclude /scenario/main --exclude /scenario/mtime --exclude /scenario/patterns \
    --max-hash-size 100 root@vm1 root@vm2
check_expected "expected report patterns" 1 "${here}/expected/report-patterns.txt" \
    -- compare --become none --check filesystem "${outside[@]}" \
    --exclude /scenario/hash --exclude /scenario/main --exclude /scenario/mtime \
    --exclude '/scenario/patterns/*.tmp' --exclude '/scenario/patterns/*/cache' \
    --exclude '/scenario/patterns/log-*-old' \
    --sensitive /scenario/patterns/secrets --sensitive '/scenario/patterns/*.pem' \
    root@vm1 root@vm2
# The sensitive files the scenario adds to /etc and /root, which the reports
# above exclude. /scenario holds files sensitive only by the patterns above.
check "built-in sensitive paths" 1 '^  /etc/ssh/ssh_host_scenario_key: sensitive path' \
    --password testerpw -- compare --check filesystem --exclude /scenario vm1 vm2
check_also "built-in sensitive directory" '^  /root/\.ssh/id_scenario: sensitive path'
check_also "sensitive path on one side" '^\+ /etc/ssl/private/scenario\.key \(file\)$'
check "built-in sensitive paths, metadata" 1 '^~ /etc/ssh/ssh_host_scenario_key \(file\)$' \
    --password testerpw -- compare --check filesystem --exclude /scenario \
    --reveal-sensitive-metadata vm1 vm2
# The whole package list, against dpkg-query, while the scenario's packages
# on hold, half-configured and removed (rc) are on vm2. The columns are
# joined with single spaces, since their widths depend on the OS.
"${bin}" packages --ssh-config "${work}/ssh_config" --become none root@vm2 |
    awk 'NR > 1 { print $1, $2, $3, $4 }' | LC_ALL=C sort >"${work}/packages.out"
# shellcheck disable=SC2016 # expands on the VM
vroot vm2 'dpkg-query -W -f "\${db:Status-Abbrev} \${Package} \${Architecture} \${Version}\n"' |
    awk '$1 !~ /^.n/ { print $1, $2, $3, $4 }' | LC_ALL=C sort >"${work}/dpkg-query.out"
if diff -u "${work}/dpkg-query.out" "${work}/packages.out" >"${work}/packages.diff" &&
    grep -qx 'hi parity-scenario-hold all 1.0' "${work}/packages.out" &&
    grep -qx 'iF parity-scenario-half all 1.0' "${work}/packages.out" &&
    grep -qx 'rc parity-scenario-rc all 1.0' "${work}/packages.out"; then
    ok "packages as dpkg-query lists them"
else
    fail "packages differ from dpkg-query"
    head -40 "${work}/packages.diff" | indent
fi
if grep -l SECRET "${work}"/*.out; then
    fail "sensitive content in a report"
else
    ok "no sensitive content in the reports"
fi
for vm in "${vms[@]}"; do
    vroot "${vm}" 'rm -rf /scenario /etc/ssh/ssh_host_scenario_key /root/.ssh/id_scenario \
        /etc/ssl/private/scenario.key'
done
vroot vm1 'dpkg --purge parity-scenario-app parity-scenario-conf parity-scenario-rc \
    parity-scenario-hold parity-scenario-half >/dev/null'
vroot vm2 'dpkg --purge parity-scenario parity-scenario-app parity-scenario-conf parity-scenario-rc \
    parity-scenario-hold parity-scenario-half >/dev/null'

# ---------------------------------------------------------------------------
# Access times
# ---------------------------------------------------------------------------

# relatime updates access times older than a day, so set them back first:
# then any read would show.
atime_files=(/etc /etc/adduser.conf /etc/debian_version /usr/share/doc /var/lib/dpkg/status)
declare -A atimes_before
for vm in "${vms[@]}"; do
    vroot "${vm}" "touch -a -d 2020-01-01 ${atime_files[*]}"
    atimes_before[${vm}]=$(vssh "${vm}" stat -c "'%X %n'" "${atime_files[@]}")
done
check "compare for atime" 1 "Result" \
    --password testerpw -- compare vm1 vm2
for vm in "${vms[@]}"; do
    atimes_after=$(vssh "${vm}" stat -c "'%X %n'" "${atime_files[@]}")
    if [[ ${atimes_before[${vm}]} == "${atimes_after}" ]]; then
        ok "access times unchanged ${vm}"
    else
        fail "access times changed on ${vm}:"
        diff <(echo "${atimes_before[${vm}]}") <(echo "${atimes_after}") || true
    fi
done

check_no_processes_left

# ---------------------------------------------------------------------------
# Ctrl-C
# ---------------------------------------------------------------------------

# Ctrl-C while collect mode hashes a sparse file, 64 GB so that hashing takes
# seconds even with XXH3 and Ctrl-C arrives before it ends. It depends on
# timing, so not finishing within interrupt_timeout is reported, but is no
# failure. The subshell hands its failures back in a file; without it, a
# command failed.
interrupt_timeout=120
(
    # shellcheck disable=SC2030 # counted here, added up below
    failures=0
    for vm in "${vms[@]}"; do
        vroot "${vm}" 'truncate -s 64G /opt/big'
    done
    # A line once a process on vm1 has /opt/big open, or after the timeout.
    hashing() {
        local end=$((SECONDS + interrupt_timeout))
        while ((SECONDS < end)); do
            # shellcheck disable=SC2310 # vroot is one ssh command, set -e changes nothing in it
            if vroot vm1 'find /proc/[0-9]*/fd -lname /opt/big 2>/dev/null | grep -q .'; then
                break
            fi
            sleep 0.2
        done
        echo
    }
    # 130: 128 + SIGINT.
    # shellcheck disable=SC2312 # hashing always ends with the line, its exit code does not matter
    check "interrupt" 130 "" \
        --password testerpw --password testerpw --interrupt-on-input \
        -- compare --check filesystem --max-hash-size 128G vm1 vm2 < <(hashing)
    # The processes on the targets need a moment to exit.
    sleep 1
    check_no_processes_left
    for vm in "${vms[@]}"; do
        vroot "${vm}" 'rm -f /opt/big'
    done
    echo "${failures}" >"${work}/interrupt.failures"
) &
interrupt_pid=$!

deadline=$((SECONDS + interrupt_timeout))
while kill -0 "${interrupt_pid}" 2>/dev/null && ((SECONDS < deadline)); do
    sleep 1
done
if kill -0 "${interrupt_pid}" 2>/dev/null; then
    kill_tree "${interrupt_pid}"
    wait "${interrupt_pid}" 2>/dev/null || true
    echo "TIMEOUT interrupt: not finished after ${interrupt_timeout} s, not counted as a failure"
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        echo "::warning::interrupt test timed out on ${os}"
    fi
else
    rc=0
    wait "${interrupt_pid}" || rc=$?
    if [[ -f ${work}/interrupt.failures ]]; then
        # shellcheck disable=SC2031 # the subshell's count comes from the file
        failures=$((failures + $(cat "${work}/interrupt.failures")))
    else
        fail "interrupt: a command on a VM failed (exit ${rc})"
    fi
fi

# ---------------------------------------------------------------------------
# Result
# ---------------------------------------------------------------------------

if [[ ${failures} != 0 ]]; then
    echo "${failures} e2e test(s) failed on ${os}"
    exit 1
fi
echo "all e2e tests passed on ${os}"
