//! The image a Dockerfile builds takes the Debian fixes its base tag lags by weeks (#61: trixie-slim 13.8 ships
//! libzstd1 1.5.7+dfsg-1, CVE-2026-124851, and OpenSSL 3.5.9-1~deb13u1, CVE-2026-107494 and CVE-2026-124709):
//! its last stage upgrades the base from a dated snapshot.debian.org of trixie, trixie-updates and trixie-security,
//! so every build installs the same packages, and fails the build below each fixed version (as gateway#75 and
//! gateway#107 do). The gates never build the image, so this reads the stage's apt step, and has `sh` parse it.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const DOCKERFILES: &[&str] = &["Dockerfile", "Dockerfile.cross"];

/// The first snapshot to carry trixie-security's OpenSSL 3.5.10-1~deb13u1 (and libzstd1's fix, 2026-11-24).
const SNAPSHOT_SINCE: &str = "20261206T000000Z";

/// The fixed versions every image's base must reach: packages the slim base carries.
const FLOORS: &[&str] = &[
    "zlib1g=1:1.3.dfsg+really1.3.1-1+deb13u1",
    "libc6=2.41-12+deb13u5",
    "libzstd1=1.5.7+dfsg-1+deb13u1",
    "libssl3t64=3.5.10-1~deb13u1",
    "openssl-provider-legacy=3.5.10-1~deb13u1",
];

/// openssl's, for an image that installs ca-certificates, which brings it.
const OPENSSL_FLOOR: &str = "openssl=3.5.10-1~deb13u1";

/// The RUN instructions of the last stage of `text`, continuations joined as Docker joins them.
fn last_stage_runs(text: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        if let Some(run) = cur.as_mut() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            match line.strip_suffix('\\') {
                Some(part) => run.push_str(part),
                None => {
                    run.push_str(line);
                    runs.push(cur.take().unwrap());
                }
            }
            continue;
        }
        let word = line.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
        if word == "FROM" {
            runs.clear();
        } else if word == "RUN" {
            let body = line.trim_start()[3..].to_string();
            match body.strip_suffix('\\') {
                Some(part) => cur = Some(part.to_string()),
                None => runs.push(body),
            }
        }
    }
    runs
}

/// What is wrong with the last stage's apt step in `text`, empty if nothing.
fn upgrade_problems(text: &str) -> Vec<String> {
    let runs = last_stage_runs(text);
    let Some(run) = runs.iter().find(|r| r.contains("upgrade -y")) else {
        return vec!["no apt-get upgrade in the last stage".into()];
    };
    let mut problems = Vec::new();
    let url = "http://snapshot.debian.org/archive/%s/";
    match run.find(url).map(|n| &run[n + url.len()..]) {
        None => problems.push("the upgrade is not from snapshot.debian.org".into()),
        Some(at) => {
            let date = &at[..at.find('/').unwrap_or(0)];
            let dated = date.len() == 16 && date.as_bytes()[8] == b'T' && date.ends_with('Z');
            if !dated || date < SNAPSHOT_SINCE {
                problems.push(format!("the snapshot is not dated on or after {SNAPSHOT_SINCE}: {date:?}"));
            }
        }
    }
    for want in ["debian trixie ", "debian trixie-updates ", "debian-security trixie-security", "$apt update"] {
        if !run.contains(want) {
            problems.push(format!("the apt step lacks {want:?}"));
        }
    }
    if !run.contains("dpkg --compare-versions") || !run.contains("exit 1") {
        problems.push("the floors do not fail the build".into());
    }
    let installs_ca = run.contains("install -y --no-install-recommends ca-certificates");
    let floors = FLOORS.iter().chain(installs_ca.then_some(&OPENSSL_FLOOR));
    for floor in floors {
        if !run.contains(&format!(" {floor}")) {
            problems.push(format!("no floor {floor}"));
        }
    }
    let ca = run.find("ca-certificates");
    if installs_ca && ca > run.find("for floor in ") {
        problems.push("the floors are checked before ca-certificates (and its openssl) is installed".into());
    }
    if !run.contains("rm -rf /tmp/snapshot.list /var/lib/apt/lists/*") {
        problems.push("the snapshot's lists stay in the image".into());
    }
    problems
}

/// Whether `sh -n` parses `script`, as the image's /bin/sh runs the RUN.
fn parses(script: &str) -> bool {
    let mut sh = Command::new("sh").arg("-n").stdin(Stdio::piped()).spawn().expect("sh");
    sh.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    sh.wait().unwrap().success()
}

#[test]
fn every_image_upgrades_its_base_from_a_dated_snapshot_with_floors() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for name in DOCKERFILES {
        let text = std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let problems = upgrade_problems(&text);
        assert!(problems.is_empty(), "{name}: {problems:#?}");
        for run in last_stage_runs(&text) {
            assert!(parses(&run), "{name}: sh -n fails on: {run}");
        }
    }
}

#[test]
fn the_check_catches_an_unpinned_old_or_unfloored_upgrade() {
    let good = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Dockerfile")).unwrap();
    assert!(upgrade_problems(&good).is_empty());
    let unpinned = "FROM debian\nRUN apt-get update && apt-get upgrade -y && apt-get install -y ca-certificates\n";
    assert!(upgrade_problems(unpinned).iter().any(|p| p.contains("snapshot.debian.org")));
    let old = good.replace(SNAPSHOT_SINCE, "20261128T000000Z");
    assert!(upgrade_problems(&old).iter().any(|p| p.contains("dated")));
    let unfloored = good.replace(" libssl3t64=3.5.10-1~deb13u1", "");
    assert_eq!(upgrade_problems(&unfloored), ["no floor libssl3t64=3.5.10-1~deb13u1"]);
    let no_openssl = good.replace(" openssl=3.5.10-1~deb13u1", "");
    assert_eq!(upgrade_problems(&no_openssl), ["no floor openssl=3.5.10-1~deb13u1"]);
    let earlier_stage = format!("{good}\nFROM debian\n");
    assert_eq!(upgrade_problems(&earlier_stage), ["no apt-get upgrade in the last stage"]);
    assert!(!parses("for floor in a; do echo; don"));
}
