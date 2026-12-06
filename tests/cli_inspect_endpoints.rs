//! Endpoint contract coverage for the `pointbreak inspect` JSON API (issue #110),
//! exercised over real HTTP against a store built at test time. The harness
//! lives in `support::inspect` so multiple inspector suites share one
//! spawn-the-real-server fixture.

mod support;

use serde_json::Value;
use support::git_repo::GitRepo;
use support::inspect::{Inspector, capture, representative_store, urlencode};
use support::pointbreak_env;

/// Find the captured Revision event id via the public read path (`read_events`).
fn captured_event_id(repo: &std::path::Path) -> String {
    pointbreak::session::read_events(repo)
        .unwrap()
        .iter()
        .find(|e| e.event_type == pointbreak::session::event::EventType::WorkObjectProposed)
        .expect("a captured review unit")
        .event_id
        .as_str()
        .to_owned()
}

/// Parsed instant from either legal `occurredAt` form.
fn occurred_instant(entry: &Value) -> i64 {
    let raw = entry["occurredAt"]
        .as_str()
        .expect("occurredAt is a string");
    pointbreak::session::parse_event_instant(raw)
        .unwrap_or_else(|| panic!("occurredAt is not a legal instant: {raw}"))
}

fn entries_of_type<'a>(history: &'a Value, event_type: &str) -> Vec<&'a Value> {
    history["entries"]
        .as_array()
        .expect("entries is an array")
        .iter()
        .filter(|e| e["eventType"] == event_type)
        .collect()
}

fn newest_history_anchor(inspector: &Inspector) -> (String, String) {
    let history = inspector.get_json("/api/history");
    let newest = history["entries"]
        .as_array()
        .expect("history entries")
        .last()
        .expect("at least one history entry");
    (
        newest["occurredAt"]
            .as_str()
            .expect("occurredAt string")
            .to_owned(),
        newest["eventId"]
            .as_str()
            .expect("eventId string")
            .to_owned(),
    )
}

fn append_count_probe_events(repo: &std::path::Path, revision_id: &str) {
    // Writes mint RFC 3339 instants through the real CLI. Ensure the first write
    // cannot share the anchor's millisecond and leave ordering to the event-id tie-break.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let repo_arg = repo.to_str().unwrap();
    let observation = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        revision_id,
        "--track",
        "agent:count-probe",
        "--title",
        "new count probe observation",
    ]);
    assert!(
        observation.status.success(),
        "observation add failed:\n{}",
        String::from_utf8_lossy(&observation.stderr)
    );
    let validation = support::pointbreak([
        "validation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        revision_id,
        "--track",
        "agent:count-probe",
        "--check-name",
        "new count probe validation",
        "--status",
        "passed",
    ]);
    assert!(
        validation.status.success(),
        "validation add failed:\n{}",
        String::from_utf8_lossy(&validation.stderr)
    );
}

/// Spawn the inspector against a throwaway repo for served-asset contract checks.
/// The static asset routes never read the store, so a bare repo keeps the
/// served-copy assertions cheap. The returned [`GitRepo`] must be held for the
/// lifetime of the [`Inspector`].
fn served_asset_inspector() -> (GitRepo, Inspector) {
    let repo = GitRepo::new();
    let inspector = Inspector::spawn(repo.path());
    (repo, inspector)
}

fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).expect("serialize canonical JSON")
}

fn exact_selection_error_bytes(message: &str) -> String {
    serde_json::json!({
        "schema": "pointbreak.inspect-change-selection-error",
        "version": 1,
        "code": "invalid_exact_selection",
        "message": message,
    })
    .to_string()
}

struct ExactRevisionFloorFixture {
    repo: GitRepo,
    change_id: String,
    revision_id: String,
    artifact_hash: String,
    origin_fact_id: String,
    target_fact_id: String,
    port_event_id: String,
    associations: Vec<(String, String)>,
}

fn exact_revision_floor_fixture() -> ExactRevisionFloorFixture {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();

    let first_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(
        first_output.status.success(),
        "first capture failed:\n{}",
        String::from_utf8_lossy(&first_output.stderr)
    );
    let first: Value = serde_json::from_slice(&first_output.stdout).unwrap();
    let first_exact = &first["reviewCursor"]["cursor"]["revision"];
    let first_revision = first_exact["revisionId"].as_str().unwrap();
    let origin_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--exact-revision",
        first_revision,
        "--track",
        "agent:floor-port",
        "--title",
        "ported origin fact",
        "--body",
        "origin context carried into the replacement",
    ]);
    assert!(
        origin_output.status.success(),
        "origin observation failed:\n{}",
        String::from_utf8_lossy(&origin_output.stderr)
    );
    let origin: Value = serde_json::from_slice(&origin_output.stdout).unwrap();
    let origin_fact_id = origin["observationId"].as_str().unwrap().to_owned();

    repo.commit_all("materialize the fact-port origin");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_output = support::pointbreak([
        "capture",
        "--repo",
        repo_arg,
        "--review-cursor",
        first["reviewCursor"]["token"].as_str().unwrap(),
        "--advance",
        "replace",
    ]);
    assert!(
        second_output.status.success(),
        "replacement capture failed:\n{}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    let second: Value = serde_json::from_slice(&second_output.stdout).unwrap();
    let second_exact = &second["reviewCursor"]["cursor"]["revision"];
    let revision_id = second_exact["revisionId"].as_str().unwrap().to_owned();
    let artifact_hash = second_exact["objectArtifactContentHash"]
        .as_str()
        .unwrap()
        .to_owned();

    let target_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--exact-revision",
        &revision_id,
        "--track",
        "agent:floor-port",
        "--title",
        "ported target fact",
        "--body",
        "materialized target for the contextual fact port",
    ]);
    assert!(
        target_output.status.success(),
        "target observation failed:\n{}",
        String::from_utf8_lossy(&target_output.stderr)
    );
    let target: Value = serde_json::from_slice(&target_output.stdout).unwrap();
    let target_fact_id = target["observationId"].as_str().unwrap().to_owned();
    let origin_exact = format!(
        "{}@{}",
        first_revision,
        first_exact["objectArtifactContentHash"].as_str().unwrap()
    );
    let port_output = support::pointbreak_env(
        [
            "fact",
            "port",
            "--repo",
            repo_arg,
            "--origin-revision",
            &origin_exact,
            "--origin-fact",
            &origin_fact_id,
            "--review-cursor",
            second["reviewCursor"]["token"].as_str().unwrap(),
            "--relation",
            "reanchored-as",
            "--target-fact",
            &target_fact_id,
            "--track",
            "agent:floor-port",
        ],
        &[("POINTBREAK_ACTOR_ID", "actor:agent:floor-port")],
    );
    assert!(
        port_output.status.success(),
        "fact port failed:\n{}",
        String::from_utf8_lossy(&port_output.stderr)
    );
    let port: Value = serde_json::from_slice(&port_output.stdout).unwrap();
    let port_event_id = port["eventId"].as_str().unwrap().to_owned();

    let mut commit_oids = [
        repo.git(["rev-parse", "HEAD~1"]).stdout.trim().to_owned(),
        repo.git(["rev-parse", "HEAD"]).stdout.trim().to_owned(),
    ];
    commit_oids.sort();
    let mut associations = Vec::new();
    for commit_oid in commit_oids.iter().rev() {
        let association_output = support::pointbreak([
            "association",
            "record",
            "--repo",
            repo_arg,
            "--exact-revision",
            &revision_id,
            "--track",
            "agent:floor-port",
            "--commit",
            commit_oid,
        ]);
        assert!(
            association_output.status.success(),
            "association record failed:\n{}",
            String::from_utf8_lossy(&association_output.stderr)
        );
        let association: Value = serde_json::from_slice(&association_output.stdout).unwrap();
        associations.push((
            association["commitAssociationId"]
                .as_str()
                .unwrap()
                .to_owned(),
            commit_oid.clone(),
        ));
    }
    associations.sort_by(|left, right| left.1.cmp(&right.1));

    ExactRevisionFloorFixture {
        repo,
        change_id: second["changeId"].as_str().unwrap().to_owned(),
        revision_id,
        artifact_hash,
        origin_fact_id,
        target_fact_id,
        port_event_id,
        associations,
    }
}

/// Smoke: the shared harness spawns the real `pointbreak inspect --port 0` server and
/// serves a well-formed history payload for a minimal store.
#[test]
fn inspector_harness_serves_history_for_minimal_store() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    capture(repo.path());

    let inspector = Inspector::spawn(repo.path());
    let history = inspector.get_json("/api/history");

    assert_eq!(history["schema"], "pointbreak.inspect-history");
    // The Change-era capture records one immutable Revision proposal. Landing
    // associations are proof-first explicit operations, not capture side effects.
    let entries = history["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let event_types: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["eventType"].as_str())
        .collect();
    assert!(
        event_types.contains(&"work_object_proposed"),
        "{event_types:?}"
    );
    assert!(!event_types.contains(&"revision_ref_associated"));
}

#[test]
fn change_pages_preserve_bare_shape_and_reject_append_stale_continuations() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    capture(repo.path());
    capture(repo.path());

    let inspector = Inspector::spawn_current(repo.path());
    let before_status = inspector.get_json("/api/derived-access/status");
    let before_generation = before_status["generationId"]
        .as_str()
        .expect("ready derived status names its current generation")
        .to_owned();
    let before_profile = inspector.get_json("/api/v2/profile");
    let before_event_count = before_profile["authorityCursor"]["eventCount"]
        .as_u64()
        .expect("ready Profile carries its live event count");
    let bare = inspector.get_json("/api/v2/changes");
    assert_eq!(bare["schema"], "pointbreak.inspect-changes-page");
    assert_eq!(bare["version"], 1);
    assert!(bare.get("next").is_none());

    let first = inspector.get_json("/api/v2/changes?limit=1&order=change_id_asc");
    assert_eq!(first["schema"], bare["schema"]);
    assert_eq!(first["version"], bare["version"]);
    let next = first["next"]
        .as_str()
        .expect("two Changes yield a continuation");

    capture(repo.path());
    inspector.wait_for_current_derived_projection();
    let after_status = inspector.get_json("/api/derived-access/status");
    assert_eq!(
        after_status["generationId"], before_generation,
        "a governed append advances the live checkpoint in the same generation"
    );
    let after_profile = inspector.get_json("/api/v2/profile");
    assert!(
        after_profile["authorityCursor"]["eventCount"]
            .as_u64()
            .expect("successor Profile carries its live event count")
            > before_event_count,
        "the receipt-backed Profile must expose the successor checkpoint"
    );
    let (status, body) = inspector.get_error(&format!(
        "/api/v2/changes?limit=1&order=change_id_asc&after={}",
        urlencode(next)
    ));
    assert!(
        status.contains("409 Conflict"),
        "status: {status}; body: {body}"
    );
    assert_eq!(body["schema"], "pointbreak.inspect-change-page-error");
    assert_eq!(body["code"], "stale_projection");
}

#[test]
fn change_attention_explains_one_primary_model_reason_without_widening_shared_profile() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    capture(repo.path());

    let inspector = Inspector::spawn_current(repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let attention = inspector.get_json("/api/v2/attention");
    let change_id = attention["changes"][0]["changeId"]
        .as_str()
        .expect("Attention Change identity");
    let presentation = &attention["presentations"][change_id];

    assert!(
        changes["presentations"][change_id]
            .get("attention")
            .is_none(),
        "ordinary Change cards must not carry Attention-only policy: {changes}"
    );
    assert_eq!(
        presentation["attention"]["primaryReason"]["kind"],
        "current_revisions_need_assessment"
    );
    assert_eq!(
        presentation["attention"]["reasons"][0], presentation["attention"]["primaryReason"],
        "reasons are ordered primary-first"
    );
    let exact = &presentation["attention"]["primaryReason"]["revisions"][0];
    assert!(exact["revisionId"].as_str().is_some());
    assert!(exact["objectArtifactContentHash"].as_str().is_some());

    let profile = inspector.get_json("/api/v2/profile");
    assert!(
        profile["documents"]
            .get("pointbreak.inspect-attention-presentation")
            .is_none(),
        "Inspector-private presentation must not widen the shared reader profile: {profile}"
    );
}

#[test]
fn change_attention_serves_a_bounded_empty_ready_page() {
    let repo = GitRepo::new();
    repo.write("README.md", "empty ready Change store\n");
    repo.commit_all("base");
    support::install_empty_ready_change_store(repo.path());

    let inspector = Inspector::spawn_current(repo.path());
    let attention = inspector.get_json("/api/v2/attention?limit=50&order=change_id_asc");

    assert_eq!(attention["schema"], "pointbreak.inspect-attention");
    assert_eq!(attention["version"], 2);
    assert_eq!(attention["changes"], serde_json::json!([]));
    assert_eq!(attention["next"], serde_json::Value::Null);
    assert!(
        attention
            .get("presentations")
            .is_none_or(|presentations| presentations == &serde_json::json!({})),
        "empty Attention page carried nonempty presentations: {attention}"
    );
}

fn with_inspector_data_child(
    repo: &std::path::Path,
    reply_limit: usize,
    check: impl FnOnce(&mut dyn FnMut(&str, &[&str]) -> (String, Value)),
) {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::Stdio;

    use base64::Engine as _;

    let mut child = support::pointbreak_command()
        .arg("__inspect-data-v1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut exchange = |frame: Value| -> Value {
        writeln!(input, "{frame}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("one complete Inspector reply")
    };
    let startup = exchange(serde_json::json!({
        "kind":"start", "epoch":1, "repo":repo, "selection":null, "reply_frame_limit":reply_limit,
    }));
    assert_eq!(startup["response"]["status"], "200 OK");
    let mut operation = 0;
    check(&mut |path, _counting| {
        operation += 1;
        let id = format!("request-{operation}");
        let request = serde_json::json!({"method":"GET", "target":path});
        #[cfg(feature = "longitudinal-counting")]
        let request = {
            let mut request = request;
            request["counting"] = serde_json::json!(_counting);
            request
        };
        let reply = exchange(serde_json::json!({
            "kind":"request","epoch":1,"operation":operation,"request_id":id,"request":request,
        }));
        assert_eq!(reply["epoch"], 1);
        assert_eq!(reply["operation"], operation);
        assert_eq!(reply["request_id"], id);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(reply["response"]["body"].as_str().unwrap())
            .unwrap();
        (
            reply["response"]["status"].as_str().unwrap().to_owned(),
            serde_json::from_slice(&bytes).unwrap(),
        )
    });
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn oversized_revision_reply_preserves_the_ordinary_inspector_child() {
    let fixture = exact_revision_floor_fixture();
    let path = format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(&fixture.change_id),
        urlencode(&fixture.revision_id),
        urlencode(&fixture.artifact_hash),
    );
    let inspector = Inspector::spawn_current(fixture.repo.path());
    assert!(inspector.get_text(&path).len() > 4096);
    drop(inspector);
    with_inspector_data_child(fixture.repo.path(), 4096, |request| {
        let (status, body) = request(&path, &[]);
        assert_eq!(status, "502 Bad Gateway");
        assert_eq!(
            body["error"],
            "Inspector response exceeds the transport limit"
        );
        let (status, body) = request("/api/version", &[]);
        assert_eq!(status, "200 OK");
        assert_eq!(body["schema"], "pointbreak.version");
    });
}

#[cfg(feature = "longitudinal-counting")]
#[test]
fn rejected_counting_requests_preserve_the_ordinary_inspector_child() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let repo = GitRepo::new();
    repo.write("README.md", "counting request fixture\n");
    repo.commit_all("base");
    let hash = "a".repeat(64);
    let mut envelope = serde_json::json!({
        "runIdentity":hash,
        "context":{
            "rootIdentity":hash, "operation":"GET /api/version", "phase":"warm",
            "baseExecutionIdentitySha256":hash, "derivativeExecutionIdentitySha256":hash,
            "manifestSha256":hash, "scheduleSha256":hash, "success":false,
            "semanticResultSha256":hash, "includeCapacityOwnership":false,
        },
    });
    let encode = |value: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap());
    let valid = encode(&envelope);
    envelope["context"]["rootIdentity"] = "".into();
    let invalid_context = encode(&envelope);
    envelope["runIdentity"] = "".into();
    let invalid_identity = encode(&envelope);
    let invalid_json = URL_SAFE_NO_PAD.encode(b"missing envelope");
    let successor =
        URL_SAFE_NO_PAD.encode(br#"{"timelinePostPinBarrier":{"setupCounterReceiptSha256":""}}"#);
    with_inspector_data_child(repo.path(), 1024 * 1024, |request| {
        for (headers, code) in [
            (vec!["!"], "invalid_counting_request"),
            (vec![invalid_json.as_str()], "invalid_counting_request"),
            (vec![valid.as_str(); 2], "invalid_counting_request"),
            (vec![invalid_identity.as_str()], "invalid_counting_request"),
            (vec![invalid_context.as_str()], "invalid_counter_receipt"),
            (vec![successor.as_str()], "unsupported_barrier_contract"),
        ] {
            let (status, body) = request("/api/version", &headers);
            assert_eq!(status, "400 Bad Request");
            assert_eq!(body["schema"], "pointbreak.longitudinal-counting-error.v1");
            assert_eq!(body["code"], code);
        }
        for headers in [vec![], vec![valid.as_str()]] {
            let (status, body) = request("/api/version", &headers);
            assert_eq!(status, "200 OK");
            assert_eq!(body["schema"], "pointbreak.version");
        }
    });
}

