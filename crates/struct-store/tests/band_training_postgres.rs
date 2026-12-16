//! `PgBandTrainingStore` against PostgreSQL itself. Ignored by default: it needs
//! `STRUCT_STORE_TEST_ADMIN_URL` (a direct URL whose role may create databases) and reads
//! `STRUCT_STORE_TEST_URL`, what the store connects through (PgBouncer in transaction mode for
//! that run; unset, the admin URL). Each test creates a database of its own, migrates it, and
//! drops it when it finishes.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{Connection, Row};
use struct_ql::band_training::{band_version, BandRow};
use struct_ql::json::Json;
use struct_store::{
    connect_options, migrate, BandTrainingStore, MigrateOptions, PgBandTrainingStore, Schema,
};

const SCHEMA: &str = "struct_installation";

fn admin_url() -> String {
    std::env::var("STRUCT_STORE_TEST_ADMIN_URL").unwrap_or_else(|_| {
        panic!(
            "STRUCT_STORE_TEST_ADMIN_URL is not set: start a database with scripts/test-postgres.sh"
        )
    })
}

fn store_url() -> String {
    std::env::var("STRUCT_STORE_TEST_URL").unwrap_or_else(|_| admin_url())
}

struct TestDb {
    name: String,
    admin: PgPool,
    pool: PgPool,
    store: PgBandTrainingStore,
}

