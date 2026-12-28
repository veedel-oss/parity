# Comparing a target with a fresh install of its release

Use this to find out what was added or changed on a legacy or manually set up target, for example before describing it as infrastructure as code.

## 1. Set up the base

Install a fresh machine (a VM is enough) with the same release and architecture as the legacy target, for example Debian 12 on amd64. Use the same installation method where you know it (netinst, cloud image, debootstrap), because each brings a slightly different package set. Do not configure anything on it apart from SSH access and sudo for your user.

Install the same version of `parity-collect` on both targets, for example with its Debian package, so that its files compare as identical.

## 2. Compare

Put the base first, so `+` (only on the legacy target) marks what was added and `-` what was removed:

```bash
parity compare targets base-vm legacy-host
```

By default this compares the installed packages and the whole file system, including a diff for every text file below `/etc` whose content differs; `--diff-path /srv/app` adds the configuration of an application elsewhere. It leaves out the [default excludes](../crates/parity-analyze/src/default.rs). Add more excludes for paths that always differ and do not interest you:

```bash
parity compare targets \
  --exclude /etc/hostname --exclude /etc/machine-id --exclude /var/lib/dhcp \
  base-vm legacy-host
```

For scripts, `--format json` prints the same result as JSON. The exit code is 0 if the targets are identical, 1 if they differ and 2 if the comparison could not be completed.

## 3. Read the result

- **Packages**: packages only on the legacy target were installed on top of the base. A different version usually means the legacy target is not up to date, or the base is newer; update both or compare against a base from the same point release.
- **Files only on the legacy target**: added configuration, local scripts, data. A directory that exists on one side only is shown once, with the number of entries below it.
- **Changed files**: type, mode, owner, group, size, link target and content are compared. Text files below `/etc` and the paths of `--diff-path` get a unified diff, also those with secrets, such as `/etc/shadow` or a private key: leave them out with `--exclude` before you share a report. A directory with changes below it is listed as changed, with the number of differences below it. Modification times are not compared unless you add `--with-mtime`.
- **Skipped on purpose**: files above the hash size limit (`--max-hash-size`, default 64M) are compared by metadata only.
- **Changed during the run**: files that changed, vanished or became another type before Parity hashed them, such as databases in use. Only files with the same size on both targets are hashed, so a file with different sizes, such as a log, is not listed here even if it changed. Run the comparison again to see which differences stay.
- Owners and groups are compared as numeric UIDs and GIDs. System users created in a different order get different numbers and show up as differences.

Expected differences between any two installations: SSH host keys, `/etc/shadow`, as each password hash has a salt of its own, `/etc/hostname`, `/etc/hosts`, `/etc/machine-id`, network configuration, `/var/lib/dpkg` and `/var/lib/apt` state files.

## Tested

The e2e tests run this workflow (`tests/e2e/src/fresh.rs`): for each tested Debian release it compares a fresh VM with a second one from the same image in which a configuration file was changed, a mode and an owner were changed and a directory tree was added, and checks that exactly these show up. It also checks that two fresh installs compare as identical (exit code 0).
