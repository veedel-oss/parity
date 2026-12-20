# shellcheck shell=sh
# The CLI's own check of parity-collect on a target, in the target's shell before the binary runs: docs/collect-mode.md, The binary
# run as root. The CLI runs it as sh -c "$script" parity run PATH [ARG...], which checks PATH and runs it with the ARGs, or as
# sh -c "$script" parity check PATH. PATH is absolute. Exits with 127 or 126 if PATH is not found or not executable, as a shell does,
# and 3 if it refuses.

action=$1
binary=$2
shift 2

[ -e "${binary}" ] || exit 127
if [ -d "${binary}" ] || [ ! -x "${binary}" ]; then
    exit 126
fi

refuse() {
    echo "parity: refusing to run ${binary} as root: $1" >&2
    exit 3
}

# sudo or su runs this path later, and a symlink could lead elsewhere by then.
real=$(readlink -f "${binary}") || refuse "cannot find its real path"
[ "${binary}" = "${real}" ] || refuse "its real path is ${real}, use that"

path=${binary}
while :; do
    info=$(stat -c "%u %a" "${path}") || refuse "cannot check ${path}"
    uid=${info% *}
    mode=${info#* }
    # The ls mode ends with + if the path has an ACL, which only ls shows here.
    long=$(ls -ld "${path}") || refuse "cannot check ${path}"
    long=${long%% *}
    if [ "${uid}" != 0 ]; then
        refuse "${path} can be changed by other users: it does not belong to root"
    elif [ $((0${mode} & 02)) != 0 ] && { [ ! -d "${path}" ] || [ $((0${mode} & 01000)) = 0 ]; }; then
        refuse "${path} can be changed by other users: it is writable by others (mode $(printf %04o "0${mode}"))"
    elif [ ! -d "${path}" ] && [ $((0${mode} & 020)) != 0 ]; then
        refuse "${path} can be changed by other users: it is writable by its group (mode $(printf %04o "0${mode}"))"
    fi
    case ${long} in
        *+) refuse "${path} has an ACL, which parity cannot check on the target" ;;
        *) ;;
    esac
    [ "${path}" = / ] && break
    path=${path%/*}
    path=${path:-/}
done

case ${action} in
    run) exec "${binary}" "$@" ;;
    *) exit 0 ;;
esac
