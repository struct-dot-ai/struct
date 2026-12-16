use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::json;
use struct_api::store::evaluations::{
    EvaluationStore, MemoryEvaluationStore, StoredOutcome, ABSENT_POSITION,
};

#[tokio::test]
async fn group_positions_are_read_from_the_snapshot_opened_by_begin() {
    let store = MemoryEvaluationStore::new();
    let mut outcome = StoredOutcome {
        monitor_id: "snapshot".into(),
        evaluation_revision: None,
        check_at: DateTime::<Utc>::UNIX_EPOCH,
        evaluated_at: None,
        completed_at: DateTime::<Utc>::UNIX_EPOCH,
        status: "ok".into(),
        limitations: json!([]),
        last_success_at: None,
        groups: json!([{"group": "east"}]),
        absent_groups: json!([]),
        absent_overflow_at: None,
        service_projection: None,
    };
    let current = (outcome.monitor_id.clone(), 0);
    let absent = (outcome.monitor_id.clone(), ABSENT_POSITION);
    let positions = [current.clone(), absent.clone()];
    store.put_outcome(outcome.clone());
    let mut before = store.begin().await.unwrap();

    std::mem::swap(&mut outcome.groups, &mut outcome.absent_groups);
    store.put_outcome(outcome);
    let mut after = store.begin().await.unwrap();

    assert_eq!(
        before.groups_at_positions(&positions).await.unwrap(),
        BTreeMap::from([(current, json!({"group": "east"}))])
    );
    assert_eq!(
        after.groups_at_positions(&positions).await.unwrap(),
        BTreeMap::from([(absent, json!({"group": "east"}))])
    );
}
