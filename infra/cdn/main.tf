# infra/cdn — the content CDN: a single GLOBAL CloudFront distribution serving HLS/MP4 from the
# regional `videos` S3 buckets, plus its us-east-1 ACM cert, OAC, CORS policy, the videos-bucket
# policy granting the distribution access, and the `cdn.${domain}` DNS record.
#
# Why its own stack: CloudFront is global, but the buckets are per-region.
# Keeping the distribution in the per-region env would (a) collide when a second region's env tried
# to create the same `cdn.${domain}` distribution/record, and (b) make it awkward to add the second
# region's bucket as a failover origin. As a dedicated stack it reads each region's videos bucket via
# remote state and owns the cross-region origin group in one place.
#
# Dependency DAG (one-directional, no cycles): bootstrap -> global -> regional env(s) -> cdn.
# This stack reads the hosted zone from `global` and the videos bucket from each regional env, and
# owns the bucket policy (so the env never needs the distribution ARN — avoids a circular dependency).
#
# MULTI-REGION (expansion): add a second `data.terraform_remote_state.regional_use2`, a second
# `origin` block for that bucket, and wrap both origins in an `origin_group` (primary + failover) so
# `manifest_url` stays a single global `cdn.${domain}`. Today there is one region, so one origin.

terraform {
  required_version = ">= 1.5"

  backend "s3" {
    bucket         = "rewind-terraform-state"
    key            = "cdn/terraform.tfstate"
    region         = "us-west-2"
    dynamodb_table = "rewind-terraform-locks"
    encrypt        = true
    profile        = "rewind"
  }

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
}

variable "aws_profile" {
  description = "AWS CLI profile name"
  type        = string
  default     = "rewind"
}

variable "environment" {
  description = "Environment name"
  type        = string
  default     = "dev"
}

# Secondary region for the CloudFront origin group. Empty = single origin (us-west-2 only). When set
# (e.g. "us-east-2"), a second origin (that region's videos bucket) is added and both are wrapped in
# an origin group with per-request 4xx/5xx failover, so `manifest_url` stays one global cdn.${domain}
# and content present in only one region is still served. Requires the secondary
# env's remote state to exist (apply the us-east-2 env first).
variable "secondary_region" {
  description = "Secondary region whose videos bucket joins the CloudFront origin group (empty = single origin)"
  type        = string
  default     = ""
}

# Default provider — used for the S3 bucket policy (the S3 control-plane API is global, so the
# provider region need not match the bucket region) and for the Route 53 record.
provider "aws" {
  region  = "us-west-2"
  profile = var.aws_profile

  default_tags {
    tags = {
      Project   = "rewind"
      ManagedBy = "terraform"
      Component = "cdn"
    }
  }
}

# CloudFront viewer certificates MUST live in us-east-1.
provider "aws" {
  alias   = "us_east_1"
  region  = "us-east-1"
  profile = var.aws_profile

  default_tags {
    tags = {
      Project   = "rewind"
      ManagedBy = "terraform"
      Component = "cdn"
    }
  }
}

# The secondary videos bucket lives in another region; PutBucketPolicy must be sent to that bucket's
# regional endpoint. Region comes from the variable, with a valid fallback so single-origin (empty
# secondary_region) still initializes — the resource using this alias is count-gated off in that case.
provider "aws" {
  alias   = "secondary"
  region  = var.secondary_region != "" ? var.secondary_region : "us-west-2"
  profile = var.aws_profile

  default_tags {
    tags = {
      Project   = "rewind"
      ManagedBy = "terraform"
      Component = "cdn"
    }
  }
}

data "terraform_remote_state" "global" {
  backend = "s3"
  config = {
    bucket  = "rewind-terraform-state"
    key     = "global/terraform.tfstate"
    region  = "us-west-2"
    profile = var.aws_profile
  }
}

# The home region's regional env (owns the primary videos bucket).
data "terraform_remote_state" "regional_usw2" {
  backend = "s3"
  config = {
    bucket  = "rewind-terraform-state"
    key     = "${var.environment}/us-west-2/terraform.tfstate"
    region  = "us-west-2"
    profile = var.aws_profile
  }
}

