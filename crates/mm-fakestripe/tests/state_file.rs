//! `MM_FAKESTRIPE_STATE_FILE`: subscriptions survive restarts; an unusable
//! state file stops the process instead of silently running memory-only.

mod common;

use serde_json::json;

#[tokio::test]
async fn subscriptions_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    let file_s = file.to_str().unwrap();

    let first = common::spawn_fake(&[("MM_FAKESTRIPE_STATE_FILE", file_s)]).await;
    let r = common::seed(
        &first,
        json!({"id":"sub_fakeKeep","customer":"cus_fakeK","price":"price_tierK",
            "status":"active","current_period_end":1_900_000_000_i64}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let before = common::retrieve(&first, "sub_fakeKeep").await;
    drop(first);

    let second = common::spawn_fake(&[("MM_FAKESTRIPE_STATE_FILE", file_s)]).await;
    let after = common::retrieve(&second, "sub_fakeKeep").await;
    assert_eq!(after.items.data[0].id, before.items.data[0].id);
    assert_eq!(after.current_period_end, 1_900_000_000);
    assert!(!dir.path().join("state.json.tmp").exists());
}

#[tokio::test]
async fn corrupt_state_file_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    std::fs::write(&file, "{not json").unwrap();

    let status =
        common::spawn_expect_exit(&[("MM_FAKESTRIPE_STATE_FILE", file.to_str().unwrap())]).await;
    assert!(!status.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");
}

#[tokio::test]
async fn state_file_in_missing_dir_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("missing").join("state.json");

    let status =
        common::spawn_expect_exit(&[("MM_FAKESTRIPE_STATE_FILE", file.to_str().unwrap())]).await;
    assert!(!status.success());
}