#[test]
fn exact_route_floor_pins_success_bytes_and_stamp_equality() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = change["currentRevisionRefs"]
        .as_array()
        .expect("current Revision refs")
        .iter()
        .find(|reference| reference["revisionId"].as_str() == Some(store.revision_id.as_str()))
        .expect("representative exact Revision");
    let revision_id = exact["revisionId"].as_str().expect("Revision identity");
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("artifact identity");

    let detail = inspector.get_json(&format!("/api/v2/changes/{}", urlencode(change_id)));
    let revision = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(artifact_hash)
    ));
    let resource = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(artifact_hash)
    ));
    let interdiff = inspector.get_json(&format!(
        "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(revision_id),
        urlencode(artifact_hash),
        urlencode(artifact_hash)
    ));

    for (route, document) in [
        ("detail", &detail),
        ("revision", &revision),
        ("resource", &resource),
        ("interdiff", &interdiff),
    ] {
        assert_eq!(
            document["projectionStamp"], changes["projectionStamp"],
            "{route} must bind the staged Change generation"
        );
    }
    assert_eq!(
        canonical_json(&resource),
        canonical_json(&revision["exactRevisionDocument"]),
        "the resource route must equal the exact Revision's nested resource bytes"
    );
    assert_eq!(interdiff["schema"], "pointbreak.review-revision-interdiff");
    assert_eq!(interdiff["version"], 1);
    assert_eq!(interdiff["interdiff"]["from"], *exact);
    assert_eq!(interdiff["interdiff"]["to"], *exact);
    assert_eq!(interdiff["interdiff"]["algorithmVersion"], "unavailable-v1");
    assert_eq!(interdiff["interdiff"]["scope"], serde_json::json!([]));
    assert_eq!(interdiff["availability"], "unavailable");
    assert!(
        interdiff.get("comparison").is_none(),
        "the first interdiff cohort is bodyless: {interdiff}"
    );
    assert_eq!(
        interdiff["diagnostics"],
        serde_json::json!(["revision_interdiff_not_available"])
    );
}

#[test]
fn repeated_exact_revision_requests_return_identical_raw_bytes() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = change["currentRevisionRefs"]
        .as_array()
        .expect("current Revision refs")
        .iter()
        .find(|reference| reference["revisionId"].as_str() == Some(store.revision_id.as_str()))
        .expect("representative exact Revision");
    let path = format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(change_id),
        urlencode(exact["revisionId"].as_str().unwrap()),
        urlencode(exact["objectArtifactContentHash"].as_str().unwrap())
    );

    let miss = inspector.get_text(&path);
    let hit = inspector.get_text(&path);
    assert_eq!(hit.as_bytes(), miss.as_bytes());
}

/// The existing fact-port HTTP case pins applicability and graph geometry; this
/// characterization freezes the attribution, contextual fact keys, and complete
/// association bytes that the exact contextual route must also preserve.
#[test]
fn exact_revision_floor_pins_fact_port_and_association_bytes() {
    let fixture = exact_revision_floor_fixture();
    let inspector = Inspector::spawn_current(fixture.repo.path());
    let body = inspector.get_text(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(&fixture.change_id),
        urlencode(&fixture.revision_id),
        urlencode(&fixture.artifact_hash)
    ));
    let revision: Value = serde_json::from_str(&body).unwrap();

    let ports = revision["factPorts"].as_array().expect("fact ports");
    assert_eq!(ports.len(), 1, "one applicable fact port: {revision}");
    assert_eq!(
        ports[0]["sourceEventIds"],
        serde_json::json!([fixture.port_event_id])
    );
    assert_eq!(ports[0]["actorId"], "actor:agent:floor-port");
    assert_eq!(ports[0]["trackId"], "agent:floor-port");

    let mut presentation_keys = revision["factPresentations"]
        .as_array()
        .expect("fact presentations")
        .iter()
        .map(|fact| fact["factId"].as_str().unwrap())
        .collect::<Vec<_>>();
    presentation_keys.sort_unstable();
    let mut expected_fact_keys = vec![
        fixture.origin_fact_id.as_str(),
        fixture.target_fact_id.as_str(),
    ];
    expected_fact_keys.sort_unstable();
    assert_eq!(presentation_keys, expected_fact_keys);
    assert_eq!(
        revision["factContentPresentations"]
            .as_object()
            .expect("fact content presentations")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        expected_fact_keys
    );

    let exact = pointbreak::model::RevisionRefV1::new(
        pointbreak::model::RevisionId::new(fixture.revision_id.clone()),
        fixture.artifact_hash.clone(),
    )
    .unwrap();
    let expected_associations = fixture
        .associations
        .iter()
        .map(|(association_id, commit_oid)| {
            pointbreak::documents::AssociationComparisonDocumentV1::new(
                pointbreak::documents::AssociationComparisonRefV1 {
                    revision: exact.clone(),
                    association_id: pointbreak::model::CommitAssociationId::new(
                        association_id.clone(),
                    ),
                    commit_oid: commit_oid.clone(),
                    comparison_base: "captured_revision".to_owned(),
                    view_kind: "landing".to_owned(),
                    proof_ref: None,
                },
                pointbreak::documents::AssociationComparisonStateV1::Unknown,
                pointbreak::documents::AssociationProofAvailabilityV1::NotRequested,
                vec!["comparison_proof_not_requested".to_owned()],
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let expected_association_bytes = canonical_json(
        &serde_json::to_value(&expected_associations).expect("serialize expected associations"),
    );
    assert!(
        body.contains(&format!("\"associations\":{expected_association_bytes}")),
        "association array bytes or commit-oid order changed: {body}"
    );
}

/// The successful exact-route floor already covers an available captured
/// resource. This characterization adds the cheap suppressed-content variant,
/// whose current wire field is `availability`, and freezes its bodyless bytes.
#[test]
fn exact_resource_floor_pins_availability_variants() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    let capture_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(
        capture_output.status.success(),
        "capture failed:\n{}",
        String::from_utf8_lossy(&capture_output.stderr)
    );
    let capture: Value = serde_json::from_slice(&capture_output.stdout).unwrap();
    let exact = &capture["reviewCursor"]["cursor"]["revision"];
    let revision_id = exact["revisionId"].as_str().unwrap();
    let remove = support::pointbreak([
        "store",
        "remove",
        "--repo",
        repo_arg,
        "--revision",
        revision_id,
    ]);
    assert!(
        remove.status.success(),
        "store remove failed:\n{}",
        String::from_utf8_lossy(&remove.stderr)
    );

    let inspector = Inspector::spawn_current(repo.path());
    let resource = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
        urlencode(capture["changeId"].as_str().unwrap()),
        urlencode(revision_id),
        urlencode(exact["objectArtifactContentHash"].as_str().unwrap())
    ));

    assert_eq!(resource["availability"], "removed");
    assert!(resource.get("capturedDocument").is_none(), "{resource}");
    assert!(resource.get("capturedDocumentHash").is_none(), "{resource}");
    assert_eq!(
        resource["diagnostics"],
        serde_json::json!(["captured_resource_removed"])
    );
}

#[test]
fn exact_routes_refuse_l0_with_the_typed_unavailable_document() {
    let repo = GitRepo::new();
    let inspector = Inspector::spawn_current_unready(repo.path());
    let change_id = format!("change:sha256:{}", "1".repeat(64));
    let revision_id = format!("rev:sha256:{}", "2".repeat(64));
    let artifact_hash = format!("sha256:{}", "3".repeat(64));
    let paths = [
        format!("/api/v2/changes/{}", urlencode(&change_id)),
        format!(
            "/api/v2/changes/{}/revisions/{}?artifactHash={}",
            urlencode(&change_id),
            urlencode(&revision_id),
            urlencode(&artifact_hash)
        ),
        format!(
            "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
            urlencode(&change_id),
            urlencode(&revision_id),
            urlencode(&artifact_hash)
        ),
        format!(
            "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
            urlencode(&change_id),
            urlencode(&revision_id),
            urlencode(&revision_id),
            urlencode(&artifact_hash),
            urlencode(&artifact_hash)
        ),
    ];
    let mut first_body = None;

    for path in paths {
        let (status, body) = inspector.raw_get(&path);
        assert!(status.contains("409 Conflict"), "{path}: {status}");
        let unavailable: pointbreak::documents::ChangeQueryUnavailableDocumentV1 =
            serde_json::from_str(&body)
                .unwrap_or_else(|error| panic!("{path}: invalid unavailable document: {error}"));
        assert!(
            matches!(
                unavailable,
                pointbreak::documents::ChangeQueryUnavailableDocumentV1::MigrationRequired {
                    ref schema,
                    version: 1,
                    ..
                } if schema == "pointbreak.store-migration-required"
            ),
            "{path}: unexpected unavailable document: {unavailable:?}"
        );
        if let Some(first_body) = &first_body {
            assert_eq!(
                &body, first_body,
                "every exact route must serve the same L0 refusal bytes"
            );
        } else {
            first_body = Some(body);
        }
    }
}

#[test]
fn exact_route_selector_refusals_stay_typed_and_pre_store() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = &changes["changes"][0];
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = &change["currentRevisionRefs"][0];
    let revision_id = exact["revisionId"].as_str().expect("Revision identity");
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("artifact identity");
    let missing_change = format!("change:sha256:{}", "f".repeat(64));
    let nonmember_revision = format!("rev:sha256:{}", "e".repeat(64));
    let cases = [
        (
            format!(
                "/api/v2/changes/{}/revisions/{}?artifactHash={}",
                urlencode(&missing_change),
                urlencode(revision_id),
                urlencode(artifact_hash)
            ),
            format!("Change {missing_change} is unavailable"),
        ),
        (
            format!(
                "/api/v2/changes/{}/revisions/{}?artifactHash={}",
                urlencode(change_id),
                urlencode(&nonmember_revision),
                urlencode(artifact_hash)
            ),
            "exact Revision is not an active member of the Change".to_owned(),
        ),
        (
            format!(
                "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
                urlencode(&missing_change),
                urlencode(revision_id),
                urlencode(revision_id),
                urlencode(artifact_hash),
                urlencode(artifact_hash)
            ),
            format!("Change {missing_change} is unavailable"),
        ),
        (
            format!(
                "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
                urlencode(change_id),
                urlencode(&nonmember_revision),
                urlencode(revision_id),
                urlencode(artifact_hash),
                urlencode(artifact_hash)
            ),
            "exact Revision is not an active member of the Change".to_owned(),
        ),
    ];

    for (path, expected_message) in cases {
        let (status, body) = inspector.get_error(&path);
        assert!(status.contains("400 Bad Request"), "{path}: {status}");
        assert_eq!(
            body["schema"], "pointbreak.inspect-change-selection-error",
            "{path}: {body}"
        );
        assert_eq!(body["version"], 1, "{path}: {body}");
        assert_eq!(body["code"], "invalid_exact_selection", "{path}: {body}");
        assert_eq!(body["message"], expected_message, "{path}: {body}");
    }
}

#[test]
fn derived_exact_change_detail_preserves_the_characterization_floor() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let detail = inspector.get_json(&format!("/api/v2/changes/{}", urlencode(change_id)));

    assert_eq!(detail["schema"], "pointbreak.review-change");
    assert_eq!(detail["version"], 1);
    assert_eq!(detail["summary"]["changeId"], change_id);
    assert_eq!(detail["projectionStamp"], changes["projectionStamp"]);
    assert!(
        detail["inspectorPresentation"]["revisionGraph"].is_object(),
        "the derived route preserves the Inspector-private graph splice: {detail}"
    );
}

#[test]
fn derived_exact_interdiff_preserves_the_characterization_floor() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = change["currentRevisionRefs"]
        .as_array()
        .expect("current Revision refs")
        .iter()
        .find(|reference| reference["revisionId"].as_str() == Some(store.revision_id.as_str()))
        .expect("representative exact Revision");
    let revision_id = exact["revisionId"].as_str().expect("Revision identity");
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("artifact identity");
    let interdiff = inspector.get_json(&format!(
        "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(revision_id),
        urlencode(artifact_hash),
        urlencode(artifact_hash)
    ));

    assert_eq!(interdiff["schema"], "pointbreak.review-revision-interdiff");
    assert_eq!(interdiff["version"], 1);
    assert_eq!(interdiff["projectionStamp"], changes["projectionStamp"]);
    assert_eq!(interdiff["interdiff"]["from"], *exact);
    assert_eq!(interdiff["interdiff"]["to"], *exact);
    assert_eq!(interdiff["interdiff"]["algorithmVersion"], "unavailable-v1");
    assert_eq!(interdiff["interdiff"]["scope"], serde_json::json!([]));
    assert_eq!(interdiff["availability"], "unavailable");
    assert!(interdiff.get("comparison").is_none());
    assert_eq!(
        interdiff["diagnostics"],
        serde_json::json!(["revision_interdiff_not_available"])
    );
}

#[test]
fn derived_exact_resource_preserves_the_characterization_floor() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = change["currentRevisionRefs"]
        .as_array()
        .expect("current Revision refs")
        .iter()
        .find(|reference| reference["revisionId"].as_str() == Some(store.revision_id.as_str()))
        .expect("representative exact Revision");
    let revision_id = exact["revisionId"].as_str().expect("Revision identity");
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("artifact identity");
    let revision = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(artifact_hash)
    ));
    let resource = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
        urlencode(change_id),
        urlencode(revision_id),
        urlencode(artifact_hash)
    ));

    assert_eq!(resource["projectionStamp"], changes["projectionStamp"]);
    assert_eq!(resource["availability"], "available");
    assert!(resource["capturedDocument"].is_object());
    assert!(resource["capturedDocumentHash"].is_string());
    assert_eq!(
        canonical_json(&resource),
        canonical_json(&revision["exactRevisionDocument"])
    );
}

#[test]
fn derived_exact_revision_preserves_the_characterization_floor() {
    let fixture = exact_revision_floor_fixture();
    let inspector = Inspector::spawn_current(fixture.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let revision_body = inspector.get_text(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(&fixture.change_id),
        urlencode(&fixture.revision_id),
        urlencode(&fixture.artifact_hash)
    ));
    let revision: Value = serde_json::from_str(&revision_body).unwrap();
    let resource = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
        urlencode(&fixture.change_id),
        urlencode(&fixture.revision_id),
        urlencode(&fixture.artifact_hash)
    ));

    assert_eq!(revision["projectionStamp"], changes["projectionStamp"]);
    assert_eq!(
        revision["exactRevisionDocument"]["projectionStamp"],
        changes["projectionStamp"]
    );
    assert_eq!(resource["projectionStamp"], changes["projectionStamp"]);
    assert_eq!(
        canonical_json(&resource),
        canonical_json(&revision["exactRevisionDocument"])
    );

    let ports = revision["factPorts"].as_array().expect("fact ports");
    assert_eq!(ports.len(), 1, "one applicable fact port: {revision}");
    assert_eq!(
        ports[0]["sourceEventIds"],
        serde_json::json!([fixture.port_event_id])
    );
    assert_eq!(ports[0]["actorId"], "actor:agent:floor-port");
    assert_eq!(ports[0]["trackId"], "agent:floor-port");

    let mut presentation_keys = revision["factPresentations"]
        .as_array()
        .expect("fact presentations")
        .iter()
        .map(|fact| fact["factId"].as_str().unwrap())
        .collect::<Vec<_>>();
    presentation_keys.sort_unstable();
    let mut expected_fact_keys = vec![
        fixture.origin_fact_id.as_str(),
        fixture.target_fact_id.as_str(),
    ];
    expected_fact_keys.sort_unstable();
    assert_eq!(presentation_keys, expected_fact_keys);
    assert_eq!(
        revision["factContentPresentations"]
            .as_object()
            .expect("fact content presentations")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        expected_fact_keys
    );

    let exact = pointbreak::model::RevisionRefV1::new(
        pointbreak::model::RevisionId::new(fixture.revision_id.clone()),
        fixture.artifact_hash.clone(),
    )
    .unwrap();
    let expected_associations = fixture
        .associations
        .iter()
        .map(|(association_id, commit_oid)| {
            pointbreak::documents::AssociationComparisonDocumentV1::new(
                pointbreak::documents::AssociationComparisonRefV1 {
                    revision: exact.clone(),
                    association_id: pointbreak::model::CommitAssociationId::new(
                        association_id.clone(),
                    ),
                    commit_oid: commit_oid.clone(),
                    comparison_base: "captured_revision".to_owned(),
                    view_kind: "landing".to_owned(),
                    proof_ref: None,
                },
                pointbreak::documents::AssociationComparisonStateV1::Unknown,
                pointbreak::documents::AssociationProofAvailabilityV1::NotRequested,
                vec!["comparison_proof_not_requested".to_owned()],
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let expected_association_bytes = canonical_json(
        &serde_json::to_value(&expected_associations).expect("serialize expected associations"),
    );
    assert!(
        revision_body.contains(&format!("\"associations\":{expected_association_bytes}")),
        "association array bytes or commit-oid order changed: {revision_body}"
    );

    let graph = &revision["inspectorPresentation"]["factGraph"];
    assert!(
        graph.is_object(),
        "the exact Revision must splice its fact graph"
    );
    assert_eq!(
        graph["factPorts"].as_array().map(Vec::len),
        Some(1),
        "the graph must carry the applicable fact-port edge: {graph}"
    );
    assert!(
        graph["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes.len() == 2),
        "the graph must materialize the origin and target facts: {graph}"
    );
}

#[test]
fn derived_exact_revision_composes_applicable_fact_ports() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    let first_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(first_output.status.success());
    let first: Value = serde_json::from_slice(&first_output.stdout).unwrap();
    let first_exact = &first["reviewCursor"]["cursor"]["revision"];
    let first_revision = first_exact["revisionId"].as_str().unwrap();

    let old_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        first_revision,
        "--track",
        "agent:graph-contract",
        "--title",
        "old unported endpoint",
    ]);
    assert!(old_output.status.success());
    let old: Value = serde_json::from_slice(&old_output.stdout).unwrap();
    let current_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        first_revision,
        "--track",
        "agent:graph-contract",
        "--title",
        "ported current endpoint",
        "--supersedes",
        old["observationId"].as_str().unwrap(),
    ]);
    assert!(current_output.status.success());
    let current: Value = serde_json::from_slice(&current_output.stdout).unwrap();

    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_output = support::pointbreak([
        "capture",
        "--repo",
        repo_arg,
        "--review-cursor",
        first["reviewCursor"]["token"].as_str().unwrap(),
        "--advance",
        "replace",
    ]);
    assert!(second_output.status.success());
    let second: Value = serde_json::from_slice(&second_output.stdout).unwrap();
    let second_exact = &second["reviewCursor"]["cursor"]["revision"];
    let origin = format!(
        "{}@{}",
        first_revision,
        first_exact["objectArtifactContentHash"].as_str().unwrap()
    );
    let port_output = pointbreak_env(
        [
            "fact",
            "port",
            "--repo",
            repo_arg,
            "--origin-revision",
            &origin,
            "--origin-fact",
            current["observationId"].as_str().unwrap(),
            "--review-cursor",
            second["reviewCursor"]["token"].as_str().unwrap(),
            "--relation",
            "context-only",
            "--track",
            "agent:floor-port",
        ],
        &[("POINTBREAK_ACTOR_ID", "actor:agent:floor-port")],
    );
    assert!(
        port_output.status.success(),
        "fact port failed:\n{}",
        String::from_utf8_lossy(&port_output.stderr)
    );
    let port: Value = serde_json::from_slice(&port_output.stdout).unwrap();

    let inspector = Inspector::spawn_current(repo.path());
    let revision = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(second["changeId"].as_str().unwrap()),
        urlencode(second_exact["revisionId"].as_str().unwrap()),
        urlencode(second_exact["objectArtifactContentHash"].as_str().unwrap())
    ));
    let ports = revision["factPorts"].as_array().expect("fact ports");
    assert_eq!(ports.len(), 1, "one applicable fact port: {revision}");
    assert_eq!(
        ports[0]["sourceEventIds"],
        serde_json::json!([port["eventId"].as_str().unwrap()])
    );
    assert_eq!(ports[0]["actorId"], "actor:agent:floor-port");
    assert_eq!(ports[0]["trackId"], "agent:floor-port");

    let facts = revision["factPresentations"]
        .as_array()
        .expect("fact presentations");
    assert!(
        facts
            .iter()
            .any(|fact| fact["factId"] == current["observationId"]),
        "the derived read must fan out to the ported origin fact: {revision}"
    );
    assert!(
        facts
            .iter()
            .all(|fact| fact["factId"] != old["observationId"]),
        "an unported relationship endpoint must not materialize: {revision}"
    );
    let graph = &revision["inspectorPresentation"]["factGraph"];
    assert!(
        graph["observationSupersedes"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "a relationship with an unmaterialized endpoint must be filtered: {graph}"
    );
    assert_eq!(
        graph["factPorts"].as_array().map(Vec::len),
        Some(1),
        "the applicable port must remain in the graph: {graph}"
    );
}

