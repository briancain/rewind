//! recommendations: the "up next" rail on the watch page (docs/DESIGN.md §10.21).
//!
//! Candidates come from three sources: the anchor video's channel, this Region's trending result
//! and the recent feed. Catalog confirms every answer is published and public at the time of the
//! request. No user data: requests are anonymous and nothing is personalized.

pub mod merge;
pub mod service;
pub mod trending;
pub mod upstream;

use std::sync::Arc;

use axum::{error_handling::HandleErrorLayer, routing::get, Router};
use tower::ServiceBuilder;

/// Requests in flight per pod before new ones are turned away with a 503.
pub const MAX_IN_FLIGHT: usize = 32;

/// The app's routes. Load shedding covers `/recommendations` only, so `/health` always answers.
pub fn router(rec: Arc<service::Recommender>) -> Router {
    let limited = ServiceBuilder::new()
        .layer(HandleErrorLayer::new(service::overloaded))
        .load_shed()
        .concurrency_limit(MAX_IN_FLIGHT);
    Router::new()
        .route(
            "/recommendations",
            get(service::recommendations).route_layer(limited),
        )
        .route("/health", get(shared::health::health_check))
        .with_state(rec)
}
