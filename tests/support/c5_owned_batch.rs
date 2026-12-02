//! Explicit native controls: actual owned writers, with A's batch alive across B.
use std::io::{BufRead as _, Write as _};
use std::process::{Child, ChildStdin};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;

use super::*;

pub(super) fn fixture(parent: &Path, profile: &str) -> (PathBuf, PathBuf, PathBuf) {
    std::fs::create_dir(parent).unwrap();
    let repo = parent.join("repo");
    let home = parent.join("home");
    std::fs::create_dir(&repo).unwrap();
    std::fs::create_dir(&home).unwrap();
    assert!(
        Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    std::fs::create_dir(home.join("keys")).unwrap();
    let key = pointbreak::keys::generate_key_in(
        &home.join("keys"),
        &pointbreak::keys::KeyName::parse("consumer").unwrap(),
    )
    .unwrap();
    let key = key.private_key_path().to_path_buf();
    success(&invoke(
        &home,
        profile,
        &owned(
            "enroll-empty",
            &args(&repo, &key, "c5-first", &"71".repeat(32)),
        ),
    ));
    std::fs::write(repo.join("actual.txt"), b"real source capture\n").unwrap();
    (repo, home, key)
}
pub(super) fn assigned_parent() -> PathBuf {
    let parent = PathBuf::from(std::env::var_os("POINTBREAK_CONSUMER_FIXTURE").unwrap());
    assert!(parent.is_absolute() && parent.is_dir());
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    parent
}

pub(super) struct SteppedCapture {
    child: Child,
    input: ChildStdin,
    steps: Receiver<Value>,
    stderr: JoinHandle<Vec<u8>>,
}
impl SteppedCapture {
    pub(super) fn start(parent: &Path, home: &Path, profile: &str, args: &[String]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pointbreak"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", home)
            .env("POINTBREAK_HOME", home)
            .env("POINTBREAK_ACTOR_ID", "actor:consumer-test")
            .env("POINTBREAK_DERIVED_ACCESS", profile)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(owned("resume-step-events", args))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::fs::write(parent.join("a.pid"), child.id().to_string()).unwrap();
        let input = child.stdin.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (sender, steps) = channel();
        let stderr = std::thread::spawn(move || {
            let mut output = Vec::new();
            for line in std::io::BufReader::new(stderr).lines() {
                let line = line.unwrap();
                assert!(
                    output.len() + line.len() < 262_144,
                    "bounded native diagnostic"
                );
                if let Some(step) = line.strip_prefix("private-change-step: ") {
                    sender.send(serde_json::from_str(step).unwrap()).unwrap();
                }
                output.extend_from_slice(line.as_bytes());
                output.push(b'\n');
            }
            output
        });
        Self {
            child,
            input,
            steps,
            stderr,
        }
    }
    pub(super) fn step(&mut self, record: usize, stopped: bool) {
        let value = self
            .steps
            .recv_timeout(Duration::from_secs(20))
            .expect("UNKNOWN child; retain PID and fixture, do not retry");
        assert_eq!(
            value,
            serde_json::json!({"record":record,"stopped":stopped})
        );
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "A must remain alive"
        );
    }
    pub(super) fn proceed(&mut self) {
        self.input.write_all(b"\n").unwrap();
    }
    pub(super) fn finish(mut self, parent: &Path) -> Output {
        drop(self.input);
        let deadline = Instant::now() + Duration::from_secs(90);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "UNKNOWN native child; retain a.pid and stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut output = self.child.wait_with_output().unwrap();
        output.stderr = self.stderr.join().unwrap();
        std::fs::write(parent.join("a.stdout"), &output.stdout).unwrap();
        std::fs::write(parent.join("a.stderr"), &output.stderr).unwrap();
        output
    }
}