/// Post-Green verification that derived exact dispatch preserves the frozen
/// selector-refusal bytes and leaves malformed route/query rejection pre-store.
#[test]
fn derived_exact_route_refusals_match_the_frozen_selection_bytes() {
    let store = representative_store();
    let inspector = Inspector::spawn_current(store.repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = changes["changes"]
        .as_array()
        .expect("Change list")
        .iter()
        .find(|change| {
            change["currentRevisionRefs"]
                .as_array()
                .is_some_and(|references| {
                    references.iter().any(|reference| {
                        reference["revisionId"].as_str() == Some(store.revision_id.as_str())
                    })
                })
        })
        .expect("representative Change");
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = change["currentRevisionRefs"]
        .as_array()
        .expect("current Revision refs")
        .iter()
        .find(|reference| reference["revisionId"].as_str() == Some(store.revision_id.as_str()))
        .expect("representative exact Revision");
    let revision_id = exact["revisionId"].as_str().expect("Revision identity");
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("artifact identity");
    let missing_change = format!("change:sha256:{}", "f".repeat(64));
    let nonmember_revision = format!("rev:sha256:{}", "e".repeat(64));
    let mismatched_hash = format!("sha256:{}", "d".repeat(64));

    for (label, selected_change, selected_revision, selected_hash, expected_message) in [
        (
            "unknown Change",
            missing_change.as_str(),
            revision_id,
            artifact_hash,
            format!("Change {missing_change} is unavailable"),
        ),
        (
            "nonmember Revision",
            change_id,
            nonmember_revision.as_str(),
            artifact_hash,
            "exact Revision is not an active member of the Change".to_owned(),
        ),
        (
            "malformed artifact hash",
            change_id,
            revision_id,
            "not-an-artifact-hash",
            "RevisionRefV1 requires a lowercase sha256 object artifact hash".to_owned(),
        ),
        (
            "mismatched artifact hash",
            change_id,
            revision_id,
            mismatched_hash.as_str(),
            "exact Revision/hash selector does not match authoritative state".to_owned(),
        ),
    ] {
        for route in ["revision", "resource"] {
            let suffix = if route == "resource" { "/resource" } else { "" };
            let path = format!(
                "/api/v2/changes/{}/revisions/{}{}?artifactHash={}",
                urlencode(selected_change),
                urlencode(selected_revision),
                suffix,
                urlencode(selected_hash)
            );
            let (status, body) = inspector.raw_get(&path);
            assert!(
                status.contains("400 Bad Request"),
                "{route} {label}: {status}"
            );
            assert_eq!(
                body,
                exact_selection_error_bytes(&expected_message),
                "{route} {label}: selection-refusal bytes"
            );
        }
    }

    let unready_repo = GitRepo::new();
    let unready = Inspector::spawn_current_unready(unready_repo.path());
    let placeholder_change = format!("change:sha256:{}", "1".repeat(64));
    let placeholder_revision = format!("rev:sha256:{}", "2".repeat(64));
    for (path, expected_message) in [
        (
            format!(
                "/api/v2/changes/{}/revisions/{}",
                urlencode(&placeholder_change),
                urlencode(&placeholder_revision)
            ),
            "missing artifactHash".to_owned(),
        ),
        (
            format!(
                "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}&artifactHash={}",
                urlencode(&placeholder_change),
                urlencode(&placeholder_revision),
                urlencode(artifact_hash),
                urlencode(artifact_hash)
            ),
            "duplicate exact selector query member: artifactHash".to_owned(),
        ),
        (
            "/api/v2/changes/%ZZ".to_owned(),
            "invalid Change route identity".to_owned(),
        ),
    ] {
        let (status, body) = unready.raw_get(&path);
        assert!(status.contains("400 Bad Request"), "{path}: {status}");
        assert_eq!(
            body,
            exact_selection_error_bytes(&expected_message),
            "{path}"
        );
    }
}

#[test]
fn change_detail_and_exact_revision_publish_inspector_private_graph_geometry() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let revision_id = capture(repo.path());
    let repo_arg = repo.path().to_str().unwrap();
    let observation = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        &revision_id,
        "--track",
        "agent:graph-contract",
        "--title",
        "Graph contract observation",
    ]);
    assert!(
        observation.status.success(),
        "observation add failed:\n{}",
        String::from_utf8_lossy(&observation.stderr)
    );

    let inspector = Inspector::spawn_current(repo.path());
    let changes = inspector.get_json("/api/v2/changes");
    let change = &changes["changes"][0];
    let change_id = change["changeId"].as_str().expect("Change identity");
    let exact = &change["currentRevisionRefs"][0];
    let artifact_hash = exact["objectArtifactContentHash"]
        .as_str()
        .expect("exact artifact identity");

    let detail = inspector.get_json(&format!("/api/v2/changes/{}", urlencode(change_id)));
    assert_eq!(
        detail["projectionStamp"], changes["projectionStamp"],
        "strict Change detail must bind to the staged derived generation"
    );
    let revision_graph = &detail["inspectorPresentation"]["revisionGraph"];
    assert_eq!(revision_graph["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(revision_graph["nodes"][0]["revision"], *exact);
    assert_eq!(revision_graph["nodes"][0]["isCurrent"], true);
    assert_eq!(
        revision_graph["nodes"][0]["contextAvailability"],
        "available"
    );
    assert_eq!(revision_graph["nodes"][0]["activationRevision"], *exact);
    let revision_digest = exact["revisionId"]
        .as_str()
        .expect("exact Revision identity")
        .rsplit(':')
        .next()
        .expect("Revision digest")
        .chars()
        .take(8)
        .collect::<String>();
    assert_eq!(
        revision_graph["nodes"][0]["displayLabel"],
        format!("current · rev:{revision_digest}")
    );
    assert!(revision_graph["nodes"][0]["x"].as_f64().is_some());
    assert!(revision_graph["nodes"][0]["y"].as_f64().is_some());
    assert!(revision_graph["bounds"]["w"].as_f64().is_some());
    assert!(revision_graph["bounds"]["h"].as_f64().is_some());

    let revision = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(change_id),
        urlencode(&revision_id),
        urlencode(artifact_hash)
    ));
    assert_eq!(
        revision["projectionStamp"], changes["projectionStamp"],
        "strict exact Revision must bind to the staged derived generation"
    );
    let resource = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}/resource?artifactHash={}",
        urlencode(change_id),
        urlencode(&revision_id),
        urlencode(artifact_hash)
    ));
    assert_eq!(
        resource["projectionStamp"], changes["projectionStamp"],
        "strict exact resource must bind to the staged derived generation"
    );
    let fact_graph = &revision["inspectorPresentation"]["factGraph"];
    assert_eq!(fact_graph["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(fact_graph["nodes"][0]["kind"], "fact");
    assert_eq!(fact_graph["nodes"][0]["family"], "observation");
    assert_eq!(fact_graph["nodes"][0]["revision"], *exact);
    assert_eq!(fact_graph["nodes"][0]["contextAvailability"], "available");
    assert_eq!(fact_graph["nodes"][0]["activationRevision"], *exact);
    let fact_id = fact_graph["nodes"][0]["factId"]
        .as_str()
        .expect("fact identity");
    assert!(fact_id.starts_with("obs:sha256:"));
    let fact_node_width = fact_graph["nodes"][0]["w"]
        .as_f64()
        .expect("fact node width");
    let digest_fragment = fact_id
        .rsplit(':')
        .next()
        .expect("fact digest")
        .chars()
        .take(8)
        .collect::<String>();
    let visible_label = format!("observation · obs:{digest_fragment}");
    assert_eq!(fact_graph["nodes"][0]["displayLabel"], visible_label);
    let minimum_readable_width = visible_label.chars().count() as f64 * 7.0 + 16.0;
    assert!(
        fact_node_width >= minimum_readable_width,
        "server geometry must size the namespace-bearing label `{visible_label}`: \
         width={fact_node_width}, minimum={minimum_readable_width}"
    );

    let profile = inspector.get_json("/api/v2/profile");
    assert!(
        profile["documents"]
            .get("pointbreak.inspect-revision-graph")
            .is_none()
            && profile["documents"]
                .get("pointbreak.inspect-fact-graph")
                .is_none(),
        "Inspector-private graph geometry must not widen the shared reader profile: {profile}"
    );
}

#[test]
fn change_revision_graph_keeps_effective_edges_separate_from_unresolved_claims() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    let first_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(first_output.status.success());
    let first: Value = serde_json::from_slice(&first_output.stdout).unwrap();
    let cursor = first["reviewCursor"]["token"]
        .as_str()
        .expect("review cursor");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_output = support::pointbreak([
        "capture",
        "--repo",
        repo_arg,
        "--review-cursor",
        cursor,
        "--advance",
        "replace",
    ]);
    assert!(second_output.status.success());
    let second: Value = serde_json::from_slice(&second_output.stdout).unwrap();

    let inspector = Inspector::spawn_current(repo.path());
    let change_id = second["changeId"].as_str().expect("Change identity");
    let detail = inspector.get_json(&format!("/api/v2/changes/{}", urlencode(change_id)));
    let graph = &detail["inspectorPresentation"]["revisionGraph"];
    let effective = graph["effectiveSupersedes"]
        .as_array()
        .expect("effective graph edges");

    assert_eq!(effective.len(), 1);
    assert_eq!(
        effective[0]["successor"],
        second["reviewCursor"]["cursor"]["revision"]
    );
    assert_eq!(
        effective[0]["predecessor"],
        first["reviewCursor"]["cursor"]["revision"]
    );
    assert!(!effective[0]["path"].as_array().unwrap().is_empty());
    assert!(
        graph["pendingOrConflictingClaims"]
            .as_array()
            .expect("unresolved claim graph edges")
            .is_empty(),
        "effective topology must not be echoed as an unresolved claim: {graph}"
    );

    let changes = inspector.get_json("/api/v2/changes");
    let from = &first["reviewCursor"]["cursor"]["revision"];
    let to = &second["reviewCursor"]["cursor"]["revision"];
    let interdiff = inspector.get_json(&format!(
        "/api/v2/changes/{}/interdiff/{}/{}?fromArtifactHash={}&toArtifactHash={}",
        urlencode(change_id),
        urlencode(from["revisionId"].as_str().unwrap()),
        urlencode(to["revisionId"].as_str().unwrap()),
        urlencode(from["objectArtifactContentHash"].as_str().unwrap()),
        urlencode(to["objectArtifactContentHash"].as_str().unwrap())
    ));
    assert_eq!(
        interdiff["projectionStamp"], changes["projectionStamp"],
        "strict interdiff must bind to the staged derived generation"
    );
}

#[test]
fn pending_change_claim_keeps_nonmember_revision_as_non_navigable_context() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    let member_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(member_output.status.success());
    let member: Value = serde_json::from_slice(&member_output.stdout).unwrap();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let context_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(context_output.status.success());
    let context: Value = serde_json::from_slice(&context_output.stdout).unwrap();
    let member_exact = &member["reviewCursor"]["cursor"]["revision"];
    let context_exact = &context["reviewCursor"]["cursor"]["revision"];
    let change_id = member["changeId"].as_str().unwrap();
    let joined = support::pointbreak([
        "change",
        "join",
        change_id,
        context_exact["revisionId"].as_str().unwrap(),
        "--operation-id",
        "change-operation:inspector-claim-context-join",
        "--repo",
        repo_arg,
    ]);
    assert!(
        joined.status.success(),
        "temporary context membership failed:\n{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let asserted = support::pointbreak([
        "change",
        "assert-relation",
        change_id,
        member_exact["revisionId"].as_str().unwrap(),
        context_exact["revisionId"].as_str().unwrap(),
        "--successor-artifact-hash",
        member_exact["objectArtifactContentHash"].as_str().unwrap(),
        "--predecessor-artifact-hash",
        context_exact["objectArtifactContentHash"].as_str().unwrap(),
        "--operation-id",
        "change-operation:inspector-claim-context",
        "--repo",
        repo_arg,
    ]);
    assert!(
        asserted.status.success(),
        "assert relation failed:\n{}",
        String::from_utf8_lossy(&asserted.stderr)
    );
    let shown = support::pointbreak(["change", "show", change_id, "--repo", repo_arg]);
    assert!(shown.status.success());
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let context_membership_claim = shown["membershipClaims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|claim| claim["revisionId"] == context_exact["revisionId"] && claim["active"] == true)
        .and_then(|claim| claim["claimId"].as_str())
        .expect("active temporary context membership claim");
    let withdrawn = support::pointbreak([
        "change",
        "withdraw-membership",
        context_membership_claim,
        "--operation-id",
        "change-operation:inspector-claim-context-withdraw",
        "--repo",
        repo_arg,
    ]);
    assert!(
        withdrawn.status.success(),
        "temporary context membership withdrawal failed:\n{}",
        String::from_utf8_lossy(&withdrawn.stderr)
    );

    let inspector = Inspector::spawn_current(repo.path());
    let detail = inspector.get_json(&format!("/api/v2/changes/{}", urlencode(change_id)));
    let graph = &detail["inspectorPresentation"]["revisionGraph"];
    assert_eq!(
        graph["pendingOrConflictingClaims"]
            .as_array()
            .expect("pending relationship claims")
            .len(),
        1,
        "nonmember predecessor cannot become effective topology: {graph}"
    );
    let context_node = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["revision"] == *context_exact)
        .expect("claim-only exact Revision node");
    assert_eq!(context_node["isMember"], false);
    assert_eq!(
        context_node["contextAvailability"],
        "relationship_context_only"
    );
    assert!(context_node.get("activationRevision").is_none());
    let member_node = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["revision"] == *member_exact)
        .expect("member exact Revision node");
    assert_eq!(member_node["contextAvailability"], "available");
    assert_eq!(member_node["activationRevision"], *member_exact);
}

#[test]
fn applicable_fact_port_filters_unmaterialized_origin_relationship_endpoints() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    let first_output = support::pointbreak(["capture", "--repo", repo_arg]);
    assert!(first_output.status.success());
    let first: Value = serde_json::from_slice(&first_output.stdout).unwrap();
    let first_exact = &first["reviewCursor"]["cursor"]["revision"];
    let first_revision = first_exact["revisionId"].as_str().unwrap();

    let old_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        first_revision,
        "--track",
        "agent:graph-contract",
        "--title",
        "old unrelated endpoint",
    ]);
    assert!(old_output.status.success());
    let old: Value = serde_json::from_slice(&old_output.stdout).unwrap();
    let new_output = support::pointbreak([
        "observation",
        "add",
        "--repo",
        repo_arg,
        "--revision",
        first_revision,
        "--track",
        "agent:graph-contract",
        "--title",
        "ported current endpoint",
        "--supersedes",
        old["observationId"].as_str().unwrap(),
    ]);
    assert!(new_output.status.success());
    let new: Value = serde_json::from_slice(&new_output.stdout).unwrap();

    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_output = support::pointbreak([
        "capture",
        "--repo",
        repo_arg,
        "--review-cursor",
        first["reviewCursor"]["token"].as_str().unwrap(),
        "--advance",
        "replace",
    ]);
    assert!(second_output.status.success());
    let second: Value = serde_json::from_slice(&second_output.stdout).unwrap();
    let second_exact = &second["reviewCursor"]["cursor"]["revision"];
    let origin = format!(
        "{}@{}",
        first_revision,
        first_exact["objectArtifactContentHash"].as_str().unwrap()
    );
    let port = support::pointbreak([
        "fact",
        "port",
        "--repo",
        repo_arg,
        "--origin-revision",
        &origin,
        "--origin-fact",
        new["observationId"].as_str().unwrap(),
        "--review-cursor",
        second["reviewCursor"]["token"].as_str().unwrap(),
        "--relation",
        "context-only",
        "--track",
        "agent:graph-contract",
    ]);
    assert!(
        port.status.success(),
        "fact port failed:\n{}",
        String::from_utf8_lossy(&port.stderr)
    );

    let inspector = Inspector::spawn_current(repo.path());
    let revision = inspector.get_json(&format!(
        "/api/v2/changes/{}/revisions/{}?artifactHash={}",
        urlencode(second["changeId"].as_str().unwrap()),
        urlencode(second_exact["revisionId"].as_str().unwrap()),
        urlencode(second_exact["objectArtifactContentHash"].as_str().unwrap())
    ));
    let graph = &revision["inspectorPresentation"]["factGraph"];
    assert!(
        graph["observationSupersedes"]
            .as_array()
            .expect("observation relationships")
            .is_empty(),
        "a relationship whose old endpoint was not ported must be omitted: {graph}"
    );
    let ported = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["factId"] == new["observationId"])
        .expect("ported fact node");
    assert_eq!(ported["revision"], *first_exact, "origin stays explicit");
    assert_eq!(ported["contextAvailability"], "available");
    assert_eq!(ported["activationRevision"], *second_exact);
    assert!(
        graph["factPorts"]
            .as_array()
            .is_some_and(|ports| ports.len() == 1)
    );
}

