output "vpc_id" {
  value = module.vpc.vpc_id
}

output "region" {
  value = var.region
}

output "private_subnet_ids" {
  value = module.vpc.private_subnet_ids
}

output "public_subnet_ids" {
  value = module.vpc.public_subnet_ids
}

output "cluster_name" {
  value = module.eks.cluster_name
}

output "cluster_endpoint" {
  value = module.eks.cluster_endpoint
}

output "ecr_repository_urls" {
  value = module.ecr.repository_urls
}

output "opensearch_endpoint" {
  value = module.regional_data.opensearch_endpoint
}

output "sqs_queue_url" {
  value = module.regional_data.sqs_queue_url
}

output "search_index_queue_url" {
  value = module.regional_data.search_index_queue_url
}

output "delete_cleanup_queue_url" {
  value = module.regional_data.delete_cleanup_queue_url
}

output "dynamodb_table_prefix" {
  value = "${local.name}-"
}

output "s3_bucket_raw" {
  value = "${local.name}-raw-${var.region}"
}

output "s3_bucket_videos" {
  value = "${local.name}-videos-${var.region}"
}

output "service_role_arns" {
  value = module.irsa.role_arns
}

output "service_namespaces" {
  description = "Kubernetes namespace of each workload. deploy.sh and the operational scripts read it."
  value       = local.service_namespaces
}

output "canary_fixtures" {
  description = "Video ids of the canary's private and unlisted fixtures in this Region"
  value       = local.canary_fixtures
}

output "public_subnet_cidrs" {
  description = "The load balancer's subnets: the only sources allowed plaintext to the frontend in the mesh"
  value       = module.vpc.public_subnet_cidrs
}

output "mesh_tag" {
  description = "Istio revision tag pods outside the meshed namespaces opt in with (istio.io/rev)"
  value       = module.mesh.tag
}

output "domain" {
  value = local.domain
}

output "cdn_domain" {
  value = local.cdn_domain
}

# Read by scripts/deploy.sh to configure the streaming service's CDN signing. Empty means unsigned
# delivery.
output "cdn_signing_secret_name" {
  value = var.cdn_signing_secret_name
}

# Consumed by the infra/cdn stack (via remote state) to wire the CloudFront origin + bucket policy.
output "videos_bucket_id" {
  value = module.regional_data.videos_bucket_id
}

output "videos_bucket_arn" {
  value = module.regional_data.s3_bucket_arns["videos"]
}

output "videos_bucket_regional_domain_name" {
  value = module.regional_data.videos_bucket_regional_domain_name
}

output "mediaconvert_role_arn" {
  value = module.regional_data.mediaconvert_role_arn
}

output "transcode_completions_queue_url" {
  value = module.regional_data.transcode_completions_queue_url
}

# Consumed by the global infra/observability stack (via remote state) to render this region's ALB
# latency widget. arn_suffix is exactly the CloudWatch "LoadBalancer" dimension (app/<name>/<id>).
output "alb_arn_suffix" {
  value = local.public_alb_arn_suffix
}

# Consumed by the global infra/cdn stack (via remote state) so its us-east-1 SNS topic for the
# global CloudFront / Route 53 health-check alarms reuses this env's alert email (single source).
output "alert_email" {
  value = var.alert_email
}

# Consumed by the infra/cdn stack (via remote state) for the global Route 53 health-check alarm
# (HealthCheckStatus metrics are published only in us-east-1).
output "health_check_id" {
  value = aws_route53_health_check.regional.id
}

# Where this region's WAF request logs land (client IP / URI / rule matches) — the source-attribution
# record for an abuse investigation. Query with CloudWatch Logs Insights.
output "waf_log_group_name" {
  value = module.waf.log_group_name
}

output "amqp_host" {
  description = "In-cluster RabbitMQ address the apps publish to and consume from"
  value       = module.messaging.amqp_host
}

output "analytics_stream_name" {
  description = "Firehose stream analytics-ingest writes to"
  value       = module.analytics.stream_name
}

output "analytics_workgroup" {
  description = "Athena workgroup for lake queries"
  value       = module.analytics.workgroup_name
}

output "analytics_database" {
  description = "Glue database holding the lake's events table"
  value       = module.analytics.database_name
}

output "analytics_bucket" {
  description = "Lake bucket"
  value       = module.analytics.bucket_name
}
