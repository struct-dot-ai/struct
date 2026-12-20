//! A ClickHouse database of a test's own at the schema's head, for the suites that read a real
//! ClickHouse: struct-api's live suites include this file, and struct-store's ignored suites
//! include it by path.

#![allow(dead_code)]

use serde_json::Value;
use struct_telemetry::{ClickHouse, Config, Connection, Runner};

/// `database`, dropped and migrated again to the schema's head, with every rollup's scheduled
/// refresh stopped when `stop_rollups`, so none runs. A refresh whose time comes while the
/// migration runs can run before its stop, and the rollup catalog would then say the rollups hold
/// the time before it: the database is made again until none has run, up to five times.
pub async fn fresh(connection: &Connection, database: &str, stop_rollups: bool) -> ClickHouse {
    let client = ClickHouse::new(connection.clone()).unwrap();
    let mut refreshed = Vec::new();
    for _ in 0..5 {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
        Runner::new(Config {
            connection: connection.clone(),
            database: database.into(),
            lock: Default::default(),
        })
        .unwrap()
        .migrate()
        .await
        .unwrap();
        if !stop_rollups {
            return client;
        }
        refreshed = stop_refreshes(&client, database).await;
        if refreshed.is_empty() {
            return client;
        }
        println!("{refreshed:?} of {database} refreshed before their stop: making it again");
    }
    panic!("a rollup of {database} refreshed before its stop at each of five tries: {refreshed:?}");
}

/// Stop every rollup's scheduled refresh in `database`: the views that ran or are running anyway,
/// none when each was stopped before its first refresh.
pub async fn stop_refreshes(client: &ClickHouse, database: &str) -> Vec<String> {
    let views = format!("SELECT view FROM system.view_refreshes WHERE database = '{database}'");
    let all = client.rows::<Value>(&views, &[]).await.unwrap();
    assert!(!all.is_empty(), "{database} has no rollup refresh to stop");
    for view in all {
        let view = view["view"].as_str().unwrap();
        client
            .execute(&format!("SYSTEM STOP VIEW {database}.`{view}`"), &[])
            .await
            .unwrap();
    }
    let refreshed = format!("{views} AND (last_success_time IS NOT NULL OR status = 'Running')");
    client
        .rows::<Value>(&refreshed, &[])
        .await
        .unwrap()
        .into_iter()
        .map(|view| view["view"].as_str().unwrap().to_string())
        .collect()
}