# The secondary region's regional env (owns the failover videos bucket). Only read when
# secondary_region is set — keeps the distribution single-origin and applyable until expansion.
data "terraform_remote_state" "regional_secondary" {
  count   = var.secondary_region != "" ? 1 : 0
  backend = "s3"
  config = {
    bucket  = "rewind-terraform-state"
    key     = "${var.environment}/${var.secondary_region}/terraform.tfstate"
    region  = "us-west-2"
    profile = var.aws_profile
  }
}

locals {
  domain     = data.terraform_remote_state.global.outputs.domain
  cdn_domain = "cdn.${local.domain}"
  zone_id    = data.terraform_remote_state.global.outputs.hosted_zone_id

  # Alert email for the global (us-east-1) CloudFront / Route 53 alarms — reused from the primary
  # env's tfvars via remote state so there's a single source of truth for the address.
  alert_email = data.terraform_remote_state.regional_usw2.outputs.alert_email

  primary_bucket_id            = data.terraform_remote_state.regional_usw2.outputs.videos_bucket_id
  primary_bucket_arn           = data.terraform_remote_state.regional_usw2.outputs.videos_bucket_arn
  primary_bucket_regional_fqdn = data.terraform_remote_state.regional_usw2.outputs.videos_bucket_regional_domain_name

  # Secondary (failover) origin, only when secondary_region is set.
  secondary_enabled              = var.secondary_region != ""
  secondary_bucket_id            = local.secondary_enabled ? data.terraform_remote_state.regional_secondary[0].outputs.videos_bucket_id : ""
  secondary_bucket_arn           = local.secondary_enabled ? data.terraform_remote_state.regional_secondary[0].outputs.videos_bucket_arn : ""
  secondary_bucket_regional_fqdn = local.secondary_enabled ? data.terraform_remote_state.regional_secondary[0].outputs.videos_bucket_regional_domain_name : ""
  secondary_origin_id            = "videos-s3-${var.secondary_region}"

  # Behaviors target the origin GROUP when a second origin exists, else the single primary origin.
  target_origin_id = local.secondary_enabled ? "videos-origin-group" : "videos-s3"
}

# --- ACM certificate (us-east-1, DNS-validated against the global hosted zone) ---
resource "aws_acm_certificate" "cdn" {
  provider          = aws.us_east_1
  domain_name       = local.cdn_domain
  validation_method = "DNS"

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_route53_record" "cdn_cert_validation" {
  for_each = {
    for dvo in aws_acm_certificate.cdn.domain_validation_options : dvo.domain_name => {
      name   = dvo.resource_record_name
      type   = dvo.resource_record_type
      record = dvo.resource_record_value
    }
  }

  zone_id = local.zone_id
  name    = each.value.name
  type    = each.value.type
  records = [each.value.record]
  ttl     = 60
}

resource "aws_acm_certificate_validation" "cdn" {
  provider                = aws.us_east_1
  certificate_arn         = aws_acm_certificate.cdn.arn
  validation_record_fqdns = [for r in aws_route53_record.cdn_cert_validation : r.fqdn]
}

# --- Origin Access Control (CloudFront -> private S3 origin) ---
resource "aws_cloudfront_origin_access_control" "videos" {
  name                              = "rewind-${var.environment}-videos-oac"
  origin_access_control_origin_type = "s3"
  signing_behavior                  = "always"
  signing_protocol                  = "sigv4"
}

# --- CORS response headers so hls.js (cross-origin XHR from the watch app) can read the manifest ---
resource "aws_cloudfront_response_headers_policy" "hls_cors" {
  name = "rewind-${var.environment}-hls-cors"

  cors_config {
    # Must be true for the player to send the signed cookie and read the response. Permitted only
    # because the allowed origin below is one exact host — the CORS spec forbids credentials with a
    # wildcard origin, and so does CloudFront.
    access_control_allow_credentials = true

    # Explicit list, not "*": the CORS spec forbids a wildcard alongside credentials, and CloudFront
    # rejects the combination outright. Range is the one that matters — the player issues byte-range
    # requests for segments.
    access_control_allow_headers {
      items = ["Origin", "Range", "Accept", "Content-Type"]
    }
    access_control_allow_methods {
      items = ["GET", "HEAD", "OPTIONS"]
    }
    access_control_allow_origins {
      items = ["https://${local.domain}"]
    }

    # Range responses are opaque to the player unless it can read these back.
    access_control_expose_headers {
      items = ["Content-Length", "Content-Range", "Accept-Ranges"]
    }

    origin_override = true
  }
}

