//! Ordinary repository commands must refuse a progress store before changing it.
mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use support::git_repo::GitRepo;
use support::pointbreak_unprepared;

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            entries.insert(path.clone(), None);
            entries.extend(snapshot(&path));
        } else {
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

#[test]
fn public_commands_preserve_stores_with_either_enrollment_marker() {
    let repo = GitRepo::new();
    repo.write("a.txt", "original");
    repo.commit_all("base");
    let store = repo.path().join(".git/pointbreak");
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
        let before = snapshot(&store);
        // These domain and maintenance routes take a repository and operate on
        // its review store. Placement, key management and version have separate contracts.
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
            "observation list --exact-revision REV --track agent:r",
            "assessment show --exact-revision REV --track agent:r",
            "validation list --exact-revision REV --track agent:r",
            "input-request list --exact-revision REV --status open",
            "attention list --revision REV",
            "change list",
            "change attention",
            "change create --operation-id change-operation:test --nonce HASH",
            "change capture --operation-id change-operation:test --initial-nonce HASH",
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
            let mut args: Vec<OsString> = cmd.split_whitespace().map(OsString::from).collect();
            args.extend(["--repo".into(), repo.path().into()]);
            let output = pointbreak_unprepared(args);
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && diagnostic.contains("progress_reader_unavailable"),
                "{command}: {diagnostic}"
            );
            assert_eq!(before, snapshot(&store), "{command}");
        }
    }
}
