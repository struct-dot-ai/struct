//! Scenarios of the publishers a caller embedding this crate restricts ([`Restriction`]), on any
//! store: `tests/observation_restrictions.rs` runs them in memory, and struct-store's
//! `tests/observation_restrictions.rs` against PostgreSQL. The hosted API's in-process publishers
//! are the oracle: each refusal keeps their code, order and words, except
//! `observation_approval_required`, which keeps only its code.

#![allow(dead_code)]

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_api::observations::model::{ObservationActor, ObservationPublication};
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::{create_draft, CreateDraftRequest};
use struct_api::observations::restriction::{DraftReview, Restriction};
use struct_api::observations::service::read_configuration;
use struct_api::observations::{Failure, ObservationStore, Observations, ObservationsConfig};
use struct_api::time::SystemClock;

/// A refusal: its status, code and message.
pub type Refusal = (u16, String, String);

pub fn refusal(status: u16, code: &str, message: &str) -> Refusal {
    (status, code.to_owned(), message.to_owned())
}

pub fn service(store: Arc<dyn ObservationStore>) -> Observations {
    Observations::new(
        store,
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    )
}

/// An agent of the kind the hosted API's agents are: `struct_agent` on the `agent` channel.
pub fn agent(agent_type: &str, agent_id: &str) -> ObservationActor {
    ObservationActor {
        kind: "struct_agent".into(),
        channel: "agent".into(),
        agent_type: Some(agent_type.into()),
        agent_id: Some(agent_id.into()),
        ..ObservationActor::default()
    }
}

pub fn person() -> ObservationActor {
    ObservationActor {
        kind: "person".into(),
        channel: "web".into(),
        user_id: Some("user_ada".into()),
        ..ObservationActor::default()
    }
}

/// A publisher with the admin key: the caller vouches for its actor.
pub fn publisher(actor: ObservationActor, restriction: Option<Restriction>) -> Publisher {
    Publisher {
        actor,
        key_id: "admin".into(),
        api_key: false,
        restriction,
    }
}

pub fn admin() -> Publisher {
    publisher(ObservationActor::key("admin"), None)
}

pub fn review() -> DraftReview {
    DraftReview {
        requester: Some("user_ada".into()),
    }
}

/// An agent restricted to its reviews, as the hosted API's agents with a scope of their own are.
pub fn reviewed(agent_id: &str) -> Publisher {
    publisher(
        agent("monitor_triage", agent_id),
        Some(Restriction::Reviewed(review())),
    )
}

/// An agent restricted to its own additions, as the hosted API's deployment evaluator is.
pub fn evaluator() -> Publisher {
    publisher(
        agent("deployment_evaluator", "evaluator"),
        Some(Restriction::OwnAdditions),
    )
}

/// An Observation on `acme.jobs.run`'s return; each `variant` is another definition of it.
fn observation(id: &str, variant: u32) -> Value {
    json!({"id": id, "description": "An Observation a restricted publisher changes", "versions": [{"definition": {
        "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
        "capture": {"status": {"read": "result", "type": "int"}},
        "emit": {"event": {"name": format!("{id}.v{variant}"), "attributes": {"job.status": {"field": "status"}}}}}}]})
}

fn document(ids: &[&str], variant: u32) -> Value {
    json!({"version": "0.1.0", "runtime": "python",
           "observations": ids.iter().map(|id| observation(id, variant)).collect::<Vec<_>>()})
    .to_string()
    .into()
}

fn request(
    target: Value,
    expected: i64,
    operations: Vec<Value>,
    extra: Value,
) -> CreateDraftRequest {
    let mut body = json!({"serviceName": "checkout", "environment": "test", "target": target,
                          "expectedTargetRevision": expected, "operations": operations});
    for (key, value) in extra.as_object().into_iter().flatten() {
        body[key] = value.clone();
    }
    create_draft(Some(&body)).unwrap()
}

fn each(kind: &str, ids: &[&str]) -> Vec<Value> {
    ids.iter()
        .map(|id| json!({"kind": kind, "observationId": id}))
        .collect()
}