#[test]
fn change_aware_timeline_is_bounded_exact_and_stale_safe_without_widening_profile() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    capture(repo.path());
    capture(repo.path());

    let inspector = Inspector::spawn_current(repo.path());
    let profile = inspector.get_json("/api/v2/profile");
    assert_eq!(profile["availability"], "ready");
    assert!(
        profile["documents"]
            .get("pointbreak.inspect-event-history")
            .is_none(),
        "the bundled Timeline must not widen the frozen shared profile: {profile}"
    );

    let first = inspector.get_json("/api/v2/history?limit=1&order=asc");
    let changes = inspector.get_json("/api/v2/changes?limit=50&order=change_id_asc");
    assert_eq!(first["schema"], "pointbreak.inspect-event-history");
    assert_eq!(first["version"], 1);
    assert_eq!(first["order"], "asc");
    assert!(
        first["authorityCursor"]["journalRecordSetHash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(
        first["sourceChangeProjectionStamp"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert_eq!(
        first["sourceChangeProjectionStamp"], changes["projectionStamp"],
        "derived Timeline must bind to the shared staged generation"
    );
    assert_eq!(
        first["authorityCursor"], profile["authorityCursor"],
        "strict Timeline and derived Profile must name one authority checkpoint"
    );
    assert!(
        first["timelineProjectionStamp"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    // Actor completion is page-scoped: exactly the writers of the returned
    // entries, never a store-wide enumeration.
    assert_eq!(
        first["completion"]["actorIds"],
        serde_json::json!([first["entries"][0]["writer"]["actorId"]]),
        "actor completion must name only this page's writers: {first}"
    );
    let entry = &first["entries"][0];
    assert!(
        entry.get("payload").is_none(),
        "raw payload leaked: {entry}"
    );
    assert!(entry.get("summary").is_some());

    let (duplicate_type_status, duplicate_type) =
        inspector.get_error("/api/v2/history?type=review_initialized,review_initialized");
    assert!(duplicate_type_status.contains("400 Bad Request"));
    assert_eq!(
        duplicate_type["schema"],
        "pointbreak.inspect-event-history-error"
    );
    assert_eq!(duplicate_type["code"], "invalid_query");

    let event_id = entry["eventId"].as_str().unwrap();
    let located = inspector.get_json(&format!(
        "/api/v2/history?limit=1&order=asc&at={}",
        urlencode(event_id)
    ));
    assert_eq!(located["matchIndex"], 0);
    assert_eq!(located["entries"][0]["eventId"], event_id);
    let (absent_status, absent) =
        inspector.get_error("/api/v2/history?limit=1&order=asc&at=evt%3Asha256%3Aabsent");
    assert!(absent_status.contains("400 Bad Request"));
    assert_eq!(absent["schema"], "pointbreak.inspect-event-history-error");
    assert_eq!(absent["code"], "invalid_query");
    assert_eq!(absent["retryable"], false);

    let all = inspector.get_json("/api/v2/history?limit=100&order=asc");
    let proposal_summary = all["entries"]
        .as_array()
        .expect("Timeline entries")
        .iter()
        .find(|entry| entry["eventType"] == "work_object_proposed")
        .map(|entry| &entry["summary"])
        .expect("captured Timeline includes a work object proposal");
    assert!(
        proposal_summary["details"]["engagementId"]
            .as_str()
            .is_some(),
        "work object summary must use presentation DTO field casing: {proposal_summary}"
    );
    assert!(
        proposal_summary["details"]["objectArtifactContentHash"]
            .as_str()
            .is_some(),
        "work object summary must expose the artifact hash in camelCase: {proposal_summary}"
    );
    assert!(
        proposal_summary["details"].get("engagement_id").is_none()
            && proposal_summary["details"]
                .get("object_artifact_content_hash")
                .is_none(),
        "wire summaries must not leak Rust field casing: {proposal_summary}"
    );
    let revision_ref = all["entries"]
        .as_array()
        .expect("Timeline entries")
        .iter()
        .flat_map(|entry| entry["revisionRefs"].as_array().into_iter().flatten())
        .next()
        .expect("captured Timeline includes an exact Revision reference");
    let revision_id = revision_ref["revisionId"]
        .as_str()
        .expect("exact Revision id");
    let artifact_hash = revision_ref["objectArtifactContentHash"]
        .as_str()
        .expect("exact Revision artifact hash");
    let selected = inspector.get_json(&format!(
        "/api/v2/history?limit=100&order=asc&revision={}&artifactHash={}",
        urlencode(revision_id),
        urlencode(artifact_hash)
    ));
    assert!(
        selected["entries"]
            .as_array()
            .expect("filtered Timeline entries")
            .iter()
            .all(|entry| entry["revisionRefs"]
                .as_array()
                .expect("revision refs")
                .iter()
                .any(|reference| {
                    reference["revisionId"] == revision_id
                        && reference["objectArtifactContentHash"] == artifact_hash
                })),
        "exact Revision filter admitted an unrelated event: {selected}"
    );
    let mismatched = inspector.get_json(&format!(
        "/api/v2/history?limit=100&order=asc&revision={}&artifactHash={}",
        urlencode(revision_id),
        urlencode("sha256:0000000000000000000000000000000000000000000000000000000000000000")
    ));
    assert_eq!(
        mismatched["matchCount"], 0,
        "Revision ID alone must not match a different artifact identity: {mismatched}"
    );

    let next = first["next"]
        .as_str()
        .expect("multiple admitted events yield a continuation")
        .to_owned();
    let second = inspector.get_json(&format!(
        "/api/v2/history?limit=1&order=asc&after={}",
        urlencode(&next)
    ));
    assert_eq!(second["offset"], 1);
    assert_ne!(
        second["entries"][0]["eventId"],
        first["entries"][0]["eventId"]
    );
    assert_eq!(
        second["timelineProjectionStamp"], first["timelineProjectionStamp"],
        "adjacent pages must bind one exact Timeline generation"
    );
    let previous = second["previous"]
        .as_str()
        .expect("the second page yields a previous continuation");
    let returned = inspector.get_json(&format!(
        "/api/v2/history?limit=1&order=asc&after={}",
        urlencode(previous)
    ));
    assert_eq!(returned["offset"], 0);
    assert_eq!(returned["entries"], first["entries"]);

    let old_event_count = first["eventCount"].as_u64().unwrap();
    capture(repo.path());
    let advanced = inspector.get_json("/api/v2/history?limit=1&order=asc");
    assert!(advanced["eventCount"].as_u64().unwrap() > old_event_count);
    assert_ne!(
        advanced["timelineProjectionStamp"], first["timelineProjectionStamp"],
        "same-generation catch-up must mint a checkpoint-bound Timeline stamp"
    );
    let (status, body) = inspector.get_error(&format!(
        "/api/v2/history?limit=1&order=asc&after={}",
        urlencode(&next)
    ));
    assert!(status.contains("409 Conflict"), "status: {status}");
    assert_eq!(body["schema"], "pointbreak.inspect-event-history-error");
    assert_eq!(body["code"], "stale_projection");

    let pre_trust_token = advanced["next"]
        .as_str()
        .expect("advanced Timeline still has an adjacent page")
        .to_owned();
    repo.write(
        ".pointbreak/allowed-signers.json",
        r#"{"allowedSigners":{"actor:git-email:reader@example.com":["did:key:z6MkehRgf7yJbgaGfYsdoAsKdBPE3dj2CYhowQdcjqSJgvVd"]}}"#,
    );
    let trust_advanced = inspector.get_json("/api/v2/history?limit=1&order=asc");
    assert_eq!(
        trust_advanced["sourceChangeProjectionStamp"],
        advanced["sourceChangeProjectionStamp"]
    );
    assert_ne!(
        trust_advanced["timelineProjectionStamp"], advanced["timelineProjectionStamp"],
        "runtime trust identity must participate in the Timeline stamp"
    );
    let (trust_status, trust_body) = inspector.get_error(&format!(
        "/api/v2/history?limit=1&order=asc&after={}",
        urlencode(&pre_trust_token)
    ));
    assert!(trust_status.contains("409 Conflict"));
    assert_eq!(
        trust_body["schema"],
        "pointbreak.inspect-event-history-error"
    );
    assert_eq!(trust_body["code"], "stale_projection");

    let (legacy_status, legacy) = inspector.get_error("/api/history");
    assert!(legacy_status.contains("426 Upgrade Required"));
    assert_eq!(legacy["code"], "reader_upgrade_required");
}

#[test]
fn change_aware_timeline_preserves_m1_as_a_typed_migration_response() {
    let repo = GitRepo::new();
    std::fs::create_dir_all(repo.path().join(".pointbreak/data/events"))
        .expect("create disposable M1 event directory");
    std::fs::write(
        repo.path().join(".pointbreak/store.local.json"),
        b"{\"schema\":\"shore.store-config\",\"version\":1,\"mode\":\"ephemeral\"}\n",
    )
    .expect("write disposable M1 store configuration");
    std::fs::write(
        repo.path()
            .join(".pointbreak/data/events/5a1f8bbdea0db6199064bb2b75dfa89382b23398c71c640f7ca3268e48e3afaf.json"),
        include_bytes!("support/assets/change-ready-store/5a1f8bbdea0db6199064bb2b75dfa89382b23398c71c640f7ca3268e48e3afaf.json"),
    )
    .expect("install M1 capability activation only");

    let inspector = Inspector::spawn_current_unready(repo.path());
    let (status, body) = inspector.get_error("/api/v2/history");

    assert!(status.contains("409 Conflict"), "status: {status}");
    assert_eq!(body["schema"], "pointbreak.store-migration-in-progress");
    assert_eq!(body["state"], "migration_in_progress");
    assert!(
        body.get("entries").is_none(),
        "partial Timeline leaked: {body}"
    );
}

#[test]
fn m1_root_with_conflicting_derived_roots_answers_typed_migration_documents() {
    let repo = GitRepo::new();
    std::fs::create_dir_all(repo.path().join(".pointbreak/data/events"))
        .expect("create disposable M1 event directory");
    std::fs::write(
        repo.path().join(".pointbreak/store.local.json"),
        b"{\"schema\":\"shore.store-config\",\"version\":1,\"mode\":\"ephemeral\"}\n",
    )
    .expect("write disposable M1 store configuration");
    std::fs::write(
        repo.path()
            .join(".pointbreak/data/events/5a1f8bbdea0db6199064bb2b75dfa89382b23398c71c640f7ca3268e48e3afaf.json"),
        include_bytes!("support/assets/change-ready-store/5a1f8bbdea0db6199064bb2b75dfa89382b23398c71c640f7ca3268e48e3afaf.json"),
    )
    .expect("install M1 capability activation only");
    for root in ["derived", ".pointbreak-derived"] {
        std::fs::create_dir_all(repo.path().join(".pointbreak/data").join(root))
            .expect("create conflicting derived root before the Inspector starts");
    }

    let inspector = Inspector::spawn_current_unready(repo.path());

    let status = inspector.get_json("/api/derived-access/status");
    assert_eq!(status["namespace"], "conflict", "{status}");
    assert_eq!(status["rebuildInFlight"], false, "{status}");

    let (profile_status, profile) = inspector.raw_get("/api/v2/profile");
    assert!(
        profile_status.contains("200 OK"),
        "status: {profile_status}; body: {profile}"
    );
    let profile: serde_json::Value = serde_json::from_str(&profile).expect("profile json");
    assert_eq!(
        profile["availability"], "migration_in_progress",
        "{profile}"
    );

    let (timeline_status, timeline) = inspector.get_error("/api/v2/history");
    assert!(
        timeline_status.contains("409 Conflict"),
        "status: {timeline_status}"
    );
    assert_eq!(timeline["state"], "migration_in_progress", "{timeline}");

    let (legacy_status, legacy) = inspector.get_error("/api/history");
    assert!(
        legacy_status.contains("409 Conflict"),
        "status: {legacy_status}"
    );
    assert_eq!(legacy["state"], "migration_in_progress", "{legacy}");

    for root in ["derived", ".pointbreak-derived"] {
        assert!(repo.path().join(".pointbreak/data").join(root).exists());
    }
}

#[test]
fn change_aware_timeline_filters_historical_change_membership_after_withdrawal() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let first: Value = serde_json::from_slice(
        &support::pointbreak(["capture", "--repo", repo.path().to_str().unwrap()]).stdout,
    )
    .expect("first capture receipt");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second: Value = serde_json::from_slice(
        &support::pointbreak(["capture", "--repo", repo.path().to_str().unwrap()]).stdout,
    )
    .expect("second capture receipt");
    let first_change = first["changeId"].as_str().expect("first Change id");
    let second_change = second["changeId"].as_str().expect("second Change id");
    let second_revision = second["revision"]["id"]
        .as_str()
        .expect("second exact Revision id");
    assert_ne!(
        first_change, second_change,
        "captures form distinct Changes"
    );

    let joined = support::pointbreak([
        "change",
        "join",
        first_change,
        second_revision,
        "--repo",
        repo.path().to_str().unwrap(),
        "--operation-id",
        "change-operation:timeline-historical-membership",
    ]);
    assert!(
        joined.status.success(),
        "join stderr:\n{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let claim_id = pointbreak::session::read_events(repo.path())
        .expect("read joined authority")
        .into_iter()
        .rev()
        .find(|event| {
            event.event_type == pointbreak::session::event::EventType::ChangeMembershipAsserted
                && event.payload["changeId"] == first_change
                && event.payload["revisionId"] == second_revision
        })
        .expect("joined membership event")
        .payload["membershipClaimId"]
        .as_str()
        .expect("membership claim id")
        .to_owned();
    let withdrawn = support::pointbreak([
        "change",
        "withdraw-membership",
        &claim_id,
        "--repo",
        repo.path().to_str().unwrap(),
        "--operation-id",
        "change-operation:timeline-historical-withdrawal",
    ]);
    assert!(
        withdrawn.status.success(),
        "withdraw stderr:\n{}",
        String::from_utf8_lossy(&withdrawn.stderr)
    );

    let inspector = Inspector::spawn_current(repo.path());
    let all = inspector.get_json("/api/v2/history?limit=100&order=asc");
    let proposal = all["entries"]
        .as_array()
        .expect("Timeline entries")
        .iter()
        .find(|entry| {
            entry["eventType"] == "work_object_proposed"
                && entry["revisionRefs"].as_array().is_some_and(|references| {
                    references
                        .iter()
                        .any(|reference| reference["revisionId"] == second_revision)
                })
        })
        .expect("second Revision proposal is present");
    assert!(
        proposal["changeIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == first_change)),
        "withdrawn membership must remain visible in historical projection: {proposal}"
    );
    assert!(
        proposal["changeIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == second_change)),
        "the proposal must retain its direct Change beside historical membership: {proposal}"
    );
    let filtered = inspector.get_json(&format!(
        "/api/v2/history?limit=100&order=asc&change={}",
        urlencode(first_change)
    ));
    assert!(
        filtered["entries"]
            .as_array()
            .expect("filtered Timeline entries")
            .iter()
            .any(|entry| entry["eventId"] == proposal["eventId"]),
        "historical Change filter excluded its admitted proposal: {filtered}"
    );
}

#[test]
fn api_attention_serves_projection() {
    let store = representative_store();
    // The fixture's human assessment REPLACES the agent one, leaving a single
    // current record. Append one extra un-replaced assessment on a distinct track
    // so two current assessments coexist and the revision is ambiguous. It must
    // be NON-accepting: a unanimously accepting current set recorded after the
    // fixture's failed clippy check would subsume the failed_validation item
    // (judgment-subsumption Rule B), and this test needs that kind visible.
    let added = support::pointbreak([
        "assessment",
        "add",
        "--repo",
        store.repo.path().to_str().unwrap(),
        "--track",
        "agent:second",
        "--assessment",
        "needs-changes",
        "--summary",
        "second opinion",
    ]);
    assert!(
        added.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&added.stderr)
    );

    let inspector = Inspector::spawn(store.repo.path());
    let attention = inspector.get_json("/api/attention");

    assert_eq!(attention["schema"], "pointbreak.inspect-attention");
    assert!(
        attention["projectionStamp"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(attention.get("eventSetHash").is_none());

    let items = attention["items"].as_array().unwrap();
    let kinds: Vec<&str> = items
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"open_input_request"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"failed_validation"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"ambiguous_assessment"), "kinds: {kinds:?}");

    // Stage guard (invariant 2): no item carries a "stage" key, and no field
    // anywhere carries a lifecycle-stage value.
    for item in items {
        let obj = item.as_object().unwrap();
        assert!(
            !obj.contains_key("stage"),
            "item carries a stage key: {item}"
        );
        for (key, value) in obj {
            if let Some(text) = value.as_str() {
                assert!(
                    !matches!(text, "reviewing" | "deciding" | "done"),
                    "item field {key} carries a lifecycle-stage value: {item}"
                );
            }
        }
    }

    // failed_validation legitimately carries a VALIDATION outcome in "status".
    let failed = items
        .iter()
        .find(|item| item["kind"] == "failed_validation")
        .expect("a failed_validation item");
    let status = failed["status"].as_str().unwrap();
    assert!(
        status == "failed" || status == "errored",
        "failed_validation status must be failed/errored, got {status}"
    );
}

#[test]
fn api_history_returns_chronological_typed_summaries() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let history = inspector.get_json("/api/history");

    assert_eq!(history["schema"], "pointbreak.inspect-history");
    assert!(
        history["projectionStamp"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(history.get("eventSetHash").is_none());
    let entries = history["entries"].as_array().unwrap();
    // capture + explicit ref association + observation + input-request +
    // 2 assessments + 2 validation checks. Capture itself no longer infers
    // continuity; the representative fixture records that association.
    assert_eq!(history["eventCount"], 8);
    assert_eq!(history["historyCount"], 8);
    assert_eq!(entries.len(), 8, "one entry per recorded event");

    // Entries are chronological (occurredAt ascending).
    let stamps: Vec<i64> = entries.iter().map(occurred_instant).collect();
    assert!(
        stamps.windows(2).all(|w| w[0] <= w[1]),
        "entries must be sorted by occurredAt asc: {stamps:?}"
    );

    // Every entry carries the identity fields the UI reads.
    for entry in entries {
        assert!(entry["eventId"].as_str().unwrap().starts_with("evt:"));
        assert!(
            entry["payloadHash"]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );
        assert!(
            entry["writer"]["actorId"]
                .as_str()
                .unwrap()
                .starts_with("actor:")
        );
        // The summary is kind-tagged. The capture event carries a domain-named
        // kind distinct from its envelope event type; every other event's tag
        // matches its event type.
        if entry["eventType"] == "work_object_proposed" {
            assert_eq!(entry["summary"]["kind"], "revision_captured");
        } else {
            assert_eq!(entry["summary"]["kind"], entry["eventType"]);
        }
    }

    // The observation summary carries its title and range target.
    let observations = entries_of_type(&history, "review_observation_recorded");
    assert_eq!(observations.len(), 1);
    let obs = observations[0];
    assert_eq!(obs["summary"]["title"], "Observed change");
    assert_eq!(obs["summary"]["target"]["kind"], "range");
    assert_eq!(obs["summary"]["target"]["filePath"], "src/lib.rs");
    assert_eq!(obs["summary"]["target"]["startLine"], 2);
    assert_eq!(obs["summary"]["target"]["endLine"], 2);
    assert_eq!(obs["trackId"], "agent:codex");
    assert_eq!(obs["subject"]["revisionId"], store.revision_id.as_str());
}

#[test]
fn api_units_lists_captured_unit_with_counts_and_target_display() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let units = inspector.get_json("/api/revisions");

    assert_eq!(units["schema"], "pointbreak.inspect-revisions-page.v1");
    assert!(units["asOf"].is_string());
    assert!(units["next"].is_null());
    assert_eq!(units["revisionCount"], 1);
    let entry = &units["entries"][0];
    assert_eq!(entry["revisionId"], store.revision_id.as_str());
    assert_eq!(entry["snapshotId"], store.snapshot_id.as_str());

    // The path-private derived display block is spliced in (regression alongside
    // cli_inspect_target_display.rs).
    assert!(entry["targetDisplay"]["label"].is_string());
    assert_eq!(entry["targetDisplay"]["pathPrivate"], true);
    assert!(entry["targetDisplay"]["head"]["commitOidShort"].is_string());
}

#[test]
fn api_revision_composite_preserves_fact_writer_identity_fields() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let revision = inspector.get_json(&format!("/api/revisions/{}", urlencode(&store.revision_id)));

    for collection in [
        "observations",
        "inputRequests",
        "assessments",
        "validationChecks",
    ] {
        for fact in revision[collection]
            .as_array()
            .unwrap_or_else(|| panic!("{collection} is an array"))
        {
            let writer = &fact["writer"];
            assert!(writer["actorId"].as_str().unwrap().starts_with("actor:"));
            assert!(writer["producer"]["name"].is_string());
            assert!(writer["producer"]["version"].is_string());
            assert_ne!(fact["trackId"], writer["actorId"]);
        }
    }
}

#[test]
fn api_revision_composite_preserves_response_state_reason_and_writer() {
    let store = representative_store();
    let repo = store.repo.path().to_str().unwrap();
    let request_id = {
        let inspector = Inspector::spawn(store.repo.path());
        let revision =
            inspector.get_json(&format!("/api/revisions/{}", urlencode(&store.revision_id)));
        revision["inputRequests"][0]["id"]
            .as_str()
            .expect("representative request id")
            .to_owned()
    };
    let output = support::pointbreak([
        "input-request",
        "respond",
        &request_id,
        "--repo",
        repo,
        "--outcome",
        "approved",
        "--reason",
        "reviewer approves the evidence",
    ]);
    assert!(
        output.status.success(),
        "input-request respond failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let inspector = Inspector::spawn(store.repo.path());
    let revision = inspector.get_json(&format!("/api/revisions/{}", urlencode(&store.revision_id)));
    let request = &revision["inputRequests"][0];
    assert_eq!(request["status"], "responded");
    let response = &request["responses"][0];
    assert_eq!(response["outcome"], "approved");
    assert_eq!(response["reason"], "reviewer approves the evidence");
    assert!(response["createdAt"].is_string());
    assert!(
        response["writer"]["actorId"]
            .as_str()
            .expect("response writer actor id")
            .starts_with("actor:")
    );
    assert!(response["writer"]["producer"]["name"].is_string());
    assert!(response["writer"]["producer"]["version"].is_string());
}

#[test]
fn api_units_include_additive_overview_summary() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let units = inspector.get_json("/api/revisions");
    let revision = inspector.get_json(&format!("/api/revisions/{}", urlencode(&store.revision_id)));

    let entry = &units["entries"][0];
    assert_eq!(entry["revisionId"], store.revision_id.as_str());
    assert_eq!(entry["snapshotId"], store.snapshot_id.as_str());
    assert!(entry["target"].is_object());
    assert!(entry["base"].is_object());
    assert!(entry["targetDisplay"].is_object());

    let overview = &entry["overview"];
    assert_eq!(overview["currentAssessment"]["status"], "resolved");
    assert_eq!(overview["currentAssessment"]["assessment"], "accepted");

    let attention = &overview["attention"];
    assert_eq!(attention["unassessed"], false);
    assert_eq!(attention["acceptedWithFollowUp"], false);
    assert_eq!(attention["openInputRequestCount"], 1);
    // The fixture's one request is open, not responded — the responded count
    // is the client's `is:answered` source and must not fold non-responded
    // states.
    assert_eq!(attention["respondedInputRequestCount"], 0);
    assert_eq!(attention["failedValidationCount"], 1);
    assert_eq!(attention["erroredValidationCount"], 0);
    assert_eq!(attention["staleFactCount"], 0);

    let validation_continuity = &overview["validationContinuity"];
    assert_eq!(validation_continuity["outstandingFailedCount"], 1);
    assert_eq!(validation_continuity["outstandingErroredCount"], 0);
    assert_eq!(validation_continuity["recoveredCount"], 0);
    assert_eq!(validation_continuity["passedCount"], 1);
    assert_eq!(validation_continuity["skippedOnlyCount"], 0);

    let counts = &overview["counts"];
    assert_eq!(counts["files"], revision["summary"]["fileCount"]);
    assert_eq!(counts["rows"], revision["summary"]["rowCount"]);
    assert_eq!(
        counts["observations"],
        revision["summary"]["observationCount"]
    );
    assert_eq!(
        counts["inputRequests"],
        revision["summary"]["inputRequestCount"]
    );
    assert_eq!(
        counts["assessments"],
        revision["summary"]["assessmentCount"]
    );
    assert_eq!(
        counts["validationChecks"],
        revision["summary"]["validationCheckCount"]
    );

    let latest_activity = &overview["latestActivity"];
    if !latest_activity.is_null() {
        assert!(latest_activity["kind"].is_string());
        assert!(latest_activity["title"].is_string());
        assert!(latest_activity["at"].is_string());
    }

    // The additive per-revision fact-meta aggregation: track ids, writer actor
    // ids, and observation tags unioned across the four fact families.
    let tracks = overview["tracks"]
        .as_array()
        .expect("tracks is an array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(tracks.contains(&"agent:codex"));
    assert!(tracks.contains(&"human:kevin"));

    let actors = overview["actors"].as_array().expect("actors is an array");
    assert!(!actors.is_empty());
    assert!(
        actors
            .iter()
            .all(|v| v.as_str().unwrap().starts_with("actor:"))
    );

    // representative_store() never tags an observation, so this fixture's union
    // is empty — the shape (a present, empty array) is what this pins.
    assert_eq!(overview["tags"], serde_json::json!([]));
}

/// A fresh page request reflects the current store snapshot; it never relies on
/// the retired complete serialized response cache.
#[test]
fn api_revisions_page_serves_fresh_payload_after_store_writes() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let first_revision = capture(repo.path());

    let inspector = Inspector::spawn(repo.path());
    let initial = inspector.get_json("/api/revisions");
    assert_eq!(initial["revisionCount"], 1);
    assert_eq!(initial["entries"][0]["revisionId"], first_revision.as_str());

    // Unchanged store version: the deterministic first page is identical.
    let repeat = inspector.get_json("/api/revisions");
    assert_eq!(repeat, initial);

    // A store write moves the snapshot and the new revision appears.
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_revision = capture(repo.path());
    inspector.rebuild_legacy_derived_projection();
    let refreshed = inspector.get_json("/api/revisions");
    assert_eq!(refreshed["revisionCount"], 2);
    let ids: Vec<&str> = refreshed["entries"]
        .as_array()
        .expect("entries is an array")
        .iter()
        .filter_map(|entry| entry["revisionId"].as_str())
        .collect();
    assert!(ids.contains(&first_revision.as_str()), "{ids:?}");
    assert!(ids.contains(&second_revision.as_str()), "{ids:?}");
    assert_ne!(refreshed["projectionStamp"], initial["projectionStamp"]);
}

#[test]
fn api_revisions_pages_are_bounded_and_stale_tokens_require_restart() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let first_revision = capture(repo.path());
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_revision = capture(repo.path());

    let inspector = Inspector::spawn(repo.path());
    let first = inspector.get_json("/api/revisions?limit=1");
    assert_eq!(first["schema"], "pointbreak.inspect-revisions-page.v1");
    assert_eq!(first["revisionCount"], 2);
    assert_eq!(first["entries"].as_array().unwrap().len(), 1);
    let next = first["next"].as_str().expect("first page continuation");

    let second = inspector.get_json(&format!("/api/revisions?limit=1&after={next}"));
    assert_eq!(second["asOf"], first["asOf"]);
    assert!(second["next"].is_null());
    let ids = [
        first["entries"][0]["revisionId"].as_str().unwrap(),
        second["entries"][0]["revisionId"].as_str().unwrap(),
    ];
    assert_ne!(ids[0], ids[1]);
    assert!(ids.contains(&first_revision.as_str()));
    assert!(ids.contains(&second_revision.as_str()));

    repo.write("src/lib.rs", "pub fn value() -> u32 { 4 }\n");
    capture(repo.path());
    inspector.rebuild_legacy_derived_projection();
    let (status, body) = inspector.get_error(&format!("/api/revisions?limit=1&after={next}"));
    assert!(status.contains("409 Conflict"));
    assert_eq!(body["error"], "restart_required");

    let (status, _) = inspector.get_error("/api/revisions?limit=501");
    assert!(status.contains("400 Bad Request"));
    let (status, _) = inspector.get_error("/api/revisions?after=not-base64!!");
    assert!(status.contains("400 Bad Request"));
}

#[test]
fn api_snapshot_returns_snapshot_scoped_artifact() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let snapshot = inspector.get_json(&format!("/api/snapshots/{}", urlencode(&store.snapshot_id)));

    assert_eq!(snapshot["schema"], "pointbreak.review-snapshot");
    assert_eq!(snapshot["version"], 1);

    // Object-scoped wire (#146): content hash + frozen diff only — no
    // identity/endpoint fields. Identity/target display live on /api/revisions(/{id}).
    assert!(
        snapshot["contentHash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(snapshot.get("revisionId").is_none());
    assert!(snapshot.get("target").is_none());
    assert!(snapshot.get("base").is_none());
    assert!(snapshot.get("source").is_none());
    assert!(snapshot.get("worktreeRootRedacted").is_none());

    // The captured diff has a real file with a hunk consistent with the edit.
    let files = snapshot["snapshot"]["files"].as_array().unwrap();
    assert!(!files.is_empty());
    let hunks = files[0]["hunks"].as_array().unwrap();
    assert!(!hunks.is_empty());
}

#[test]
fn api_freshness_exposes_the_event_count_marker() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let history = inspector.get_json("/api/history");
    let freshness = inspector.get_json("/api/freshness");

    assert_eq!(freshness["schema"], "pointbreak.inspect-freshness");
    assert_eq!(freshness["version"], 1);
    // The cheap change key is the event-log head marker — the event count, equal
    // to what a full history read reports, but computed without the full read.
    // (Monotonic-on-append and stable-across-envelope-edit are proven at the
    // journal level, in the backend `head_marker` tests.)
    assert!(freshness["eventCount"].is_u64());
    assert_eq!(freshness["eventCount"], history["eventCount"]);
    // The full-read fields are gone from the cheap probe: the freshness path no
    // longer folds or hashes the log. The event-set hash stays the authoritative
    // confirm stamp on the full-read endpoints (asserted for /api/history above).
    assert!(freshness.get("eventSetHash").is_none());
    assert!(freshness.get("diagnosticCount").is_none());
    // The commit-graph stamp is the second change key: a pure-git ref move —
    // most importantly a landing fast-forward — flips revision merge statuses
    // without appending an event, and the polling client refetches on either
    // key (#467).
    assert!(freshness["commitGraphStamp"].is_string());
}

#[test]
fn error_routes_over_real_socket() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    // Unknown route → 404 JSON.
    let (status, body) = inspector.get_error("/api/nope");
    assert!(status.contains("404"), "status: {status}");
    assert_eq!(body["error"], "no such route");

    // Missing required path member → 400 JSON.
    let (status, body) = inspector.get_error("/api/snapshots/");
    assert!(status.contains("400"), "status: {status}");
    assert!(body["error"].as_str().unwrap().contains("id"));

    // Non-GET method → 405.
    let status = inspector.request("POST", "/api/history");
    assert!(status.contains("405"), "status: {status}");
}

#[test]
fn payloads_never_expose_raw_repository_paths_on_path_private_surfaces() {
    let store = representative_store();
    let repo_path = store.repo.path().to_string_lossy().to_string();
    let inspector = Inspector::spawn(store.repo.path());

    // The freshness probe is a bare event count — genuinely path-free.
    let freshness = inspector.get_json("/api/freshness");
    assert!(!freshness.to_string().contains(&repo_path));

    // The snapshot wire is object-scoped — it carries no endpoint/target at all,
    // so there is no worktree path to leak (the redaction logic is gone).
    let snapshot = inspector.get_json(&format!("/api/snapshots/{}", urlencode(&store.snapshot_id)));
    assert!(snapshot.get("target").is_none());
    assert!(
        !snapshot.to_string().contains(&repo_path),
        "object-scoped wire must not carry the raw worktree path"
    );

    // The derived targetDisplay label on /api/revisions is always path-private
    // (basename + short OID only), even though the verbatim `target.worktreeRoot`
    // it sits beside legitimately carries the path for a working-tree capture
    // (see finding: no-raw-paths scope widened post-0062).
    let units = inspector.get_json("/api/revisions");
    let target_display = &units["entries"][0]["targetDisplay"];
    assert!(!target_display.to_string().contains(&repo_path));
}

#[test]
fn inspect_history_endpoint_renders_endorsement_readback() {
    let home = tempfile::tempdir().unwrap();
    let env_home = home.path().to_str().unwrap();
    let env: [(&str, &str); 1] = [("POINTBREAK_HOME", env_home)];
    assert!(
        pointbreak_env(["key", "init", "--name", "default"], &env)
            .status
            .success()
    );
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn v() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn v() -> u32 { 2 }\n");
    let repo_arg = repo.path().to_str().unwrap();
    // Enroll the default key under kevin (reader trust config in the repo).
    assert!(
        pointbreak_env(
            [
                "key",
                "enroll",
                "default",
                "--actor",
                "actor:git-email:kevin@swiber.dev",
                "--repo",
                repo_arg,
            ],
            &env,
        )
        .status
        .success()
    );
    // Capture UNSIGNED so the detached endorsement carrier is not deduped, then endorse.
    assert!(
        pointbreak_env(
            ["capture", "--repo", repo_arg],
            &[("POINTBREAK_HOME", env_home), ("POINTBREAK_SIGNING", "off")],
        )
        .status
        .success()
    );
    let target = captured_event_id(repo.path());
    assert!(
        pointbreak_env(
            ["endorse", &target, "--repo", repo_arg],
            &[
                ("POINTBREAK_HOME", env_home),
                ("POINTBREAK_ACTOR_ID", "actor:git-email:kevin@swiber.dev"),
            ],
        )
        .status
        .success()
    );

    // The inspector reads the repo's reader config (allowed-signers.json), so it
    // resolves the same reader-relative classification as the CLI.
    let inspector = Inspector::spawn(repo.path());
    let history = inspector.get_json("/api/history");
    let endorsement = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e.get("endorsements").and_then(|x| x.get(0)))
        .expect("an endorsement readback in the inspector history");
    assert_eq!(endorsement["classification"], "endorsement-trusted");
    assert_eq!(endorsement["endorser"], "actor:git-email:kevin@swiber.dev");
}

#[test]
fn tokens_css_is_served_as_the_single_token_source() {
    let (_repo, inspector) = served_asset_inspector();

    // The fourth served asset is reachable and carries the semantic status
    // aliases, the radii scale, and the sans stack — the single token source.
    let (status, body) = inspector.raw_get("/tokens.css");
    assert!(
        status.contains("200 OK"),
        "tokens.css is served, got {status}"
    );
    assert!(
        body.contains("--success"),
        "tokens.css holds the semantic status aliases"
    );
    assert!(
        body.contains("--r-md"),
        "tokens.css carries the radii scale"
    );
    assert!(body.contains("--sans"), "tokens.css carries the sans stack");

    // index.html links tokens.css before app.css so the cascade resolves vars first.
    let index = inspector.get_text("/");
    let tokens_at = index.find("/tokens.css").expect("index links /tokens.css");
    let app_at = index.find("/app.css").expect("index links /app.css");
    assert!(
        tokens_at < app_at,
        "tokens.css must be linked before app.css"
    );
}

#[test]
fn app_css_no_longer_declares_the_root_token_block() {
    let (_repo, inspector) = served_asset_inspector();
    let app_css = inspector.get_text("/app.css");
    // The single :root lives in tokens.css now; app.css is component rules only.
    // Match the bare selector so `:root{` (no space) cannot slip past the guard.
    assert!(
        !app_css.contains(":root"),
        "app.css must not declare any :root token block (single-sourced in tokens.css)"
    );
}

#[test]
fn design_system_docs_state_the_component_state_contract() {
    let readme = include_str!("../src/cli/inspect/design-system/README.md");
    let styles = include_str!("../src/cli/inspect/design-system/styles.css");

    assert!(
        !styles.contains("mirror the live inspector 1:1"),
        "the gallery stylesheet must not claim complete live-app mirroring"
    );
    assert!(
        readme.contains("component/state preview"),
        "README names the narrower gallery contract"
    );
    assert!(
        readme.contains("not a full live-app mirror"),
        "README says runtime behavior belongs to the live inspector"
    );
    assert!(
        readme.contains("shared tokens"),
        "README keeps token sharing explicit"
    );
    assert!(
        readme.contains("status/readback/diff/shell/feedback"),
        "README names the critical parity surface set"
    );
    assert!(
        readme.contains("../assets/tokens.css") && readme.contains("live token source"),
        "README names the served token sheet as Review's live source"
    );
    assert!(
        readme.contains("contrast-check.mjs") && readme.contains("audit of record"),
        "README names the product-local contrast audit"
    );
    assert!(
        readme.contains("Node") && readme.contains("design tooling only"),
        "README keeps Node outside the Rust build and runtime"
    );
    assert!(
        !readme.contains("PR #261") && !styles.contains("PR #261"),
        "gallery docs should describe current state, not a completed PR redo"
    );
}

#[test]
fn design_system_bake_is_gated_by_a_local_live_token_audit() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let audit_path = root.join("src/cli/inspect/design-system/contrast-check.mjs");
    let audit = std::fs::read_to_string(&audit_path)
        .unwrap_or_else(|error| panic!("{} must exist: {error}", audit_path.display()));
    let bake = std::fs::read_to_string(root.join("src/cli/inspect/design-system/_bodies/bake.sh"))
        .expect("design-system bake script is readable");

    for required in [
        "assets/tokens.css",
        "--bg-row-sel",
        "--sel-bg",
        "--diff-add-fg",
        "--emph-add-bg",
        "--error-bg",
        "--evt-assessment",
        "--tok-keyword",
    ] {
        assert!(audit.contains(required), "audit must require {required}");
    }
    assert!(
        !audit.contains("withpointbreak.com"),
        "the product audit must not depend on the marketing repository"
    );

    let audit_at = bake
        .find("contrast-check.mjs")
        .expect("bake invokes the product-local contrast audit");
    let publish_at = bake
        .find("cat \"$TOKENS\"")
        .expect("bake publishes the generated token layer");
    assert!(
        audit_at < publish_at,
        "contrast verification must run before generated files are written"
    );
}

