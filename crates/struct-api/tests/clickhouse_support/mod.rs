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
        if !stop_rollups || stop_refreshes(&client, database).await {
            return client;
        }
        println!("a rollup of {database} refreshed before its stop: making it again");
    }
    panic!("a rollup of {database} refreshed before its stop at each of five tries");
}

/// Stop every rollup's scheduled refresh in `database`, and say whether none ran before its stop.
async fn stop_refreshes(client: &ClickHouse, database: &str) -> bool {
    let views = format!("SELECT view FROM system.view_refreshes WHERE database = '{database}'");
    for view in client.rows::<Value>(&views, &[]).await.unwrap() {
        let view = view["view"].as_str().unwrap();
        client
            .execute(&format!("SYSTEM STOP VIEW {database}.{view}"), &[])
            .await
            .unwrap();
    }
    let refreshed = format!("{views} AND last_success_time IS NOT NULL");
    client
        .rows::<Value>(&refreshed, &[])
        .await
        .unwrap()
        .is_empty()
}