/// A baseline draft adding `ids`.
pub fn adding(ids: &[&str], expected: i64) -> CreateDraftRequest {
    request(
        json!({"kind": "baseline"}),
        expected,
        each("addObservation", ids),
        json!({"document": document(ids, 1)}),
    )
}

/// A baseline draft of operations of `kind` (`stopObservation`, `removeObservation`, ...).
pub fn changing(kind: &str, ids: &[&str], expected: i64) -> CreateDraftRequest {
    request(
        json!({"kind": "baseline"}),
        expected,
        each(kind, ids),
        json!({}),
    )
}

/// A baseline draft putting another version of `id` first.
pub fn prepending(id: &str, expected: i64, variant: u32) -> CreateDraftRequest {
    request(
        json!({"kind": "baseline"}),
        expected,
        each("prependVersions", &[id]),
        json!({"document": document(&[id], variant)}),
    )
}

/// A new overlay adding `ids`, for an hour.
pub fn overlay_adding(overlay: &str, ids: &[&str]) -> CreateDraftRequest {
    request(
        json!({"kind": "overlay", "id": overlay}),
        0,
        each("addObservation", ids),
        json!({"document": document(ids, 1), "completion": {"expiresAfterSeconds": 3600}}),
    )
}

/// A draft ending `overlay`, at its `revision`.
pub fn ending(overlay: &str, revision: i64) -> CreateDraftRequest {
    request(
        json!({"kind": "overlay", "id": overlay}),
        revision,
        vec![json!({"kind": "endOverlay"})],
        json!({}),
    )
}

/// A baseline draft setting `id`'s versions to `definitions`, in that order.
pub fn setting(id: &str, expected: i64, definitions: &[&str]) -> CreateDraftRequest {
    request(
        json!({"kind": "baseline"}),
        expected,
        vec![json!({"kind": "setVersions", "observationId": id, "definitionIds": definitions})],
        json!({}),
    )
}

/// A new overlay putting another version of the baseline's `id`, as of `baseline`, first, for an
/// hour.
pub fn overlay_prepending(
    overlay: &str,
    id: &str,
    baseline: i64,
    variant: u32,
) -> CreateDraftRequest {
    request(
        json!({"kind": "overlay", "id": overlay}),
        0,
        each("prependVersions", &[id]),
        json!({"document": document(&[id], variant), "completion": {"expiresAfterSeconds": 3600},
               "dependencies": [{"observationId": id, "baselineRevision": baseline}]}),
    )
}

/// A draft moving `overlay`'s deadline to `seconds` from now, at its `revision`.
pub fn overlay_expiring(overlay: &str, revision: i64, seconds: i64) -> CreateDraftRequest {
    request(
        json!({"kind": "overlay", "id": overlay}),
        revision,
        vec![json!({"kind": "setOverlayExpiry", "completion": {"expiresAfterSeconds": seconds}})],
        json!({}),
    )
}