# --- Signed access ------------------------------------------------------------------------------
#
# Two switches rather than one, because turning enforcement on before the signing service ships would
# break playback: register the key first, then require it.
#
# Signed COOKIES rather than signed URLs: an HLS stream is a manifest plus many segment requests that
# the player derives from relative paths, so per-URL signing would mean rewriting manifests. One
# cookie carrying a wildcard policy covers every request for a video.

variable "signing_public_key_pem" {
  description = "PEM-encoded RSA public key whose private half signs viewer policies. Empty means no key is registered. The public half is not sensitive; the private half lives in a secret read by the service that issues cookies."
  type        = string
  default     = ""
}

variable "require_signed_access" {
  description = "Whether the distribution rejects requests without a valid signature. Requires signing_public_key_pem, and requires that whatever issues the cookies is already deployed — otherwise playback breaks."
  type        = bool
  default     = false

  validation {
    condition     = !var.require_signed_access || var.signing_public_key_pem != ""
    error_message = "require_signed_access needs signing_public_key_pem: there is nothing to trust otherwise."
  }
}

resource "aws_cloudfront_public_key" "signing" {
  count = var.signing_public_key_pem == "" ? 0 : 1

  name        = "rewind-${var.environment}-cdn-signing"
  encoded_key = var.signing_public_key_pem
  comment     = "Verifies viewer policies signed by the streaming service."
}

resource "aws_cloudfront_key_group" "signing" {
  count = var.signing_public_key_pem == "" ? 0 : 1

  name    = "rewind-${var.environment}-cdn-signing"
  items   = [aws_cloudfront_public_key.signing[0].id]
  comment = "Key group trusted by the videos distribution."
}

resource "aws_cloudfront_distribution" "videos" {
  enabled         = true
  comment         = "rewind-${var.environment} HLS delivery"
  aliases         = [local.cdn_domain]
  price_class     = "PriceClass_100"
  is_ipv6_enabled = true

  # Primary origin: the us-west-2 videos bucket.
  origin {
    domain_name              = local.primary_bucket_regional_fqdn
    origin_id                = "videos-s3"
    origin_access_control_id = aws_cloudfront_origin_access_control.videos.id

    # Origin Shield (in the primary bucket's region) consolidates cache-fills through one regional
    # cache, reducing origin load for the long tail. At expansion it
    # also smooths the origin-group failover path.
    origin_shield {
      enabled              = true
      origin_shield_region = "us-west-2"
    }
  }

  # Secondary (failover) origin: the secondary region's videos bucket. Reuses the same OAC (a signing
  # config, not bucket-specific). Only present when secondary_region is set.
  dynamic "origin" {
    for_each = local.secondary_enabled ? [1] : []
    content {
      domain_name              = local.secondary_bucket_regional_fqdn
      origin_id                = local.secondary_origin_id
      origin_access_control_id = aws_cloudfront_origin_access_control.videos.id

      origin_shield {
        enabled              = true
        origin_shield_region = var.secondary_region
      }
    }
  }

  # Origin group: try the primary bucket first, fail over to the secondary on 4xx/5xx so content
  # present in only one region (e.g. not yet CRR-replicated) is still served. Only present when a
  # secondary origin exists.
  dynamic "origin_group" {
    for_each = local.secondary_enabled ? [1] : []
    content {
      origin_id = "videos-origin-group"

      failover_criteria {
        status_codes = [403, 404, 500, 502, 503, 504]
      }

      member {
        origin_id = "videos-s3"
      }
      member {
        origin_id = local.secondary_origin_id
      }
    }
  }

  default_cache_behavior {
    target_origin_id       = local.target_origin_id
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS"]
    cached_methods         = ["GET", "HEAD"]

    # AWS-managed policies: CachingOptimized (cache) + CORS-S3Origin (forward Origin to S3).
    cache_policy_id            = "658327ea-f89d-4fab-a63d-7e88639e58f6"
    origin_request_policy_id   = "88a5eaf4-2fd4-4709-b370-b4c650ea3fcf"
    response_headers_policy_id = aws_cloudfront_response_headers_policy.hls_cors.id

    # Signature checking happens before the cache lookup, and the managed cache policy above does not
    # include cookies in the cache key, so gating access this way does not fragment the cache per
    # viewer. Empty = serve anyone.
    trusted_key_groups = var.require_signed_access ? [aws_cloudfront_key_group.signing[0].id] : []
  }

  restrictions {
    geo_restriction {
      restriction_type = "none"
    }
  }

  viewer_certificate {
    acm_certificate_arn      = aws_acm_certificate_validation.cdn.certificate_arn
    ssl_support_method       = "sni-only"
    minimum_protocol_version = "TLSv1.2_2021"
  }
}