#[test]
fn design_system_gallery_is_claude_design_sync_ready() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let design_system = root.join("src/cli/inspect/design-system");
    let styles = std::fs::read_to_string(design_system.join("styles.css"))
        .expect("design-system stylesheet is readable");
    let bake = std::fs::read_to_string(design_system.join("_bodies/bake.sh"))
        .expect("design-system bake script is readable");
    let readme = std::fs::read_to_string(design_system.join("README.md"))
        .expect("design-system README is readable");
    let gitignore = std::fs::read_to_string(design_system.join(".gitignore"))
        .expect("design-system gitignore is readable");
    let identity = std::fs::read_to_string(design_system.join("_bodies/identity-large.body.html"))
        .expect("large identity body is readable");
    let brand_check = std::fs::read_to_string(design_system.join("brand-check.mjs"))
        .expect("design-system brand checker is readable");

    assert!(
        !styles.contains("url(\"/pointbreak-logo-mono") && !styles.contains("../../assets/"),
        "gallery styles must not use origin-absolute or project-escaping mono-logo URLs"
    );
    assert!(
        styles.contains("url(\"logo/pointbreak-logo-mono.svg\")"),
        "gallery styles use one project-root-relative mono-logo URL"
    );
    assert!(
        bake.contains(
            "cp \"$DS/../assets/pointbreak-logo-mono.svg\" \"$DS/logo/pointbreak-logo-mono.svg\""
        ),
        "bake publishes the live mono logo inside the synced project"
    );
    assert!(
        bake.contains("s#url(\"logo/#url(\"../logo/#g"),
        "bake rewrites project-root logo URLs for one-level-deep cards"
    );
    assert!(
        readme.contains("pointbreak-product-ds"),
        "README names the active Claude Design project"
    );
    assert!(
        identity.contains("<svg class=\"large-identity-mark large-identity-mark-multiband\"")
            && !identity.contains("<img"),
        "large identity must inline multiband geometry so SVG sanitization cannot remove its fills"
    );
    for fill in [
        "var(--wave-deep)",
        "var(--wave-trough)",
        "var(--wave-face)",
        "var(--wave-mid)",
        "var(--wave-crest)",
    ] {
        assert!(
            styles.contains(fill),
            "large identity styles must use {fill}"
        );
    }
    assert!(
        brand_check.contains("_bodies/identity-large.body.html")
            && brand_check.contains("inline identity geometry"),
        "brand check must validate inline identity geometry against the brand lock"
    );
    for ignored in [
        "/logo/pointbreak-logo-mono.svg",
        "/_ds_*",
        "/_adherence.oxlintrc.json",
        "templates/**/.thumbnail",
    ] {
        assert!(
            gitignore.contains(ignored),
            "gitignore must include {ignored}"
        );
    }
}

