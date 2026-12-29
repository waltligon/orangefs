use ofs_enroll::audit::AuditLog;
use ofs_enroll::store::Store;
use serde_json::json;
use tempfile::tempdir;

#[test]
fn sticky_lease_reuses_uid_and_tombstone_blocks_reuse() {
    let dir = tempdir().unwrap();
    let store = Store::open(&dir.path().join("leases.sqlite")).unwrap();
    let a = store
        .allocate_lease("https://login.example", "user-1", [500000, 500010], vec![500000])
        .unwrap();
    let b = store
        .allocate_lease("https://login.example", "user-1", [500000, 500010], vec![500000])
        .unwrap();
    assert_eq!(a.uid, b.uid);
    assert_eq!(a.username, b.username);
    store.tombstone("https://login.example", "user-1").unwrap();
    let err = store
        .allocate_lease("https://login.example", "user-1", [500000, 500010], vec![500000])
        .unwrap_err()
        .to_string();
    assert!(err.contains("tombstoned"), "{err}");
    let c = store
        .allocate_lease("https://login.example", "user-2", [500000, 500010], vec![500000])
        .unwrap();
    assert_ne!(c.uid, a.uid);
}

#[test]
fn audit_log_is_hash_chained() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("audit.log");
    let mut log = AuditLog::open(&path).unwrap();
    log.append(json!({"event":"enroll","kid":"aa"})).unwrap();
    log.append(json!({"event":"renew","kid":"aa"})).unwrap();
    AuditLog::verify(&path).unwrap();
}