// This is a test counter context, not a qualification execution identity.
#[cfg(feature = "longitudinal-counting")]
pub(super) fn counted(mut args: Vec<String>, receipt: &Path) -> Vec<String> {
    use base64::Engine as _;
    let request = serde_json::json!({"runIdentity":"1".repeat(64),"receiptPath":receipt,
        "context":{"rootIdentity":"2".repeat(64),"operation":"C5_CAPTURE","phase":"cold",
        "baseExecutionIdentitySha256":"3".repeat(64),"derivativeExecutionIdentitySha256":"4".repeat(64),
        "manifestSha256":"5".repeat(64),"scheduleSha256":"6".repeat(64),"success":false,
        "semanticResultSha256":"7".repeat(64),"includeCapacityOwnership":false}});
    args.extend([
        "--longitudinal-counting".into(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&request).unwrap()),
    ]);
    args
}
#[cfg(feature = "longitudinal-counting")]
pub(super) fn no_history_work(path: &Path, existing_carriers: u64) {
    let receipt: pointbreak::bench_support::longitudinal::LongitudinalCounterReceiptV1 =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    receipt.validate().unwrap();
    assert!(receipt.success);
    let c = receipt.counters;
    // Duplicate publication validates the existing carrier addressed by its exact key.
    assert_eq!(c.event_decodes, existing_carriers);
    for (name, value) in [
        ("directory entries", c.directory_entries_walked),
        ("identity rows", c.authority_identity_rows_scanned),
        ("journal inspections", c.strict_journal_inspections),
        ("history fallbacks", c.full_history_fallbacks),
        ("event folds", c.event_folds),
        ("history sort", c.chronological_sort_items),
        ("projection rebuild", c.projection_rebuilds),
        ("state rebuild", c.state_rebuilds),
    ] {
        assert_eq!(value, 0, "{name}");
    }
}

#[test]
#[cfg(feature = "longitudinal-counting")]
#[ignore = "exact C5 source review and native admission; assigned empty retained parent"]
fn owned_batch_interleaves_real_writers_without_history_work() {
    use sha2::{Digest as _, Sha256};
    let parent = assigned_parent();
    for profile in ["off", "sqlite-wal-bodyless-v1"] {
        let case = parent.join(profile);
        let (repo, home, key) = fixture(&case, profile);
        let store = repo.join(".git/pointbreak");
        let capture = capture_args(&repo, &key, "c5-capture", &"71".repeat(32));
        let mut a = SteppedCapture::start(
            &case,
            &home,
            profile,
            &counted(capture.clone(), &case.join("a-counts.json")),
        );
        a.step(1, false);
        let (plan_path, original_plan) = capture_plan(&store);
        let b_output = invoke(
            &home,
            profile,
            &owned(
                "resume",
                &counted(
                    args(&repo, &key, "c5-b", &"72".repeat(32)),
                    &case.join("b-counts.json"),
                ),
            ),
        );
        let b = success(&b_output);
        assert_eq!(b["complete"], true);
        assert!(
            a.child.try_wait().unwrap().is_none(),
            "B must publish before A exits"
        );
        a.proceed();
        a.step(2, false);
        a.proceed();
        a.step(3, false);
        a.proceed();
        let output = a.finish(&case);
        let captured = success(&output);
        assert_eq!(captured["complete"], true);
        // Both commands have exited; this oracle opens only an offline DB/WAL copy.
        let ledger = capture_ledger_snapshot(&store, &case, "settled");
        assert_eq!(ledger["phase"], "SETTLED_PRESENT");
        let events = captured["events"].as_array().unwrap();
        let receipts = &ledger["receipts"];
        assert_eq!(
            receipts[b["events"][0]["idempotencyKey"].as_str().unwrap()]["sequence"],
            3
        );
        assert_eq!(
            receipts[b["events"][0]["idempotencyKey"].as_str().unwrap()]["originalAttempt"],
            ack(&b_output)["attemptId"]
        );
        for (event, sequence) in events.iter().zip([2, 4, 5]) {
            let key = event["idempotencyKey"].as_str().unwrap();
            let receipt = &receipts[key];
            assert_eq!(receipt["sequence"], sequence);
            assert_eq!(
                receipt["originalAttempt"],
                event["appendAcknowledgement"]["attemptId"]
            );
            assert_eq!(
                event["appendAcknowledgement"]["appendSettlement"],
                "confirmed"
            );
            let expected = if profile == "off" {
                "off"
            } else {
                "not_observed"
            };
            assert_eq!(
                event["appendAcknowledgement"]["derived"]["availability"],
                expected
            );
            assert!(
                event["appendAcknowledgement"]["derived"]
                    .get("token")
                    .is_none()
            );
            let carriers = files(&store.join("events"));
            let bytes = carriers
                .values()
                .find(|bytes| {
                    serde_json::from_slice::<Value>(bytes).unwrap()["idempotencyKey"] == key
                })
                .unwrap();
            assert_eq!(receipt["storedLength"], bytes.len());
            assert_eq!(
                receipt["storedSha256"],
                format!("{:x}", Sha256::digest(bytes))
            );
        }
        assert_eq!(events.len(), 3);
        assert_eq!(std::fs::read(&plan_path).unwrap(), original_plan);
        let carriers = files(&store.join("events"));
        let retried = success(&invoke(&home, profile, &owned("resume", &capture)));
        assert!(
            retried["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["outcome"] == "existing")
        );
        assert_eq!(retried["revision"], captured["revision"]);
        assert_eq!(files(&store.join("events")), carriers);
        assert_eq!(std::fs::read(plan_path).unwrap(), original_plan);
        no_history_work(&case.join("a-counts.json"), 0);
        no_history_work(&case.join("b-counts.json"), 0);
    }
}

fn capture_plan(store: &Path) -> (PathBuf, Vec<u8>) {
    files(&store.join("operations"))
        .into_iter()
        .find(|(_, bytes)| {
            serde_json::from_slice::<Value>(bytes).unwrap()["captureRevision"].is_object()
        })
        .unwrap()
}
fn copy_tree(source: &Path, target: &Path) {
    std::fs::create_dir(target).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        let target = target.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            std::fs::copy(path, target).unwrap();
        }
    }
}