#[test]
fn design_system_brand_assets_are_locked_and_verified_offline() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let design_system = root.join("src/cli/inspect/design-system");
    let lock_path = design_system.join("pointbreak-brand.lock.json");
    let lock_source = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|error| panic!("{} must exist: {error}", lock_path.display()));
    let lock: serde_json::Value =
        serde_json::from_str(&lock_source).expect("brand lock is valid JSON");
    let checker_path = design_system.join("brand-check.mjs");
    let checker = std::fs::read_to_string(&checker_path)
        .unwrap_or_else(|error| panic!("{} must exist: {error}", checker_path.display()));
    let bake = std::fs::read_to_string(design_system.join("_bodies/bake.sh"))
        .expect("design-system bake script is readable");
    let server = std::fs::read_to_string(root.join("src/cli/inspect/server.rs"))
        .expect("inspector server source is readable");
    let index = std::fs::read_to_string(root.join("src/cli/inspect/assets/index.html"))
        .expect("inspector index is readable");

    assert_eq!(lock["schema"], "com.withpointbreak.brand-lock/v1");
    assert_eq!(
        lock["source"]["repository"],
        "https://github.com/withpointbreak/brand"
    );
    assert_eq!(
        lock["source"]["commit"],
        "45f3bc61a00535f5f7b59bf04dc6391a1153f31c"
    );
    assert_eq!(
        lock["source"]["manifestSha256"],
        "a6d36770cd2e9db2951c45835c7739fbb6d89ad45e959c50fe2bbe2e7a76eabe"
    );
    for field in ["commit", "manifestSha256"] {
        let value = lock["source"][field]
            .as_str()
            .unwrap_or_else(|| panic!("source.{field} must be a string"));
        let expected_len = if field == "commit" { 40 } else { 64 };
        assert_eq!(value.len(), expected_len, "source.{field} has exact length");
        assert!(
            value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "source.{field} is lowercase hexadecimal"
        );
    }

    let destinations = lock["artifacts"]
        .as_array()
        .expect("brand lock artifacts are an array")
        .iter()
        .map(|artifact| {
            artifact["destination"]
                .as_str()
                .expect("every locked artifact has a destination")
        })
        .collect::<std::collections::BTreeSet<_>>();
    let mut expected = vec![
        "src/cli/inspect/assets/pointbreak-logo-mono.svg".to_owned(),
        "src/cli/inspect/design-system/logo/pointbreak-logo.svg".to_owned(),
        "src/cli/inspect/design-system/fonts/OFL.txt".to_owned(),
    ];
    for name in [
        "Bold",
        "BoldItalic",
        "ExtraBold",
        "ExtraBoldItalic",
        "ExtraLight",
        "ExtraLightItalic",
        "Italic",
        "Light",
        "LightItalic",
        "Medium",
        "MediumItalic",
        "Regular",
        "SemiBold",
        "SemiBoldItalic",
        "Thin",
        "ThinItalic",
    ] {
        expected.push(format!(
            "src/cli/inspect/design-system/fonts/JetBrainsMono-{name}.woff2"
        ));
    }
    for destination in expected {
        assert!(
            destinations.contains(destination.as_str()),
            "brand lock must cover {destination}"
        );
    }

    for forbidden in [
        "node:child_process",
        "fetch(",
        "http.request",
        "https.request",
        "POINTBREAK_BRAND_DIR",
        "/Users/",
    ] {
        assert!(
            !checker.contains(forbidden),
            "offline checker must not contain {forbidden}"
        );
    }
    let brand_at = bake
        .find("brand-check.mjs")
        .expect("bake invokes the offline brand checker");
    let audit_at = bake
        .find("contrast-check.mjs")
        .expect("bake invokes the local contrast audit");
    assert!(
        brand_at < audit_at,
        "brand verification must precede contrast verification"
    );
    assert!(
        !server.contains("design-system/logo") && !index.contains("pointbreak-logo.svg"),
        "the multiband logo must remain gallery-only; live chrome keeps its mono asset"
    );
}

#[test]
fn design_system_gallery_covers_live_shell_and_overlay_states() {
    let bodies = [
        include_str!("../src/cli/inspect/design-system/_bodies/navigation-topbar.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/inputs-controls.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/feedback-diagnostics.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/data-diff.body.html"),
    ]
    .join("\n");
    let styles = include_str!("../src/cli/inspect/design-system/styles.css");
    let bake = include_str!("../src/cli/inspect/design-system/_bodies/bake.sh");

    for marker in [
        "id=\"topbar\"",
        "id=\"lens-switcher\"",
        "class=\"lens-tab\"",
        "class=\"split\"",
        "id=\"master\"",
        "id=\"detail\"",
        "class=\"route-diagnostic\"",
        "id=\"cmd-palette\"",
        "class=\"cmd-item\"",
        "class=\"cmd-empty\"",
        "id=\"key-help\"",
        "class=\"key-help-list\"",
        "class=\"lens-heading\">Timeline",
        "class=\"lens-meta\"",
        "data-lens=\"changes\"",
        "data-lens=\"attention\"",
        "data-state=\"degraded\"",
        "id=\"diff-page\"",
        "class=\"advisory-note\"",
        "class=\"reader-scope-note\"",
        "class=\"modal\"",
        "class=\"modal-card\"",
        "data-ds-state=\"narrow\"",
    ] {
        assert!(bodies.contains(marker), "gallery bodies include {marker}");
    }

    for selector in [
        ".lens-tab",
        ".route-diagnostic",
        ".cmd-item",
        ".key-help-list",
        ".lens-heading",
        ".lens-meta",
        ".diff-page",
        ".advisory-note",
        ".reader-scope-note",
        ".modal-card",
        ".split",
    ] {
        assert!(
            styles.contains(selector),
            "gallery styles include {selector}"
        );
    }

    for output in [
        "navigation/topbar-light.html",
        "inputs/controls-light.html",
        "feedback/diagnostics-light.html",
    ] {
        assert!(bake.contains(output), "bake matrix includes {output}");
    }

    let normalized_bake = bake.split_whitespace().collect::<Vec<_>>().join(" ");
    for named_pair in [
        "bake navigation-topbar.body.html navigation/topbar.html Navigation \"Navigation — top bar, tabs, stats\" \"\" \"\" \"Navigation — dark\" \"Dark theme\"",
        "bake inputs-controls.body.html inputs/controls.html Inputs \"Inputs — toolbar, buttons, toggles\" \"\" \"\" \"Inputs — dark\" \"Dark theme\"",
        "bake feedback-diagnostics.body.html feedback/diagnostics.html Feedback \"Feedback — diagnostics & errors\" \"\" \"\" \"Feedback — dark\" \"Dark theme\"",
    ] {
        assert!(
            normalized_bake.contains(named_pair),
            "dark theme twin carries explicit marker name + subtitle: {named_pair}"
        );
    }
}

#[test]
fn design_system_gallery_covers_the_shipped_attention_lens() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let body = std::fs::read_to_string(
        root.join("src/cli/inspect/design-system/_bodies/data-attention.body.html"),
    )
    .expect("Attention gallery body exists");
    let styles = std::fs::read_to_string(root.join("src/cli/inspect/design-system/styles.css"))
        .expect("gallery styles exist");

    for marker in [
        "change-card-attention",
        "change-card-attention-reason",
        "change-card-attention-ask",
        "change-card-attention-evidence",
        "change-card-attention-action",
        "change-card-attention-diagnostics",
    ] {
        assert!(
            body.contains(marker) || styles.contains(marker),
            "missing {marker}"
        );
    }
    for marker in [
        "Current Revision assessment coverage is incomplete.",
        "Assess every current Revision.",
        "Exact Revisions rev:sha256:aaaa1111 and rev:sha256:cccc2222",
        "Next: Open an exact Revision and record its assessment.",
        "Operative requests remain unresolved.",
        "Open request input-request:sha256:4f67c810.",
    ] {
        assert!(
            body.contains(marker),
            "Attention body must include {marker}"
        );
    }
}

#[test]
fn design_system_gallery_wraps_card_primaries_in_the_shipped_heading() {
    let cards = include_str!("../src/cli/inspect/design-system/_bodies/data-cards.body.html");
    let attention =
        include_str!("../src/cli/inspect/design-system/_bodies/data-attention.body.html");
    let styles = include_str!("../src/cli/inspect/design-system/styles.css");

    for body in [cards, attention] {
        assert!(
            body.contains("<h3 class=\"change-card-heading\">"),
            "gallery Change cards expose the card headline through a real heading"
        );
    }
    assert!(
        styles.contains(".unit-card > h3.change-card-heading"),
        "gallery styles must reset the card heading wrapper typography"
    );
    assert!(
        attention.contains("<h2 class=\"attention-group-heading\">"),
        "gallery Attention lens shows the served reason-type group headings"
    );
    assert!(
        styles.contains(".attention-group-heading"),
        "gallery styles must style the Attention group heading"
    );
}

#[test]
fn design_system_promotes_selected_review_treatments_and_soft_operational_dark() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tokens = std::fs::read_to_string(root.join("src/cli/inspect/assets/tokens.css"))
        .expect("live Review tokens exist");
    for declaration in [
        "--bg: #101817;",
        "--bg-elev: #151f1e;",
        "--bg-row: #1b2725;",
        "--bg-row-sel: #243331;",
        "--bg-topbar: #131d1b;",
        "--sel-bg: #243331;",
        "--bg-code: #121c1a;",
        "--border: #2d3d39;",
        "--fg: #e5ebe7;",
        "--fg-dim: #9eaaa5;",
        "--accent: #5ce5f4;",
        "--accent-strong: #1fc4d6;",
        "--on-accent: #071012;",
        "--bg: #fbfaf7;",
        "--bg-elev: #ffffff;",
        "--bg-row: #f4f2ed;",
        "--bg-row-sel: #e4e1da;",
        "--bg-topbar: #f2f0eb;",
        "--sel-bg: #f4f2ed;",
        "--bg-code: #ffffff;",
        "--border: #a1aaa6;",
        "--fg: #1b1d1c;",
        "--fg-dim: #4e5853;",
        "--accent: #006875;",
        "--accent-strong: #007885;",
        "--on-accent: #ffffff;",
    ] {
        assert!(
            tokens.contains(declaration),
            "live tokens must promote {declaration}"
        );
    }

    // Density, semantic status, and syntax aliases were controls in the study,
    // not selected treatments.
    for unchanged in [
        "--row-pad: 8px 14px;",
        "--row-pad: 4px 12px;",
        "--success: #6dd28a;",
        "--success: #1a7f37;",
        "--tok-string: var(--success);",
        "--tok-type: var(--info);",
    ] {
        assert!(
            tokens.contains(unchanged),
            "unselected contract must remain unchanged: {unchanged}"
        );
    }

    let styles = std::fs::read_to_string(root.join("src/cli/inspect/design-system/styles.css"))
        .expect("gallery styles exist");
    let mono_identity = styles
        .split(".large-identity-mark-mono {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("large mono identity selector");
    let multiband_identity = styles
        .split(".large-identity-mark-multiband {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("large multiband identity selector");
    assert!(mono_identity.contains("display: none;"));
    assert!(multiband_identity.contains("display: block;"));

    let app_css = std::fs::read_to_string(root.join("src/cli/inspect/assets/app.css"))
        .expect("live component styles exist");
    assert!(app_css.contains("url(\"/pointbreak-logo-mono.svg\")"));
    assert!(
        !app_css.contains("pointbreak-logo.svg"),
        "compact live chrome must remain mono"
    );
}

#[test]
fn design_system_final_state_has_no_temporary_visual_system() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !root.join("src/cli/inspect/design-system/variants").exists(),
        "the promoted visual system must not leave a temporary variant directory"
    );

    let bake = include_str!("../src/cli/inspect/design-system/_bodies/bake.sh");
    for forbidden in [
        "data-visual-variant",
        "bake_variant",
        "bake_comparison",
        "comparisons/",
    ] {
        assert!(
            !bake.contains(forbidden),
            "final bake must not contain {forbidden}"
        );
    }
    assert!(bake.contains("identity/large.html"));
    assert!(bake.contains("identity/large-light.html"));
    assert!(bake.contains("data/attention.html"));
    assert!(bake.contains("data/attention-light.html"));

    let review_facts =
        include_str!("../src/cli/inspect/design-system/_bodies/data-review-facts.body.html");
    for marker in ["replaced", "current", "signature valid"] {
        assert!(
            review_facts.contains(marker),
            "review-facts comparison preserves {marker}"
        );
    }
    let attention =
        include_str!("../src/cli/inspect/design-system/_bodies/data-attention.body.html");
    for marker in [
        "attention-group-heading",
        "change-card-attention-evidence",
        "change-card-attention-action",
        "accepted with follow-up",
    ] {
        assert!(attention.contains(marker));
    }
    assert!(!attention.contains("stale-assessment"));

    let large_identity =
        include_str!("../src/cli/inspect/design-system/_bodies/identity-large.body.html");
    assert!(
        large_identity.contains("<svg class=\"large-identity-mark large-identity-mark-multiband\"")
    );
    assert!(!large_identity.contains("<img"));
}

