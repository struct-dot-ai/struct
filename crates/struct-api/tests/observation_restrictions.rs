//! The publishers a caller embedding this crate restricts, in memory ([`restriction_support`]).

mod restriction_support;

use std::sync::Arc;

use struct_api::observations::{MemoryObservations, ObservationStore};
use struct_api::time::SystemClock;

fn store() -> Arc<dyn ObservationStore> {
    Arc::new(MemoryObservations::new(Arc::new(SystemClock)))
}

#[tokio::test]
async fn a_reviewed_draft_keeps_its_pin() {
    restriction_support::a_reviewed_draft_keeps_its_pin(store()).await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_reviews_publishes_only_its_own_reviewed_drafts() {
    restriction_support::a_publisher_restricted_to_its_reviews_publishes_only_its_own_reviewed_drafts(store()).await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_reviews_changes_only_capture_its_kind_published_first() {
    restriction_support::a_publisher_restricted_to_its_reviews_changes_only_capture_its_kind_published_first(store()).await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_reviews_adds_back_nothing_removed() {
    restriction_support::a_publisher_restricted_to_its_reviews_adds_back_nothing_removed(store())
        .await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_own_additions_publishes_only_new_baseline_additions() {
    restriction_support::a_publisher_restricted_to_its_own_additions_publishes_only_new_baseline_additions(store()).await;
}

#[tokio::test]
async fn a_preview_restricted_to_reviews_publishes_reviewed_drafts() {
    restriction_support::a_preview_restricted_to_reviews_publishes_reviewed_drafts(store()).await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_reviews_keeps_the_order_up_to_a_version_another_kind_published(
) {
    restriction_support::a_publisher_restricted_to_its_reviews_keeps_the_order_up_to_a_version_another_kind_published(store()).await;
}

#[tokio::test]
async fn a_publisher_restricted_to_its_reviews_extends_no_overlay_over_capture_another_kind_published(
) {
    restriction_support::a_publisher_restricted_to_its_reviews_extends_no_overlay_over_capture_another_kind_published(store()).await;
}