/// The definition IDs of `id`'s baseline versions, in their order.
pub async fn versions(store: &Arc<dyn ObservationStore>, scope_id: &str, id: &str) -> Vec<String> {
    let mut tx = store.begin().await.unwrap();
    let state = read_configuration(tx.as_mut(), scope_id, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    state.owned(None)[id]
        .versions
        .iter()
        .map(|version| version.definition_id.clone())
        .collect()
}

/// A draft `creator` creates: for its review, when it is restricted to its reviews.
pub async fn draft(
    service: &Observations,
    creator: &Publisher,
    request: CreateDraftRequest,
) -> String {
    let created = match creator.restriction.as_ref().and_then(Restriction::review) {
        Some(review) => {
            service
                .create_reviewed_draft(&creator.actor, &request, review)
                .await
        }
        None => service.create_draft(&creator.actor, &request).await,
    };
    created
        .unwrap_or_else(|failure| panic!("the draft must be created: {failure:?}"))
        .id
}

pub async fn publish(
    service: &Observations,
    publisher: &Publisher,
    draft_id: &str,
) -> Result<ObservationPublication, Refusal> {
    match service.publish(publisher, draft_id).await {
        Ok(publication) => Ok(publication),
        Err(Failure::Observation(error)) => Err((error.status.as_u16(), error.code, error.message)),
        Err(other) => panic!("a refusal of the Observations' own was expected: {other:?}"),
    }
}

/// A draft `publisher` creates and publishes.
pub async fn land(
    service: &Observations,
    publisher: &Publisher,
    request: CreateDraftRequest,
) -> ObservationPublication {
    let id = draft(service, publisher, request).await;
    publish(service, publisher, &id)
        .await
        .unwrap_or_else(|refused| panic!("the publication must commit: {refused:?}"))
}

/// The validation a draft is stored with.
pub async fn stored_validation(store: &Arc<dyn ObservationStore>, draft_id: &str) -> Value {
    let mut tx = store.begin().await.unwrap();
    let row = tx.draft(draft_id).await.unwrap().unwrap();
    tx.commit().await.unwrap();
    row.validation
}

pub async fn baseline_revision(service: &Observations, scope_id: &str) -> i64 {
    service.get_scope(scope_id).await.unwrap().baseline_revision
}

fn approval(draft_id: &str) -> Refusal {
    refusal(
        403,
        "observation_approval_required",
        &format!(
            "Review draft {draft_id} and publish that exact draft with a current key that may publish Observations."
        ),
    )
}

fn not_its_review() -> Refusal {
    refusal(
        403,
        "observation_agent_forbidden",
        "An agent can publish only its own scoped draft.",
    )
}

/// A draft created for a review keeps its pin in its validation, as the hosted API writes it: the
/// scope's incarnation, the next deadline of a live overlay as Python's `isoformat` writes it, or
/// `null`, and who asked, or `null`. A draft created otherwise keeps none.
pub async fn a_reviewed_draft_keeps_its_pin(store: Arc<dyn ObservationStore>) {
    let service = service(store.clone());
    let creator = agent("monitor_triage", "a1");
    let plain = service
        .create_draft(&creator, &adding(&["seed.obs"], 0))
        .await
        .unwrap();
    assert!(stored_validation(&store, &plain.id)
        .await
        .get("agentReview")
        .is_none());
    let scope = service.get_scope(&plain.scope_id).await.unwrap();

    let asked = service
        .create_reviewed_draft(&creator, &adding(&["seed.obs"], 0), &review())
        .await
        .unwrap();
    let validation = stored_validation(&store, &asked.id).await;
    assert_eq!(
        validation["agentReview"],
        json!({"scopeIncarnation": scope.incarnation, "validUntil": null, "requesterUserId": "user_ada"})
    );
    assert_eq!(validation["validatedAgainstRevision"], json!(0));
    let unasked = service
        .create_reviewed_draft(&creator, &adding(&["seed.obs"], 0), &DraftReview::default())
        .await
        .unwrap();
    assert_eq!(
        stored_validation(&store, &unasked.id).await["agentReview"],
        json!({"scopeIncarnation": scope.incarnation, "validUntil": null, "requesterUserId": null})
    );

    // A live overlay's deadline bounds the review.
    land(&service, &admin(), overlay_adding("timed", &["timed.obs"])).await;
    let timed = service
        .create_reviewed_draft(&creator, &adding(&["seed.obs"], 0), &review())
        .await
        .unwrap();
    let pin = stored_validation(&store, &timed.id).await["agentReview"].clone();
    let deadline = {
        let mut tx = store.begin().await.unwrap();
        let state = read_configuration(tx.as_mut(), &scope.id, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        state.next_expiry().unwrap()
    };
    let written = pin["validUntil"].as_str().unwrap();
    assert!(written.ends_with("+00:00"), "{written}");
    assert_eq!(
        DateTime::parse_from_rfc3339(written)
            .unwrap()
            .timestamp_micros(),
        deadline.timestamp_micros()
    );
    assert_eq!(pin["scopeIncarnation"], json!(scope.incarnation));
    assert_eq!(pin["requesterUserId"], json!("user_ada"));
}

/// A publisher restricted to its reviews publishes only its own drafts created for review: a
/// retry answers the receipt, and another agent's attempt is refused before the receipt is looked
/// up. Unrestricted publishers keep their rule: only a person, or an MCP client acting for one,
/// publishes a reviewed draft.
pub async fn a_publisher_restricted_to_its_reviews_publishes_only_its_own_reviewed_drafts(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store);
    let (a1, a2) = (reviewed("a1"), reviewed("a2"));
    let own = draft(&service, &a1, adding(&["agent.obs"], 0)).await;
    let receipt = publish(&service, &a1, &own).await.unwrap();
    assert_eq!(receipt.published_by.as_ref(), Some(&a1.actor));
    assert_eq!(publish(&service, &a1, &own).await.unwrap().id, receipt.id);
    assert_eq!(
        publish(&service, &a2, &own).await.unwrap_err(),
        not_its_review()
    );

    let plain = service
        .create_draft(&a1.actor, &adding(&["plain.obs"], 1))
        .await
        .unwrap()
        .id;
    assert_eq!(
        publish(&service, &a1, &plain).await.unwrap_err(),
        not_its_review()
    );
    let theirs = draft(&service, &a2, adding(&["theirs.obs"], 1)).await;
    assert_eq!(
        publish(&service, &a1, &theirs).await.unwrap_err(),
        not_its_review()
    );

    let (status, code, _) = publish(&service, &admin(), &theirs).await.unwrap_err();
    assert_eq!((status, code.as_str()), (403, "publication_forbidden"));
    let approved = publish(&service, &publisher(person(), None), &theirs)
        .await
        .unwrap();
    assert_eq!(approved.published_by, Some(person()));
}

/// A publisher restricted to its reviews changes only capture an actor of its kind published
/// first: lifetimes, memberships and overlays. Otherwise a person must publish the same draft.
pub async fn a_publisher_restricted_to_its_reviews_changes_only_capture_its_kind_published_first(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store);
    let (a1, a2) = (reviewed("a1"), reviewed("a2"));
    let first = land(&service, &admin(), adding(&["key.obs"], 0)).await;
    let scope_id = first.scope_id.clone();
    land(&service, &a1, adding(&["agent.obs", "mixed.obs"], 1)).await;

    let stop = draft(&service, &a1, changing("stopObservation", &["key.obs"], 2)).await;
    assert_eq!(
        publish(&service, &a1, &stop).await.unwrap_err(),
        approval(&stop)
    );
    // Another agent of the kind published it first: which one does not matter.
    land(
        &service,
        &a2,
        changing("stopObservation", &["agent.obs"], 2),
    )
    .await;

    // A version a key published first is a membership of another kind.
    land(&service, &admin(), prepending("mixed.obs", 3, 2)).await;
    let mixed = draft(
        &service,
        &a1,
        changing("stopObservation", &["mixed.obs"], 4),
    )
    .await;
    assert_eq!(
        publish(&service, &a1, &mixed).await.unwrap_err(),
        approval(&mixed)
    );
    // The approval: a person publishes that exact draft.
    publish(&service, &publisher(person(), None), &mixed)
        .await
        .unwrap();
    assert_eq!(baseline_revision(&service, &scope_id).await, 5);

    // An overlay a key created, and one the agent created.
    let theirs = land(&service, &admin(), overlay_adding("keyed", &["keyed.obs"])).await;
    let end = draft(&service, &a1, ending("keyed", theirs.target_revision)).await;
    assert_eq!(
        publish(&service, &a1, &end).await.unwrap_err(),
        approval(&end)
    );
    let own = land(&service, &a1, overlay_adding("agents", &["agents.obs"])).await;
    land(&service, &a1, ending("agents", own.target_revision)).await;
}

