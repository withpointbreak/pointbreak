//! Record evidence through the real CLI signer and repository-backed owner.
use super::*;

#[test]
#[ignore = "requires an assigned empty disposable macOS APFS repository"]
fn interrupted_observation_add_retains_the_original_attempt_and_exact_target() {
    let case = assigned_parent().join("subject");
    let (repo, home, key) = fixture(&case, PROFILE);
    let reviewer = pointbreak::keys::generate_key_in(
        &home.join("keys"),
        &pointbreak::keys::KeyName::parse("reviewer").unwrap(),
    )
    .unwrap();
    let reviewer_key = reviewer.private_key_path().to_str().unwrap();
    let store = repo.join(".git/pointbreak");
    let a = capture_a(&repo, &key, &home);
    save(case.join("capture-a.json"), &a);
    let cursor = read_cursor(&home, &repo, &a);
    let title = "Verify the checksum on revision A";
    let command: Vec<String> = [
        "observation",
        "add",
        "--repo",
        repo.to_str().unwrap(),
        "--review-cursor",
        &cursor,
        "--track",
        "agent:review",
        "--title",
        title,
        "--sign-key",
        reviewer_key,
        "--idempotency-key",
        "checksum-review",
        "--format",
        "json",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let before = files(&store.join("events"));
    let cut = invoke(
        &home,
        PROFILE,
        &owned("resume-cut-after-presence", &command),
    );
    assert_eq!(cut.status.code(), Some(79), "{cut:?}");
    let after = files(&store.join("events"));
    assert_eq!(after.len(), before.len() + 1);
    let (_, bytes) = after
        .iter()
        .find(|(p, _)| !before.contains_key(*p))
        .unwrap();
    let event: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(event["signature"]["alg"], "ed25519");
    assert_eq!(event["payload"]["title"], title);
    assert_eq!(
        event["payload"]["target"]["revisionId"],
        a["revision"]["revisionId"]
    );
    save(case.join("observation.json"), &event);
    let pending = capture_ledger_snapshot(&store, &case, "observation-after-cut");
    assert_eq!(pending["phase"], "PROVED_PRESENT");
    let original = &pending["obligation"];
    assert_eq!(original["key"], event["idempotencyKey"]);
    let plans = files(&store.join("operations"));
    let mut wrong = command.clone();
    *wrong.iter_mut().find(|v| v.as_str() == title).unwrap() = "A different observation".into();
    let conflict = invoke(&home, PROFILE, &owned("resume", &wrong));
    assert!(
        !conflict.status.success()
            && String::from_utf8_lossy(&conflict.stderr).contains("inputs differ"),
        "{conflict:?}"
    );
    assert_eq!(
        pending,
        capture_ledger_snapshot(&store, &case, "after-refusal")
    );
    let mut wrong_key = command.clone();
    *wrong_key
        .iter_mut()
        .find(|arg| arg.as_str() == reviewer_key)
        .unwrap() = key.to_str().unwrap().into();
    let refused = invoke(&home, PROFILE, &owned("resume", &wrong_key));
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("signer differs"),
        "{refused:?}"
    );
    assert_eq!(
        pending,
        capture_ledger_snapshot(&store, &case, "after-signer-refusal")
    );
    for name in ["retry", "duplicate"] {
        let counts = case.join(format!("observation-{name}-counts.json"));
        let output = invoke(&home, PROFILE, &counted(owned("resume", &command), &counts));
        let result = success(&output);
        no_history_work(&counts, 1);
        let append = ack(&output);
        assert_eq!(result["eventsCreated"], 0);
        assert_eq!(result["eventsExisting"], 1);
        assert_eq!(result["eventId"], event["eventId"]);
        assert_eq!(result["observationId"], event["payload"]["observationId"]);
        assert_eq!(result["revisionId"], a["revision"]["revisionId"]);
        assert_eq!(append["authorityOutcome"], "existing");
        assert_eq!(append["appendSettlement"], "confirmed");
        assert_eq!(append["attemptId"], original["attemptId"]);
        assert_eq!(after, files(&store.join("events")));
        assert_eq!(plans, files(&store.join("operations")));
        save(
            case.join(format!("observation-{name}.json")),
            &json!({"receipt":result,"append":append}),
        );
    }
    let settled = capture_ledger_snapshot(&store, &case, "observation-settled");
    let receipt = &settled["receipts"][original["key"].as_str().unwrap()];
    for (done, pending) in [
        ("originalAttempt", "attemptId"),
        ("storedLength", "expectedLength"),
        ("storedSha256", "expectedSha256"),
        ("sequence", "nextHead"),
    ] {
        assert_eq!(receipt[done], original[pending]);
    }
    let current = read_cursor(&home, &repo, &a);
    std::fs::write(repo.join("actual.txt"), NEW_LINE).unwrap();
    let replace = advance_args(&repo, &key, "after-observation", &current, "replace");
    let b = success(&invoke(&home, PROFILE, &owned("resume", &replace)));
    assert_eq!(b["complete"], true);
    assert_eq!(b["changeId"], a["changeId"]);
    assert_ne!(b["revision"]["revisionId"], a["revision"]["revisionId"]);
    save(case.join("capture-b.json"), &b);
    let before_stale = files(&store.join("events"));
    let mut stale = command;
    *stale
        .iter_mut()
        .find(|v| v.as_str() == "checksum-review")
        .unwrap() = "new-observation-on-old-cursor".into();
    let refused = invoke(&home, PROFILE, &owned("resume", &stale));
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("generation is stale"),
        "{refused:?}"
    );
    assert_eq!(files(&store.join("events")), before_stale);
    println!(
        "PASS original signed observation and append attempt, duplicate retry, replacement and stale writer refusal"
    );
}
