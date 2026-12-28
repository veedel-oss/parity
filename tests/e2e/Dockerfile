# Runs qemu for the e2e tests (src/vms.rs), so the host needs only docker and
# /dev/kvm.
FROM debian:trixie@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c

# hadolint ignore=DL3008 # the archive keeps only the current versions
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        qemu-system-x86 \
        qemu-utils \
        genisoimage \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 runner \
    && useradd --uid 1000 --gid 1000 --create-home runner

USER 1000:1000
WORKDIR /home/runner
