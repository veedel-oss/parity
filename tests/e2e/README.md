# e2e tests

`run.sh OS` tests what only a real system can show: an own kernel, real ssh, sudo and su. The OS is one of `debian-10`, `debian-11`, `debian-12` or `debian-13`; nothing else is tested. CI runs all four, one job per OS (`.github/workflows/e2e.yml`). How to run them locally is in [CONTRIBUTING.md](../../CONTRIBUTING.md#tests).

## How they run

Each run boots two VMs, `vm1` and `vm2`, from the latest genericcloud image of the release from cloud.debian.org: the `latest` folder, without a checksum check. The image is cached in `~/.cache/parity-vm` and downloaded again when the server has a newer one. qemu runs in a container built from the [Dockerfile](Dockerfile) here.

The static binary is installed in `/usr/local/bin` on both VMs and tested over real ssh, with sudo, with su and as root.

## What they cover

- the workspace tests, run as root on each VM
- `ping`, `packages` and `compare` with sudo, with su and as root
- the whole package list of `packages`, against `dpkg-query`
- escalation and connection errors, and the checks of the installed binary, with the exact messages and output of `ping` in [expected/commands.txt](expected/commands.txt)
- colours on a terminal, none with `NO_COLOR`, a dumb `TERM` or `--color never`, and into a pipe with `--color always`
- a machine compared with itself is identical, and `/proc/kmsg`, bound to another path, is never read
- two fresh installs compare as identical, and changes made to one show up
- the whole report, as text and as JSON, and with the two machines swapped, against the files in [expected/](expected/), for a scenario ([scenario.sh](scenario.sh)) with:
  - one of each kind of difference
  - packages:
    - installed on one side
    - in another version on each side
    - removed on one side with its conffile kept (`rc`)
    - on hold
    - half-configured
    - with a conffile changed by hand
  - modification times, compared with `--with-mtime`
  - files above `--max-hash-size`, compared by metadata only
  - `--exclude` and `--sensitive` patterns with `*`, and a sensitive directory
- no report shows the content of a sensitive path, built in or added, or of a hard link to one, also with `--reveal-sensitive-metadata`
- dpkg's journal
- access times on ext4
- no process left behind after errors and after Ctrl-C while hashing a 64 GB file

Older kernels down to Linux 3.2 are kept working by using only their system calls ([collect-mode.md](../../docs/collect-mode.md#minimum-kernel)), not by tests. There are no container tests: containers share the host kernel, so VMs cover everything they would.
