#![cfg(all(windows, feature = "experimental-enrolled-progress"))]

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest as _, Sha256};

#[path = "support/owned_capture_ledger.rs"]
mod owned_capture_ledger;
#[path = "support/windows_replacement.rs"]
mod replacement;

struct Fixture {
    repo: PathBuf,
    home: PathBuf,
    evidence: PathBuf,
    key: PathBuf,
    git: PathBuf,
    profile: &'static str,
}

impl Fixture {
    fn command(&self, executable: &Path) -> Command {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let path = std::env::join_paths([
            self.git.parent().unwrap(),
            &system.join("System32"),
            &system,
        ])
        .unwrap();
        let mut cmd = Command::new(executable);
        cmd.env_clear()
            .env("SystemRoot", &system)
            .env("WINDIR", &system)
            .env("ComSpec", system.join("System32/cmd.exe"))
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("TEMP", &self.home)
            .env("TMP", &self.home)
            .env("POINTBREAK_HOME", &self.home)
            .env("POINTBREAK_ACTOR_ID", "actor:consumer-test")
            .env("POINTBREAK_DERIVED_ACCESS", self.profile)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("empty.gitconfig"))
            .current_dir(&self.repo);
        cmd
    }

    fn product(&self) -> Command {
        self.command(Path::new(env!("CARGO_BIN_EXE_pointbreak")))
    }

    fn run(&self, name: &str, mode: &str, capture: bool, exit: i32) -> String {
        let mut cmd = self.product();
        cmd.args(["__owned-change-v1", &"1".repeat(64), mode, "change"])
            .arg(if capture { "capture" } else { "create" })
            .arg("--repo")
            .arg(&self.repo)
            .arg("--operation-id")
            .arg(if capture {
                "change-operation:ntfs-capture"
            } else {
                "change-operation:ntfs-create"
            })
            .arg(if capture {
                "--initial-nonce"
            } else {
                "--nonce"
            })
            .arg("71".repeat(32));
        if capture {
            cmd.args([
                "--include-untracked",
                "--summary",
                "NTFS interrupted initial capture",
            ]);
        }
        cmd.arg("--sign-key")
            .arg(&self.key)
            .args(["--format", "json"]);
        self.execute(name, cmd, None, exit)
    }

    fn execute(&self, name: &str, mut cmd: Command, input: Option<&Value>, exit: i32) -> String {
        use std::io::Write as _;
        let stdout = self.evidence.join(format!("{name}.stdout"));
        let stderr = self.evidence.join(format!("{name}.stderr"));
        let mut child = cmd
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(File::create_new(&stdout).unwrap())
            .stderr(File::create_new(&stderr).unwrap())
            .spawn()
            .unwrap();
        if let Some(input) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(input).unwrap())
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "unknown live process {} in {name}; preserve fixture",
                child.id()
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        let diagnostic = fs::read_to_string(stderr).unwrap();
        assert_eq!(status.code(), Some(exit), "{name}: {diagnostic}");
        if exit == 0 {
            fs::read_to_string(stdout).unwrap()
        } else {
            diagnostic
        }
    }
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn ids(paths: &[PathBuf]) -> Vec<String> {
    let fsutil = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/fsutil.exe");
    paths
        .iter()
        .map(|path| {
            let out = Command::new(&fsutil)
                .args(["file", "queryfileid"])
                .arg(path)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "NTFS file ID query failed for {}",
                path.display()
            );
            let id = String::from_utf8(out.stdout)
                .unwrap()
                .split_whitespace()
                .last()
                .unwrap()
                .to_owned();
            assert!(
                id.starts_with("0x")
                    && id[2..].len() == 32
                    && id[2..].bytes().all(|c| c.is_ascii_hexdigit())
            );
            id
        })
        .collect()
}

fn fresh_fixture(profile: &'static str) -> Fixture {
    let base = PathBuf::from(std::env::var_os("POINTBREAK_NTFS_FIXTURE").unwrap());
    let repo = base.join("repo");
    let home = base.join("home");
    let evidence = base.join("evidence");
    let store = repo.join(".git/pointbreak");
    assert!(base.is_absolute() && store.is_dir());
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    File::create_new(home.join("empty.gitconfig")).unwrap();
    fs::create_dir(home.join("keys")).unwrap();
    let key = pointbreak::keys::generate_key_in(
        &home.join("keys"),
        &pointbreak::keys::KeyName::parse("consumer").unwrap(),
    )
    .unwrap();
    Fixture {
        repo,
        home,
        evidence,
        key: key.private_key_path().to_owned(),
        git: PathBuf::from(std::env::var_os("POINTBREAK_NTFS_GIT").unwrap()),
        profile,
    }
}