# --- Allow only this distribution to read each region's videos bucket (OAC) ---
# Owned here (not in the env) so the env never needs the distribution ARN — keeps the env -> cdn
# dependency one-directional.
#
# `s3:ListBucket` is granted alongside `s3:GetObject` purely so S3 answers a missing key with
# `404 NoSuchKey` instead of `403 AccessDenied` (it won't confirm non-existence to a principal that
# can't list). Without it, "object isn't there" and "the OAC grant is broken" are the same status
# code, which is what makes the `cdn-content-errors` alarm below readable.
#
# Not a viewer-reachable enumeration primitive: the behavior's CachingOptimized cache policy and
# CORS-S3Origin origin request policy both set `QueryStringBehavior = none`, so CloudFront strips
# `?list-type=2` (and everything else) before signing the origin request.
resource "aws_s3_bucket_policy" "videos_cloudfront_usw2" {
  bucket = local.primary_bucket_id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid       = "AllowCloudFrontOAC"
        Effect    = "Allow"
        Principal = { Service = "cloudfront.amazonaws.com" }
        Action    = "s3:GetObject"
        Resource  = "${local.primary_bucket_arn}/*"
        Condition = {
          StringEquals = { "AWS:SourceArn" = aws_cloudfront_distribution.videos.arn }
        }
      },
      {
        Sid       = "AllowCloudFrontListForNotFound"
        Effect    = "Allow"
        Principal = { Service = "cloudfront.amazonaws.com" }
        Action    = "s3:ListBucket"
        Resource  = local.primary_bucket_arn
        Condition = {
          StringEquals = { "AWS:SourceArn" = aws_cloudfront_distribution.videos.arn }
        }
      },
    ]
  })
}

# Same grants for the secondary region's videos bucket (only when the origin group is enabled).
resource "aws_s3_bucket_policy" "videos_cloudfront_secondary" {
  count    = local.secondary_enabled ? 1 : 0
  provider = aws.secondary
  bucket   = local.secondary_bucket_id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid       = "AllowCloudFrontOAC"
        Effect    = "Allow"
        Principal = { Service = "cloudfront.amazonaws.com" }
        Action    = "s3:GetObject"
        Resource  = "${local.secondary_bucket_arn}/*"
        Condition = {
          StringEquals = { "AWS:SourceArn" = aws_cloudfront_distribution.videos.arn }
        }
      },
      {
        Sid       = "AllowCloudFrontListForNotFound"
        Effect    = "Allow"
        Principal = { Service = "cloudfront.amazonaws.com" }
        Action    = "s3:ListBucket"
        Resource  = local.secondary_bucket_arn
        Condition = {
          StringEquals = { "AWS:SourceArn" = aws_cloudfront_distribution.videos.arn }
        }
      },
    ]
  })
}

# --- DNS: cdn.${domain} -> distribution (takes precedence over the *.${domain} ALB wildcard) ---
resource "aws_route53_record" "cdn" {
  zone_id = local.zone_id
  name    = local.cdn_domain
  type    = "A"

  alias {
    name                   = aws_cloudfront_distribution.videos.domain_name
    zone_id                = aws_cloudfront_distribution.videos.hosted_zone_id
    evaluate_target_health = false
  }
}

# --- Alerting for the global content CDN (CloudFront metrics are emitted only in us-east-1) ---
# CloudFront metrics are GLOBAL, published only in us-east-1, so their alarms — and the SNS topic they
# notify — must live in us-east-1 (the per-region observability topics can't be targeted from a
# us-east-1 alarm). This topic reuses the env's alert email.
# NOTE: applying this creates a NEW SNS email subscription — you must click the confirmation email
# once before alerts deliver. (This same topic is reused by the Route 53 health-check alarms.)
resource "aws_sns_topic" "global_alerts" {
  provider = aws.us_east_1
  name     = "rewind-${var.environment}-global-alerts"
}