#[test]
fn design_system_soft_operational_dark_study_stays_gallery_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let study = root.join("src/cli/inspect/design-system/studies/soft-operational-dark");
    for required in ["README.md", "tokens.css", "audit.mjs", "bake.sh"] {
        assert!(
            study.join(required).is_file(),
            "soft operational study must include {required}"
        );
    }

    let study_tokens = std::fs::read_to_string(study.join("tokens.css"))
        .expect("soft operational study tokens exist");
    assert!(
        study_tokens.contains("data-tone=\"study-baseline\""),
        "study must retain the accepted pre-trial baseline"
    );
    for held_constant in [
        "--accent",
        "--success",
        "--warning",
        "--danger",
        "--diff-add-bg",
        "--tok-keyword",
        "--row-pad",
    ] {
        assert!(
            !study_tokens.contains(held_constant),
            "study must not override held-constant token {held_constant}"
        );
    }

    let live_tokens = include_str!("../src/cli/inspect/assets/tokens.css");
    let live_styles = include_str!("../src/cli/inspect/assets/app.css");
    let canonical_bake = include_str!("../src/cli/inspect/design-system/_bodies/bake.sh");
    for live_source in [live_tokens, live_styles, canonical_bake] {
        assert!(
            !live_source.contains("soft-operational"),
            "the gallery-only study must not enter live tokens, styles, or the canonical bake"
        );
    }
}

#[test]
fn design_system_contrast_audit_gates_every_syntax_tinted_row_pair() {
    let audit = include_str!("../src/cli/inspect/design-system/contrast-check.mjs");
    for marker in [
        "add row",
        "delete row",
        "emphasized add",
        "emphasized delete",
    ] {
        assert!(audit.contains(marker), "final audit must cover {marker}");
    }
    assert!(
        !audit.contains("result.diagnostic") && !audit.contains("diagnostic = false"),
        "syntax/tinted-row pairs must be release gates, not diagnostics"
    );
    assert!(!audit.contains("--variant"));

    let tokens = include_str!("../src/cli/inspect/assets/tokens.css");
    for correction in [
        "--diff-add-bg: #f3fbf3;",
        "--diff-del-bg: #fff8f6;",
        "--emph-add-bg: #e0ffe0;",
        "--emph-del-bg: #fff2e6;",
    ] {
        assert!(
            tokens.contains(correction),
            "light diff correction must include {correction}"
        );
    }
}

#[test]
fn review_visual_promotion_leaves_terminal_palettes_compatibility_frozen() {
    let terminal = include_str!("../src/cli/theme.rs");
    let readme = include_str!("../src/cli/inspect/design-system/README.md");
    assert!(readme.contains("remain compatibility-frozen"));
    assert!(readme.contains("not mechanically follow"));
    for pinned in [
        "\\x1b[38;2;90;169;230m",  // existing dark function color
        "\\x1b[48;2;0;96;0m",      // existing dark add emphasis
        "\\x1b[38;2;3;105;161m",   // existing light function color
        "\\x1b[48;2;160;239;160m", // existing light add emphasis
    ] {
        assert!(
            terminal.contains(pinned),
            "terminal compatibility pin must remain {pinned:?}"
        );
    }
}

#[test]
fn design_system_gallery_keeps_change_graph_panning_and_exact_copy_in_sync() {
    let styles = include_str!("../src/cli/inspect/design-system/styles.css");
    let data_cards = include_str!("../src/cli/inspect/design-system/_bodies/data-cards.body.html");

    assert!(
        styles.contains(".relationship-graph-viewport")
            && styles.contains("overflow-x: auto")
            && styles.contains("max-width: none"),
        "gallery Change graph should retain the live intrinsic-width panning contract"
    );
    assert!(
        data_cards.contains("data-graph-viewport")
            && data_cards.contains("tabindex=\"0\"")
            && data_cards.contains("data-graph-textual-equivalent"),
        "gallery Change graph should expose keyboard panning and a complete text alternative"
    );
    assert!(
        data_cards.contains("exact Revision rev:sha256:58fe0c5ff8b8; artifact sha256:b8ecfc8ffbb7")
            && data_cards.contains("Choose an exact current Revision"),
        "gallery Change cards should retain full exact identity and explicit plural choices"
    );
    assert!(
        !data_cards.contains("revision thread") && !data_cards.contains("current in thread"),
        "gallery examples should not revive Revision-thread ownership"
    );
}

#[test]
fn public_inspector_fixtures_describe_the_served_change_review() {
    let navigation_gallery =
        include_str!("../src/cli/inspect/design-system/_bodies/navigation-topbar.body.html");
    let input_gallery =
        include_str!("../src/cli/inspect/design-system/_bodies/inputs-controls.body.html");
    let timeline_gallery =
        include_str!("../src/cli/inspect/design-system/_bodies/data-timeline.body.html");
    let card_gallery =
        include_str!("../src/cli/inspect/design-system/_bodies/data-cards.body.html");
    let attention_gallery =
        include_str!("../src/cli/inspect/design-system/_bodies/data-attention.body.html");
    let diff_gallery = include_str!("../src/cli/inspect/design-system/_bodies/data-diff.body.html");
    let gallery = [
        navigation_gallery,
        input_gallery,
        timeline_gallery,
        card_gallery,
        attention_gallery,
        diff_gallery,
    ]
    .join("\n");
    for marker in [
        "Timeline",
        "Changes",
        "Attention",
        "Change card",
        "reason",
        "evidence",
        "next action",
        "data-state=\"degraded\"",
        "class=\"lens-heading\"",
        "id=\"diff-page\"",
        "data-graph-viewport",
    ] {
        assert!(
            gallery.contains(marker),
            "design gallery must present the served Change review's {marker:?}"
        );
    }
    for retired in [
        "data-lens=\"list\"",
        "data-lens=\"threads\"",
        "data-state=\"stalled\"",
        "Unit card",
        "revision thread",
        "diff-demo",
    ] {
        assert!(
            !gallery.contains(retired),
            "canonical gallery must not present retired composition marker {retired:?}"
        );
    }

    let gallery_about = include_str!("../src/cli/inspect/design-system/ABOUT.md");
    let gallery_readme = include_str!("../src/cli/inspect/design-system/README.md");
    assert!(gallery_about.contains("`pointbreak inspect`"));
    assert!(!gallery_about.contains("`shore inspect`"));
    assert!(gallery_readme.contains("Timeline, Changes, and Attention"));

    let (_repo, inspector) = served_asset_inspector();
    let help = inspector.get_text("/");
    for marker in [
        "open Timeline / Changes / Attention",
        "open the selected event or Change",
        "id=\"diff-page\"",
    ] {
        assert!(
            help.contains(marker),
            "served help and shell must describe the active Change review's {marker:?}"
        );
    }

    let manual = include_str!("../docs/manual-testing.md");
    for marker in [
        "Timeline",
        "Changes",
        "Attention",
        "No Changes.",
        ".revision.revisionId",
    ] {
        assert!(
            manual.contains(marker),
            "manual testing must cover the served Change review's {marker:?}"
        );
    }

    let density = include_str!("../src/cli/inspect/design-system/density-check.mjs");
    for marker in ["Timeline", "Changes", "Attention"] {
        assert!(
            density.contains(marker),
            "density fixtures must include the active {marker} lens"
        );
    }

    let browser = [
        include_str!("../scripts/change-inspector-browser-verify.sh"),
        include_str!("../scripts/change-inspector-browser-verify.mjs"),
    ]
    .join("\n");
    for marker in [
        ".revision.revisionId",
        "#connection-status",
        "#store-chip-repo",
        "#store-identity-rows",
        "#refresh-status",
        "degraded",
        "#master h1",
        "No Changes.",
        "change-card-attention-reason",
        "change-card-attention-evidence",
        "change-card-attention-action",
        "exact fact relationship graph",
        "data-graph-viewport",
        "density-compact",
        "#diff-page",
    ] {
        assert!(
            browser.contains(marker),
            "browser verification must retain the active Change review's {marker:?} marker"
        );
    }
    assert!(
        !browser.contains("data-state=\"stalled\"") && !browser.contains("\"stalled\""),
        "browser verification must describe recoverable liveness as degraded, not stalled"
    );
}

#[test]
fn canonical_change_cards_match_the_served_axes_and_keyboard_semantics() {
    let cards = include_str!("../src/cli/inspect/design-system/_bodies/data-cards.body.html");
    let topbar =
        include_str!("../src/cli/inspect/design-system/_bodies/navigation-topbar.body.html");

    for axis in [
        "<dt>Topology</dt>",
        "<dt>Lifecycle</dt>",
        "<dt>Attention</dt>",
        "<dt>Availability</dt>",
    ] {
        assert!(
            cards.contains(axis),
            "canonical Change cards must show the served {axis:?} state axis"
        );
    }
    assert!(
        !cards.contains("<dt>Qualification</dt>"),
        "canonical Change cards must not retain a non-served Qualification axis"
    );
    assert!(
        topbar.contains("class=\"lens-count\""),
        "canonical top bar must use the served Attention lens-count marker"
    );
    assert!(
        !topbar.contains("class=\"attention-badge\""),
        "canonical top bar must not retain the retired Attention badge marker"
    );
    assert!(
        !cards.contains("change-revision-node is-context\" tabindex=\"0\""),
        "relationship-only Change graph context must remain out of the tab order"
    );
}

#[test]
fn browser_program_checks_narrow_keyboard_bounds_for_both_relationship_graphs() {
    let browser = include_str!("../scripts/change-inspector-browser-verify.mjs");
    for (graph, variable, screenshot) in [
        (
            "change-revision-graph",
            "narrowChangeGraphViewport",
            "narrow-change-revision-graph",
        ),
        (
            "fact-relationship-graph",
            "narrowFactGraphViewport",
            "narrow-exact-detail",
        ),
    ] {
        let selector = format!("#detail-body .{graph} [data-graph-viewport]");
        let declaration = format!("const {variable} = page.locator(");
        let start = browser
            .find(&declaration)
            .unwrap_or_else(|| panic!("browser program must select the narrow {graph} viewport"));
        let tail = &browser[start..];
        let end = tail
            .find(screenshot)
            .unwrap_or_else(|| panic!("browser program must capture the exercised narrow {graph}"));
        let block = &tail[..end];
        let focus = format!("await {variable}.focus();");
        for marker in [
            selector.as_str(),
            focus.as_str(),
            "keyboard.press(\"End\")",
            "keyboard.press(\"Home\")",
            "isMeasuredGraphEnd(",
        ] {
            assert!(
                block.contains(marker),
                "browser program must exercise {marker:?} after selecting the narrow {graph} viewport"
            );
        }
    }
}

// The theme flip, the OS-preference default, and the localStorage round-trip are
// runtime client behavior; with no JS execution harness in the served envelope they
// cannot be unit-tested. These assert the served-copy contracts that the wiring is
// present — stable, user-visible strings and attributes — over the HTTP harness.
#[test]
fn tokens_css_carries_a_light_theme_override_block() {
    let (_repo, inspector) = served_asset_inspector();
    let tokens = inspector.get_text("/tokens.css");
    // The light theme is a semantic-alias override, not a second :root.
    assert!(
        tokens.contains("[data-theme=\"light\"]"),
        "tokens.css carries the light-theme alias override block"
    );
    // color-scheme is declared so native controls/scrollbars match the theme.
    assert!(
        tokens.contains("color-scheme"),
        "tokens.css declares color-scheme"
    );
}

#[test]
fn view_panel_exposes_accessible_theme_choices() {
    let (_repo, inspector) = served_asset_inspector();
    let index = inspector.get_text("/");
    assert!(
        index.contains(">Theme</span>")
            && index.contains("name=\"theme-mode\" value=\"system\"")
            && index.contains("name=\"theme-mode\" value=\"light\"")
            && index.contains("name=\"theme-mode\" value=\"dark\""),
        "the View panel carries explicit system/light/dark theme choices"
    );
}

// The rendered glyphs/shapes and the density flip are runtime CSS/DOM behavior;
// these assert the served-copy CSS contracts that the redundancy layer and the
// tokens are present, over the HTTP harness.
#[test]
fn status_palette_has_a_non_color_redundancy_layer() {
    let (_repo, inspector) = served_asset_inspector();
    let app_css = inspector.get_text("/app.css");
    // Color is not the only channel: each status carries a glyph via ::before content.
    assert!(
        app_css.contains("::before") && app_css.contains("content:"),
        "status classes carry a per-state glyph so meaning never rides on hue alone"
    );
    // Head vs superseded differs in border style, not only hue.
    assert!(
        app_css.contains("dashed"),
        "superseded revisions read as dashed, a shape cue beyond color"
    );
    // ID-heavy mono columns get tabular figures + slashed zero.
    assert!(
        app_css.contains("tabular-nums") && app_css.contains("slashed-zero"),
        "mono/id columns disambiguate 0/O and align digits"
    );
}

#[test]
fn positive_advisory_states_use_text_not_checkmark_glyphs() {
    let (_repo, inspector) = served_asset_inspector();
    let app_css = inspector.get_text("/app.css");
    let gallery_css = include_str!("../src/cli/inspect/design-system/styles.css");
    let gallery_bodies = [
        include_str!("../src/cli/inspect/design-system/_bodies/data-diff.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/data-review-facts.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/data-timeline.body.html"),
        include_str!("../src/cli/inspect/design-system/_bodies/feedback-diagnostics.body.html"),
    ]
    .join("\n");

    for (label, css) in [("app", app_css.as_str()), ("gallery", gallery_css)] {
        assert!(
            !css.contains("content: \"✓\""),
            "{label} CSS should not use a positive checkmark glyph"
        );
        for selector in [
            ".fact-status.passed::before",
            ".fact-status.responded::before",
            ".fact-status.current::before",
            ".verdict-accepted .verdict-value::before",
            ".verdict-accepted_with_follow_up .verdict-value::before",
            ".s-added::before",
        ] {
            assert!(
                !css.contains(selector),
                "{label} CSS should leave positive state labels text-only: {selector}"
            );
        }
        // The signature readback is the one positive state that leads with a
        // marker: a neutral middot (never a checkmark, guarded above) so a valid
        // timeline row still carries a status mark alongside the non-positive
        // glyphs. The served inspector and the gallery mirror stay in sync on it.
        assert!(
            css.contains(".verify-valid::before") && css.contains("content: \"·\""),
            "{label} signature readback leads valid rows with a neutral middot, not a checkmark"
        );
        for glyph in [
            "content: \"✕\"",
            "content: \"!\"",
            "content: \"?\"",
            "content: \"~\"",
            "content: \"○\"",
        ] {
            assert!(
                css.contains(glyph),
                "{label} CSS keeps non-positive status glyph redundancy: {glyph}"
            );
        }
    }

    for label in [
        "accepted",
        "passed",
        "responded",
        "current",
        "signature valid",
        "added",
    ] {
        assert!(
            gallery_bodies.contains(label),
            "gallery examples keep the positive state text label visible: {label}"
        );
    }
}

#[test]
fn tokens_css_carries_the_type_scale() {
    let (_repo, inspector) = served_asset_inspector();
    let tokens = inspector.get_text("/tokens.css");
    for step in ["--fs-xs", "--fs-sm", "--fs-md", "--fs-base"] {
        assert!(
            tokens.contains(step),
            "tokens.css carries the {step} type-scale step"
        );
    }
}

#[test]
fn view_panel_exposes_density_choices() {
    let (_repo, inspector) = served_asset_inspector();
    let index = inspector.get_text("/");
    assert!(
        index.contains(">Density</span>")
            && index.contains("name=\"density-mode\" value=\"comfortable\"")
            && index.contains("name=\"density-mode\" value=\"compact\""),
        "the View panel carries explicit comfortable/compact density choices"
    );
}

// The advisory / read-only framing is rendered DOM text, not a `title`-only tooltip.
// It moved from a persistent top-bar badge into the store-identity popover note
// (issue #391 follow-up): the badge was redundant on a wholly read-only tool, but the
// substantive posture — recorded state only, reader-relative verification — stays in
// the served index.html as a real `<p>`, not hidden behind a `title` attribute.
#[test]
fn advisory_framing_is_rendered_text_not_tooltip_only() {
    let (_repo, inspector) = served_asset_inspector();
    let index = inspector.get_text("/");

    assert!(
        index.contains("never gates writes") && index.contains("reader-relative"),
        "the store-identity popover carries the read-only / advisory framing as rendered text"
    );
}

