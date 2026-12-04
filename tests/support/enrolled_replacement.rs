//! Real enrolled commands on an operator-assigned, disposable macOS repository.
use serde_json::json;

use super::c5_owned_batch::{SteppedCapture, assigned_parent, counted, fixture, no_history_work};
use super::*;

const PROFILE: &str = "sqlite-wal-bodyless-v1";
const NEW_LINE: &str = "replacement B includes checksum verification\n";

fn save(path: PathBuf, value: &Value) {
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn read_cursor(home: &Path, repo: &Path, a: &Value) -> String {
    success(&invoke_data(home, data_request(repo, "rebuild")));
    let mut req = data_request(repo, "read_changes");
    req["operation"] = json!({"review_cursor":{"changeId":a["changeId"],"revisionId":a["revision"]["revisionId"]}});
    let cursor = success(&invoke_data(home, req));
    cursor["reviewCursor"]["token"].as_str().unwrap().to_owned()
}

fn advance_args(repo: &Path, key: &Path, op: &str, cursor: &str, intent: &str) -> Vec<String> {
    let summary = if intent == "replace" {
        "replacement B"
    } else {
        "parallel B"
    };
    advance_with_summary(repo, key, op, cursor, intent, summary)
}

fn advance_with_summary(
    repo: &Path,
    key: &Path,
    op: &str,
    cursor: &str,
    intent: &str,
    summary: &str,
) -> Vec<String> {
    vec![
        "change".into(),
        "capture".into(),
        "--repo".into(),
        repo.display().to_string(),
        "--operation-id".into(),
        format!("change-operation:{op}"),
        "--cursor".into(),
        cursor.into(),
        "--advance".into(),
        intent.into(),
        "--include-untracked".into(),
        "--summary".into(),
        summary.into(),
        "--sign-key".into(),
        key.display().to_string(),
        "--format".into(),
        "json".into(),
    ]
}

#[test]
#[ignore = "requires an assigned empty disposable macOS APFS repository"]
fn identical_retry_after_unpublished_intent() {
    let case = assigned_parent().join("subject");
    let (repo, home, key) = fixture(&case, PROFILE);
    let store = repo.join(".git/pointbreak");
    let run = |mode, cmd: &[String]| invoke(&home, PROFILE, &owned(mode, cmd));
    let cut = |mode, cmd: &[String], label| {
        let stopped = run(mode, cmd);
        assert_eq!(stopped.status.code(), Some(79), "{stopped:?}");
        capture_ledger_snapshot(&store, &case, label)
    };
    let check_spent = |pending: &Value, settled: &Value| {
        assert_eq!(pending["phase"], "INTENT");
        let obligation = &pending["obligation"];
        let receipt = &settled["receipts"][obligation["key"].as_str().unwrap()];
        assert_eq!(receipt["storedSha256"], obligation["expectedSha256"]);
        assert_eq!(receipt["storedLength"], obligation["expectedLength"]);
        assert_eq!(receipt["sequence"], obligation["nextHead"]);
        assert_ne!(receipt["originalAttempt"], obligation["attemptId"]);
    };

    let initial = capture_args(&repo, &key, "original-a", &"71".repeat(32));
    let start = files(&store.join("events"));
    let first = cut("resume-cut-after-intent", &initial, "initial-first");
    let plans = files(&store.join("operations"));
    let second = cut("resume-cut-after-intent", &initial, "initial-second");
    assert_ne!(
        first["obligation"]["attemptId"],
        second["obligation"]["attemptId"]
    );
    assert_eq!(files(&store.join("events")), start);
    let a = success(&run("resume", &initial));
    let settled = capture_ledger_snapshot(&store, &case, "initial-settled");
    check_spent(&first, &settled);
    check_spent(&second, &settled);
    assert_eq!(files(&store.join("operations")), plans);
    let cursor = read_cursor(&home, &repo, &a);

    let observation: Vec<String> = [
        "observation",
        "add",
        "--repo",
        repo.to_str().unwrap(),
        "--review-cursor",
        &cursor,
        "--track",
        "agent:review",
        "--title",
        "Verify checksum",
        "--sign-key",
        key.to_str().unwrap(),
        "--idempotency-key",
        "observation-on-a",
        "--format",
        "json",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let pending = cut("resume-cut-after-intent", &observation, "observation-cut");
    let original_plan = files(&store.join("operations"));
    let output = run("resume", &observation);
    let obs = success(&output);
    assert_eq!(obs["revisionId"], a["revision"]["revisionId"]);
    let settled = capture_ledger_snapshot(&store, &case, "observation-settled");
    check_spent(&pending, &settled);
    let duplicate = run("resume", &observation);
    assert_eq!(success(&duplicate)["eventsExisting"], 1);
    assert_eq!(ack(&output)["attemptId"], ack(&duplicate)["attemptId"]);
    assert_eq!(files(&store.join("operations")), original_plan);

    let cursor = read_cursor(&home, &repo, &a);
    std::fs::write(repo.join("actual.txt"), NEW_LINE).unwrap();
    let cmd = advance_args(&repo, &key, "replace-a", &cursor, "replace");
    cut("resume-cut-after-presence", &cmd, "proposal-present");
    let plans = files(&store.join("operations"));
    let pending = cut("resume-cut-after-intent", &cmd, "membership-cut");
    let present = cut("resume-cut-after-presence", &cmd, "membership-present");
    assert_eq!(pending["obligation"]["key"], present["obligation"]["key"]);
    let relation = cut("resume-cut-after-intent", &cmd, "relation-cut");
    let b = success(&run("resume", &cmd));
    assert_eq!(b["complete"], true);
    assert_ne!(b["revision"]["revisionId"], a["revision"]["revisionId"]);
    let settled = capture_ledger_snapshot(&store, &case, "advance-settled");
    check_spent(&pending, &settled);
    check_spent(&relation, &settled);
    let events = files(&store.join("events"));
    let again = success(&run("resume", &cmd));
    for (first, duplicate) in b["events"]
        .as_array()
        .unwrap()
        .iter()
        .zip(again["events"].as_array().unwrap())
    {
        assert_eq!(duplicate["outcome"], "existing");
        assert_eq!(
            duplicate["appendAcknowledgement"]["attemptId"],
            first["appendAcknowledgement"]["attemptId"]
        );
    }
    assert_eq!(files(&store.join("events")), events);
    assert_eq!(files(&store.join("operations")), plans);
}

fn capture_a(repo: &Path, key: &Path, home: &Path) -> Value {
    success(&invoke(
        home,
        PROFILE,
        &owned(
            "resume",
            &capture_args(repo, key, "original-a", &"71".repeat(32)),
        ),
    ))
}

fn observe_a(case: &Path, home: &Path, store: &Path, a: &Value) -> Value {
    observe(case, home, store, a, false)
}

fn observe(case: &Path, home: &Path, store: &Path, a: &Value, peer: bool) -> Value {
    let (input, signer, output, receipt_name, attempt) = if peer {
        (
            "capture-b.json",
            "sign_captured_peer_observation",
            "observation-b.json",
            "observation-b-receipt.json",
            "d",
        )
    } else {
        (
            "capture-a.json",
            "sign_captured_observation",
            "observation.json",
            "observation-receipt.json",
            "e",
        )
    };
    use sha2::{Digest as _, Sha256};
    save(case.join(input), a);
    let library = PathBuf::from(std::env::var_os("POINTBREAK_CONSUMER_LIBTEST").unwrap());
    assert_eq!(
        format!("{:x}", Sha256::digest(std::fs::read(&library).unwrap())),
        std::env::var("POINTBREAK_CONSUMER_LIBTEST_SHA256").unwrap()
    );
    let signed = Command::new(library)
        .env_clear()
        .env("HOME", home)
        .env("POINTBREAK_CONSUMER_FIXTURE", case)
        .args([
            "--exact",
            &format!("session::append_progress::inspector_fixture::{signer}"),
            "--ignored",
        ])
        .output()
        .unwrap();
    assert!(
        signed.status.success()
            && String::from_utf8_lossy(&signed.stdout).contains("1 passed; 0 failed"),
        "{signed:?}"
    );
    let event: Value = serde_json::from_slice(&std::fs::read(case.join(output)).unwrap()).unwrap();
    assert_eq!(
        event["payload"]["target"]["revisionId"],
        a["revision"]["revisionId"]
    );
    let receipt = success(&invoke_private_json(
        home,
        "__owned-append-v1",
        json!({
            "version":1,"root":store,"requestId":"1".repeat(64),"enrollmentActor":"actor:consumer-test",
            "operation":{"kind":"append","attemptId":attempt.repeat(64),"event":event}
        }),
    ));
    assert_eq!(receipt["finalized"], true);
    assert_eq!(receipt["outcome"], "created");
    save(case.join(receipt_name), &receipt);
    event
}

#[test]
#[ignore = "requires an assigned empty macOS fixture and exact feature-enabled binaries"]
fn interrupted_retry_preserves_signed_events_and_exact_evidence() {
    interrupted_retry("replace", "pointbreak.owned-replacement-plan.v1", 3);
}

#[test]
#[ignore = "requires an assigned empty macOS fixture and exact feature-enabled binaries"]
fn interrupted_parallel_retry_preserves_both_revisions_and_signed_evidence() {
    interrupted_retry("parallel", "pointbreak.owned-parallel-plan.v1", 2);
}

fn interrupted_retry(intent: &str, schema: &str, event_count: usize) {
    let line_b = if intent == "parallel" {
        "parallel B includes independent checksum verification\n"
    } else {
        NEW_LINE
    };
    let parent = assigned_parent();
    let case = parent.join("subject");
    let (repo, home, key) = fixture(&case, PROFILE);
    let store = repo.join(".git/pointbreak");
    let a = capture_a(&repo, &key, &home);
    let event = observe_a(&case, &home, &store, &a);
    let cursor = read_cursor(&home, &repo, &a);
    let before = files(&store.join("events"));
    std::fs::write(repo.join("actual.txt"), line_b).unwrap();
    let op = format!("{intent}-b");
    let cmd = advance_args(&repo, &key, &op, &cursor, intent);
    let cut = invoke(&home, PROFILE, &owned("resume-cut-after-presence", &cmd));
    assert_eq!(cut.status.code(), Some(79), "{cut:?}");
    let partial = files(&store.join("events"));
    assert_eq!(partial.len(), before.len() + 1);
    let pending = capture_ledger_snapshot(&store, &case, "after-cut");
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    let plans = files(&store.join("operations"));
    let wrapped: Value = plans
        .values()
        .map(|v| serde_json::from_slice::<Value>(v).unwrap())
        .find(|p| p["schema"] == schema)
        .unwrap();
    let frozen = wrapped["plan"]["events"].as_array().unwrap();
    assert_eq!(frozen.len(), event_count);
    assert_eq!(frozen[0]["eventType"], "t:02");
    assert_eq!(frozen[1]["eventType"], "t:18");
    assert!(frozen.iter().all(|e| e["signature"].is_object()));
    let other_intent = if intent == "parallel" {
        "replace"
    } else {
        "parallel"
    };
    let mut alternate = cmd.clone();
    let flag = alternate.iter().position(|arg| arg == "--advance").unwrap();
    alternate[flag + 1] = other_intent.to_owned();
    let wrong = invoke(&home, PROFILE, &owned("resume", &alternate));
    assert!(
        !wrong.status.success()
            && String::from_utf8_lossy(&wrong.stderr).contains("different inputs"),
        "{wrong:?}"
    );
    assert_eq!(files(&store.join("events")), partial);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(
        capture_ledger_snapshot(&store, &case, "after-wrong-intent"),
        pending
    );
    std::fs::write(
        repo.join("actual.txt"),
        "source moved during interrupted operation\n",
    )
    .unwrap();
    let changed = invoke(&home, PROFILE, &owned("resume", &cmd));
    assert!(
        !changed.status.success() && String::from_utf8_lossy(&changed.stderr).contains("source"),
        "{changed:?}"
    );
    assert_eq!(
        capture_ledger_snapshot(&store, &case, "after-refusal"),
        pending
    );
    assert_eq!(files(&store.join("events")), partial);
    std::fs::write(repo.join("actual.txt"), line_b).unwrap();
    let counts = case.join("retry-counts.json");
    let b = success(&invoke(
        &home,
        PROFILE,
        &owned("resume", &counted(cmd.clone(), &counts)),
    ));
    no_history_work(&counts, 1);
    assert_eq!(b["complete"], true);
    assert_eq!(b["changeId"], a["changeId"]);
    assert_ne!(b["revision"]["revisionId"], a["revision"]["revisionId"]);
    assert_ne!(
        b["revision"]["objectArtifactContentHash"],
        a["revision"]["objectArtifactContentHash"]
    );
    let carriers = files(&store.join("events"));
    assert_eq!(carriers.len(), before.len() + event_count);
    for (path, bytes) in partial {
        assert_eq!(carriers.get(&path), Some(&bytes));
    }
    let settled = capture_ledger_snapshot(&store, &case, "after-retry");
    assert_eq!(settled["phase"], "SETTLED_PRESENT");
    let obligation = &pending["obligation"];
    let original = &settled["receipts"][obligation["key"].as_str().unwrap()];
    assert_eq!(original["originalAttempt"], obligation["attemptId"]);
    assert_eq!(original["storedSha256"], obligation["expectedSha256"]);
    assert_eq!(original["sequence"], obligation["nextHead"]);
    let receipts = b["events"].as_array().unwrap();
    assert_eq!(receipts.len(), event_count);
    for (i, (f, r)) in frozen.iter().zip(receipts).enumerate() {
        assert!(
            carriers
                .values()
                .any(|bytes| serde_json::from_slice::<Value>(bytes).unwrap() == *f)
        );
        assert_eq!(f["idempotencyKey"], r["idempotencyKey"]);
        assert_eq!(r["outcome"], if i == 0 { "existing" } else { "created" });
        assert_eq!(r["appendAcknowledgement"]["appendSettlement"], "confirmed");
        assert_eq!(
            r["appendAcknowledgement"]["attemptId"],
            settled["receipts"][r["idempotencyKey"].as_str().unwrap()]["originalAttempt"]
        );
    }
    let repeated = success(&invoke(&home, PROFILE, &owned("resume", &cmd)));
    assert_eq!(repeated["revision"], b["revision"]);
    assert!(
        repeated["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["outcome"] == "existing")
    );
    assert_eq!(files(&store.join("events")), carriers);
    assert_eq!(
        capture_ledger_snapshot(&store, &case, "after-duplicate"),
        settled
    );
    assert_eq!(files(&store.join("operations")), plans);
    refused_without_effect(&home, &store, data_request(&repo, "read_changes"), "stale");
    save(case.join("capture-b.json"), &b);
    let reference = |r: &Value, line: &str| json!({"changeId":r["changeId"],"revisionId":r["revision"]["revisionId"],"objectId":r["revision"]["objectId"],"artifactHash":r["revision"]["objectArtifactContentHash"],"capturedLine":line});
    save(
        case.join(if intent == "parallel" {
            "parallel.json"
        } else {
            "replacement.json"
        }),
        &json!({
            "A":reference(&a,"real source capture"), "B":reference(&b,line_b.trim_end()),"filePath":"actual.txt",
            "evidence":[{"family":"observation","marker":event["payload"]["title"],"id":event["payload"]["observationId"],"recordingEventId":event["eventId"]}]
        }),
    );
}

#[test]
#[ignore = "requires an assigned empty macOS fixture"]
fn intervening_writer_invalidates_incomplete_replacement() {
    intervening_writer("replace");
}

#[test]
#[ignore = "requires an assigned empty macOS fixture"]
fn intervening_writer_invalidates_incomplete_parallel_capture() {
    intervening_writer("parallel");
}

#[test]
#[ignore = "requires an assigned empty macOS fixture"]
fn intervening_writer_preserves_published_membership_and_relations() {
    let parent = assigned_parent();
    for consolidate in [false, true] {
        let case = parent.join(if consolidate {
            "between-relations"
        } else {
            "after-membership"
        });
        let (repo, home, key) = fixture(&case, PROFILE);
        let store = repo.join(".git/pointbreak");
        let a = capture_a(&repo, &key, &home);
        let source = repo.join("actual.txt");
        let mut cursor = read_cursor(&home, &repo, &a);
        let b = if consolidate {
            std::fs::write(&source, "parallel predecessor B\n").unwrap();
            let parallel = advance_args(&repo, &key, "peer", &cursor, "parallel");
            let b = success(&invoke(&home, PROFILE, &owned("resume", &parallel)));
            cursor = read_cursor(&home, &repo, &a);
            Some(b)
        } else {
            None
        };
        let mut replace = advance_args(&repo, &key, "successor", &cursor, "replace");
        if let Some(b) = &b {
            replace.extend([
                "--predecessor".into(),
                b["revision"]["revisionId"].as_str().unwrap().into(),
                "--predecessor-artifact-hash".into(),
                b["revision"]["objectArtifactContentHash"]
                    .as_str()
                    .unwrap()
                    .into(),
            ]);
        }
        std::fs::write(&source, NEW_LINE).unwrap();
        let mut writer = SteppedCapture::start(&case, &home, PROFILE, &replace);
        let applied = if consolidate { 3 } else { 2 };
        for i in 1..=applied {
            writer.step(i, false);
            if i < applied {
                writer.proceed();
            }
        }
        let plan = files(&store.join("operations"))
            .values()
            .map(|bytes| serde_json::from_slice::<Value>(bytes).unwrap())
            .find(|plan| plan["plan"]["operationId"] == "change-operation:successor")
            .unwrap();
        let events = plan["plan"]["events"].as_array().unwrap();
        assert_eq!(events.len(), applied + 1);
        let edge = &events.last().unwrap()["payload"];
        let successor = edge["successor"]["revisionId"].as_str().unwrap();
        let predecessor = edge["predecessor"]["revisionId"].as_str().unwrap();

        // An unrelated Change declaration advances the same ledger between records.
        let other = args(&repo, &key, "other-change", &"74".repeat(32));
        success(&invoke(&home, PROFILE, &owned("resume", &other)));
        let stable = files(&store.join("events"));
        writer.proceed();
        writer.step(applied, true);
        writer.proceed();
        let stopped = writer.finish(&case);
        assert!(
            !stopped.status.success()
                && String::from_utf8_lossy(&stopped.stderr).contains("boundary changed")
        );
        let retry = invoke(&home, PROFILE, &owned("resume", &replace));
        assert!(
            !retry.status.success()
                && String::from_utf8_lossy(&retry.stderr).contains("boundary changed")
        );
        assert_eq!(files(&store.join("events")), stable);
        success(&invoke_data(&home, data_request(&repo, "rebuild")));
        let doc = success(&invoke_data(&home, data_request(&repo, "read_changes")));
        let change = doc["changes"]["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["changeId"] == a["changeId"])
            .unwrap();
        let current: std::collections::BTreeSet<_> = change["currentRevisionRefs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["revisionId"].as_str().unwrap())
            .collect();
        assert_eq!(current, [successor, predecessor].into_iter().collect());
    }
}

fn intervening_writer(intent: &str) {
    let parent = assigned_parent();
    let case = parent.join("race");
    let (repo, home, key) = fixture(&case, PROFILE);
    let store = repo.join(".git/pointbreak");
    let a = capture_a(&repo, &key, &home);
    let cursor = read_cursor(&home, &repo, &a);
    std::fs::write(repo.join("actual.txt"), NEW_LINE).unwrap();
    let b = advance_args(&repo, &key, "interrupted", &cursor, intent);
    let mut writer = SteppedCapture::start(&case, &home, PROFILE, &b);
    writer.step(1, false);
    std::fs::write(repo.join("actual.txt"), "independent competing capture C\n").unwrap();
    let c = success(&invoke(
        &home,
        PROFILE,
        &owned(
            "resume",
            &capture_args(&repo, &key, "competing-c", &"71".repeat(32)),
        ),
    ));
    assert_eq!(c["complete"], true);
    assert_eq!(c["changeId"], a["changeId"]);
    std::fs::write(repo.join("actual.txt"), NEW_LINE).unwrap();
    let immutable = files(&store.join("events"));
    writer.proceed();
    writer.step(1, true);
    writer.proceed();
    let stopped = writer.finish(&case);
    assert!(
        !stopped.status.success()
            && String::from_utf8_lossy(&stopped.stderr).contains("boundary changed"),
        "{stopped:?}"
    );
    let retry = invoke(&home, PROFILE, &owned("resume", &b));
    assert!(
        !retry.status.success()
            && String::from_utf8_lossy(&retry.stderr).contains("boundary changed"),
        "{retry:?}"
    );
    success(&invoke_data(&home, data_request(&repo, "rebuild")));
    let plans = files(&store.join("operations"));
    let stale = invoke(
        &home,
        PROFILE,
        &owned(
            "resume",
            &advance_args(&repo, &key, "stale", &cursor, intent),
        ),
    );
    assert!(!stale.status.success(), "{stale:?}");
    assert_eq!(files(&store.join("events")), immutable);
    assert_eq!(files(&store.join("operations")), plans);
}

#[test]
#[ignore = "requires an assigned empty macOS fixture"]
fn completed_retry_distinguishes_later_work_from_pending_work() {
    let parent = assigned_parent();
    let case = parent.join("completed");
    let (repo, home, key) = fixture(&case, PROFILE);
    let store = repo.join(".git/pointbreak");
    let a = capture_a(&repo, &key, &home);
    let cursor = read_cursor(&home, &repo, &a);
    std::fs::write(repo.join("actual.txt"), NEW_LINE).unwrap();
    let b = advance_args(&repo, &key, "finished", &cursor, "replace");
    let first = success(&invoke(&home, PROFILE, &owned("resume", &b)));
    assert_eq!(first["complete"], true);

    let other = args(&repo, &key, "foreign-obligation", &"74".repeat(32));
    let cut = invoke(&home, PROFILE, &owned("resume-cut-after-presence", &other));
    assert_eq!(cut.status.code(), Some(79), "{cut:?}");
    let before = capture_ledger_snapshot(&store, &case, "foreign-pending");
    let refused = invoke(&home, PROFILE, &owned("resume", &b));
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("foreign pending"),
        "{refused:?}"
    );
    assert_eq!(
        before,
        capture_ledger_snapshot(&store, &case, "foreign-still-pending")
    );
    success(&invoke(&home, PROFILE, &owned("resume", &other)));
    let immutable = files(&store.join("events"));
    let later = success(&invoke(&home, PROFILE, &owned("resume", &b)));
    assert_eq!(first["revision"], later["revision"]);
    assert!(
        later["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["outcome"] == "existing")
    );
    assert_eq!(files(&store.join("events")), immutable);
}

#[path = "enrolled_consolidation.rs"]
mod consolidation;

#[path = "enrolled_observation.rs"]
mod observation;
