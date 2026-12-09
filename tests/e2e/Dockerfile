# Runs qemu for the e2e tests (src/vms.rs), so the host needs only docker and
# /dev/kvm.
FROM debian:trixie@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2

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