resource "aws_sns_topic_subscription" "global_alerts_email" {
  provider  = aws.us_east_1
  topic_arn = aws_sns_topic.global_alerts.arn
  protocol  = "email"
  endpoint  = local.alert_email
}

variable "cloudfront_5xx_error_rate_threshold" {
  description = "CloudFront 5xxErrorRate (%) over 5 min above which the alarm fires. Edge/origin 5xx breaks playback for viewers even though streaming returned a 200 manifest URL."
  type        = number
  default     = 5
}

variable "cloudfront_min_requests" {
  description = "Minimum CloudFront requests in a 5-min period before the 5xx error-rate alarm evaluates. Below this the distribution is effectively idle and a per-request percentage is meaningless (a single error on 2 requests = 50%). Gates out low-traffic false positives on this demo; real playback generates far more requests per window."
  type        = number
  default     = 50
}

variable "cdn_log_retention_days" {
  description = "Retention for the CloudFront access-log group. Short by design — the log group is for request attribution during an investigation, not an archive (matches the WAF request-log retention)."
  type        = number
  default     = 14
}

variable "cdn_content_error_threshold" {
  description = "Errors (4xx+5xx) per 5 min on content paths (/hls/, /mp4/, /thumbnails/) above which the content-delivery alarm fires. An absolute count, not a rate — see the alarm's comment."
  type        = number
  default     = 10
}

# --- Standard logging (v2) -> CloudWatch Logs, in us-east-1 -------------------------------------
# CloudFront was the one request path with alarms but no attribution: `AWS/CloudFront` metrics say an
# error rate moved, never which URL or which IP. Same gap WAF request logging closed for the ALB
# (DESIGN §10.8), same answer — log every request, not a sample.
#
# CloudWatch Logs rather than S3 because a metric filter can read it, which the content-error alarm
# below needs. Retention is short to bound cost, matching the WAF log group.
#
# Standard logging v2 goes through the CloudWatch Logs delivery API (source -> destination ->
# delivery), not the distribution's legacy `logging_config`. CloudFront is global, so all three
# objects and the log group live in us-east-1.
resource "aws_cloudwatch_log_group" "cdn_access" {
  provider = aws.us_east_1
  # No "/"-style path: CloudFront restricts the delivery-destination log group name to [\w-].
  name              = "rewind-${var.environment}-cdn-access-logs"
  retention_in_days = var.cdn_log_retention_days
}

resource "aws_cloudwatch_log_delivery_source" "cdn_access" {
  provider     = aws.us_east_1
  name         = "rewind-${var.environment}-cdn-access-logs"
  log_type     = "ACCESS_LOGS"
  resource_arn = aws_cloudfront_distribution.videos.arn
}

resource "aws_cloudwatch_log_delivery_destination" "cdn_access" {
  provider      = aws.us_east_1
  name          = "rewind-${var.environment}-cdn-access-logs-cwl"
  output_format = "json"

  delivery_destination_configuration {
    destination_resource_arn = aws_cloudwatch_log_group.cdn_access.arn
  }
}

resource "aws_cloudwatch_log_delivery" "cdn_access" {
  provider                 = aws.us_east_1
  delivery_source_name     = aws_cloudwatch_log_delivery_source.cdn_access.name
  delivery_destination_arn = aws_cloudwatch_log_delivery_destination.cdn_access.arn

  # Attribution fields only — who asked for what, and what the edge/origin did about it.
  # Omitted on purpose:
  #   - `cs(Cookie)`: a session bearer token must not be replayable out of a log group (same reason
  #     the WAF log redacts `cookie`). Cookie logging also needs a distribution-level opt-in.
  #   - `cs-uri-query`: nothing here signs via query string today (private video is a presigned MP4
  #     straight from S3, never through CloudFront), but the deferred signed-URL work would put
  #     `Signature` / `Key-Pair-Id` in it. `cs-uri-stem` carries the attribution signal alone.
  record_fields = [
    "date",
    "time",
    "c-ip",
    "c-country",
    "cs-method",
    "cs-uri-stem",
    "sc-status",
    "sc-bytes",
    "time-taken",
    "x-edge-location",
    "x-edge-result-type",
    "x-edge-detailed-result-type",
    "x-edge-response-result-type",
    "x-edge-request-id",
    "x-host-header",
    "cs-protocol",
    "cs(Referer)",
    "cs(User-Agent)",
  ]
}