#[test]
#[ignore = "requires the bound normal owner console and its fresh protected NTFS fixture"]
fn interrupted_initial_capture_retains_repository_and_original_attempt() {
    let fixture = fresh_fixture("off");
    let store = fixture.repo.join(".git/pointbreak");
    let create = parse(&fixture.run("create", "enroll-empty", false, 0));
    assert_eq!(create["complete"], true);
    fs::write(
        fixture.repo.join("actual.txt"),
        b"source from the NTFS worktree\n",
    )
    .unwrap();
    let events = store.join("events");
    let operations = store.join("operations");
    let before = files(&events);
    let mut spent = Vec::new();
    let mut retained_plans = None;
    for label in ["first", "second"] {
        fixture.run(
            &format!("intent-{label}"),
            "resume-cut-after-intent",
            true,
            79,
        );
        let intent = owned_capture_ledger::capture_ledger_snapshot(
            &store,
            &fixture.evidence,
            &format!("before-publication-{label}"),
        );
        assert_eq!(intent["phase"], "INTENT");
        assert_eq!(files(&events), before);
        let current_plans = files(&operations);
        assert_eq!(
            retained_plans.get_or_insert_with(|| current_plans.clone()),
            &current_plans
        );
        spent.push(intent["obligation"].clone());
    }
    assert_ne!(spent[0]["attemptId"], spent[1]["attemptId"]);
    fixture.run("interrupted", "resume-cut-after-presence", true, 79);
    let cut = owned_capture_ledger::capture_ledger_snapshot(
        &store,
        &fixture.evidence,
        "after-interruption",
    );
    assert_eq!(cut["phase"], "PROVED_PRESENT");
    let obligation = &cut["obligation"];
    for absent in &spent {
        assert_ne!(absent["attemptId"], obligation["attemptId"]);
        for field in ["key", "expectedSha256", "expectedLength", "nextHead"] {
            assert_eq!(absent[field], obligation[field]);
        }
    }
    println!(
        "PASS identical NTFS retries after two unpublished attempts preserve the signed plan and sequence"
    );
    let plans = files(&operations);
    assert_eq!(retained_plans.as_ref(), Some(&plans));
    let (plan_path, plan) = plans
        .iter()
        .find_map(|(path, bytes)| {
            let plan: Value = serde_json::from_slice(bytes).unwrap();
            plan["captureRevision"].is_object().then_some((path, plan))
        })
        .unwrap();
    let planned = plan["events"].as_array().unwrap();
    assert_eq!(planned.len(), 3);
    let hash = plan["captureRevision"]["objectArtifactContentHash"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap();
    assert!(hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()));
    let artifact = store.join("artifacts/objects").join(format!("{hash}.json"));
    let object = fs::read(&artifact).unwrap();
    assert!(String::from_utf8_lossy(&object).contains("actual.txt"));
    let names = vec![
        fixture.repo.clone(),
        fixture.repo.join(".git"),
        fixture.repo.join(".git/pointbreak.link.lock"),
        store.clone(),
        operations.clone(),
        plan_path.clone(),
        store.join("artifacts"),
        store.join("artifacts/objects"),
        artifact.clone(),
    ];
    let original_ids = ids(&names);
    fs::write(
        fixture.evidence.join("file-ids.json"),
        serde_json::to_vec_pretty(&names.iter().zip(&original_ids).collect::<Vec<_>>()).unwrap(),
    )
    .unwrap();
    let partial = files(&events);
    assert_eq!(partial.len(), before.len() + 1);
    for (path, bytes) in &before {
        assert_eq!(&partial[path], bytes);
    }
    let (_, first_bytes) = partial
        .iter()
        .find(|(p, _)| !before.contains_key(*p))
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(first_bytes).unwrap(),
        planned[0]
    );
    assert_eq!(obligation["key"], planned[0]["idempotencyKey"]);
    assert_eq!(
        obligation["expectedSha256"],
        format!("{:x}", Sha256::digest(first_bytes))
    );
    assert_eq!(obligation["expectedLength"], first_bytes.len());
    println!("PASS interrupted signed capture and original ledger obligation");

    // A competing clone lock must refuse before the outstanding operation can advance.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&names[2])
        .unwrap();
    lock.try_lock().unwrap();
    assert!(
        fixture
            .run("busy-clone", "resume", true, 2)
            .contains("clone_binding_busy")
    );
    drop(lock);
    assert_eq!(files(&events), partial);
    // FILE_SHARE_READ grants readers access while denying a writable file barrier.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(plan_path)
        .unwrap();
    let refusal = fixture.run("blocked-flush", "resume", true, 2);
    assert!(
        refusal.contains("NTFS repository handle") && refusal.contains("os error 32"),
        "{refusal}"
    );
    drop(held);
    assert_eq!(files(&operations), plans);
    assert_eq!(files(&events), partial);
    assert_eq!(fs::read(&artifact).unwrap(), object);
    assert_eq!(ids(&names), original_ids);
    assert_eq!(
        owned_capture_ledger::capture_ledger_snapshot(&store, &fixture.evidence, "after-refusals"),
        cut
    );
    println!("PASS clone lock and unavailable flush handle preserve the pending append");

    let resumed = parse(&fixture.run("resume", "resume", true, 0));
    assert_eq!(
        resumed["schema"],
        "pointbreak.owned-change-capture-receipt.v1"
    );
    assert_eq!(resumed["complete"], true);
    assert_eq!(resumed["changeId"], create["changeId"]);
    assert_eq!(
        resumed["revision"]["revisionId"],
        plan["captureRevision"]["revisionId"]
    );
    assert_eq!(
        resumed["revision"]["objectArtifactContentHash"],
        plan["captureRevision"]["objectArtifactContentHash"]
    );
    let settled =
        owned_capture_ledger::capture_ledger_snapshot(&store, &fixture.evidence, "after-resume");
    assert_eq!(settled["phase"], "SETTLED_PRESENT");
    let first = &settled["receipts"][obligation["key"].as_str().unwrap()];
    for (field, original) in [
        ("originalAttempt", "attemptId"),
        ("storedLength", "expectedLength"),
        ("storedSha256", "expectedSha256"),
        ("sequence", "nextHead"),
    ] {
        assert!(!first[field].is_null());
        assert_eq!(first[field], obligation[original]);
    }
    let complete = files(&events);
    assert_eq!(complete.len(), before.len() + 3);
    let receipt_events = resumed["events"].as_array().unwrap();
    assert_eq!(receipt_events.len(), 3);
    for (i, (event, receipt)) in planned.iter().zip(receipt_events).enumerate() {
        assert_eq!(event["signature"]["alg"], "ed25519");
        assert_eq!(
            receipt["outcome"],
            if i == 0 { "existing" } else { "created" }
        );
        assert_eq!(receipt["eventId"], event["eventId"]);
        assert_eq!(receipt["idempotencyKey"], event["idempotencyKey"]);
        let key = receipt["idempotencyKey"].as_str().unwrap();
        let stored = &complete[&events.join(format!("{:x}.json", Sha256::digest(key.as_bytes())))];
        assert_eq!(serde_json::from_slice::<Value>(stored).unwrap(), *event);
        assert_eq!(
            receipt["appendAcknowledgement"]["appendSettlement"],
            "confirmed"
        );
        assert_eq!(
            receipt["appendAcknowledgement"]["attemptId"],
            settled["receipts"][key]["originalAttempt"]
        );
    }
    let retry = parse(&fixture.run("duplicate", "resume", true, 0));
    assert_eq!(retry["complete"], true);
    assert_eq!(retry["revision"], resumed["revision"]);
    let duplicate = retry["events"].as_array().unwrap();
    assert_eq!(duplicate.len(), 3);
    for (again, earlier) in duplicate.iter().zip(receipt_events) {
        assert_eq!(again["outcome"], "existing");
        assert_eq!(again["eventId"], earlier["eventId"]);
        assert_eq!(
            again["appendAcknowledgement"]["attemptId"],
            earlier["appendAcknowledgement"]["attemptId"]
        );
    }
    assert_eq!(
        owned_capture_ledger::capture_ledger_snapshot(&store, &fixture.evidence, "after-duplicate"),
        settled
    );
    assert_eq!(files(&operations), plans);
    assert_eq!(files(&events), complete);
    assert_eq!(fs::read(&artifact).unwrap(), object);
    assert_eq!(ids(&names), original_ids);
    println!("PASS repository, signed plan, artifact and original attempt survive completed retry");
}

