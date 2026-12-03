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

LABEL org.opencontainers.image.source="https://github.com/tacplus-dev/oauth" \
      org.opencontainers.image.created="${BUILD_DATE}" \
      org.opencontainers.image.authors="Jody Scott <jody@thescottsweb.com>" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.vendor="tacplus.dev" \
      org.opencontainers.image.title="OAuth" \
      org.opencontainers.image.description="Session management service for Schematic control plane"

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*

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