/// A publisher restricted to its reviews adds back nothing a publication removed: the least such
/// ID is named.
pub async fn a_publisher_restricted_to_its_reviews_adds_back_nothing_removed(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store);
    let a1 = reviewed("a1");
    land(&service, &a1, adding(&["zeta.obs", "alpha.obs"], 0)).await;
    land(
        &service,
        &a1,
        changing("removeObservation", &["zeta.obs", "alpha.obs"], 1),
    )
    .await;
    let again = draft(&service, &a1, adding(&["zeta.obs", "alpha.obs"], 2)).await;
    assert_eq!(
        publish(&service, &a1, &again).await.unwrap_err(),
        refusal(
            409,
            "observation_removed",
            "An agent cannot add back previously removed Observation 'alpha.obs'."
        )
    );
}

/// A publisher restricted to its own additions publishes only its own drafts that add new
/// Observations to the baseline, refused for the first reason in the hosted API's order before
/// any receipt is looked up, and none that adds back what a publication removed: the first such ID
/// in the draft's operations, which it keeps in the order of their IDs, is named.
pub async fn a_publisher_restricted_to_its_own_additions_publishes_only_new_baseline_additions(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store);
    let evaluator = evaluator();
    let only = |reason: &str| {
        refusal(
            403,
            "agent_additions_only",
            &format!("Struct's agents can only add new baseline observations: {reason}."),
        )
    };
    let receipt = land(&service, &evaluator, adding(&["new.obs"], 0)).await;
    assert_eq!(receipt.published_by.as_ref(), Some(&evaluator.actor));

    let keyed = draft(&service, &admin(), adding(&["keyed.obs"], 1)).await;
    let not_its_own = only("the draft was not created by this agent");
    assert_eq!(
        publish(&service, &evaluator, &keyed).await.unwrap_err(),
        not_its_own
    );
    publish(&service, &admin(), &keyed).await.unwrap();
    assert_eq!(
        publish(&service, &evaluator, &keyed).await.unwrap_err(),
        not_its_own
    );

    let keyed_overlay = draft(&service, &admin(), overlay_adding("keyed", &["o.obs"])).await;
    assert_eq!(
        publish(&service, &evaluator, &keyed_overlay)
            .await
            .unwrap_err(),
        not_its_own
    );
    let overlay = draft(&service, &evaluator, overlay_adding("own", &["o.obs"])).await;
    assert_eq!(
        publish(&service, &evaluator, &overlay).await.unwrap_err(),
        only("the draft targets an overlay")
    );
    let stop = draft(
        &service,
        &evaluator,
        changing("stopObservation", &["new.obs"], 2),
    )
    .await;
    assert_eq!(
        publish(&service, &evaluator, &stop).await.unwrap_err(),
        only("the draft does something other than add new observations")
    );
    let pinned = service
        .create_reviewed_draft(&evaluator.actor, &adding(&["late.obs"], 2), &review())
        .await
        .unwrap()
        .id;
    let (status, code, _) = publish(&service, &evaluator, &pinned).await.unwrap_err();
    assert_eq!((status, code.as_str()), (403, "publication_forbidden"));

    land(&service, &admin(), adding(&["zeta.obs", "alpha.obs"], 2)).await;
    land(
        &service,
        &admin(),
        changing("removeObservation", &["zeta.obs", "alpha.obs"], 3),
    )
    .await;
    let back = draft(&service, &evaluator, adding(&["zeta.obs", "alpha.obs"], 4)).await;
    assert_eq!(
        publish(&service, &evaluator, &back).await.unwrap_err(),
        refusal(
            409,
            "observation_removed",
            "A publication removed observation 'alpha.obs' from this scope. An agent can't add it back."
        )
    );
}