fn captured_current_fixture() -> (Fixture, Value) {
    let fixture = fresh_fixture("sqlite-wal-bodyless-v1");
    let store = fixture.repo.join(".git/pointbreak");
    let change = parse(&fixture.run("create", "enroll-empty", false, 0));
    fs::write(
        fixture.repo.join("actual.txt"),
        b"Windows Inspector current-read fixture\n",
    )
    .unwrap();
    let capture = parse(&fixture.run("capture", "resume", true, 0));
    assert_eq!(change["changeId"], capture["changeId"]);
    assert_eq!(capture["complete"], true);
    assert!(!store.join("derived").exists());
    (fixture, capture)
}

fn run_current_inspector(control: Option<&str>) {
    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let driver =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/windows-current-inspector.ps1");
    let mut command = Command::new(ps);
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"])
        .arg(driver);
    if let Some(control) = control {
        command.args(["-ContinuityControl", control]);
    }
    let status = command
        .env("POINTBREAK_NTFS_PRODUCT", env!("CARGO_BIN_EXE_pointbreak"))
        .status()
        .unwrap();
    assert!(
        status.success(),
        "see retained owner-console Inspector diagnostics"
    );
}

fn check_exact_read_continuity(control: &str) {
    let (fixture, _) = captured_current_fixture();
    let events = fixture.repo.join(".git/pointbreak/events");
    let before = files(&events);
    run_current_inspector(Some(control));
    assert_eq!(files(&events), before);
}

