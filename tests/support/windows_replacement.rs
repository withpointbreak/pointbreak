//! Interrupted repository-backed advances followed by exact Inspector reads.
use serde_json::json;

use super::*;

struct AdvanceCase {
    intent: &'static str,
    operation: &'static str,
    summary: &'static str,
    source: &'static str,
    schema: &'static str,
    event_count: usize,
    receipt: &'static str,
    inspector: &'static str,
}

fn request(f: &Fixture, name: &str, entry: &str, body: Value) -> Value {
    let mut cmd = f.product();
    cmd.arg(entry);
    parse(&f.execute(name, cmd, Some(&body), 0))
}

fn observe(f: &Fixture, receipt: &Value, peer: bool) -> Value {
    let (capture_name, signer_name, event_name, attempt) = if peer {
        (
            "capture-b.json",
            "sign_captured_peer_observation",
            "observation-b.json",
            "d",
        )
    } else {
        (
            "capture-a.json",
            "sign_captured_observation",
            "observation.json",
            "e",
        )
    };
    let side = if peer { "b" } else { "a" };
    let parent = f.home.parent().unwrap().canonicalize().unwrap();
    fs::write(
        parent.join(capture_name),
        serde_json::to_vec(receipt).unwrap(),
    )
    .unwrap();
    let library = PathBuf::from(std::env::var_os("POINTBREAK_CONSUMER_LIBTEST").unwrap());
    let mut signer = f.command(&library);
    signer.env("POINTBREAK_CONSUMER_FIXTURE", &parent).args([
        "--exact",
        &format!("session::append_progress::inspector_fixture::{signer_name}"),
        "--ignored",
    ]);
    assert!(
        f.execute(&format!("sign-observation-{side}"), signer, None, 0)
            .contains("1 passed; 0 failed")
    );
    let event: Value = serde_json::from_slice(&fs::read(parent.join(event_name)).unwrap()).unwrap();
    assert_eq!(event["signature"]["alg"], "ed25519");
    assert_eq!(
        event["payload"]["target"]["revisionId"],
        receipt["revision"]["revisionId"]
    );
    let appended = request(
        f,
        &format!("append-observation-{side}"),
        "__owned-append-v1",
        json!({
            "version":1,"root":f.repo.join(".git/pointbreak"),"requestId":"1".repeat(64),
            "enrollmentActor":"actor:consumer-test",
            "operation":{"kind":"append","attemptId":attempt.repeat(64),"event":event}
        }),
    );
    assert_eq!(appended["finalized"], true);
    assert_eq!(appended["outcome"], "created");
    fs::write(
        f.evidence.join(format!("observation-{side}.json")),
        serde_json::to_vec_pretty(&event).unwrap(),
    )
    .unwrap();
    event
}

fn advance_command(
    f: &Fixture,
    case: &AdvanceCase,
    mode: &str,
    cursor: &str,
    intent: &str,
) -> Command {
    let mut cmd = f.product();
    cmd.args([
        "__owned-change-v1",
        &"1".repeat(64),
        mode,
        "change",
        "capture",
        "--repo",
    ])
    .arg(&f.repo)
    .args([
        "--operation-id",
        case.operation,
        "--cursor",
        cursor,
        "--advance",
        intent,
        "--include-untracked",
        "--summary",
        case.summary,
        "--sign-key",
    ])
    .arg(&f.key)
    .args(["--format", "json"]);
    cmd
}

#[test]
#[ignore = "requires the bound normal Windows owner console, Edge and one fresh NTFS fixture"]
fn interrupted_retry_keeps_review_evidence_on_a_and_shows_b_as_current() {
    interrupted_retry(REPLACE);
}

#[test]
#[ignore = "requires the bound normal Windows owner console, Edge and one fresh NTFS fixture"]
fn interrupted_parallel_retry_keeps_both_current_and_review_evidence_on_a() {
    interrupted_retry(PARALLEL);
}

const REPLACE: AdvanceCase = AdvanceCase {
    intent: "replace",
    operation: "change-operation:ntfs-replace-b",
    summary: "replacement B",
    source: "replacement B includes checksum verification\n",
    schema: "pointbreak.owned-replacement-plan.v1",
    event_count: 3,
    receipt: "replacement-b",
    inspector: "Replacement",
};

const PARALLEL: AdvanceCase = AdvanceCase {
    intent: "parallel",
    operation: "change-operation:ntfs-parallel-b",
    summary: "parallel B",
    source: "parallel B includes independent checksum verification\n",
    schema: "pointbreak.owned-parallel-plan.v1",
    event_count: 2,
    receipt: "parallel-b",
    inspector: "Parallel",
};

