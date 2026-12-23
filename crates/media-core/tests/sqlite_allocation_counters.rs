//! Alone in its file, so in a process of its own: SQLite takes the setting
//! only before its first use.

#[tokio::test]
async fn sqlite_stops_counting_its_allocations() {
    assert!(media_core::db::stop_counting_allocations());
    let db = media_core::db::Db::connect_memory().await.unwrap();
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(tables > 0, "the migrated schema is in memory");
    // SAFETY: reads a counter. With the counters on it holds the bytes of the
    // open database, and is never 0 here.
    assert_eq!(unsafe { libsqlite3_sys::sqlite3_memory_used() }, 0);
}