/// A preview a publisher restricted to its reviews starts and stops publishes drafts created for
/// its review, which it publishes; a preview's overlay changes only through the preview.
pub async fn a_preview_restricted_to_reviews_publishes_reviewed_drafts(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store.clone());
    let a1 = reviewed("a1");
    let source = draft(&service, &a1, adding(&["preview.obs"], 0)).await;
    let preview = service
        .start_preview(&a1, &source, 300, Utc::now())
        .await
        .unwrap();
    assert_eq!(preview.publication.published_by.as_ref(), Some(&a1.actor));
    let copy = stored_validation(&store, &preview.publication.draft_id).await;
    assert_eq!(copy["agentReview"]["requesterUserId"], json!("user_ada"));

    let end = draft(
        &service,
        &a1,
        ending(&preview.preview_id, preview.publication.target_revision),
    )
    .await;
    assert_eq!(
        publish(&service, &a1, &end).await.unwrap_err(),
        refusal(
            422,
            "reserved_id",
            "Use the preview tools to change a preview."
        )
    );

    let stopped = service
        .stop_preview(&a1, &preview.preview_id, &SystemClock)
        .await
        .unwrap();
    let publication = stopped.publication.expect("the stop publishes");
    assert_eq!(publication.published_by.as_ref(), Some(&a1.actor));
    let stop = service.get_draft(&publication.draft_id).await.unwrap();
    assert_eq!(stop.created_by.as_ref(), Some(&a1.actor));
    assert!(stored_validation(&store, &publication.draft_id)
        .await
        .get("agentReview")
        .is_some());
}