#[test]
fn api_history_windows_with_limit_and_continues_via_offset() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let full = inspector.get_json("/api/history");
    let total = full["entries"].as_array().unwrap().len();
    let event_count = full["eventCount"].clone();
    assert!(
        total >= 2,
        "representative store should yield multiple history entries, got {total}"
    );

    let page1 = inspector.get_json("/api/history?limit=1");
    assert_eq!(page1["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page1["offset"], 0);
    // Identity always reports the full event set, never the window.
    assert_eq!(page1["eventCount"], event_count);
    assert_eq!(page1["matchCount"], total);

    // The window is positional: the next page is offset=1. No opaque cursor.
    let page2 = inspector.get_json("/api/history?limit=1&offset=1");
    assert_eq!(page2["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page2["offset"], 1);
    // Page two continues strictly after page one — no overlap.
    assert_ne!(
        page2["entries"][0]["eventId"],
        page1["entries"][0]["eventId"]
    );
    // The endpoint no longer carries an opaque cursor — paging is positional.
    assert!(full.as_object().unwrap().get("nextCursor").is_none());
    assert!(page1.as_object().unwrap().get("nextCursor").is_none());
}

#[cfg(feature = "bench")]
#[test]
fn api_history_adjacent_page_reads_a_trusted_longitudinal_l1_root() {
    use pointbreak::bench_support::longitudinal::{
        LongitudinalExecutionIdentityV1, LongitudinalMaterializeOptionsV1, LongitudinalTierV1,
        materialize_longitudinal_workload_v1,
    };

    let repo = GitRepo::new();
    pointbreak::session::set_store_mode_for_repo(
        repo.path(),
        pointbreak::session::StoreMode::Ephemeral,
    )
    .unwrap();
    materialize_longitudinal_workload_v1(LongitudinalMaterializeOptionsV1::new(
        repo.path(),
        LongitudinalTierV1::L1,
        LongitudinalExecutionIdentityV1 {
            source_commit: "1".repeat(40),
            source_tree: "2".repeat(40),
            cargo_lock_sha256: "3".repeat(64),
            runner_sha256: "4".repeat(64),
            build_profile: "endpoint-regression".to_owned(),
            operating_system: std::env::consts::OS.to_owned(),
            architecture: std::env::consts::ARCH.to_owned(),
            filesystem: "disposable".to_owned(),
            parent_commit: None,
        },
    ))
    .unwrap();

    let inspector = Inspector::spawn(repo.path());
    let adjacent = inspector.get_json("/api/history?order=desc&limit=100&offset=100");
    assert_eq!(adjacent["offset"], 100);
    assert_eq!(adjacent["entries"].as_array().unwrap().len(), 100);
    assert!(
        adjacent["matchCount"].as_u64().unwrap() > 200,
        "the adjacent page must come from the complete projected history"
    );
}

#[test]
fn api_history_rejects_malformed_window_params() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    // A non-numeric limit is a usage error.
    assert!(
        inspector
            .get_error("/api/history?limit=abc")
            .0
            .contains("400")
    );
    // A non-numeric offset is a usage error too.
    assert!(
        inspector
            .get_error("/api/history?offset=abc")
            .0
            .contains("400")
    );
    // A stray `cursor=` is not a recognized param — it is ignored, not a 400.
    assert_eq!(
        inspector.get_json("/api/history?cursor=whatever")["matchCount"],
        inspector.get_json("/api/history")["matchCount"]
    );
}

#[test]
fn api_history_q_filters_entries_and_reports_facets_and_match_count() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let full = inspector.get_json("/api/history");
    let observations = entries_of_type(&full, "review_observation_recorded").len();
    assert!(observations >= 1, "store should have observations");

    let filtered = inspector.get_json("/api/history?type=review_observation_recorded");
    // The page is observations only, and matchCount is the filtered (post-type) size.
    assert!(
        filtered["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["eventType"] == "review_observation_recorded")
    );
    assert_eq!(filtered["matchCount"], observations);
    // Facets still report ALL types — they exclude the `type` page filter (INV-3).
    assert_eq!(
        filtered["facets"]["review_observation_recorded"],
        observations
    );
    assert!(
        filtered["facets"]["review_assessment_recorded"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "facets count assessments even under a type=observation page filter"
    );
}

#[test]
fn api_history_q_full_text_search_narrows_the_page() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let full = inspector.get_json("/api/history");
    let total = full["matchCount"].as_u64().unwrap();

    // A `q` term present on some but not all entries narrows the page and the count.
    let filtered = inspector.get_json("/api/history?q=type%3Aobservation");
    let filtered_count = filtered["matchCount"].as_u64().unwrap();
    assert!(filtered_count <= total);
    assert!(
        filtered["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["eventType"] == "review_observation_recorded")
    );
}

#[test]
fn api_history_reports_distinct_track_actor_and_tag_key_values() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    // This is the FIRST request against a freshly spawned inspector with no
    // params — the cold-cache bootstrap path. It must carry the store's REAL
    // vocabulary already: first-load autocomplete is exactly this cold case, so
    // an empty placeholder here would be a lie on the wire, not a harmless gap.
    let full = inspector.get_json("/api/history");
    let track = full["distinctValues"]["track"].as_array().unwrap();
    let actor = full["distinctValues"]["actor"].as_array().unwrap();
    assert!(
        !track.is_empty(),
        "the fixture store has entries with a track"
    );
    assert!(
        !actor.is_empty(),
        "the fixture store has entries with a writer actor"
    );
    assert!(full["distinctValues"]["tag"].is_array());
}

#[test]
fn api_history_distinct_values_survive_a_narrowing_query() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let unfiltered = inspector.get_json("/api/history");
    let track_values: Vec<String> = unfiltered["distinctValues"]["track"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert!(
        !track_values.is_empty(),
        "the fixture store has entries with a track"
    );
    let some_track = track_values[0].clone();

    // A free-text term that matches no entry narrows `matchCount` to zero —
    // if distinct values were scoped to the matched set, this response would
    // report an EMPTY vocabulary. It must instead still surface `some_track`.
    let narrowed = inspector.get_json("/api/history?q=zzz-no-such-token-zzz");
    assert_eq!(
        narrowed["matchCount"], 0,
        "sanity check: the query matches nothing"
    );
    let narrowed_track_values: Vec<String> = narrowed["distinctValues"]["track"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert!(narrowed_track_values.contains(&some_track));
}

#[test]
fn api_history_distinct_values_are_lowercased_identically_cold_and_warm() {
    // A store built with MIXED-case actor/tag values, so the two computation
    // paths' casing can actually diverge if they disagree. (Track ids cannot
    // carry mixed case — the CLI validates them lowercase at write time — so
    // actor and tag are the two live casing axes.)
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 {\n    1\n}\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 {\n    2\n}\n");
    let repo_arg = repo.path().to_str().unwrap();

    support::pointbreak(["capture", "--repo", repo_arg]);
    let written = pointbreak_env(
        [
            "observation",
            "add",
            "--repo",
            repo_arg,
            "--track",
            "agent:codex",
            "--title",
            "Mixed-case actor and tag",
            "--body",
            "checking cold/warm casing parity",
            "--tag",
            "Issue:191",
        ],
        // The override must start with the literal, case-sensitive `actor:`
        // scheme or it's rejected and the writer silently falls back to Git
        // identity — the mixed casing has to live in the remainder, not the
        // prefix.
        &[("POINTBREAK_ACTOR_ID", "actor:Mixed:Case")],
    );
    assert!(
        written.status.success(),
        "the fixture observation write must succeed: {}",
        String::from_utf8_lossy(&written.stderr)
    );

    let inspector = Inspector::spawn(repo.path());
    // The very FIRST request is the cold-cache default path.
    let cold = inspector.get_json("/api/history");
    // A query param forces the general, record-built path.
    let warm = inspector.get_json("/api/history?q=checking");

    assert_eq!(
        cold["distinctValues"], warm["distinctValues"],
        "the cold default response and a queried response must report identical distinct values"
    );
    let track = cold["distinctValues"]["track"].as_array().unwrap();
    assert!(
        track.iter().any(|v| v == "agent:codex"),
        "the explicit track is in the vocabulary: {track:?}"
    );
    let actor = cold["distinctValues"]["actor"].as_array().unwrap();
    assert!(
        actor.iter().any(|v| v == "actor:mixed:case"),
        "actor must be lowercased: {actor:?}"
    );
    assert!(
        !actor.iter().any(|v| v == "actor:Mixed:Case"),
        "the raw-case actor must not also appear as a separate value: {actor:?}"
    );
    let tag = cold["distinctValues"]["tag"].as_array().unwrap();
    assert!(
        tag.iter().any(|v| v == "issue"),
        "the tag key must be lowercased: {tag:?}"
    );
}

#[test]
fn api_history_rejects_an_unsupported_qualifier_with_400() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    // attention: is a revision qualifier; on the event timeline it is a 400, never
    // a silently-empty page.
    let (status, body) = inspector.get_error("/api/history?q=attention%3Ax");
    assert!(status.contains("400"), "status: {status}");
    assert!(body.get("error").is_some(), "body: {body}");
}

#[test]
fn api_history_aliases_status_to_check_and_reports_a_deprecation_notice() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    // status:passed runs as check:passed AND rides a deprecation hint back on
    // queryNotices — not a 400.
    let filtered = inspector.get_json("/api/history?q=status%3Apassed");
    let notices = filtered["queryNotices"]
        .as_array()
        .expect("queryNotices array");
    assert!(
        !notices.is_empty(),
        "expected a deprecation notice: {filtered}"
    );
    assert!(filtered["matchCount"].as_u64().unwrap() >= 1);
    for entry in filtered["entries"].as_array().unwrap() {
        assert_eq!(entry["eventType"], "validation_check_recorded");
        assert_eq!(entry["summary"]["status"], "passed"); // the aliased filter narrowed
    }
}

#[test]
fn api_history_offset_windows_the_filtered_set() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let total = inspector.get_json("/api/history")["matchCount"]
        .as_u64()
        .unwrap();
    let page = inspector.get_json("/api/history?offset=1&limit=2");
    assert_eq!(page["offset"], 1);
    assert!(page["entries"].as_array().unwrap().len() <= 2);
    assert_eq!(page["matchCount"], total);
}

#[test]
fn api_history_at_locates_the_page_and_sets_match_index() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let full = inspector.get_json("/api/history");
    let target = full["entries"][0]["eventId"].as_str().unwrap().to_owned();
    let located = inspector.get_json(&format!("/api/history?limit=2&at={}", urlencode(&target)));
    assert!(located["matchIndex"].is_u64());
    assert!(
        located["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["eventId"] == target.as_str())
    );
}

#[test]
fn api_history_unparamd_shape_is_unchanged_plus_additive_fields() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let full = inspector.get_json("/api/history");
    let entries = full["entries"].as_array().unwrap().len();
    // Unchanged: schema + historyCount = entries.
    assert_eq!(full["schema"], "pointbreak.inspect-history");
    assert_eq!(full["historyCount"], entries);
    // Positional paging surface: facets/matchCount/offset always present, matchIndex
    // only for at=, and no opaque cursor (dropped in favor of offset/at).
    assert!(full["facets"].is_object());
    assert_eq!(full["offset"], 0);
    assert_eq!(full["matchCount"], entries);
    assert!(full.get("matchIndex").is_none() || full["matchIndex"].is_null());
    assert!(full.as_object().unwrap().get("nextCursor").is_none());
}

#[test]
fn api_history_rejects_malformed_offset_and_order() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    assert!(
        inspector
            .get_error("/api/history?offset=abc")
            .0
            .contains("400")
    );
    assert!(
        inspector
            .get_error("/api/history?order=sideways")
            .0
            .contains("400")
    );
}

#[test]
fn api_history_reflects_a_new_event_after_an_append() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let before = inspector.get_json("/api/history")["matchCount"]
        .as_u64()
        .unwrap();

    // Append a new event: a second capture over a changed worktree records a new
    // work_object_proposed event, bumping event_log_head_marker so the projection
    // cache invalidates (INV-5).
    store.repo.write(
        "src/lib.rs",
        "pub fn value() -> u32 {\n    99\n}\n\npub fn other() -> u32 {\n    7\n}\n",
    );
    capture(store.repo.path());
    inspector.rebuild_legacy_derived_projection();

    let after = inspector.get_json("/api/history")["matchCount"]
        .as_u64()
        .unwrap();
    assert!(
        after > before,
        "the cache invalidates on a new event (marker changed): {before} -> {after}"
    );
}

#[test]
fn new_count_endpoint_counts_events_newer_than_the_since_anchor() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let (occurred_at, event_id) = newest_history_anchor(&inspector);

    append_count_probe_events(store.repo.path(), &store.revision_id);
    inspector.rebuild_legacy_derived_projection();

    let count = inspector.get_json(&format!(
        "/api/history/new-count?sinceOccurredAt={}&sinceEventId={}",
        urlencode(&occurred_at),
        urlencode(&event_id)
    ));
    assert_eq!(count["schema"], "pointbreak.inspect-history-new-count");
    assert_eq!(count["newCount"], 2);
}

#[test]
fn new_count_respects_the_active_query() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());
    let (occurred_at, event_id) = newest_history_anchor(&inspector);

    append_count_probe_events(store.repo.path(), &store.revision_id);
    inspector.rebuild_legacy_derived_projection();

    let anchor = format!(
        "sinceOccurredAt={}&sinceEventId={}",
        urlencode(&occurred_at),
        urlencode(&event_id)
    );
    let observation_query = inspector.get_json(&format!(
        "/api/history/new-count?{anchor}&q=type%3Aobservation"
    ));
    assert_eq!(observation_query["newCount"], 1);

    let type_filter = inspector.get_json(&format!(
        "/api/history/new-count?{anchor}&type=review_observation_recorded"
    ));
    assert_eq!(type_filter["newCount"], 1);

    let track_filter = inspector.get_json(&format!(
        "/api/history/new-count?{anchor}&track=agent%3Acount-probe"
    ));
    assert_eq!(track_filter["newCount"], 2);

    let snapshot_filter = inspector.get_json(&format!(
        "/api/history/new-count?{anchor}&snapshot={}",
        urlencode(&store.snapshot_id)
    ));
    assert_eq!(snapshot_filter["newCount"], 2);

    let descending = inspector.get_json(&format!("/api/history/new-count?{anchor}&order=desc"));
    assert_eq!(descending["newCount"], 2);
}

#[test]
fn new_count_without_an_anchor_is_zero() {
    let repo = GitRepo::new();
    let inspector = Inspector::spawn(repo.path());

    let count = inspector.get_json("/api/history/new-count");
    assert_eq!(count["schema"], "pointbreak.inspect-history-new-count");
    assert_eq!(count["newCount"], 0);
}

#[test]
fn new_count_with_half_an_anchor_is_a_400() {
    let store = representative_store();
    let inspector = Inspector::spawn(store.repo.path());

    let (status, _) = inspector.get_error("/api/history/new-count?sinceEventId=evt%3Asha256%3Ax");
    assert!(status.contains("400"), "unexpected status: {status}");
}

/// A swept note body must not kill the inspector: the revision detail hydrates
/// with `include_body` hardcoded, and the history base cache hydrates every
/// body — both previously hard-errored on a removed-and-swept blob.
#[test]
fn inspector_serves_revision_and_history_over_a_swept_body() {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let revision_id = capture(repo.path());
    let arg = repo.path().to_str().unwrap();

    let body = "x".repeat(5000);
    let observation = pointbreak_env(
        [
            "observation",
            "add",
            "--repo",
            arg,
            "--track",
            "agent:codex",
            "--title",
            "a large observation",
            "--body",
            &body,
        ],
        &[],
    );
    assert!(
        observation.status.success(),
        "observation add stderr:\n{}",
        String::from_utf8_lossy(&observation.stderr)
    );
    let removed = pointbreak_env(
        ["store", "remove", "--repo", arg, "--revision", &revision_id],
        &[],
    );
    assert!(removed.status.success());
    let compacted = pointbreak_env(["store", "compact", "--repo", arg, "--yes"], &[]);
    assert!(compacted.status.success());

    let inspector = Inspector::spawn(repo.path());

    let revision = inspector.get_json(&format!("/api/revisions/{}", urlencode(&revision_id)));
    let entry = &revision["observations"][0];
    assert!(entry.get("body").is_none());
    assert_eq!(entry["bodyContentState"], "physically_removed");

    let history = inspector.get_json("/api/history");
    assert_eq!(history["schema"], "pointbreak.inspect-history");
    assert!(
        !history["entries"].as_array().unwrap().is_empty(),
        "the always-hydrating history base cache must survive a swept body"
    );
}

#[test]
fn the_cli_and_the_inspector_agree_on_order_for_one_store() {
    // Two captures, so the store holds two Changes whose activity order is
    // known (the second capture is the newer one) independent of their ids.
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo.write("src/lib.rs", "pub fn value() -> u32 { 2 }\n");
    let first_revision = capture(repo.path());
    repo.write("src/lib.rs", "pub fn value() -> u32 { 3 }\n");
    let second_revision = capture(repo.path());
    assert_ne!(first_revision, second_revision);

    let inspector = Inspector::spawn_current(repo.path());
    let page = |query: &str| inspector.get_json(&format!("/api/v2/changes?limit=100{query}"));
    let ids_of = |document: &Value| {
        document["changes"]
            .as_array()
            .expect("changes array")
            .iter()
            .map(|change| change["changeId"].as_str().expect("change id").to_owned())
            .collect::<Vec<_>>()
    };
    let cli = |extra: &[&str]| -> Value {
        let mut args = vec!["change", "list", "--repo", repo.path().to_str().unwrap()];
        args.extend_from_slice(extra);
        let output = pointbreak_env(args, &[]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("list JSON")
    };

    let default_page = page("");
    assert_eq!(default_page["order"], "activity_desc");
    assert_eq!(ids_of(&default_page).len(), 2);
    assert_eq!(
        default_page["changes"][0]["currentRevisionRefs"][0]["revisionId"], second_revision,
        "the newest capture leads under activity_desc"
    );
    let default_cli = cli(&[]);
    assert_eq!(default_cli["order"], "activity_desc");
    assert_eq!(ids_of(&default_cli), ids_of(&default_page));

    let ascending_page = page("&order=change_id_asc");
    let ascending_cli = cli(&["--order", "change_id_asc"]);
    assert_eq!(ascending_page["order"], "change_id_asc");
    assert_eq!(ascending_cli["order"], "change_id_asc");
    assert_eq!(ids_of(&ascending_cli), ids_of(&ascending_page));
    let mut sorted = ids_of(&ascending_page);
    sorted.sort_unstable();
    assert_eq!(ids_of(&ascending_page), sorted);
}
