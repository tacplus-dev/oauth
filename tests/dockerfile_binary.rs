//! The release builds `Dockerfile` for linux/amd64 and linux/arm64 in one `docker buildx build`, from the commit
//! and what its gates built (tacplus-dev/looper's publish): a binary the gates built for their runner's machine
//! alone, copied by a path that is not per platform, would ship in the other platform's image too and not run
//! there, and the release refuses it. So the gates cross-build both platforms' static binaries with cargo-zigbuild
//! (justfile: release-binaries) to bin/oauth-linux-<arch>, the image copies its platform's by `${TARGETARCH}`, and
//! the launcher comes from its pinned release, each platform's asset checked by its sha256.

use std::path::Path;

fn read(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The Dockerfile's instructions, one per entry: comments and blank lines dropped, continuations joined.
fn instructions() -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in read("Dockerfile").lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        match t.strip_suffix('\\') {
            Some(part) => {
                cur.push_str(part.trim_end());
                cur.push(' ');
            }
            None => {
                cur.push_str(t);
                out.push(std::mem::take(&mut cur));
            }
        }
    }
    out
}

#[test]
fn copies_its_platforms_binary_by_targetarch() {
    let all = instructions();
    // Everything the image takes from its build context: its platform's binary alone.
    let context: Vec<&String> = all
        .iter()
        .filter(|i| i.starts_with("COPY ") || i.starts_with("ADD "))
        .filter(|i| !i.contains("--from=") && !i.contains("://"))
        .collect();
    assert_eq!(
        context,
        ["COPY bin/oauth-linux-${TARGETARCH} /usr/local/bin/oauth"],
        "the image copies from its context only its platform's binary: {all:#?}"
    );
    let arg = all.iter().position(|i| i == "ARG TARGETARCH");
    let copy = all.iter().position(|i| i.starts_with("COPY bin/oauth-linux-"));
    let last_from = all.iter().rposition(|i| i.starts_with("FROM "));
    assert!(arg > last_from && arg < copy, "ARG TARGETARCH in the last stage before the binary's COPY: {all:#?}");
}

/// The launcher release the image pins, and its assets' sha256 (the release's checksums.txt).
const LAUNCHER_VERSION: &str = "v0.1.0";
const LAUNCHER_SHA256: [(&str, &str); 2] = [
    ("amd64", "903693ab56879b5a5b54779c3e20efa3ddd5f1269fb0c2274882befb7df69e0f"),
    ("arm64", "f07933da11e08812afa87d814ecbd187087f20c2af7f62d0c1d356754643ec16"),
];

#[test]
fn runs_under_the_pinned_launcher_release() {
    let all = instructions();
    let has = |want: &str| assert!(all.iter().any(|i| i == want), "no instruction {want:?} in {all:#?}");
    // Global, before the first FROM, so the launcher stage can declare and read them.
    let first = all.iter().position(|i| i.starts_with("FROM ")).expect("a FROM");
    let global = &all[..first];
    assert!(global.contains(&format!("ARG LAUNCHER_VERSION={LAUNCHER_VERSION}")), "{global:#?}");
    for (arch, sum) in LAUNCHER_SHA256 {
        assert!(global.contains(&format!("ARG LAUNCHER_SHA256_{arch}={sum}")), "{global:#?}");
    }
    has("FROM scratch AS launcher");
    for (arch, _) in LAUNCHER_SHA256 {
        has(&format!(
            "ADD --chmod=0755 --checksum=sha256:${{LAUNCHER_SHA256_{arch}}} \
             https://github.com/tacplus-dev/launcher/releases/download/${{LAUNCHER_VERSION}}/launcher-linux-{arch} \
             /launcher-{arch}"
        ));
    }
    let launchers: Vec<&String> = all.iter().filter(|i| i.contains("/usr/local/bin/launcher")).collect();
    assert_eq!(
        launchers,
        ["COPY --from=launcher /launcher-${TARGETARCH} /usr/local/bin/launcher"],
        "the image's launcher is not the pinned release's"
    );
    // The launcher probes the chassis's plaintext health port, 8444: pointed at the TLS port (8443) without
    // HEALTH_CA it fails every probe and kills the child after 5 min (launcher README; seatrials 2026-12-08).
    has(r#"ENV LAUNCH_CMD="oauth" HEALTH_PORT=8444"#);
    has(r#"ENTRYPOINT ["launcher"]"#);
}

/// The gates build what the image copies: both platforms' static binaries, each put at the path the Dockerfile
/// reads for its TARGETARCH.
#[test]
fn the_gates_build_the_binary_for_both_platforms() {
    let justfile = read("justfile");
    let gates = justfile
        .lines()
        .find(|l| l.starts_with("gates:"))
        .unwrap_or_else(|| panic!("no gates recipe in {justfile}"));
    assert!(gates.split_whitespace().any(|d| d == "release-binaries"), "the gates do not build the binaries: {gates}");
    let recipe = justfile
        .split_once("\nrelease-binaries:")
        .map(|(_, r)| r.split("\n\n").next().unwrap())
        .unwrap_or_else(|| panic!("no release-binaries recipe in {justfile}"));
    assert!(recipe.contains("set -euo pipefail"), "a failed build must fail the gates: {recipe}");
    assert!(recipe.contains("cargo zigbuild --release --locked --target \"$triple\""), "{recipe}");
    for (arch, triple) in [("amd64", "x86_64-unknown-linux-musl"), ("arm64", "aarch64-unknown-linux-musl")] {
        assert!(recipe.contains(&format!("{arch}={triple}")), "no {arch} build for {triple}: {recipe}");
    }
    assert!(recipe.contains(r#"cp "target/$triple/release/oauth" "bin/oauth-linux-$arch""#), "{recipe}");
    // The binaries are the gates' outputs, never committed, and reach the image's build context.
    assert!(read(".gitignore").lines().any(|l| l.trim() == "bin/"), "bin/ is not ignored");
    for l in read(".dockerignore").lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let pattern = l.trim_start_matches('/');
        assert!(
            !(pattern.starts_with("bin") || pattern.starts_with('*') || pattern == "."),
            "{l} keeps the binaries out of the build context"
        );
    }
}
