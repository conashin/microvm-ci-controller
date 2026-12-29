# Root filesystem of job and builder microVMs. Built by guest/build-rootfs.sh.
ARG BASE=ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09

FROM ${BASE} AS unpack
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates xz-utils unzip zstd
COPY actions-runner.tar.gz gitea-runner.xz buildkit.tar.gz rc.tar.gz /in/
RUN mkdir -p /out/actions-runner /out/buildkit /out/bin \
 && tar -xzf /in/actions-runner.tar.gz -C /out/actions-runner \
 && tar -xzf /in/buildkit.tar.gz -C /out/buildkit \
 && tar -xzf /in/rc.tar.gz -C /out/bin rc \
 && xz -dc /in/gitea-runner.xz > /out/bin/gitea-runner \
 && chmod 0755 /out/bin/*

# Ubuntu's generic kernel: the VM boots the same build its modules come from.
# Firecracker loads an ELF image, so take it out of the compressed vmlinuz
# (the offsets are fields of the x86 boot protocol header).
COPY kernel-image.deb kernel-modules.deb kernel-modules-extra.deb /in/
RUN for deb in /in/kernel-*.deb; do dpkg-deb -x "$deb" /tmp/kernel || exit 1; done \
 && z=$(echo /tmp/kernel/boot/vmlinuz-*) \
 && u() { od -An -t"u$1" -j"$2" -N"$1" "$z" | tr -d ' '; } \
 && start=$(( ($(u 1 497) + 1) * 512 + $(u 4 584) )) \
 && mkdir -p /out/boot \
 && tail -c +$((start + 1)) "$z" | head -c $(( $(u 4 588) - 4 )) | zstd -qdc > /out/boot/vmlinux \
 && cp -a /tmp/kernel/lib/modules /out/modules

FROM ${BASE}
ENV DEBIAN_FRONTEND=noninteractive
# The CI toolchain every job starts with. Add project needs here and rebuild.
# Docker, the GitHub CLI and Node.js come from their own signed repositories.
ARG NODE_MAJOR=26
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
 && install -d -m 0755 /etc/apt/keyrings \
 && curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc \
 && curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg -o /etc/apt/keyrings/github-cli.gpg \
 && curl -fsSL https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key | gpg --dearmor -o /etc/apt/keyrings/nodesource.gpg \
 && chmod a+r /etc/apt/keyrings/* \
 && . /etc/os-release \
 && echo "deb [arch=amd64 signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/ubuntu $VERSION_CODENAME stable" > /etc/apt/sources.list.d/docker.list \
 && echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/github-cli.gpg] https://cli.github.com/packages stable main' > /etc/apt/sources.list.d/github-cli.list \
 && echo "deb [arch=amd64 signed-by=/etc/apt/keyrings/nodesource.gpg] https://deb.nodesource.com/node_$NODE_MAJOR.x nodistro main" > /etc/apt/sources.list.d/nodesource.list \
 && apt-get update && apt-get install -y --no-install-recommends \
      bash busybox-static wget git git-lfs openssh-client sudo jq rsync \
      kmod nftables iproute2 iputils-ping iptables procps util-linux e2fsprogs \
      tar gzip bzip2 xz-utils zstd zip unzip \
      build-essential cmake pkg-config libssl-dev zlib1g-dev \
      python3 python3-pip python3-venv nodejs gh \
      docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin \
 && git lfs install --system \
 && rm -rf /var/lib/apt/lists/*

# To /usr/lib: /lib is a link to it and must stay one.
COPY --from=unpack /out/modules /usr/lib/modules
COPY --from=unpack /out/boot /boot
RUN depmod "$(ls /usr/lib/modules)"

COPY --from=unpack /out/actions-runner /opt/actions-runner
# Libraries the GitHub runner needs (.NET: ICU, OpenSSL, Kerberos).
RUN apt-get update && /opt/actions-runner/bin/installdependencies.sh && rm -rf /var/lib/apt/lists/*

COPY --from=unpack /out/bin/rc /out/bin/gitea-runner /usr/local/bin/
COPY --from=unpack /out/buildkit/bin/buildkitd /usr/local/bin/buildkitd
COPY --from=unpack /out/buildkit/bin/buildkit-runc /usr/local/bin/buildkit-runc
COPY --from=unpack /out/buildkit/bin/buildctl /usr/local/libexec/buildctl

RUN useradd --create-home --uid 1001 --shell /bin/bash runner \
 && echo 'runner ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/runner && chmod 0440 /etc/sudoers.d/runner \
 && chown -R runner:runner /opt/actions-runner \
 && usermod -aG docker runner \
 && install -d -o runner -g runner /opt/hostedtoolcache \
 && mkdir -p /overlay /cache

COPY init /sbin/mvos-init
COPY agent job-started.sh kvm-check /usr/local/lib/mvos/
COPY buildctl mvos-s3 mvos-cache-opts /usr/local/bin/
COPY buildkitd.toml /etc/buildkit/buildkitd.toml
RUN chmod 0755 /sbin/mvos-init /usr/local/lib/mvos/* /usr/local/bin/buildctl /usr/local/bin/mvos-*
