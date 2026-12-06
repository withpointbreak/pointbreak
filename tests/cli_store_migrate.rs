mod support;

use support::git_repo::GitRepo;
use support::{install_empty_ready_change_store, pointbreak, pointbreak_unprepared};

fn repo() -> GitRepo {
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.commit_all("base");
    repo
}

#[test]
fn store_migrate_refuses_l0_with_typed_change_migration_guidance() {
    let repo = repo();
    let output =
        pointbreak_unprepared(["store", "migrate", "--repo", repo.path().to_str().unwrap()]);

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("migration_required"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn store_migrate_refuses_l2_until_exact_transfer_is_activated_without_mutation() {
    let repo = repo();
    install_empty_ready_change_store(repo.path());
    let marker = repo.path().join(".pointbreak/data/keep.txt");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"keep").unwrap();

    let output = pointbreak([
        "store",
        "migrate",
        "--retire-source",
        "--repo",
        repo.path().to_str().unwrap(),
    ]);

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("change_store_transfer_unavailable"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(marker).unwrap(), b"keep");
}

#[test]
fn public_migration_refuses_ephemeral_sources_before_transfer() {
    let repo = repo();
    let path = repo.path().to_str().unwrap();
    assert!(
        pointbreak_unprepared(["store", "mode", "ephemeral", "--repo", path])
            .status
            .success()
    );
    let target = repo.path().join(".git/pointbreak");
    std::fs::create_dir_all(target.join("append-progress")).unwrap();
    for (ready, refusal) in [
        (false, "migration_required"),
        (true, "change_store_transfer_unavailable"),
    ] {
        if ready {
            install_empty_ready_change_store(repo.path());
        }
        let output =
            pointbreak_unprepared(["store", "migrate", "--include-ephemeral", "--repo", path]);
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && diagnostic.contains(refusal),
            "{diagnostic}"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        assert!(target.join("append-progress").is_dir());
    }
}
