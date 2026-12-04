//! Resume a consolidation with the first supersession durable and the second still missing.
use super::*;

const CONSOLIDATE: AdvanceCase = AdvanceCase {
    intent: "replace",
    operation: "change-operation:ntfs-consolidate-c",
    summary: "consolidated C",
    source: "consolidated C verifies both checksums\n",
    schema: "pointbreak.owned-consolidation-plan.v1",
    event_count: 4,
    receipt: "consolidation-c",
    inspector: "Consolidation",
};

fn exact(receipt: &Value) -> Value {
    let r = &receipt["revision"];
    json!({"revisionId":r["revisionId"],"objectArtifactContentHash":r["objectArtifactContentHash"]})
}

#[test]
#[ignore = "requires the bound normal Windows owner console, Edge and one fresh NTFS fixture"]
fn interrupted_retry_keeps_only_c_current_and_evidence_on_each_predecessor() {
    let (f, a) = captured_current_fixture();
    let store = f.repo.join(".git/pointbreak");
    let a_fact = observe(&f, &a, false);
    let first_cursor = rebuilt_cursor(&f, &a, "a");
    let source = f.repo.join("actual.txt");
    fs::write(&source, PARALLEL.source).unwrap();
    let b = parse(&f.execute(
        PARALLEL.receipt,
        advance_command(&f, &PARALLEL, "resume", &first_cursor, PARALLEL.intent),
        None,
        0,
    ));
    let b_fact = observe(&f, &b, true);
    assert_ne!(
        a_fact["payload"]["observationId"],
        b_fact["payload"]["observationId"]
    );
    assert_ne!(a_fact["eventId"], b_fact["eventId"]);
    let cursor = rebuilt_cursor(&f, &a, "parallel");
    let run = |name: &str, mode: &str, token: &str, peer: &Value, exit| {
        let mut cmd = advance_command(&f, &CONSOLIDATE, mode, token, CONSOLIDATE.intent);
        cmd.args([
            "--predecessor",
            peer["revisionId"].as_str().unwrap(),
            "--predecessor-artifact-hash",
            peer["objectArtifactContentHash"].as_str().unwrap(),
        ]);
        f.execute(name, cmd, None, exit)
    };
    let snapshot =
        |label: &str| owned_capture_ledger::capture_ledger_snapshot(&store, &f.evidence, label);
    let peer = exact(&b);
    let before = files(&store.join("events"));
    fs::write(&source, CONSOLIDATE.source).unwrap();
    assert!(
        run("stale-cursor", "resume", &first_cursor, &peer, 2).contains("exact current member")
    );
    run(
        "cut-proposal",
        "resume-cut-after-presence",
        &cursor,
        &peer,
        79,
    );
    let pending = snapshot("after-cut");
    let partial = files(&store.join("events"));
    assert_eq!(partial.len(), before.len() + 1);
    assert!(before.iter().all(|(k, v)| partial.get(k) == Some(v)));
    let plans = files(&store.join("operations"));
    let artifacts = files(&store.join("artifacts/objects"));
    let plan = plans
        .values()
        .map(|v| serde_json::from_slice::<Value>(v).unwrap())
        .find(|p| p["schema"] == CONSOLIDATE.schema)
        .unwrap();
    assert!(plan["signature"].is_string());
    let frozen = plan["plan"]["events"].as_array().unwrap();
    assert_eq!(
        frozen
            .iter()
            .map(|e| e["eventType"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["t:02", "t:18", "t:21", "t:21"]
    );
    assert!(frozen.iter().all(|e| e["signature"]["alg"] == "ed25519"));
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    assert_eq!(pending["obligation"]["key"], frozen[0]["idempotencyKey"]);
    let mut wrong = peer.clone();
    wrong["objectArtifactContentHash"] = a["revision"]["objectArtifactContentHash"].clone();
    assert!(
        run("wrong-predecessor", "resume", &cursor, &wrong, 2).contains("exact current member")
    );
    assert_eq!(snapshot("after-wrong-predecessor"), pending);
    fs::write(&source, "changed during retry\n").unwrap();
    assert!(run("wrong-source", "resume", &cursor, &peer, 2).contains("source"));
    assert_eq!(snapshot("after-source-refusal"), pending);
    assert_eq!(files(&store.join("events")), partial);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    fs::write(&source, CONSOLIDATE.source).unwrap();

    // The cut fires on a newly proved event. A retry first settles the pending
    // receipt, reuses its exact prefix, and reaches the next new event.
    let mut obligations = vec![pending["obligation"].clone()];
    for (index, label) in [(1, "cut-membership"), (2, "between-supersessions")] {
        run(label, "resume-cut-after-presence", &cursor, &peer, 79);
        let state = snapshot(&format!("{label}-ledger"));
        assert_eq!(state["phase"], "PROVED_PRESENT");
        assert_eq!(state["obligation"]["key"], frozen[index]["idempotencyKey"]);
        obligations.push(state["obligation"].clone());
        assert_eq!(files(&store.join("events")).len(), before.len() + index + 1);
    }
    let prefix = files(&store.join("events"));
    let c = parse(&run(CONSOLIDATE.receipt, "resume", &cursor, &peer, 0));
    assert_eq!(c["complete"], true);
    assert_eq!(a["changeId"], c["changeId"]);
    assert_eq!(b["changeId"], c["changeId"]);
    for p in [&a, &b] {
        assert_ne!(p["revision"]["revisionId"], c["revision"]["revisionId"]);
        assert_ne!(
            p["revision"]["objectArtifactContentHash"],
            c["revision"]["objectArtifactContentHash"]
        );
        assert_eq!(
            frozen[2..]
                .iter()
                .filter(|e| e["payload"]["relation"] == "supersedes"
                    && e["payload"]["changeId"] == c["changeId"]
                    && e["payload"]["successor"] == exact(&c)
                    && e["payload"]["predecessor"] == exact(p))
                .count(),
            1
        );
    }
    let complete = files(&store.join("events"));
    assert_eq!(complete.len(), before.len() + 4);
    assert!(prefix.iter().all(|(k, v)| complete.get(k) == Some(v)));
    let settled = snapshot("after-retry");
    assert_eq!(settled["phase"], "SETTLED_PRESENT");
    for o in obligations {
        let r = &settled["receipts"][o["key"].as_str().unwrap()];
        for (actual, expected) in [
            ("originalAttempt", "attemptId"),
            ("storedSha256", "expectedSha256"),
            ("storedLength", "expectedLength"),
            ("sequence", "nextHead"),
        ] {
            assert!(!r[actual].is_null());
            assert_eq!(r[actual], o[expected]);
        }
    }
    let duplicate = parse(&run("duplicate-c", "resume", &cursor, &peer, 0));
    assert_eq!(duplicate["revision"], c["revision"]);
    assert_eq!(duplicate["events"].as_array().unwrap().len(), 4);
    assert_eq!(c["events"].as_array().unwrap().len(), 4);
    for (i, e) in frozen.iter().enumerate() {
        let r = &c["events"][i];
        let d = &duplicate["events"][i];
        let k = e["idempotencyKey"].as_str().unwrap();
        assert!(
            complete
                .values()
                .any(|v| serde_json::from_slice::<Value>(v).unwrap() == *e)
        );
        assert_eq!(r["eventId"], e["eventId"]);
        assert_eq!(r["outcome"], if i < 3 { "existing" } else { "created" });
        assert_eq!(r["appendAcknowledgement"]["appendSettlement"], "confirmed");
        assert_eq!(
            r["appendAcknowledgement"]["attemptId"],
            settled["receipts"][k]["originalAttempt"]
        );
        assert_eq!(d["eventId"], r["eventId"]);
        assert_eq!(d["outcome"], "existing");
        assert_eq!(
            d["appendAcknowledgement"]["attemptId"],
            r["appendAcknowledgement"]["attemptId"]
        );
    }
    assert_eq!(snapshot("after-duplicate"), settled);
    assert_eq!(files(&store.join("events")), complete);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    fs::write(
        f.evidence.join("consolidation-plan.json"),
        serde_json::to_vec_pretty(&plan).unwrap(),
    )
    .unwrap();
    println!(
        "PASS interrupted A+B to C resumed between supersessions with original attempts; duplicate created no Revision"
    );
    let paths: Vec<_> = complete
        .keys()
        .chain(plans.keys())
        .chain(artifacts.keys())
        .cloned()
        .collect();
    let identities = ids(&paths);
    run_current_inspector(Some(CONSOLIDATE.inspector));
    assert_eq!(files(&store.join("events")), complete);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    assert_eq!(snapshot("after-inspector"), settled);
    assert_eq!(ids(&paths), identities);
    println!(
        "PASS signed event, plan and artifact bytes, NTFS identities, and original settlements preserved"
    );
}