/// A publisher restricted to its reviews keeps the order of the versions up to each one another
/// kind published first: dropping its own later version publishes, while putting its own first or
/// dropping the other kind's version needs a person. A refusal changes nothing.
pub async fn a_publisher_restricted_to_its_reviews_keeps_the_order_up_to_a_version_another_kind_published(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store.clone());
    let a1 = reviewed("a1");
    let first = land(&service, &a1, adding(&["ord.obs"], 0)).await;
    let scope_id = first.scope_id.clone();
    land(&service, &admin(), prepending("ord.obs", 1, 2)).await;
    let published = versions(&store, &scope_id, "ord.obs").await;
    let [keyed, agents] = [published[0].as_str(), published[1].as_str()];

    let reordered = draft(&service, &a1, setting("ord.obs", 2, &[agents, keyed])).await;
    assert_eq!(
        publish(&service, &a1, &reordered).await.unwrap_err(),
        approval(&reordered)
    );
    let dropped = draft(&service, &a1, setting("ord.obs", 2, &[agents])).await;
    assert_eq!(
        publish(&service, &a1, &dropped).await.unwrap_err(),
        approval(&dropped)
    );
    assert_eq!(baseline_revision(&service, &scope_id).await, 2);
    assert_eq!(versions(&store, &scope_id, "ord.obs").await, published);

    land(&service, &a1, setting("ord.obs", 2, &[keyed])).await;
    assert_eq!(
        versions(&store, &scope_id, "ord.obs").await,
        vec![keyed.to_owned()]
    );
}

/// A publisher restricted to its reviews puts no overlay version over capture another kind
/// published first, nor extends its overlay once another kind published a version under it; it
/// still shortens that overlay. A refusal changes nothing.
pub async fn a_publisher_restricted_to_its_reviews_extends_no_overlay_over_capture_another_kind_published(
    store: Arc<dyn ObservationStore>,
) {
    let service = service(store.clone());
    let a1 = reviewed("a1");
    let first = land(&service, &admin(), adding(&["base.obs"], 0)).await;
    let scope_id = first.scope_id.clone();
    let over = draft(&service, &a1, overlay_prepending("over", "base.obs", 1, 2)).await;
    assert_eq!(
        publish(&service, &a1, &over).await.unwrap_err(),
        approval(&over)
    );

    // Its own overlay over its own capture; then a key puts a version under it.
    land(&service, &a1, adding(&["own.obs"], 1)).await;
    let own = land(&service, &a1, overlay_prepending("own", "own.obs", 2, 2)).await;
    land(&service, &admin(), prepending("own.obs", 2, 3)).await;
    let head = service.get_scope(&scope_id).await.unwrap().head_revision;
    let longer = draft(
        &service,
        &a1,
        overlay_expiring("own", own.target_revision, 7200),
    )
    .await;
    assert_eq!(
        publish(&service, &a1, &longer).await.unwrap_err(),
        approval(&longer)
    );
    assert_eq!(
        service.get_scope(&scope_id).await.unwrap().head_revision,
        head
    );

    let shorter = land(
        &service,
        &a1,
        overlay_expiring("own", own.target_revision, 600),
    )
    .await;
    assert_eq!(shorter.publication_revision, head + 1);
}