# The single biggest playback blind spot: video bytes (HLS/MP4/thumbnails) reach viewers via this
# distribution, not the ALB, so an edge/origin 5xx is invisible to every ALB/per-service alarm.
# 5xxErrorRate is a default (free) CloudFront metric; dimension Region = "Global". It is GATED on
# request volume via metric math (IF Requests >= cloudfront_min_requests) — a percentage over 1-2
# requests is meaningless and produced a false page during a deploy (one error on two requests = 50%).
# (OriginLatency would require the paid additional-metrics monitoring subscription — omitted, matching
# the project's cost stance on paid CloudWatch/WAF features.)
#
# Kept metric-based on purpose: it still fires if the access-log delivery above breaks.
resource "aws_cloudwatch_metric_alarm" "cloudfront_5xx" {
  provider            = aws.us_east_1
  alarm_name          = "rewind-${var.environment}-cdn-5xx-error-rate"
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 1
  threshold           = var.cloudfront_5xx_error_rate_threshold
  alarm_description   = "CloudFront 5xx error rate > ${var.cloudfront_5xx_error_rate_threshold}% (with >= ${var.cloudfront_min_requests} req/5min) — video delivery (HLS/MP4/thumbnails) is failing at the edge/origin"
  alarm_actions       = [aws_sns_topic.global_alerts.arn]
  treat_missing_data  = "notBreaching"

  metric_query {
    id          = "gated"
    expression  = "IF(reqs >= ${var.cloudfront_min_requests}, rate, 0)"
    label       = "5xxErrorRate (gated on >= ${var.cloudfront_min_requests} req/5min)"
    return_data = true
  }
  metric_query {
    id = "rate"
    metric {
      metric_name = "5xxErrorRate"
      namespace   = "AWS/CloudFront"
      period      = 300
      stat        = "Average"
      dimensions  = { DistributionId = aws_cloudfront_distribution.videos.id, Region = "Global" }
    }
  }
  metric_query {
    id = "reqs"
    metric {
      metric_name = "Requests"
      namespace   = "AWS/CloudFront"
      period      = 300
      stat        = "Sum"
      dimensions  = { DistributionId = aws_cloudfront_distribution.videos.id, Region = "Global" }
    }
  }
}

# --- Broad content-delivery failure, measured on CONTENT paths only -----------------------------
# Replaces an alarm on CloudFront `TotalErrorRate` (4xx+5xx as a percent of requests), which is not a
# usable signal here:
#   - `cdn.<domain>` is discoverable from its ACM cert in Certificate Transparency, so it takes a
#     constant trickle of internet scanning. Every probe for a key that never existed is a 4xx.
#   - There is no steady viewer base to dilute them: the 4xx rate sat at 97-99% every day for weeks
#     on ~150-200 requests/day while real playback served 200s throughout.
# The `>= cloudfront_min_requests` gate only suppressed that. Any sweep putting 50+ requests in one
# window un-suppressed a rate already pinned near 100% — how this alarm fired twice, both times
# reporting "broad content-delivery failure" with every video playing normally.
#
# No pure-metric gate fixes it, because `TotalErrorRate` can't tell a probe for a key that never
# existed from a failing request for a real video. Gating on successful traffic would be worse: a
# total origin/OAC break drives successes to zero, suppressing the outage the alarm exists for.
#
# So: an absolute count of errors on the three prefixes this distribution serves. Baseline-independent
# (a `/.env` probe contributes nothing) and it still catches the broad failure — a broken OAC/bucket
# policy or a missing-output transcode regression turns every content request into a 4xx.
resource "aws_cloudwatch_log_metric_filter" "cdn_content_errors" {
  provider       = aws.us_east_1
  name           = "rewind-${var.environment}-cdn-content-errors"
  log_group_name = aws_cloudwatch_log_group.cdn_access.name

  # `sc-status` and `cs-uri-stem` arrive as JSON strings, hence prefix wildcards over a numeric
  # comparison. Hyphens are valid in a JSON property selector.
  pattern = "{ ($.sc-status = 4* || $.sc-status = 5*) && ($.cs-uri-stem = \"/hls/*\" || $.cs-uri-stem = \"/mp4/*\" || $.cs-uri-stem = \"/thumbnails/*\") }"

  metric_transformation {
    name      = "ContentPathErrors"
    namespace = "Rewind/CDN"
    value     = "1"
    # Emit 0 on non-matching records so the metric stays continuous while logs flow and the alarm
    # self-clears instead of going missing-data.
    default_value = "0"
    unit          = "Count"
  }
}

