//! analytics-ingest: moves events from RabbitMQ into the analytics lake. For now a placeholder
//! that holds the Firehose and Athena SDKs in the lock file at the same release as the rest of the
//! AWS SDK.

fn main() {
    let _ = (
        std::any::type_name::<aws_sdk_firehose::Client>(),
        std::any::type_name::<aws_sdk_athena::Client>(),
    );
}
