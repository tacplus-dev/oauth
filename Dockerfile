# OAuth Release Image
# Layers the pre-built oauth binary onto a minimal runtime image.

# The base is a build argument: a fleet may hand in its own hardened base, the
# default is the public one (no private registry in a public contract's repo),
# pinned by digest, never a floating tag, so a rebuild of a commit ships the base
# that was scanned (#36); nightly maintenance moves the digest (tacplus-dev/looper#234).
ARG BASE_IMAGE=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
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

COPY target/release/oauth /usr/local/bin/oauth

# Every service runs under the launcher (github.com/tacplus-dev/launcher): PID 1
# that forwards signals, propagates the exit code, and kills a deadlocked child
# on gRPC health. The fleet's image pipeline puts the binary beside the Dockerfile.
ARG TARGETARCH
COPY launcher-linux-${TARGETARCH} /usr/local/bin/launcher
ENV LAUNCH_CMD="oauth" HEALTH_PORT=8443
USER 65532:65532
ENTRYPOINT ["launcher"]
