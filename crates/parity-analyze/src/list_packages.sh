# shellcheck shell=sh
# Lists the packages of a target: docs/architecture.md, Packages. The CLI runs it as sh -c "$script" parity NONCE, in the SSH user's shell.

mark="PARITY-PACKAGES $1"
# Shell startup files can print text without a line break at its end.
printf '\n%s\n' "${mark}"
if [ ! -x /usr/bin/dpkg-query ]; then
    echo "${mark} none"
    exit 0
fi
# shellcheck disable=SC2016 # dpkg-query expands the fields
/usr/bin/env -i LC_ALL=C /usr/bin/dpkg-query -W -f '${Package}\t${Architecture}\t${Version}\t${Status}\n'
result=$?
# Other distributions have the tools of dpkg too, as a package.
[ -e /etc/debian_version ] || result="${result} foreign"
echo "${mark} ${result}"
