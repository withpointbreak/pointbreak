//! An interrupted proposal and a second interruption between two supersession claims.
use super::*;

fn exact(receipt: &Value) -> Value {
    let r = &receipt["revision"];
    json!({"revisionId":r["revisionId"],"objectArtifactContentHash":r["objectArtifactContentHash"]})
}

#[test]
#[ignore = "requires an assigned empty macOS fixture and exact feature-enabled binaries"]
fn interrupted_retry_preserves_both_predecessors_evidence() {
    let case = assigned_parent().join("subject");
    let (repo, home, key) = fixture(&case, PROFILE);
    let store = repo.join(".git/pointbreak");
    let a = capture_a(&repo, &key, &home);
    let a_fact = observe_a(&case, &home, &store, &a);
    let first_cursor = read_cursor(&home, &repo, &a);
    let source = repo.join("actual.txt");
    std::fs::write(&source, "independent B verifies the second checksum\n").unwrap();
    let b = success(&invoke(
        &home,
        PROFILE,
        &owned(
            "resume",
            &advance_args(&repo, &key, "parallel-b", &first_cursor, "parallel"),
        ),
    ));
    let b_fact = observe(&case, &home, &store, &b, true);
    assert_ne!(
        a_fact["payload"]["observationId"],
        b_fact["payload"]["observationId"]
    );
    let cursor = read_cursor(&home, &repo, &a);
    let mut cmd = advance_with_summary(
        &repo,
        &key,
        "consolidate-c",
        &cursor,
        "replace",
        "consolidated C",
    );
    cmd.extend([
        "--predecessor".into(),
        b["revision"]["revisionId"].as_str().unwrap().into(),
        "--predecessor-artifact-hash".into(),
        b["revision"]["objectArtifactContentHash"]
            .as_str()
            .unwrap()
            .into(),
    ]);
    const C: &str = "consolidated C verifies both checksums\n";
    std::fs::write(&source, C).unwrap();
    let before = files(&store.join("events"));
    let run = |mode, args: &[String]| invoke(&home, PROFILE, &owned(mode, args));
    let before_plans = files(&store.join("operations"));
    let before_artifacts = files(&store.join("artifacts/objects"));
    let mut stale = cmd.clone();
    let cursor_arg = stale.iter().position(|arg| arg == "--cursor").unwrap() + 1;
    stale[cursor_arg] = first_cursor;
    let refused = run("resume", &stale);
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("exact current member"),
        "{refused:?}"
    );
    assert_eq!(files(&store.join("events")), before);
    assert_eq!(files(&store.join("operations")), before_plans);
    assert_eq!(files(&store.join("artifacts/objects")), before_artifacts);
    let cut = run("resume-cut-after-presence", &cmd);
    assert_eq!(cut.status.code(), Some(79), "{cut:?}");
    let snapshot = |name| capture_ledger_snapshot(&store, &case, name);
    let pending = snapshot("after-cut");
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    let partial = files(&store.join("events"));
    assert_eq!(partial.len(), before.len() + 1);
    let plans = files(&store.join("operations"));
    let artifacts = files(&store.join("artifacts/objects"));
    let wrapped = plans
        .values()
        .map(|v| serde_json::from_slice::<Value>(v).unwrap())
        .find(|v| v["schema"] == "pointbreak.owned-consolidation-plan.v1")
        .unwrap();
    let frozen = wrapped["plan"]["events"].as_array().unwrap();
    assert_eq!(
        frozen
            .iter()
            .map(|e| e["eventType"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["t:02", "t:18", "t:21", "t:21"]
    );
    assert!(frozen.iter().all(|e| e["signature"]["alg"] == "ed25519"));
    let mut wrong = cmd.clone();
    *wrong.last_mut().unwrap() = a["revision"]["objectArtifactContentHash"]
        .as_str()
        .unwrap()
        .into();
    let rejected = run("resume", &wrong);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert_eq!(snapshot("after-wrong-predecessor"), pending);
    std::fs::write(&source, "source drift\n").unwrap();
    let rejected = run("resume", &cmd);
    assert!(
        !rejected.status.success() && String::from_utf8_lossy(&rejected.stderr).contains("source"),
        "{rejected:?}"
    );
    assert_eq!(snapshot("after-source-refusal"), pending);
    assert_eq!(files(&store.join("events")), partial);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    std::fs::write(&source, C).unwrap();

    let mut writer = SteppedCapture::start(&case, &home, PROFILE, &cmd);
    for i in 1..=3 {
        writer.step(i, false);
        if i < 3 {
            writer.proceed();
        }
    }
    let stopped = writer.finish(&case);
    assert!(
        !stopped.status.success()
            && String::from_utf8_lossy(&stopped.stderr).contains("event-gap control closed"),
        "{stopped:?}"
    );
    let prefix = files(&store.join("events"));
    assert_eq!(prefix.len(), before.len() + 3);
    let three = snapshot("between-relations");
    let original = &pending["obligation"];
    assert_eq!(
        three["receipts"][original["key"].as_str().unwrap()]["originalAttempt"],
        original["attemptId"]
    );
    let counts = case.join("retry-counts.json");
    let c = success(&run("resume", &counted(cmd.clone(), &counts)));
    no_history_work(&counts, 3);
    assert_eq!(c["complete"], true);
    assert_eq!(c["changeId"], a["changeId"]);
    assert_eq!(b["changeId"], a["changeId"]);
    assert_ne!(exact(&a), exact(&c));
    assert_ne!(exact(&b), exact(&c));
    let edges = &frozen[2..];
    for predecessor in [&a, &b] {
        assert_eq!(
            edges
                .iter()
                .filter(|e| e["payload"]["changeId"] == a["changeId"]
                    && e["payload"]["relation"] == "supersedes"
                    && e["payload"]["successor"] == exact(&c)
                    && e["payload"]["predecessor"] == exact(predecessor))
                .count(),
            1
        );
    }
    let completed = files(&store.join("events"));
    assert_eq!(completed.len(), before.len() + 4);
    assert!(prefix.iter().all(|(k, v)| completed.get(k) == Some(v)));
    let settled = snapshot("after-retry");
    let repeated = success(&run("resume", &cmd));
    assert_eq!(repeated["revision"], c["revision"]);
    assert_eq!(c["events"].as_array().unwrap().len(), 4);
    assert_eq!(repeated["events"].as_array().unwrap().len(), 4);
    for (i, event) in frozen.iter().enumerate() {
        let receipt = &c["events"][i];
        let duplicate = &repeated["events"][i];
        let id = event["idempotencyKey"].as_str().unwrap();
        assert!(
            completed
                .values()
                .any(|v| serde_json::from_slice::<Value>(v).unwrap() == *event)
        );
        assert_eq!(receipt["eventId"], event["eventId"]);
        assert_eq!(
            receipt["outcome"],
            if i < 3 { "existing" } else { "created" }
        );
        assert_eq!(
            receipt["appendAcknowledgement"]["attemptId"],
            settled["receipts"][id]["originalAttempt"]
        );
        assert_eq!(duplicate["eventId"], receipt["eventId"]);
        assert_eq!(
            duplicate["appendAcknowledgement"]["attemptId"],
            receipt["appendAcknowledgement"]["attemptId"]
        );
        assert_eq!(duplicate["outcome"], "existing");
    }
    assert_eq!(files(&store.join("events")), completed);
    assert_eq!(snapshot("after-duplicate"), settled);
    assert_eq!(files(&store.join("operations")), plans);
    assert_eq!(files(&store.join("artifacts/objects")), artifacts);
    save(case.join("frozen-plan.json"), &wrapped);
    save(case.join("capture-c.json"), &c);
    save(case.join("duplicate-c.json"), &repeated);
}
