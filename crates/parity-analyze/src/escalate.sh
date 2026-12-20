# shellcheck shell=sh
# Runs a command as root, in the SSH user's shell. The CLI runs it as sh -c "$script" parity sudo WORD..., or as
# sh -c "$script" parity su COMMAND. Without a terminal, nothing would hide a password while it is typed, so nothing may ask for one:
# sudo runs with -n, as with visiblepw in sudoers(5) it would ask all the same, and su, which always asks, does not start.
# Exits with 4 if the missing terminal can be the reason why it failed, otherwise as sudo or su does.

become=$1
shift

if [ "${become}" = su ]; then
    [ -t 0 ] || exit 4
    exec su -c "$1" root
fi

[ -t 0 ] && exec sudo -- "$@"
sudo -n -- "$@"
result=$?
[ "${result}" -ne 1 ] || exit 4
exit "${result}"
