//! Ordinary repository commands must refuse a progress store before changing it.
mod support;

use std::ffi::OsString;
use std::fs;

use sha2::{Digest, Sha256};
use support::git_repo::GitRepo;
use support::pointbreak_unprepared;
use support::snapshots::directory_tree;

#[test]
fn public_commands_preserve_stores_with_either_enrollment_marker() {
    for ephemeral in [false, true] {
        verify_refusals(ephemeral);
    }
}

fn verify_refusals(ephemeral: bool) {
    let repo = GitRepo::new();
    repo.write("a.txt", "original");
    repo.commit_all("base");
    let repo_path = repo.path().to_str().unwrap();
    let store = if ephemeral {
        let mode = pointbreak_unprepared(["store", "mode", "ephemeral", "--repo", repo_path]);
        assert!(
            mode.status.success(),
            "{}",
            String::from_utf8_lossy(&mode.stderr)
        );
        repo.path().join(".pointbreak/data")
    } else {
        repo.path().join(".git/pointbreak")
    };
    // Obtain a valid migration request before marking its actual destination.
    let dry = pointbreak_unprepared(["change", "migrate-dry-run", "--repo", repo_path]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    let inputs = tempfile::tempdir().unwrap();
    let dry_path = inputs.path().join("dry.json");
    fs::write(&dry_path, &dry.stdout).unwrap();
    let manifest = doc["manifestHash"].as_str().unwrap();
    let cohort = doc["roots"][0]["cohortManifestHash"].as_str().unwrap();
    let home = support::harness_home();
    let backup = home.join("refused-backup");
    let tree = || {
        directory_tree(&[
            repo.path().join(".pointbreak"),
            repo.path().join(".git"),
            home.clone(),
        ])
    };
    fs::create_dir_all(store.join("events")).unwrap();
    fs::create_dir_all(store.join("artifacts/objects")).unwrap();
    fs::write(store.join("artifacts/objects/keep"), b"original artifact").unwrap();
    let selector = store.join("append-progress");
    let activation = store.join("events").join(format!(
        "{:x}.json",
        Sha256::digest(b"store_capability_activation:review_change_revision_v1:root")
    ));
    for directory_marker in [true, false] {
        if directory_marker {
            fs::create_dir(&selector).unwrap();
        } else {
            fs::remove_dir(&selector).unwrap();
            fs::write(
                &activation,
                br#"{"minimumReaderProfile":"review_change_revision_progress_v1"}"#,
            )
            .unwrap();
        }
        let before = tree();
        assert_inspector_refuses_data(repo.path());
        assert_eq!(before, tree(), "ordinary Inspector (ephemeral={ephemeral})");
        // These domain and maintenance routes take a repository and operate on
        // its resolved store. Store list/unlink/forget manage user-level families;
        // enrollment requires a clone-local store. Store mode, key, identity and
        // version likewise have separate contracts.
        let digest = "1".repeat(64);
        let revision = format!("rev:sha256:{digest}");
        for command in [
            "capture",
            "history",
            "diff",
            "endorse review",
            "assessment add --track agent:r --assessment accepted",
            "assessment show",
            "association record --track agent:r --commit HEAD",
            "association list",
            "association withdraw --track agent:r id",
            "association land --review-cursor cursor --track agent:r --commit HEAD",
            "attention list",
            "observation add --track agent:r --title test",
            "observation list",
            "input-request open --track agent:r --title test --reason failed-gate",
            "input-request list",
            "input-request show id",
            "input-request respond --outcome approved id",
            "validation add --track agent:r --check-name test --status passed",
            "validation list",
            "fact port --origin-revision REV --origin-fact id --review-cursor cursor --relation context-only --track agent:r",
            "revision list",
            "revision show REV",
            "summary show",
            "summary check file",
            "change profile",
            "change show CHANGE",
            "change select CHANGE",
            "change revision CHANGE REV --artifact-hash sha256:HASH",
            "change resource CHANGE REV --artifact-hash sha256:HASH",
            "change interdiff CHANGE REV REV2 --from-artifact-hash sha256:HASH --to-artifact-hash sha256:HASH",
            "change join CHANGE REV --operation-id change-operation:test",
            "change withdraw-membership change-membership:sha256:HASH --operation-id change-operation:test",
            "change assert-relation CHANGE REV REV2 --predecessor-artifact-hash sha256:HASH --successor-artifact-hash sha256:HASH --operation-id change-operation:test",
            "change withdraw-relation change-revision-relation:sha256:HASH --operation-id change-operation:test",
            "change link CHANGE CHANGE2 --relation related-work --operation-id change-operation:test",
            "change migrate-dry-run",
            "change migrate --dry-run DRY --ack-manifest MANIFEST --ack-cohort-manifest COHORT --ack-minimum-reader review_change_revision_v1 --ack-v0-9-unsupported --backup BACKUP --operation-id matrix-migration",
            "observation list --exact-revision REV --track agent:r",
            "assessment show --exact-revision REV --track agent:r",
            "validation list --exact-revision REV --track agent:r",
            "input-request list --exact-revision REV --status open",
            "attention list --revision REV",
            "change list",
            "change attention",
            "change create --operation-id change-operation:test --nonce HASH",
            "change capture --operation-id change-operation:test --initial-nonce HASH",
            "store paths",
            "store status",
            "store derived status",
            "store derived build",
            "store derived rebuild",
            "store migrate --include-ephemeral",
            "store link test",
            "store remove --revision REV",
            "store gc --yes",
            "store compact --yes",
        ] {
            let cmd = command
                .replace("REV2", &format!("rev:sha256:{}", "2".repeat(64)))
                .replace("CHANGE2", &format!("change:sha256:{}", "2".repeat(64)))
                .replace("CHANGE", &format!("change:sha256:{digest}"))
                .replace("REV", &revision)
                .replace("HASH", &digest);
            let mut args: Vec<OsString> = cmd
                .split_whitespace()
                .map(|arg| match arg {
                    "DRY" => dry_path.as_os_str().to_owned(),
                    "BACKUP" => backup.as_os_str().to_owned(),
                    "MANIFEST" => manifest.into(),
                    "COHORT" => cohort.into(),
                    _ => OsString::from(arg),
                })
                .collect();
            args.extend(["--repo".into(), repo.path().into()]);
            let output = if command.starts_with("change create ") {
                support::pointbreak_unprepared_env(
                    args,
                    &[("POINTBREAK_ACTOR_ID", "actor:agent:reviewer")],
                )
            } else {
                pointbreak_unprepared(args)
            };
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && diagnostic.contains("progress_reader_unavailable"),
                "{command}: {diagnostic}"
            );
            assert_eq!(before, tree(), "{command} (ephemeral={ephemeral})");
        }
    }
}

fn assert_inspector_refuses_data(repo: &std::path::Path) {
    use support::timing::{HANG_GUARD, poll_backoff};

    let inspector = support::inspect::Inspector::spawn_current_authenticated_with_env(repo, &[]);
    // The server reports the enrollment error on its child's stderr during
    // initialization. Data requests receive the supervisor's unavailable response.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    for attempt in 0.. {
        let diagnostic = inspector.stderr_text();
        if diagnostic.contains("progress_reader_unavailable") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Inspector enrollment refusal: {diagnostic}"
        );
        std::thread::sleep(poll_backoff(attempt));
    }
    let status = inspector.get_json("/api/derived-access/status");
    assert_eq!(status["availability"], "unavailable");
    assert_eq!(status["servingCurrent"], false);
    let (http, error) = inspector.get_error("/api/v2/changes");
    assert!(
        http.starts_with("HTTP/1.1 503") && error["error"].is_string(),
        "{http} {error}"
    );
}
