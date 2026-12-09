//! analytics-ingest: forwards events from its RabbitMQ queue to the analytics lake's Firehose
//! stream, and, run as `service trending`, the nightly trending job (docs/DESIGN.md §10.20).

pub mod consumer;
pub mod flush;
pub mod record;
pub mod trending;
