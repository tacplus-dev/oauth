# Local development builds only — not used in CI/CD.

TACPLUS := env_var_or_default("TACPLUS_BIN", "tacplus")

default: generate

generate:
  #!/usr/bin/env bash
  set -euo pipefail
  {{TACPLUS}} build --tag latest

# The repository's gates. `generate` runs first, so the build and the tests see
# freshly generated code from the compiler of the tacplus.yaml floor. The
# generated-code check: target/generated-sources is regenerated, never edited by
# hand, so no generated file may be tracked; that the hand-written crate builds
# and its tests pass against the regenerated model is the rest of it. Then the
# image's binaries.
gates: generate && release-binaries
  test -z "$(git ls-files target tacplus bin)"
  cargo build --all-targets --locked
  cargo test --locked

# The binary the image ships, one per platform it is built for: the release
# pipeline builds linux/amd64 and linux/arm64 in one `docker buildx build` from
# what the gates built, so the gates cross-build both (static musl, with
# cargo-zigbuild and zig, which tacplus.lock's build image carries; the flags
# of the fleet gateway's `rust:` client recipe, tacplus#195) and put each where
# the Dockerfile COPYs it by TARGETARCH: bin/oauth-linux-<arch>, untracked.
release-binaries:
  #!/usr/bin/env bash
  set -euo pipefail
  mkdir -p bin
  for pair in amd64=x86_64-unknown-linux-musl arm64=aarch64-unknown-linux-musl; do
    arch="${pair%%=*}" triple="${pair#*=}"
    cargo zigbuild --release --locked --target "$triple"
    cp "target/$triple/release/oauth" "bin/oauth-linux-$arch"
  done