resource "aws_cloudwatch_metric_alarm" "cdn_content_errors" {
  provider            = aws.us_east_1
  alarm_name          = "rewind-${var.environment}-cdn-content-errors"
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 2
  datapoints_to_alarm = 2
  metric_name         = aws_cloudwatch_log_metric_filter.cdn_content_errors.metric_transformation[0].name
  namespace           = aws_cloudwatch_log_metric_filter.cdn_content_errors.metric_transformation[0].namespace
  period              = 300
  statistic           = "Sum"
  threshold           = var.cdn_content_error_threshold
  alarm_description   = "More than ${var.cdn_content_error_threshold} errors per 5 min on content paths (/hls/, /mp4/, /thumbnails/) at cdn.${local.domain} for 10 min — video delivery is failing for viewers"
  alarm_actions       = [aws_sns_topic.global_alerts.arn]
  treat_missing_data  = "notBreaching"
}

# --- Route 53 health-check alarms (HealthCheckStatus is global, published only in us-east-1) ---
# The per-region health checks drive latency-failover. If a region's check goes unhealthy, viewers
# are silently failed away to the other region (added latency + the ~1-2s cross-region login race that
# can 401). HealthCheckStatus is 1 (healthy) / 0 (unhealthy); alarm when it drops below 1. Health-check
# ids come from each env's remote state. Primary always; secondary only when the origin group exists.
resource "aws_cloudwatch_metric_alarm" "route53_health_primary" {
  provider            = aws.us_east_1
  alarm_name          = "rewind-${var.environment}-route53-health-us-west-2"
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 2
  metric_name         = "HealthCheckStatus"
  namespace           = "AWS/Route53"
  period              = 60
  statistic           = "Minimum"
  threshold           = 1
  alarm_description   = "Route 53 health check for us-west-2 is unhealthy — the region is failing away, viewers routed cross-region"
  alarm_actions       = [aws_sns_topic.global_alerts.arn]
  treat_missing_data  = "notBreaching"

  dimensions = {
    HealthCheckId = data.terraform_remote_state.regional_usw2.outputs.health_check_id
  }
}

resource "aws_cloudwatch_metric_alarm" "route53_health_secondary" {
  count               = local.secondary_enabled ? 1 : 0
  provider            = aws.us_east_1
  alarm_name          = "rewind-${var.environment}-route53-health-${var.secondary_region}"
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 2
  metric_name         = "HealthCheckStatus"
  namespace           = "AWS/Route53"
  period              = 60
  statistic           = "Minimum"
  threshold           = 1
  alarm_description   = "Route 53 health check for ${var.secondary_region} is unhealthy — the region is failing away, viewers routed cross-region"
  alarm_actions       = [aws_sns_topic.global_alerts.arn]
  treat_missing_data  = "notBreaching"

  dimensions = {
    HealthCheckId = data.terraform_remote_state.regional_secondary[0].outputs.health_check_id
  }
}

output "cdn_domain" {
  value = local.cdn_domain
}

output "distribution_id" {
  value = aws_cloudfront_distribution.videos.id
}

# Read by scripts/deploy.sh: when the CDN rejects unsigned requests, a deploy without the signing
# secret would make every video fail, so the deploy refuses to run.
output "require_signed_access" {
  value = var.require_signed_access
}

output "cdn_access_log_group" {
  description = "CloudWatch Logs group (us-east-1) carrying this distribution's access logs — the starting point for CDN request attribution."
  value       = aws_cloudwatch_log_group.cdn_access.name
}