impl TestDb {
    async fn create(prefix: &str) -> TestDb {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let name = format!("{prefix}_{stamp}");
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        let schema = Schema::new(SCHEMA).unwrap();
        migrate(&admin, &schema, &MigrateOptions::default())
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&store_url()).unwrap().database(&name))
            .await
            .unwrap();
        TestDb {
            name,
            admin,
            pool: pool.clone(),
            store: PgBandTrainingStore::new(pool, schema),
        }
    }

    async fn finish(self) {
        self.pool.close().await;
        self.admin.close().await;
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
    }

    async fn insert_monitor(
        &self,
        id: &str,
        name: &str,
        source_type: &str,
        source_config: Value,
        enabled: bool,
        deleted_at: Option<DateTime<Utc>>,
    ) {
        let sql = format!(
            "INSERT INTO \"{SCHEMA}\".monitors \
             (id, name, severity, source_type, source_config, evaluation_window_seconds, \
              cadence_seconds, threshold, for_seconds, recovery_for_seconds, enabled, \
              current_state, next_eval_at, labels, group_by_keys, delivery_configs, \
              notification_group_ids, no_data_behavior, no_data_threshold_seconds, \
              group_expiry_seconds, deleted_at, created_at, updated_at) \
             VALUES ($1, $2, 'warning', $3, $4, 300, 60, '{{}}'::jsonb, 0, 0, $5, 'ok', \
                     now(), '{{}}'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, 'ignore', 300, \
                     86400, $6, now(), now())"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .persistent(false)
            .bind(id)
            .bind(name)
            .bind(source_type)
            .bind(source_config)
            .bind(enabled)
            .bind(deleted_at)
            .execute(&self.admin)
            .await
            .unwrap();
    }

    async fn band_rows(
        &self,
        monitor_id: &str,
    ) -> Vec<(String, i16, String, f64, f64, String, i32)> {
        let sql = format!(
            "SELECT group_key, slot, monitor_version, center, spread, model, samples \
             FROM \"{SCHEMA}\".monitor_anomaly_bands \
             WHERE monitor_id = $1 ORDER BY group_key, slot"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .persistent(false)
            .bind(monitor_id)
            .fetch_all(&self.admin)
            .await
            .unwrap();
        rows.into_iter()
            .map(|r| {
                (
                    r.get("group_key"),
                    r.get("slot"),
                    r.get("monitor_version"),
                    r.get("center"),
                    r.get("spread"),
                    r.get("model"),
                    r.get("samples"),
                )
            })
            .collect()
    }

    async fn training_row(&self, monitor_id: &str) -> Option<(String, DateTime<Utc>, i32)> {
        let sql = format!(
            "SELECT monitor_version, trained_at, bands \
             FROM \"{SCHEMA}\".monitor_anomaly_band_trainings WHERE monitor_id = $1"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .persistent(false)
            .bind(monitor_id)
            .fetch_optional(&self.admin)
            .await
            .unwrap()
            .map(|r| {
                (
                    r.get("monitor_version"),
                    r.get("trained_at"),
                    r.get("bands"),
                )
            })
    }
}

fn anomaly_condition(filter: &str) -> Value {
    json!({
        "version": "struct-condition/1",
        "kind": "monitor",
        "queries": [
            {
                "name": "A",
                "signal": "logs",
                "filter": filter,
                "aggregation": "count()",
                "window": "5m"
            }
        ],
        "detect": {
            "kind": "anomaly",
            "on": "A",
            "direction": "above"
        }
    })
}

fn to_ql_json(value: &Value) -> Json {
    Json::parse(&value.to_string()).unwrap()
}

#[tokio::test]
#[ignore]
async fn condition_monitors_and_documents_filter_to_enabled_live_condition_monitors() {
    let db = TestDb::create("band_training_list").await;
    let cond = anomaly_condition("severity = 'ERROR'");
    db.insert_monitor(
        "m_live",
        "Live anomaly",
        "condition",
        json!({"condition": cond}),
        true,
        None,
    )
    .await;
    db.insert_monitor(
        "m_disabled",
        "Disabled anomaly",
        "condition",
        json!({"condition": anomaly_condition("severity = 'WARN'")}),
        false,
        None,
    )
    .await;
    db.insert_monitor(
        "m_deleted",
        "Deleted anomaly",
        "condition",
        json!({"condition": anomaly_condition("severity = 'INFO'")}),
        true,
        Some(Utc::now()),
    )
    .await;
    db.insert_monitor("m_metric", "Legacy metric", "metric", json!({}), true, None)
        .await;

    let monitors = db.store.condition_monitors().await.unwrap();
    assert_eq!(monitors.len(), 1);
    assert_eq!(monitors[0].0, "m_live");
    assert_eq!(
        band_version(&monitors[0].1),
        band_version(&to_ql_json(&cond))
    );

    assert!(db
        .store
        .condition_document("m_live")
        .await
        .unwrap()
        .is_some());
    assert!(db
        .store
        .condition_document("m_disabled")
        .await
        .unwrap()
        .is_none());
    assert!(db
        .store
        .condition_document("m_deleted")
        .await
        .unwrap()
        .is_none());
    assert!(db
        .store
        .condition_document("m_metric")
        .await
        .unwrap()
        .is_none());
    assert!(db
        .store
        .condition_document("m_missing")
        .await
        .unwrap()
        .is_none());

    db.finish().await;
}

#[tokio::test]
#[ignore]
async fn replace_bands_inserts_replaces_records_empty_and_rejects_stale_versions() {
    let db = TestDb::create("band_training_replace").await;
    let cond = anomaly_condition("service.name = 'api'");
    let version = band_version(&to_ql_json(&cond));
    db.insert_monitor(
        "m1",
        "API error anomaly",
        "condition",
        json!({"condition": cond}),
        true,
        None,
    )
    .await;

    let t1 = Utc.with_ymd_and_hms(2026, 12, 8, 10, 0, 0).unwrap();
    let initial_rows = vec![
        BandRow {
            group_key: String::new(),
            slot: 0,
            center: 10.0,
            spread: 2.5,
            model: "seasonal",
            samples: 40,
        },
        BandRow {
            group_key: String::new(),
            slot: 1,
            center: 12.0,
            spread: 3.0,
            model: "recent",
            samples: 18,
        },
    ];
    let replaced = db
        .store
        .replace_bands("m1", &version, &initial_rows, t1)
        .await
        .unwrap();
    assert!(replaced);

    assert_eq!(
        db.band_rows("m1").await,
        vec![
            (
                String::new(),
                0,
                version.clone(),
                10.0,
                2.5,
                "seasonal".to_string(),
                40
            ),
            (
                String::new(),
                1,
                version.clone(),
                12.0,
                3.0,
                "recent".to_string(),
                18
            ),
        ]
    );
    assert_eq!(db.training_row("m1").await, Some((version.clone(), t1, 2)));

    let states = db.store.training_states().await.unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states["m1"].version, version);
    assert_eq!(states["m1"].trained_at.unix_micros(), t1.timestamp_micros());

    // Version mismatch writes nothing and returns Ok(false).
    let t_stale = Utc.with_ymd_and_hms(2026, 12, 8, 11, 0, 0).unwrap();
    let stale_rows = vec![BandRow {
        group_key: String::new(),
        slot: 5,
        center: 99.0,
        spread: 1.0,
        model: "recent",
        samples: 5,
    }];
    let wrote_stale = db
        .store
        .replace_bands("m1", "deadbeef00000000", &stale_rows, t_stale)
        .await
        .unwrap();
    assert!(!wrote_stale);
    // Existing bands and training state remain untouched.
    assert_eq!(db.band_rows("m1").await.len(), 2);
    assert_eq!(db.training_row("m1").await, Some((version.clone(), t1, 2)));

    // Replacing with a new set deletes previous rows and inserts only the new ones.
    let t2 = Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
    let updated_rows = vec![BandRow {
        group_key: "svc=checkout".to_string(),
        slot: 42,
        center: 5.5,
        spread: 1.25,
        model: "seasonal",
        samples: 60,
    }];
    assert!(db
        .store
        .replace_bands("m1", &version, &updated_rows, t2)
        .await
        .unwrap());
    assert_eq!(
        db.band_rows("m1").await,
        vec![(
            "svc=checkout".to_string(),
            42,
            version.clone(),
            5.5,
            1.25,
            "seasonal".to_string(),
            60
        )]
    );
    assert_eq!(db.training_row("m1").await, Some((version.clone(), t2, 1)));

    // Empty rows still delete old bands and upsert training state (bands = 0).
    let t3 = Utc.with_ymd_and_hms(2026, 12, 8, 13, 0, 0).unwrap();
    assert!(db
        .store
        .replace_bands("m1", &version, &[], t3)
        .await
        .unwrap());
    assert!(db.band_rows("m1").await.is_empty());
    assert_eq!(db.training_row("m1").await, Some((version.clone(), t3, 0)));

    // Missing monitor returns Ok(false).
    assert!(!db
        .store
        .replace_bands("m_missing", &version, &updated_rows, t3)
        .await
        .unwrap());

    db.finish().await;
}

#[tokio::test]
#[ignore]
async fn an_older_result_of_the_same_version_never_replaces_a_newer_one() {
    let db = TestDb::create("band_training_order").await;
    let cond = anomaly_condition("service.name = 'api'");
    let version = band_version(&to_ql_json(&cond));
    db.insert_monitor(
        "m1",
        "API error anomaly",
        "condition",
        json!({"condition": cond}),
        true,
        None,
    )
    .await;
    let band = |center: f64| {
        vec![BandRow {
            group_key: String::new(),
            slot: 0,
            center,
            spread: 1.0,
            model: "recent",
            samples: 30,
        }]
    };
    let earlier = Utc.with_ymd_and_hms(2026, 12, 8, 10, 0, 0).unwrap();
    let later = Utc.with_ymd_and_hms(2026, 12, 8, 10, 5, 0).unwrap();

    // Two copies trained the monitor; the one that read later commits first.
    assert!(db
        .store
        .replace_bands("m1", &version, &band(20.0), later)
        .await
        .unwrap());
    assert!(!db
        .store
        .replace_bands("m1", &version, &band(10.0), earlier)
        .await
        .unwrap());
    let centers: Vec<f64> = db.band_rows("m1").await.iter().map(|row| row.3).collect();
    assert_eq!(centers, vec![20.0]);
    assert_eq!(
        db.training_row("m1").await,
        Some((version.clone(), later, 1))
    );

    // A later result of the same version still replaces it.
    let latest = Utc.with_ymd_and_hms(2026, 12, 8, 11, 0, 0).unwrap();
    assert!(db
        .store
        .replace_bands("m1", &version, &band(30.0), latest)
        .await
        .unwrap());
    assert_eq!(
        db.training_row("m1").await,
        Some((version.clone(), latest, 1))
    );

    // An edit: the new version's result replaces the old version's bands even when it was trained
    // at an earlier time than they were.
    let edited = anomaly_condition("service.name = 'payments'");
    let edited_version = band_version(&to_ql_json(&edited));
    let sql = format!("UPDATE \"{SCHEMA}\".monitors SET source_config = $1 WHERE id = 'm1'");
    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .persistent(false)
        .bind(json!({"condition": edited}))
        .execute(&db.admin)
        .await
        .unwrap();
    assert!(db
        .store
        .replace_bands("m1", &edited_version, &band(5.0), earlier)
        .await
        .unwrap());
    assert_eq!(
        db.training_row("m1").await,
        Some((edited_version, earlier, 1))
    );
    let centers: Vec<f64> = db.band_rows("m1").await.iter().map(|row| row.3).collect();
    assert_eq!(centers, vec![5.0]);

    db.finish().await;
}
