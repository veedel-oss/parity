#!/usr/bin/env bash
# Runs the e2e tests for the OSes given, or for all of images.txt: one OS with its output here, several at the same time, each with two
# VMs of its own and its output in target/e2e/<OS>.log. FILTER, if set, is the filter of the tests. `make e2e` builds what the runs share
# first and names it in PARITY_E2E_* (README.md, How they run).
set -euo pipefail

cd "$(dirname "$0")/../.."
if (($# > 0)); then
    oses=("$@")
else
    names=$(awk '!/^#/ { print $1 }' tests/e2e/images.txt)
    mapfile -t oses <<<"${names}"
fi
filter=()
if [[ -n "${FILTER-}" ]]; then
    filter=(-- "${FILTER}")
fi
if ((${#oses[@]} == 1)); then
    PARITY_E2E_OS="${oses[0]}" exec cargo test --locked --manifest-path tests/e2e/Cargo.toml "${filter[@]}"
fi
logs=target/e2e
mkdir -p "${logs}"

# Each run in a process group of its own, which Ctrl-C reaches through the trap: the tests remove their containers on SIGINT.
set -m
declare -A os_of start_of
for os in "${oses[@]}"; do
    PARITY_E2E_OS="${os}" cargo test --locked --manifest-path tests/e2e/Cargo.toml "${filter[@]}" </dev/null >"${logs}/${os}.log" 2>&1 &
    os_of[$!]="${os}"
    start_of[$!]="${SECONDS}"
done
echo "e2e tests running for ${oses[*]}, output in ${logs}/<OS>.log"

interrupted=
interrupt() {
    interrupted=yes
    local pid
    for pid in "${!os_of[@]}"; do
        kill -INT -- "-${pid}" 2>/dev/null || true
    done
}
trap interrupt INT TERM

failed=()
while ((${#os_of[@]} > 0)); do
    pid=
    status=0
    wait -n -p pid "${!os_of[@]}" || status=$?
    # A trapped signal ends the wait without a run that ended, and unsets pid.
    [[ -n "${pid-}" ]] || continue
    os="${os_of[${pid}]}"
    seconds=$((SECONDS - start_of[${pid}]))
    unset "os_of[${pid}]"
    if ((status == 0)); then
        echo "${os}: passed in ${seconds} s"
    else
        echo "${os}: failed after ${seconds} s"
        failed+=("${os}")
    fi
done

if [[ -n "${interrupted}" ]]; then
    echo "interrupted" >&2
    exit 130
fi
for os in "${failed[@]}"; do
    printf '\n==> %s/%s.log <==\n' "${logs}" "${os}"
    tail -n 40 "${logs}/${os}.log"
done
((${#failed[@]} == 0)) || {
    echo "error: the e2e tests failed for ${failed[*]}" >&2
    exit 1
}