#[test]
#[ignore = "exact C5 source review and native admission; assigned empty retained parent"]
fn owned_batch_gap_refuses_replacement_without_recreation_and_releases_on_error() {
    let parent = assigned_parent();
    for kind in [
        "missing-root",
        "replace-root",
        "missing-clone",
        "replace-clone",
        "missing-authority",
        "replace-authority",
        "missing-selector",
        "replace-selector",
        "binding",
        "plan",
        "artifact",
    ] {
        let case = parent.join(kind);
        let profile = "sqlite-wal-bodyless-v1";
        let (repo, home, key) = fixture(&case, profile);
        let store = repo.join(".git/pointbreak");
        let capture = capture_args(&repo, &key, "c5-capture", &"71".repeat(32));
        let mut a = SteppedCapture::start(&case, &home, profile, &capture);
        a.step(1, false);
        let (plan_path, original_plan) = capture_plan(&store);
        let plan: Value = serde_json::from_slice(&original_plan).unwrap();
        let artifact = plan["captureRevision"]["objectArtifactContentHash"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        let target = match kind {
            "missing-root" | "replace-root" => store.clone(),
            "missing-clone" | "replace-clone" => repo.join(".git/pointbreak.link.lock"),
            "missing-authority" | "replace-authority" => store.join("authority.writer.lock"),
            "missing-selector" | "replace-selector" => store.join("append-progress/active.json"),
            "binding" => repo.join(".git/pointbreak.link.json"),
            "plan" => plan_path.clone(),
            "artifact" => store
                .join("artifacts/objects")
                .join(format!("{artifact}.json")),
            _ => unreachable!(),
        };
        let saved = case.join("original-object");
        let existed = target.exists();
        let same_identity_bytes = matches!(kind, "plan" | "artifact");
        if existed {
            if same_identity_bytes {
                std::fs::copy(&target, &saved).unwrap();
            } else {
                std::fs::rename(&target, &saved).unwrap();
            }
        }
        if same_identity_bytes {
            let mut bytes = std::fs::read(&target).unwrap();
            bytes[0] ^= 1;
            std::fs::write(&target, bytes).unwrap();
        } else if kind.starts_with("replace-") {
            if saved.is_dir() {
                copy_tree(&saved, &target);
            } else {
                std::fs::copy(&saved, &target).unwrap();
            }
        } else if !kind.starts_with("missing-") {
            std::fs::write(&target, b"invalid replacement\n").unwrap();
        }
        let before = tree_bytes(&repo);
        let retained = saved.is_dir().then(|| tree_bytes(&saved));
        a.proceed();
        a.step(1, true);
        assert!(
            tree_bytes(&repo) == before,
            "{kind}: pre-SQL refusal must preserve every object"
        );
        if let Some(retained) = retained {
            assert!(tree_bytes(&saved) == retained);
        }
        if kind.starts_with("missing-") {
            assert!(!target.exists(), "no recreation");
        }
        if target.exists() {
            std::fs::rename(&target, case.join("rejected-object")).unwrap();
        }
        if existed {
            std::fs::rename(&saved, &target).unwrap();
        }
        // A is still alive after its error; only a real B publication proves all
        // hidden command-slot Rc/lock owners retired on that error path.
        let b = success(&invoke(
            &home,
            profile,
            &owned(
                "resume",
                &args(&repo, &key, "c5-after-error", &"72".repeat(32)),
            ),
        ));
        assert_eq!(b["complete"], true);
        assert!(
            a.child.try_wait().unwrap().is_none(),
            "B must publish before A exits"
        );
        a.proceed();
        assert!(!a.finish(&case).status.success());
        let retry = success(&invoke(&home, profile, &owned("resume", &capture)));
        assert_eq!(retry["complete"], true);
        assert_eq!(retry["events"][0]["outcome"], "existing");
        assert_eq!(std::fs::read(plan_path).unwrap(), original_plan);
    }
}