fn rebuilt_cursor(f: &Fixture, a: &Value, label: &str) -> String {
    let data = |name: &str, operation: Value| {
        request(
            f,
            name,
            "__owned-data-v1",
            json!({
                "version":1,"repository":f.repo,"requestId":"1".repeat(64),
                "enrollmentActor":"actor:consumer-test","operation":operation
            }),
        )
    };
    data(&format!("rebuild-{label}"), json!("rebuild"));
    let selection = data(
        &format!("cursor-{label}"),
        json!({"review_cursor":{
            "changeId":a["changeId"],"revisionId":a["revision"]["revisionId"]
        }}),
    );
    selection["reviewCursor"]["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn interrupted_retry(case: AdvanceCase) {
    let (f, a) = captured_current_fixture();
    let store = f.repo.join(".git/pointbreak");
    observe(&f, &a, false);
    let cursor = rebuilt_cursor(&f, &a, "a");
    let source = f.repo.join("actual.txt");
    let before = files(&store.join("events"));
    fs::write(&source, case.source).unwrap();
    let run = |name: &str, mode: &str, intent: &str, exit| {
        f.execute(
            name,
            advance_command(&f, &case, mode, &cursor, intent),
            None,
            exit,
        )
    };
    run("interrupt-b", "resume-cut-after-presence", case.intent, 79);

    let snapshot = |name| owned_capture_ledger::capture_ledger_snapshot(&store, &f.evidence, name);
    let partial = files(&store.join("events"));
    let plans = files(&store.join("operations"));
    let artifacts = files(&store.join("artifacts/objects"));
    let retained = plans
        .values()
        .map(|v| serde_json::from_slice::<Value>(v).unwrap())
        .find(|v| v["schema"] == case.schema)
        .unwrap();
    assert!(retained["signature"].is_string());
    let frozen = retained["plan"]["events"].as_array().unwrap();
    assert_eq!(frozen.len(), case.event_count);
    assert_eq!(frozen[0]["eventType"], "t:02");
    assert_eq!(frozen[1]["eventType"], "t:18");
    assert!(frozen.iter().all(|e| e["signature"]["alg"] == "ed25519"));
    assert_eq!(partial.len(), before.len() + 1);
    assert!(before.iter().all(|(p, b)| partial.get(p) == Some(b)));
    let first = partial
        .iter()
        .find(|(p, _)| !before.contains_key(*p))
        .unwrap()
        .1;
    assert_eq!(serde_json::from_slice::<Value>(first).unwrap(), frozen[0]);
    let pending = snapshot("after-cut");
    let obligation = &pending["obligation"];
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    assert_eq!(obligation["key"], frozen[0]["idempotencyKey"]);
    assert_eq!(
        obligation["expectedSha256"],
        format!("{:x}", Sha256::digest(first))
    );

    let other_intent = if case.intent == "parallel" {
        "replace"
    } else {
        "parallel"
    };
    assert!(run("refuse-intent", "resume", other_intent, 2).contains("different inputs"));
    assert_eq!(snapshot("after-wrong-intent"), pending);
    assert_eq!(files(&store.join("events")), partial);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);

    fs::write(&source, "different working input during retry\n").unwrap();
    assert!(run("refuse-drift", "resume", case.intent, 2).contains("source"));
    assert_eq!(snapshot("after-refusal"), pending);
    assert_eq!(files(&store.join("events")), partial);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    fs::write(&source, case.source).unwrap();
    let b = parse(&run(case.receipt, "resume", case.intent, 0));
    assert_eq!(b["complete"], true);
    assert_eq!(b["changeId"], a["changeId"]);
    assert_ne!(b["revision"]["revisionId"], a["revision"]["revisionId"]);
    assert_ne!(
        b["revision"]["objectArtifactContentHash"],
        a["revision"]["objectArtifactContentHash"]
    );
    let settled = snapshot("after-retry");
    assert_eq!(settled["phase"], "SETTLED_PRESENT");
    let original = &settled["receipts"][obligation["key"].as_str().unwrap()];
    for (stored, expected) in [
        ("originalAttempt", "attemptId"),
        ("storedLength", "expectedLength"),
        ("storedSha256", "expectedSha256"),
        ("sequence", "nextHead"),
    ] {
        assert!(!original[stored].is_null());
        assert_eq!(original[stored], obligation[expected]);
    }
    let complete = files(&store.join("events"));
    assert_eq!(complete.len(), before.len() + case.event_count);
    assert!(partial.iter().all(|(p, v)| complete.get(p) == Some(v)));
    let receipts = b["events"].as_array().unwrap();
    assert_eq!(receipts.len(), case.event_count);
    for (i, (e, r)) in frozen.iter().zip(receipts).enumerate() {
        let key = e["idempotencyKey"].as_str().unwrap();
        let file = store
            .join("events")
            .join(format!("{:x}.json", Sha256::digest(key.as_bytes())));
        assert_eq!(
            serde_json::from_slice::<Value>(&complete[&file]).unwrap(),
            *e
        );
        assert_eq!(r["eventId"], e["eventId"]);
        assert_eq!(r["outcome"], if i == 0 { "existing" } else { "created" });
        assert_eq!(r["appendAcknowledgement"]["appendSettlement"], "confirmed");
        assert_eq!(
            r["appendAcknowledgement"]["attemptId"],
            settled["receipts"][key]["originalAttempt"]
        );
    }
    let duplicate = parse(&run("duplicate-b", "resume", case.intent, 0));
    assert_eq!(duplicate["revision"], b["revision"]);
    let repeated = duplicate["events"].as_array().unwrap();
    assert_eq!(repeated.len(), case.event_count);
    for (r, earlier) in repeated.iter().zip(receipts) {
        assert_eq!(r["outcome"], "existing");
        assert_eq!(r["eventId"], earlier["eventId"]);
        assert_eq!(
            r["appendAcknowledgement"]["attemptId"],
            earlier["appendAcknowledgement"]["attemptId"]
        );
    }
    assert_eq!(snapshot("after-duplicate"), settled);
    println!(
        "PASS interrupted {} retry reused the signed plan and original attempt; duplicate created no Revision",
        case.intent
    );
    assert_eq!(files(&store.join("events")), complete);
    let paths: Vec<_> = complete
        .keys()
        .chain(plans.keys())
        .chain(artifacts.keys())
        .cloned()
        .collect();
    let identities = ids(&paths);
    run_current_inspector(Some(case.inspector));
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    assert_eq!(files(&store.join("events")), complete);
    assert_eq!(snapshot("after-inspector"), settled);
    assert_eq!(ids(&paths), identities);
    println!(
        "PASS signed event, plan and artifact bytes, NTFS identities, and original settlement preserved"
    );
}

#[path = "windows_consolidation.rs"]
mod consolidation;

#[path = "windows_observation.rs"]
mod observation;