#[test]
#[ignore = "requires the normal Windows owner console and a fresh NTFS fixture"]
fn exact_read_refuses_an_event_directory_change() {
    check_exact_read_continuity("EventChild");
}

#[test]
#[ignore = "requires the normal Windows owner console and a fresh NTFS fixture"]
fn exact_read_reports_the_ntfs_scan_limit_under_unrelated_activity() {
    check_exact_read_continuity("VolumeActivity");
}

#[test]
#[ignore = "requires the normal Windows owner console, bound browser and a fresh NTFS fixture"]
fn current_read_before_recovery_then_inspector_shows_captured_revision() {
    check_recovery_publication(None);
}

#[test]
#[ignore = "requires Windows owner console, bound Edge and fresh NTFS fixture"]
fn explicit_recovery_restores_an_exact_revision_after_unrelated_volume_activity() {
    check_recovery_publication(Some("RecoverVolume"));
}

#[test]
#[ignore = "requires Windows owner console and a fresh NTFS fixture"]
fn explicit_recovery_refuses_a_transient_change_after_the_first_scan_step() {
    check_recovery_publication(Some("RecoverEvent"));
}

fn check_recovery_publication(control: Option<&str>) {
    let (fixture, capture) = captured_current_fixture();
    let store = fixture.repo.join(".git/pointbreak");
    let parents = ["operations", "artifacts/objects", "events"];
    let immutable = || {
        parents
            .iter()
            .flat_map(|dir| files(&store.join(dir)))
            .collect::<BTreeMap<_, _>>()
    };
    let before = immutable();
    let paths: Vec<_> = before.keys().cloned().collect();
    let identities = ids(&paths);
    let ledger =
        owned_capture_ledger::capture_ledger_snapshot(&store, &fixture.evidence, "before-read");
    run_current_inspector(control);
    if control != Some("RecoverEvent") {
        let report: Value = serde_json::from_slice(
            &fs::read(fixture.evidence.join("inspector-result.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["changeId"], capture["changeId"]);
        assert_eq!(report["revisionId"], capture["revision"]["revisionId"]);
        assert_eq!(
            report["artifactHash"],
            capture["revision"]["objectArtifactContentHash"]
        );
        assert_eq!(report["beforeRecovery"]["code"], "projection_unstable");
        assert_eq!(report["beforeRecovery"]["httpStatus"], 503);
        assert_eq!(report["recoveryPosts"], 1);
        assert_eq!(report["currentChoices"], 1);
        assert_eq!(
            fs::read_dir(store.join("derived/publications"))
                .unwrap()
                .count(),
            if control == Some("RecoverVolume") {
                2
            } else {
                1
            }
        );
    }
    assert_eq!(immutable(), before);
    assert_eq!(ids(&paths), identities);
    assert_eq!(
        owned_capture_ledger::capture_ledger_snapshot(&store, &fixture.evidence, "after-inspector"),
        ledger
    );
    println!(
        "PASS signed authority bytes, file identities and completed ledger state were preserved"
    );
}
