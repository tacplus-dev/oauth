# OAuth Release Image
# Layers the pre-built oauth binary onto a minimal runtime image, for each
# platform the release builds (linux/amd64 and linux/arm64, one buildx build):
# the gates cross-build both (justfile: release-binaries) to bin/oauth-linux-<arch>,
# and the image copies its platform's by TARGETARCH.

# The launcher every service runs under (github.com/tacplus-dev/launcher): PID 1
# that forwards signals, propagates the exit code, and kills a deadlocked child
# on gRPC health. It comes from a pinned launcher release, each binary's sha256
# from that release's checksums.txt: the build fails on any other binary. To move
# it, change the version and both checksums together.
ARG LAUNCHER_VERSION=v0.1.0
ARG LAUNCHER_SHA256_amd64=903693ab56879b5a5b54779c3e20efa3ddd5f1269fb0c2274882befb7df69e0f
ARG LAUNCHER_SHA256_arm64=f07933da11e08812afa87d814ecbd187087f20c2af7f62d0c1d356754643ec16

# The base is a build argument: a fleet may hand in its own hardened base, the
# default is the public one (no private registry in a public contract's repo),
# pinned by digest, never a floating tag, so a rebuild of a commit ships the base
# that was scanned (#36); nightly maintenance moves the digest (tacplus-dev/looper#234).
ARG BASE_IMAGE=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# Both launcher binaries are fetched and checked in one stage, and the final
# stage copies its platform's.
FROM scratch AS launcher
ARG LAUNCHER_VERSION
ARG LAUNCHER_SHA256_amd64
ARG LAUNCHER_SHA256_arm64
ADD --chmod=0755 --checksum=sha256:${LAUNCHER_SHA256_amd64} \
    https://github.com/tacplus-dev/launcher/releases/download/${LAUNCHER_VERSION}/launcher-linux-amd64 /launcher-amd64
ADD --chmod=0755 --checksum=sha256:${LAUNCHER_SHA256_arm64} \
    https://github.com/tacplus-dev/launcher/releases/download/${LAUNCHER_VERSION}/launcher-linux-arm64 /launcher-arm64

FROM ${BASE_IMAGE}

ARG BUILD_DATE
ARG VCS_REF
ARG VERSION

LABEL org.opencontainers.image.created="${BUILD_DATE}" \
      org.opencontainers.image.authors="Jody Scott <jody@thescottsweb.com>" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.vendor="tacplus.dev" \
      org.opencontainers.image.title="OAuth" \
      org.opencontainers.image.description="Session management service for Schematic control plane"

# ca-certificates (and the openssl it brings) is not in the slim base.
# The base tag lags Debian's fixes by weeks (13.8's, built 2026-11-24, ships
# libzstd1 1.5.7+dfsg-1, CVE-2026-124851, and OpenSSL 3.5.9-1~deb13u1,
# CVE-2026-107494 and CVE-2026-124709): upgrade it from trixie, trixie-updates
# and trixie-security as snapshot.debian.org dated them, so every build installs
# the same packages (13.8's, and trixie-security's libzstd1 deb13u1 and OpenSSL
# 3.5.10-1~deb13u1), fail the build below the fixed versions (#61, as
# gateway#75 and gateway#107 do), and drop what apt and dpkg write that would
# date the image (lists, caches, logs). A base a fleet hands in must carry each
# floored package too. Move the date to take later fixes, the digest once the
# tag carries them; tests/dockerfile_upgrade.rs checks the floors.
RUN printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/%s/20261206T000000Z/ %s main\n' \
      debian trixie debian trixie-updates debian-security trixie-security > /tmp/snapshot.list \
 && apt="apt-get -qq -o Dir::Etc::SourceList=/tmp/snapshot.list -o Dir::Etc::SourceParts=/nonexistent -o Acquire::Retries=3" \
 && $apt update \
 && DEBIAN_FRONTEND=noninteractive $apt upgrade -y --no-install-recommends \
 && DEBIAN_FRONTEND=noninteractive $apt install -y --no-install-recommends ca-certificates \
 && for floor in zlib1g=1:1.3.dfsg+really1.3.1-1+deb13u1 libc6=2.41-12+deb13u5 libzstd1=1.5.7+dfsg-1+deb13u1 libssl3t64=3.5.10-1~deb13u1 openssl-provider-legacy=3.5.10-1~deb13u1 openssl=3.5.10-1~deb13u1; do \
      have="$(dpkg-query -W -f='${Version}' "${floor%%=*}")"; \
      dpkg --compare-versions "$have" ge "${floor#*=}" \
        || { echo "${floor%%=*} $have is older than ${floor#*=} (#61)" >&2; exit 1; }; \
    done \
 && $apt clean \
 && rm -rf /tmp/snapshot.list /var/lib/apt/lists/* /var/cache/apt/*.bin /var/log/apt/* /var/log/dpkg.log \
      /var/log/alternatives.log /var/cache/ldconfig/aux-cache /var/cache/debconf/*-old /var/lib/dpkg/*-old

# oauth needs no root: it runs as a fixed UID/GID, not a useradd default, so the
# operator's securityContext (runAsUser/runAsGroup 65532) can name it (#22). It
# writes no file (its state is in memory and the kernel), so it owns no directory.
RUN groupadd --system --gid 65532 oauth \
 && useradd --system --uid 65532 --gid 65532 --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin oauth

# This platform's binary (static musl), as the gates built it, and its launcher.
ARG TARGETARCH
COPY bin/oauth-linux-${TARGETARCH} /usr/local/bin/oauth
COPY --from=launcher /launcher-${TARGETARCH} /usr/local/bin/launcher
ENV LAUNCH_CMD="oauth" HEALTH_PORT=8443
USER 65532:65532
ENTRYPOINT ["launcher"]
