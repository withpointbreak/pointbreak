//! A real reviewer signs A, retries the original NTFS append, and reads A after replacement.
use super::*;

#[test]
#[ignore = "requires the normal Windows owner console, bound Edge and a fresh NTFS fixture"]
fn interrupted_observation_add_retains_original_attempt_and_evidence_on_a() {
    let (f, a) = captured_current_fixture();
    let store = f.repo.join(".git/pointbreak");
    let snapshot = |name| owned_capture_ledger::capture_ledger_snapshot(&store, &f.evidence, name);
    let cursor = rebuilt_cursor(&f, &a, "a");
    let reviewer = pointbreak::keys::generate_key_in(
        &f.home.join("keys"),
        &pointbreak::keys::KeyName::parse("reviewer").unwrap(),
    )
    .unwrap();
    let key = reviewer.private_key_path();
    let title = "Verify the checksum on revision A";
    let request_key = "checksum-review";
    let record = |name: &str, mode: &str, signing_key: &Path, text: &str, request: &str, exit| {
        let mut command = f.product();
        command
            .args([
                "__owned-change-v1",
                &"1".repeat(64),
                mode,
                "observation",
                "add",
                "--repo",
            ])
            .arg(&f.repo)
            .args([
                "--review-cursor",
                &cursor,
                "--track",
                "agent:review",
                "--title",
                text,
                "--idempotency-key",
                request,
                "--sign-key",
            ])
            .arg(signing_key)
            .args(["--format", "json"]);
        f.execute(name, command, None, exit)
    };
    let before = files(&store.join("events"));
    let prior_plans = files(&store.join("operations"));
    record(
        "interrupt-observation",
        "resume-cut-after-presence",
        key,
        title,
        request_key,
        79,
    );

    let partial = files(&store.join("events"));
    let plans = files(&store.join("operations"));
    assert_eq!(partial.len(), before.len() + 1);
    assert!(before.iter().all(|(p, v)| partial.get(p) == Some(v)));
    assert_eq!(plans.len(), prior_plans.len() + 1);
    assert!(prior_plans.iter().all(|(p, v)| plans.get(p) == Some(v)));
    let (event_path, bytes) = partial
        .iter()
        .find(|(p, _)| !before.contains_key(*p))
        .unwrap();
    let event: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(event["eventType"], "t:03");
    assert_eq!(event["signer"], reviewer.signer_id().as_str());
    assert_eq!(event["signature"]["alg"], "ed25519");
    assert_eq!(event["payload"]["title"], title);
    assert_eq!(
        event["payload"]["target"]["revisionId"],
        a["revision"]["revisionId"]
    );
    fs::write(f.evidence.join("observation-a.json"), bytes).unwrap();
    let (plan_path, plan_bytes) = plans
        .iter()
        .find(|(p, _)| !prior_plans.contains_key(*p))
        .unwrap();
    let plan: Value = serde_json::from_slice(plan_bytes).unwrap();
    assert_eq!(plan["schema"], "pointbreak.owned-observation-plan.v1");
    assert_eq!(plan["event"], event);
    assert_eq!(plan["cursor"], cursor);
    assert!(plan["anchor"].is_object() && plan["signature"].is_string());
    let original_paths = [event_path.clone(), plan_path.clone()];
    let original_ids = ids(&original_paths);
    let pending = snapshot("observation-after-cut");
    let obligation = &pending["obligation"];
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    assert_eq!(obligation["key"], event["idempotencyKey"]);
    assert_eq!(obligation["expectedLength"], bytes.len());
    assert_eq!(
        obligation["expectedSha256"],
        format!("{:x}", Sha256::digest(bytes))
    );
    assert!(
        record(
            "wrong-title",
            "resume",
            key,
            "A different observation",
            request_key,
            2
        )
        .contains("inputs differ")
    );
    assert!(
        record("wrong-signer", "resume", &f.key, title, request_key, 2).contains("signer differs")
    );
    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(plan_path)
        .unwrap();
    let refused = record("blocked-flush", "resume", key, title, request_key, 2);
    assert!(
        refused.contains("NTFS repository handle") && refused.contains("os error 32"),
        "{refused}"
    );
    drop(held);
    assert_eq!(snapshot("after-refusals"), pending);
    for name in ["observation-retry", "observation-duplicate"] {
        let result = parse(&record(name, "resume", key, title, request_key, 0));
        assert_eq!(result["eventsCreated"], 0);
        assert_eq!(result["eventsExisting"], 1);
        assert_eq!(result["revisionId"], a["revision"]["revisionId"]);
        assert_eq!(result["eventId"], event["eventId"]);
        assert_eq!(result["observationId"], event["payload"]["observationId"]);
        let stderr = fs::read_to_string(f.evidence.join(format!("{name}.stderr"))).unwrap();
        let ack = parse(
            stderr
                .lines()
                .find_map(|line| line.strip_prefix("private-change-ack: "))
                .unwrap(),
        );
        assert_eq!(ack["authorityOutcome"], "existing");
        assert_eq!(ack["appendSettlement"], "confirmed");
        assert_eq!(ack["attemptId"], obligation["attemptId"]);
        assert_eq!(files(&store.join("events")), partial);
        assert_eq!(files(&store.join("operations")), plans);
        assert_eq!(ids(&original_paths), original_ids);
    }
    let settled = snapshot("observation-settled");
    assert_eq!(settled["phase"], "SETTLED_PRESENT");
    let obs_key = obligation["key"].as_str().unwrap();
    let receipt = &settled["receipts"][obs_key];
    for (field, pending_field) in [
        ("originalAttempt", "attemptId"),
        ("storedLength", "expectedLength"),
        ("storedSha256", "expectedSha256"),
        ("sequence", "nextHead"),
    ] {
        assert!(!receipt[field].is_null());
        assert_eq!(receipt[field], obligation[pending_field]);
    }
    println!(
        "PASS signed observation on A resumed the original NTFS attempt after interruption; duplicate created no event"
    );
    let token = rebuilt_cursor(&f, &a, "observed-a");
    fs::write(f.repo.join("actual.txt"), REPLACE.source).unwrap();
    let b = parse(&f.execute(
        REPLACE.receipt,
        advance_command(&f, &REPLACE, "resume", &token, REPLACE.intent),
        None,
        0,
    ));
    assert_eq!(b["complete"], true);
    assert_eq!(b["changeId"], a["changeId"]);
    assert_ne!(b["revision"]["revisionId"], a["revision"]["revisionId"]);
    let events = files(&store.join("events"));
    let final_plans = files(&store.join("operations"));
    let artifacts = files(&store.join("artifacts/objects"));
    let paths: Vec<_> = events
        .keys()
        .chain(final_plans.keys())
        .chain(artifacts.keys())
        .cloned()
        .collect();
    let identities = ids(&paths);
    let completed = snapshot("before-inspector");
    assert_eq!(&completed["receipts"][obs_key], receipt);
    run_current_inspector(Some("ObservationAdd"));
    assert_eq!(ids(&original_paths), original_ids);
    assert_eq!(fs::read(event_path).unwrap(), *bytes);
    assert_eq!(fs::read(plan_path).unwrap(), *plan_bytes);
    // Refresh the published NTFS interval before exercising a fresh stale writer.
    rebuilt_cursor(&f, &b, "current-b");
    let stale = record(
        "stale-writer",
        "resume",
        key,
        title,
        "new-observation-on-old-cursor",
        2,
    );
    assert!(stale.contains("change_graph_stale"), "{stale}");
    assert_eq!(snapshot("after-stale-writer"), completed);
    assert_eq!(files(&store.join("operations")), final_plans);
    assert_eq!(files(&store.join("events")), events);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    assert_eq!(ids(&paths), identities);
    println!(
        "PASS stale observation refused and signed bytes, NTFS identities and original settlement preserved"
    );
}
