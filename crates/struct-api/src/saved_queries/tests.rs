//! Who sees, changes and deletes each saved query, and what is kept. The store is the in-memory one,
//! wrapped so a test can run something just before a change or a delete takes effect: another
//! request landing in between.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::FutureExt;

use super::*;
use crate::store::saved_queries::MemorySavedQueries;

type Hook = Box<dyn Fn(&MemorySavedQueries) + Send + Sync>;

#[derive(Clone)]
struct Meanwhile {
    inner: MemorySavedQueries,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl Meanwhile {
    fn new() -> Self {
        Self {
            inner: MemorySavedQueries::new(),
            hook: Arc::new(Mutex::new(None)),
        }
    }

    fn then(&self, hook: impl Fn(&MemorySavedQueries) + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn run(&self) {
        if let Some(hook) = self.hook.lock().unwrap().as_ref() {
            hook(&self.inner);
        }
    }
}

#[async_trait]
impl SavedQueryStore for Meanwhile {
    async fn visible(
        &self,
        user_id: &str,
        signal: &str,
    ) -> Result<Vec<SavedQueryRecord>, StoreError> {
        self.inner.visible(user_id, signal).await
    }
    async fn get(&self, id: &str) -> Result<Option<SavedQueryRecord>, StoreError> {
        self.inner.get(id).await
    }
    async fn add(&self, query: SavedQueryRecord, limit: u64) -> Result<Added, StoreError> {
        self.inner.add(query, limit).await
    }
    async fn change(
        &self,
        id: &str,
        owner_user_id: &str,
        change: &SavedQueryChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SavedQueryRecord>, StoreError> {
        self.run();
        self.inner.change(id, owner_user_id, change, now).await
    }
    async fn remove(&self, id: &str, user_id: &str, admin: bool) -> Result<bool, StoreError> {
        self.run();
        self.inner.remove(id, user_id, admin).await
    }
}

struct People;

#[async_trait]
impl Names for People {
    async fn people(&self, ids: &BTreeSet<String>) -> Result<BTreeMap<String, String>, StoreError> {
        let known = [("user-avery", "Avery Lee"), ("user-sam", "Sam Rivera")];
        Ok(known
            .iter()
            .filter(|(id, _)| ids.contains(*id))
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect())
    }
    async fn keys(&self, _: &BTreeSet<String>) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(BTreeMap::new())
    }
}

fn noon() -> DateTime<Utc> {
    "2026-12-08T12:00:00Z".parse().unwrap()
}

fn caller(user_id: &str, is_admin: bool) -> SavedQueryCaller {
    SavedQueryCaller {
        user_id: user_id.into(),
        is_admin,
    }
}

fn avery() -> SavedQueryCaller {
    caller("user-avery", true)
}
fn sam() -> SavedQueryCaller {
    caller("user-sam", false)
}
fn riley() -> SavedQueryCaller {
    caller("user-riley", false)
}

fn json(text: &str) -> Json {
    Json::parse(text).unwrap()
}

const LOGS: &str = r#"{"version":"struct-condition/1","kind":"query","range":{"last":"4h"},"result":"raw","queries":[{"name":"logs","signal":"logs","filter":"severity_number >= 17","select":["timestamp","body"],"limit":100}]}"#;
const TRACES: &str = r#"{"version":"struct-condition/1","kind":"query","result":"trace_summary","queries":[{"name":"traces","signal":"traces","limit":50}]}"#;

fn scope() -> ReadScope {
    ReadScope::single("telemetry")
}

fn service() -> (SavedQueries, Meanwhile) {
    let store = Meanwhile::new();
    let saved = SavedQueries::new(Arc::new(store.clone()), SavedQueriesConfig::default())
        .with_names(Arc::new(People));
    (saved, store)
}

async fn save(
    saved: &SavedQueries,
    who: &SavedQueryCaller,
    name: &str,
    visibility: &str,
    signal: &str,
    document: &str,
) -> Result<SavedQueryView, SavedQueryError> {
    saved
        .create(
            who,
            NewSavedQuery {
                name: name.into(),
                signal: signal.into(),
                visibility: visibility.into(),
                document: json(document),
            },
            &scope(),
            noon(),
        )
        .await
}

async fn logs(
    saved: &SavedQueries,
    who: &SavedQueryCaller,
    name: &str,
    visibility: &str,
) -> SavedQueryView {
    save(saved, who, name, visibility, "logs", LOGS)
        .await
        .unwrap()
}

fn invalid(result: Result<SavedQueryView, SavedQueryError>) -> String {
    match result {
        Err(SavedQueryError::Invalid(message)) => message,
        other => panic!("expected a refused document, got {other:?}"),
    }
}

#[tokio::test]
async fn keeps_the_query_without_its_range_in_the_writers_key_order() {
    let (saved, store) = service();
    let view = logs(&saved, &sam(), "Dispatch errors", "private").await;
    assert_eq!(view.name, "Dispatch errors");
    assert!(view.mine && view.can_delete);
    assert_eq!(view.owner_name, "Sam Rivera");
    assert_eq!(view.document.get("range"), None);
    let stored = store.inner.all();
    assert_eq!(stored[0].owner_user_id, "user-sam");
    assert_eq!(
        stored[0].document_text,
        r#"{"version":"struct-condition/1","kind":"query","result":"raw","queries":[{"name":"logs","signal":"logs","filter":"severity_number >= 17","select":["timestamp","body"],"limit":100}]}"#
    );
    assert_eq!(
        serde_json::to_string(&view.document).unwrap(),
        stored[0].document_text
    );
}

#[tokio::test]
async fn lists_ones_own_and_the_teams_queries_of_one_tab_and_never_anyone_elses_private_one() {
    let (saved, _) = service();
    logs(&saved, &sam(), "Sam private", "private").await;
    logs(&saved, &sam(), "Sam team", "team").await;
    logs(&saved, &riley(), "Riley team", "team").await;
    logs(&saved, &avery(), "Avery private", "private").await;
    save(&saved, &sam(), "Sam traces", "team", "traces", TRACES)
        .await
        .unwrap();

    let list = saved.list(&sam(), "logs").await.unwrap().queries;
    let seen: Vec<(&str, bool, bool)> = list
        .iter()
        .map(|q| (q.name.as_str(), q.mine, q.can_delete))
        .collect();
    assert_eq!(
        seen,
        [
            ("Riley team", false, false),
            ("Sam private", true, true),
            ("Sam team", true, true)
        ]
    );
    assert_eq!(list[0].owner_name, "A person");
    let list = saved.list(&avery(), "logs").await.unwrap().queries;
    let seen: Vec<(&str, bool)> = list
        .iter()
        .map(|q| (q.name.as_str(), q.can_delete))
        .collect();
    assert_eq!(
        seen,
        [
            ("Avery private", true),
            ("Riley team", true),
            ("Sam team", true)
        ]
    );
    let traces = saved.list(&riley(), "traces").await.unwrap().queries;
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].name, "Sam traces");
}

