#!/usr/bin/env bash
#
# packaging/deb/copyright.sh PACKAGE OUT
#
# Writes the copyright file of the Debian package PACKAGE, parity or parity-collect, to OUT: the license notices of everything linked
# into its binary, also released as LICENSES. Needs cargo and cargo-about (CARGO_ABOUT, or else from the PATH), and fails unless the
# file lists exactly the crates of cargo tree: docs/maintaining.md, License notices.

set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "usage: $0 PACKAGE OUT" >&2
    exit 2
fi
package=$1
out=$2
case ${package} in
    parity | parity-collect) ;;
    *)
        echo "$0: ${package} is neither parity nor parity-collect" >&2
        exit 2
        ;;
esac
root=$(cd "$(dirname "$0")/../.." && pwd)
about=${CARGO_ABOUT:-cargo-about}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# What Cargo links into the binary, without Parity's own crates, which have a path: "<name> <version>".
cargo tree --locked --manifest-path "${root}/Cargo.toml" -p "${package}" --target x86_64-unknown-linux-musl -e normal,no-proc-macro \
    --prefix none --format '{p}' | awk '!/ \(\// { print $1, substr($2, 2) }' | sort -u >"${work}/linked"

# Offline, cargo-about reads only the files of the crates, never their repositories. The threshold is that of deny.toml.
cargo fetch --locked --manifest-path "${root}/Cargo.toml"
"${about}" generate --offline --locked --fail --threshold 0.93 -c "${root}/packaging/deb/about.toml" \
    -m "${root}/crates/${package}/Cargo.toml" -o "${work}/rendered" "${root}/packaging/deb/copyright.hbs"

# cargo-about's graph also holds the proc macros and what only they use: only the linked crates get a paragraph. The crates under
# Apache-2.0 here go to the file apache, with their folder.
: >"${work}/apache"
awk -v package="${package}" -v root="${root}" -v linked="${work}/linked" -v apache="${work}/apache" '
    function fail(message) {
        print "packaging/deb/copyright.sh: " message >"/dev/stderr"
        failed = 1
        exit 1
    }
    # A line of a license text as a continuation line of a field.
    function continuation(line) {
        sub(/\r$/, "", line)
        return line ~ /^[ \t]*$/ ? " ." : " " line
    }
    function file(path,   line, read) {
        while ((read = (getline line <path)) > 0) {
            print continuation(line)
        }
        if (read < 0) {
            fail("cannot read " path)
        }
        close(path)
    }
    function paragraph(   t, i, first, last, line, n, holders, seen, ids, named) {
        if (ntexts == 0) {
            fail("cargo-about found no license text for " name " " version)
        }
        n = 0
        for (t = 1; t <= ntexts; t++) {
            if (kind[t] != "own") {
                fail(name " " version " has no license file of its own for " id[t])
            }
            for (i = 1; i <= lines[t]; i++) {
                line = text[t, i]
                sub(/\r$/, "", line)
                # Not the placeholder in the appendix of Apache-2.0.
                if (line ~ /^[ \t]*Copyright[ \t]/ && line !~ /\[yyyy\]/) {
                    sub(/^[ \t]*Copyright[ \t]+/, "", line)
                    sub(/^(\([cC]\)|©)[ \t]*/, "", line)
                    sub(/[ \t]+$/, "", line)
                    if (!(line in seen)) {
                        seen[line] = 1
                        holders[++n] = line
                    }
                }
            }
            if (!(id[t] in named)) {
                named[id[t]] = 1
                ids = ids (ids == "" ? "" : " and ") id[t]
            }
        }
        if ("Apache-2.0" in named) {
            print name " " version "\t" dir >apache
        }
        # Without a copyright line in its license files, the authors from Cargo.toml.
        if (n == 0) {
            for (i = 1; i <= nauthors; i++) {
                holders[++n] = authors[i]
            }
        }
        if (n == 0) {
            holders[++n] = "The authors of " name
        }
        print "Files: vendor/" name "/*"
        print "Copyright: " holders[1]
        for (i = 2; i <= n; i++) {
            print " " holders[i]
        }
        print "Comment: " name " " version ", licensed under " declared "."
        print "License: " ids
        for (t = 1; t <= ntexts; t++) {
            if (t > 1) {
                print " ."
            }
            first = 1
            last = lines[t]
            while (first <= last && text[t, first] ~ /^[ \t\r]*$/) {
                first++
            }
            while (last >= first && text[t, last] ~ /^[ \t\r]*$/) {
                last--
            }
            for (i = first; i <= last; i++) {
                print continuation(text[t, i])
            }
        }
        print ""
    }
    BEGIN {
        while ((getline line <linked) > 0) {
            wanted[line] = 1
        }
        close(linked)
    }
    intext && $0 == "@@end" {
        intext = 0
        next
    }
    intext {
        text[ntexts, ++lines[ntexts]] = $0
        next
    }
    /^@@crate / {
        name = $2
        version = $3
        declared = $0
        sub(/^@@crate [^ ]+ [^ ]+ /, "", declared)
        dir = ""
        nauthors = 0
        ntexts = 0
        next
    }
    /^@@manifest / {
        dir = substr($0, 12)
        sub(/\/Cargo\.toml$/, "", dir)
        next
    }
    /^@@author / {
        authors[++nauthors] = substr($0, 10)
        gsub(/ *<[^>]*>/, "", authors[nauthors])
        next
    }
    /^@@text / {
        ntexts++
        id[ntexts] = $2
        kind[ntexts] = $3
        lines[ntexts] = 0
        intext = 1
        next
    }
    /^@@done$/ {
        if ((name " " version) in wanted) {
            paragraph()
        }
        next
    }
    /^@@file / {
        file(root "/" $2)
        next
    }
    /^@@/ {
        fail("unknown line from the template: " $0)
    }
    {
        gsub(/@PACKAGE@/, package)
        print
    }
    END {
        if (failed) {
            exit 1
        }
        if (intext) {
            fail("the template ends within the license text of " name " " version ", without @@end")
        }
    }
' "${work}/rendered" >"${work}/copyright"

# Apache-2.0 asks to pass on the content of a NOTICE file (4(d)), which cargo-about leaves out.
while IFS=$'\t' read -r crate dir; do
    if [[ ! -d ${dir} ]]; then
        echo "$0: no source directory of ${crate} from cargo-about: ${dir}" >&2
        exit 1
    fi
    notices=$(find "${dir}" -mindepth 1 -maxdepth 1 -iname 'notice*' -printf ' %f')
    if [[ -n "${notices}" ]]; then
        echo "$0: ${crate} is under Apache-2.0 here and has a NOTICE file, whose content cargo-about leaves out:${notices}" >&2
        exit 1
    fi
done <"${work}/apache"

if grep -n '&quot;\|&lt;\|&gt;\|&amp;\|&#x' "${work}/copyright" >&2; then
    echo "$0: these lines have HTML entities: packaging/deb/copyright.hbs must put in values with {{{ }}}" >&2
    exit 1
fi
# The crate paragraphs once more, checked on their own against cargo tree.
linked=$(awk '{ print $1 }' "${work}/linked" | sort)
listed=$(sed -n 's|^Files: vendor/\([^/]*\)/\*$|\1|p' "${work}/copyright" | sort)
if [[ "${listed}" != "${linked}" ]]; then
    echo "$0: the copyright file of ${package} does not list the crates linked into it (< linked, > listed)" >&2
    diff <(echo "${linked}") <(echo "${listed}") >&2 || true
    exit 1
fi
cp "${work}/copyright" "${out}"
