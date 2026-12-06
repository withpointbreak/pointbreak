use std::path::Path;

use serde_json::Value;

// Inspect a closed copy so the independent oracle never opens the live ledger.
pub(super) fn capture_ledger_snapshot(store: &Path, parent: &Path, label: &str) -> Value {
    let selection: Value = serde_json::from_slice(
        &std::fs::read(
            store
                .join("append-progress/enrollment")
                .join(format!("{}.json", "1".repeat(64))),
        )
        .unwrap(),
    )
    .unwrap();
    let incarnation = selection["incarnationId"].as_str().unwrap();
    assert!(!incarnation.contains(['/', '\\']));
    let source = store.join("append-progress/incarnations").join(incarnation);
    let copy = parent.join(label);
    std::fs::create_dir(&copy).unwrap();
    for name in ["ledger.sqlite", "ledger.sqlite-wal"] {
        let path = source.join(name);
        if path.exists() {
            std::fs::copy(path, copy.join(name)).unwrap();
        }
    }
    let db = rusqlite::Connection::open_with_flags(
        copy.join("ledger.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (phase, obligation): (String, Option<String>) = db
        .query_row(
            "SELECT phase,original_obligation_json FROM current WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let mut receipts = serde_json::Map::new();
    {
        let mut query = db.prepare("SELECT sequence,key,stored_sha256,stored_length,original_attempt FROM receipt ORDER BY sequence").unwrap();
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .unwrap();
        for row in rows {
            let (sequence, key, sha, length, attempt) = row.unwrap();
            receipts.insert(key.clone(), serde_json::json!({"sequence":sequence,"key":key,"storedSha256":sha,"storedLength":length,"originalAttempt":attempt}));
        }
    }
    db.close().unwrap();
    let result = serde_json::json!({"phase":phase,"obligation":obligation.map(|value| serde_json::from_str::<Value>(&value).unwrap()),"receipts":receipts});
    std::fs::write(
        copy.join("observed.json"),
        serde_json::to_vec_pretty(&result).unwrap(),
    )
    .unwrap();
    result
}
