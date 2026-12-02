//! Every image a Dockerfile builds runs as the fixed non-root UID/GID 65532:65532
//! (#22; tacplus-dev/blobstore#18), never root: a fixed one, not a useradd default,
//! so the operator's pod securityContext (runAsUser/runAsGroup 65532) can name it.
//! The last stage's last `USER` is the image's user.

use std::path::Path;

const DOCKERFILES: &[&str] = &["Dockerfile", "Dockerfile.cross"];

/// The user the final stage of `text` runs as: its last `USER`, `None` for none (root).
fn image_user(text: &str) -> Option<String> {
    let mut user = None;
    for line in text.lines().map(str::trim) {
        let mut words = line.split_whitespace();
        match words.next().unwrap_or_default().to_ascii_uppercase().as_str() {
            "FROM" => user = None,
            "USER" => user = words.next().map(str::to_string),
            _ => {}
        }
    }
    user
}

#[test]
fn every_image_runs_as_65532() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for name in DOCKERFILES {
        let text = std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(image_user(&text).as_deref(), Some("65532:65532"), "{name}: the image's USER");
    }
}

#[test]
fn the_check_reads_the_last_stage() {
    assert_eq!(image_user("FROM debian\nENTRYPOINT [\"x\"]"), None);
    assert_eq!(image_user("FROM rust AS builder\nUSER 65532:65532\nFROM debian"), None);
    assert_eq!(image_user("FROM debian\nUSER 0\nUSER 65532:65532").as_deref(), Some("65532:65532"));
    assert_eq!(image_user("FROM debian\nUSER 65532:65532\nUSER root").as_deref(), Some("root"));
}