#[tokio::test]
async fn refuses_a_document_a_run_would_refuse_and_stores_nothing() {
    let cases = [
        (
            LOGS.replace(r#""kind":"query""#, r#""kind":"monitor""#),
            r#"kind: save a query document (kind "query")"#,
        ),
        (
            LOGS.replace(r#""signal":"logs","filter""#, r#""signal":"spans","filter""#),
            "queries[logs].signal: Input should be",
        ),
        (
            LOGS.replace(r#""result":"raw""#, r#""result":"everything""#),
            "result: Input should be",
        ),
        (
            LOGS.replace("severity_number >= 17", "severity_number >"),
            "queries[logs].filter: filter syntax error",
        ),
        (
            r#"{"version":"struct-condition/1","kind":"query","result":"table","queries":[{"name":"A","signal":"logs","aggregation":"count()","groupBy":["service.name"],"having":"count() >"}]}"#.into(),
            "queries[A].having: having syntax error",
        ),
        (
            r#"{"version":"struct-condition/1","kind":"query","result":"time_series","step":"1m","output":["T"],"queries":[{"name":"A","signal":"traces","aggregation":"count()"},{"name":"B","signal":"traces","aggregation":"count()"}],"traceOperators":[{"name":"T","expression":"A => B"}]}"#.into(),
            "trace operators isn't supported yet",
        ),
    ];
    for (document, problem) in cases {
        let (saved, store) = service();
        let signal = if document.contains("traces") {
            "traces"
        } else {
            "logs"
        };
        let message = invalid(save(&saved, &sam(), "Broken", "private", signal, &document).await);
        assert!(message.starts_with("The query can't run: "), "{message}");
        assert!(message.contains(problem), "{message} lacks {problem}");
        assert!(store.inner.all().is_empty());

        let kept = logs(&saved, &sam(), "Runs", "private").await;
        let changed = saved
            .update(
                &sam(),
                &kept.id,
                SavedQueryUpdate {
                    document: Some(json(&document)),
                    ..SavedQueryUpdate::default()
                },
                &scope(),
                noon(),
            )
            .await;
        assert!(invalid(changed).contains(problem));
        assert_eq!(
            store.inner.all()[0].document_text,
            serde_json::to_string(&kept.document).unwrap()
        );
    }
}

#[tokio::test]
async fn its_tab_is_the_one_its_document_opens_in_and_moves_only_with_its_document() {
    let (saved, store) = service();
    let message = invalid(save(&saved, &sam(), "Mislabelled", "private", "metrics", LOGS).await);
    assert!(
        message
            .ends_with(r#"opens on Explore's logs tab, so its signal is "logs", not "metrics"."#),
        "{message}"
    );
    assert!(store.inner.all().is_empty());
    let mixed = r#"{"version":"struct-condition/1","kind":"query","result":"time_series","step":"1m","output":["A","B"],"queries":[{"name":"A","signal":"logs","aggregation":"count()"},{"name":"B","signal":"metrics","metric":{"metric":"queue_depth","time":"avg","space":"avg"}}]}"#;
    let view = save(&saved, &sam(), "Errors and depth", "private", "logs", mixed)
        .await
        .unwrap();
    assert_eq!(view.signal, "logs");

    let alone = |signal: Option<&str>, document: Option<&str>| SavedQueryUpdate {
        signal: signal.map(str::to_owned),
        document: document.map(json),
        ..SavedQueryUpdate::default()
    };
    for request in [
        alone(Some("traces"), None),
        alone(None, Some(TRACES)),
        alone(Some("metrics"), Some(TRACES)),
    ] {
        let refused = saved
            .update(&sam(), &view.id, request, &scope(), noon())
            .await;
        assert!(invalid(refused).contains("opens on Explore's"));
    }
    assert_eq!(store.inner.all()[0].signal, "logs");

    store.then(|_| panic!("nothing to write"));
    let same = saved
        .update(
            &sam(),
            &view.id,
            alone(Some("logs"), None),
            &scope(),
            noon(),
        )
        .await
        .unwrap();
    assert_eq!(same.signal, "logs");
    store.then(|_| {});
    let moved = saved
        .update(
            &sam(),
            &view.id,
            alone(Some("traces"), Some(TRACES)),
            &scope(),
            noon(),
        )
        .await
        .unwrap();
    assert_eq!(moved.signal, "traces");
    assert_eq!(store.inner.all()[0].signal, "traces");
}

#[tokio::test]
async fn refuses_a_save_past_the_limit() {
    let store = Meanwhile::new();
    let saved = SavedQueries::new(
        Arc::new(store.clone()),
        SavedQueriesConfig {
            limit: 1,
            ..SavedQueriesConfig::default()
        },
    );
    logs(&saved, &sam(), "First", "private").await;
    let refused = save(&saved, &riley(), "Second", "private", "logs", LOGS).await;
    assert_eq!(
        refused,
        Err(SavedQueryError::Full(
            "An installation can keep 1 saved queries. Delete one first.".into()
        ))
    );
    assert_eq!(store.inner.all().len(), 1);
    assert_eq!(MAX_SAVED_QUERIES, 1_000);
    assert_eq!(thousands(1_000), "1,000");
    assert_eq!(thousands(1_234_567), "1,234,567");
}

#[tokio::test]
async fn only_the_owner_changes_a_query_and_another_persons_private_one_does_not_exist() {
    let (saved, _) = service();
    let team = logs(&saved, &sam(), "Team", "team").await;
    let private = logs(&saved, &sam(), "Private", "private").await;
    let rename = || SavedQueryUpdate {
        name: Some("Renamed".into()),
        ..SavedQueryUpdate::default()
    };
    match saved
        .update(&avery(), &team.id, rename(), &scope(), noon())
        .await
    {
        Err(SavedQueryError::Forbidden(message)) => {
            assert!(message.contains("Save it as a new one"))
        }
        other => panic!("{other:?}"),
    }
    for (who, id) in [(avery(), private.id.as_str()), (sam(), "missing")] {
        assert_eq!(
            saved.update(&who, id, rename(), &scope(), noon()).await,
            Err(SavedQueryError::NotFound)
        );
    }
    let moved = LOGS
        .replace("severity_number >= 17", "body CONTAINS 'retry'")
        .replace(r#""last":"4h""#, r#""last":"7d""#);
    let later: DateTime<Utc> = "2026-12-08T13:00:00Z".parse().unwrap();
    let changed = saved
        .update(
            &sam(),
            &private.id,
            SavedQueryUpdate {
                name: Some("Retries".into()),
                visibility: Some("team".into()),
                document: Some(json(&moved)),
                ..SavedQueryUpdate::default()
            },
            &scope(),
            later,
        )
        .await
        .unwrap();
    assert_eq!(
        (changed.name.as_str(), changed.visibility.as_str()),
        ("Retries", "team")
    );
    assert_eq!(changed.document.get("range"), None);
    assert_eq!((changed.created_at, changed.updated_at), (noon(), later));
}

#[tokio::test]
async fn a_change_to_a_query_deleted_meanwhile_is_not_found() {
    let (saved, store) = service();
    let view = logs(&saved, &sam(), "Gone soon", "private").await;
    let id = view.id.clone();
    store.then(move |rows| {
        let removed = rows.remove(&id, "user-sam", false).now_or_never();
        assert_eq!(removed, Some(Ok(true)));
    });
    let request = SavedQueryUpdate {
        name: Some("Late".into()),
        ..SavedQueryUpdate::default()
    };
    assert_eq!(
        saved
            .update(&sam(), &view.id, request, &scope(), noon())
            .await,
        Err(SavedQueryError::NotFound)
    );
}

#[tokio::test]
async fn the_owner_deletes_and_an_admin_deletes_only_a_team_query() {
    let (saved, store) = service();
    let sams_team = logs(&saved, &sam(), "Sam team", "team").await;
    let sams_private = logs(&saved, &sam(), "Sam private", "private").await;
    let rileys_team = logs(&saved, &riley(), "Riley team", "team").await;
    match saved.delete(&riley(), &sams_team.id).await {
        Err(SavedQueryError::Forbidden(message)) => {
            assert!(message.contains("or an admin for a team query"))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        saved.delete(&avery(), &sams_private.id).await,
        Err(SavedQueryError::NotFound)
    );
    saved.delete(&avery(), &rileys_team.id).await.unwrap();
    saved.delete(&sam(), &sams_private.id).await.unwrap();
    let left: Vec<String> = store.inner.all().into_iter().map(|row| row.id).collect();
    assert_eq!(left, std::slice::from_ref(&sams_team.id));
    assert_eq!(
        saved.delete(&sam(), &sams_private.id).await,
        Err(SavedQueryError::NotFound)
    );
}

#[tokio::test]
async fn an_admin_deletes_nothing_its_owner_made_private_meanwhile() {
    let (saved, store) = service();
    let view = logs(&saved, &sam(), "Sam team", "team").await;
    let id = view.id.clone();
    store.then(move |rows| {
        let made_private = SavedQueryChange {
            visibility: Some(PRIVATE.into()),
            ..SavedQueryChange::default()
        };
        let at = "2026-12-08T12:30:00Z".parse().unwrap();
        let changed = rows
            .change(&id, "user-sam", &made_private, at)
            .now_or_never();
        assert!(matches!(changed, Some(Ok(Some(_)))));
    });
    assert_eq!(
        saved.delete(&avery(), &view.id).await,
        Err(SavedQueryError::NotFound)
    );
    assert_eq!(store.inner.all().len(), 1);
}

#[test]
fn a_document_saved_without_a_range_is_checked_and_kept_as_sent() {
    let bare = LOGS.replace(r#""range":{"last":"4h"},"#, "");
    let (text, tab) = checked_document(&json(&bare), &scope()).unwrap();
    assert_eq!((text.as_str(), tab.as_str()), (bare.as_str(), "logs"));
}
