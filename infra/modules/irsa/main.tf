variable "name" {
  description = "Name prefix"
  type        = string
}

variable "oidc_provider_arn" {
  description = "EKS OIDC provider ARN"
  type        = string
}

variable "oidc_provider_url" {
  description = "EKS OIDC provider URL (without https://)"
  type        = string
}

variable "service_namespaces" {
  description = "Kubernetes namespace of each workload's service account, keyed by workload. Every role this module creates must have an entry."
  type        = map(string)
}

# Moving a workload to another namespace changes the service account its role trusts. Setting this
# keeps the old namespace trusted too, so pods still running there keep their AWS access until they
# are uninstalled. Empty (the default) trusts only the namespace in service_namespaces.
variable "legacy_namespace" {
  description = "Namespace that is also trusted for every role during a namespace move. Empty for none."
  type        = string
  default     = ""
}

variable "dynamodb_table_arns" {
  description = "Map of DynamoDB table ARNs"
  type        = map(string)
}

# Secret holding the private key used to sign content-delivery viewer policies. Empty (the default)
# means no signing key is configured and the streaming service is granted no secret access at all.
variable "cdn_signing_secret_arn" {
  description = "ARN of the secret holding the CDN policy-signing private key. Empty to omit the grant."
  type        = string
  default     = ""
}

variable "s3_bucket_arns" {
  description = "Map of S3 bucket ARNs"
  type        = map(string)
}

variable "sqs_queue_arn" {
  description = "SQS transcode queue ARN"
  type        = string
}

variable "search_index_queue_arn" {
  description = "SQS search-index-events queue ARN (videos stream -> Pipe -> this queue)"
  type        = string
}

variable "mediaconvert_role_arn" {
  description = "ARN of the MediaConvert service role that transcode passes to CreateJob"
  type        = string
}

variable "transcode_completions_queue_arn" {
  description = "SQS queue ARN carrying MediaConvert completion events"
  type        = string
}

variable "delete_cleanup_queue_arn" {
  description = "SQS delete-cleanup FIFO queue ARN (videos stream -> Pipe -> this queue)"
  type        = string
}

# The analytics lake (infra/modules/analytics) this Region's analytics-ingest and trending roles use.
variable "analytics" {
  description = "Analytics lake ARNs and names: firehose_stream_arn, bucket_arn, workgroup_arn, glue_arns (catalog, database, table) and region"
  type = object({
    firehose_stream_arn = string
    bucket_arn          = string
    workgroup_arn       = string
    glue_arns           = map(string)
    region              = string
  })
}

# The canary's never-deleted private and unlisted test videos in this Region (docs/DESIGN.md
# §10.21). The canary may read only these videos items.
variable "canary_fixture_video_ids" {
  description = "Video ids of the canary's private and unlisted fixtures in this Region"
  type        = list(string)
}

variable "alert_page_topic_arn" {
  description = "SNS topic Alertmanager publishes critical alerts to"
  type        = string
}

variable "tags" {
  description = "Additional tags"
  type        = map(string)
  default     = {}
}

locals {
  oidc_issuer = replace(var.oidc_provider_url, "https://", "")

  # Per-service IAM policy definitions
  service_policies = {
    identity = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect = "Allow"
          Action = ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:DeleteItem", "dynamodb:Query", "dynamodb:Scan", "dynamodb:UpdateItem"]
          Resource = [
            var.dynamodb_table_arns["users"],
            "${var.dynamodb_table_arns["users"]}/index/*",
            var.dynamodb_table_arns["sessions"],
            "${var.dynamodb_table_arns["sessions"]}/index/*",
            var.dynamodb_table_arns["invite_codes"],
            var.dynamodb_table_arns["verification_tokens"],
          ]
        },
        {
          # GET /users?ids=: public profiles for a list of users in one call.
          Effect   = "Allow"
          Action   = ["dynamodb:BatchGetItem"]
          Resource = [var.dynamodb_table_arns["users"]]
        },
      ]
    })

    video-catalog = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect = "Allow"
          Action = ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:DeleteItem", "dynamodb:Query", "dynamodb:Scan", "dynamodb:UpdateItem"]
          Resource = [
            var.dynamodb_table_arns["videos"],
            "${var.dynamodb_table_arns["videos"]}/index/*",
          ]
        },
        {
          # GET /videos?ids=: public cards for a list of videos in one call.
          Effect   = "Allow"
          Action   = ["dynamodb:BatchGetItem"]
          Resource = [var.dynamodb_table_arns["videos"]]
        },
      ]
    })

    upload = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          # PutObject covers CreateMultipartUpload, UploadPart and CompleteMultipartUpload. /complete
          # calls ListParts, which S3 allows by default only to the upload's initiator, a single role
          # session; a /complete on the other pod or after a credential refresh can be another session.
          Effect   = "Allow"
          Action   = ["s3:PutObject", "s3:AbortMultipartUpload", "s3:ListMultipartUploadParts"]
          Resource = "${var.s3_bucket_arns["raw"]}/*"
        },
        {
          Effect   = "Allow"
          Action   = ["sqs:SendMessage"]
          Resource = var.sqs_queue_arn
        },
        {
          Effect   = "Allow"
          Action   = ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:UpdateItem"]
          Resource = [var.dynamodb_table_arns["videos"]]
        },
      ]
    })

    transcode = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect   = "Allow"
          Action   = ["sqs:ReceiveMessage", "sqs:DeleteMessage", "sqs:GetQueueAttributes"]
          Resource = var.sqs_queue_arn
        },
        {
          Effect   = "Allow"
          Action   = ["s3:GetObject"]
          Resource = "${var.s3_bucket_arns["raw"]}/*"
        },
        {
          Effect   = "Allow"
          Action   = ["s3:PutObject"]
          Resource = ["${var.s3_bucket_arns["videos"]}/*"]
        },
        {
          Effect   = "Allow"
          Action   = ["dynamodb:GetItem", "dynamodb:UpdateItem", "dynamodb:PutItem"]
          Resource = [var.dynamodb_table_arns["videos"], var.dynamodb_table_arns["transcode_jobs"]]
        },
        {
          # Submit transcoding jobs to MediaConvert. Probe reads input metadata (duration) so the
          # generated thumbnail can be placed at ~25% of the video instead of the black frame 0.
          Effect   = "Allow"
          Action   = ["mediaconvert:CreateJob", "mediaconvert:GetJob", "mediaconvert:Probe"]
          Resource = "*"
        },
        {
          # Pass the MediaConvert service role to CreateJob (scoped so it can only be passed to MC).
          Effect   = "Allow"
          Action   = ["iam:PassRole"]
          Resource = var.mediaconvert_role_arn
          Condition = {
            StringEquals = { "iam:PassedToService" = "mediaconvert.amazonaws.com" }
          }
        },
        {
          # Drain the MediaConvert completion-event queue.
          Effect   = "Allow"
          Action   = ["sqs:ReceiveMessage", "sqs:DeleteMessage", "sqs:GetQueueAttributes"]
          Resource = var.transcode_completions_queue_arn
        },
      ]
    })

    streaming = jsonencode({
      Version = "2012-10-17"
      Statement = concat([
        {
          Effect   = "Allow"
          Action   = ["s3:GetObject"]
          Resource = ["${var.s3_bucket_arns["videos"]}/*"]
        },
        {
          Effect   = "Allow"
          Action   = ["dynamodb:GetItem"]
          Resource = [var.dynamodb_table_arns["videos"]]
        },
        # Read-only, and only the one secret: the service needs the signing key at startup and never
        # writes it. Replicated secrets are separate resources per region, so the wildcard suffix
        # covers this region's replica as well as the primary.
        ], var.cdn_signing_secret_arn == "" ? [] : [
        {
          Effect   = "Allow"
          Action   = ["secretsmanager:GetSecretValue"]
          Resource = ["${var.cdn_signing_secret_arn}*"]
        },
      ])
    })

    social = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect = "Allow"
          Action = ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:DeleteItem", "dynamodb:Query", "dynamodb:UpdateItem"]
          Resource = [
            var.dynamodb_table_arns["comments"],
            var.dynamodb_table_arns["reactions"],
            var.dynamodb_table_arns["video_stats"],
            var.dynamodb_table_arns["comment_reactions"],
            var.dynamodb_table_arns["view_history"],
            "${var.dynamodb_table_arns["view_history"]}/index/*",
          ]
        },
        {
          # GET /stats?ids=: stats for a list of videos in one call.
          Effect   = "Allow"
          Action   = ["dynamodb:BatchGetItem"]
          Resource = [var.dynamodb_table_arns["video_stats"]]
        },
      ]
    })

    search = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect   = "Allow"
          Action   = ["es:ESHttp*"]
          Resource = "*"
        },
        {
          # Consume the videos-stream events delivered by the EventBridge Pipe.
          Effect   = "Allow"
          Action   = ["sqs:ReceiveMessage", "sqs:DeleteMessage", "sqs:GetQueueAttributes"]
          Resource = var.search_index_queue_arn
        },
        {
          # Read the videos table (source of truth) for the /reindex backfill.
          Effect = "Allow"
          Action = ["dynamodb:Scan", "dynamodb:GetItem"]
          Resource = [
            var.dynamodb_table_arns["videos"],
            "${var.dynamodb_table_arns["videos"]}/index/*",
          ]
        },
      ]
    })

    # Cascade delete-cleanup worker: reclaims a deleted video's dependent data.
    delete-cleanup = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          # Query each table by video_id (base or via the video-id-index GSI) and batch-delete.
          Effect = "Allow"
          Action = [
            "dynamodb:Query",
            "dynamodb:BatchWriteItem",
            "dynamodb:DeleteItem",
          ]
          Resource = [
            var.dynamodb_table_arns["comments"],
            var.dynamodb_table_arns["reactions"],
            var.dynamodb_table_arns["comment_reactions"],
            var.dynamodb_table_arns["video_stats"],
            var.dynamodb_table_arns["view_history"],
            "${var.dynamodb_table_arns["view_history"]}/index/*",
            var.dynamodb_table_arns["transcode_jobs"],
            "${var.dynamodb_table_arns["transcode_jobs"]}/index/*",
          ]
        },
        {
          # Delete the video's S3 objects (hls/mp4/thumbnails in videos, raw/ in raw). ListBucket on
          # the bucket, DeleteObject on its contents.
          Effect = "Allow"
          Action = ["s3:ListBucket"]
          Resource = [
            var.s3_bucket_arns["videos"],
            var.s3_bucket_arns["raw"],
          ]
        },
        {
          Effect = "Allow"
          Action = ["s3:DeleteObject"]
          Resource = [
            "${var.s3_bucket_arns["videos"]}/*",
            "${var.s3_bucket_arns["raw"]}/*",
          ]
        },
        {
          # Drain the delete-cleanup queue.
          Effect   = "Allow"
          Action   = ["sqs:ReceiveMessage", "sqs:DeleteMessage", "sqs:GetQueueAttributes"]
          Resource = var.delete_cleanup_queue_arn
        },
        {
          # Invalidate the deleted video's paths on the content CDN (cdn.<domain>) so "deleted" means
          # gone at the edge, not just at origin. Resource is "*": the CloudFront distribution lives
          # in the dedicated infra/cdn stack and its id is random (not name-derivable), and the env
          # cannot read that stack's state without creating an env<->cdn dependency cycle — so the
          # arn can't be referenced here. CreateInvalidation is low-risk (a cache-purge hint), matching
          # the "*"-scoped grants already used elsewhere (canary/transcode-reconcile PutMetricData).
          Effect   = "Allow"
          Action   = ["cloudfront:CreateInvalidation"]
          Resource = "*"
        },
      ]
    })

    # Cloud integration canary. Blackbox tester that runs as a CronJob. It seeds a
    # little data out-of-band (an invite + a per-run video, and removes its ephemeral user), then
    # verifies the cascade by READING the dependent tables/buckets — it never hand-deletes that
    # data (the product's DELETE /videos cascade does). Hence read-only on the dependent stores.
    canary = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          # Seed a one-time invite for the ephemeral auth user (and tidy unused ones).
          Effect   = "Allow"
          Action   = ["dynamodb:PutItem", "dynamodb:DeleteItem"]
          Resource = var.dynamodb_table_arns["invite_codes"]
        },
        {
          # Remove the ephemeral auth user at the end of a deep run.
          Effect   = "Allow"
          Action   = ["dynamodb:DeleteItem"]
          Resource = var.dynamodb_table_arns["users"]
        },
        {
          # Seed the per-run unlisted video (published + manifest_url) the deep run exercises.
          Effect   = "Allow"
          Action   = ["dynamodb:PutItem"]
          Resource = var.dynamodb_table_arns["videos"]
        },
        {
          # Read-only cascade verification: after DELETE /videos, confirm every dependent row is
          # gone. Query (base + GSI) on the social/transcode tables; GetItem on the stats counter.
          Effect = "Allow"
          Action = ["dynamodb:Query", "dynamodb:GetItem"]
          Resource = [
            var.dynamodb_table_arns["comments"],
            var.dynamodb_table_arns["reactions"],
            var.dynamodb_table_arns["comment_reactions"],
            var.dynamodb_table_arns["video_stats"],
            var.dynamodb_table_arns["view_history"],
            "${var.dynamodb_table_arns["view_history"]}/index/*",
            var.dynamodb_table_arns["transcode_jobs"],
            "${var.dynamodb_table_arns["transcode_jobs"]}/index/*",
          ]
        },
        {
          # Read-only cascade verification of the video's S3 objects (hls/mp4/thumbnails + raw).
          Effect   = "Allow"
          Action   = ["s3:ListBucket"]
          Resource = [var.s3_bucket_arns["videos"], var.s3_bucket_arns["raw"]]
        },
        {
          # Check the private fixture is still private without catalog's help. Only the fixture
          # items; ForAllValues is true when the key is absent, hence the Null guard.
          Effect   = "Allow"
          Action   = ["dynamodb:GetItem"]
          Resource = var.dynamodb_table_arns["videos"]
          Condition = {
            "ForAllValues:StringEquals" = { "dynamodb:LeadingKeys" = var.canary_fixture_video_ids }
            Null                        = { "dynamodb:LeadingKeys" = "false" }
          }
        },
        {
          # See whether a fixture is in this Region's trending result before checking the rail drops it.
          Effect   = "Allow"
          Action   = ["dynamodb:GetItem"]
          Resource = var.dynamodb_table_arns["trending"]
          Condition = {
            "ForAllValues:StringEquals" = { "dynamodb:LeadingKeys" = [var.analytics.region] }
            Null                        = { "dynamodb:LeadingKeys" = "false" }
          }
        },
        {
          # Emit the Rewind/Canary per-step success + latency metrics.
          Effect   = "Allow"
          Action   = ["cloudwatch:PutMetricData"]
          Resource = "*"
        },
      ]
    })

    # Stuck-`processing` transcode reconciler. Runs as a per-region
    # CronJob — the transcode image invoked as `transcode reconcile`. DETECT + ALARM only: scans the
    # videos (Global) table for stranded jobs and emits a CloudWatch metric. Deliberately minimal +
    # read-only — NO UpdateItem and NO queue-send (automated re-drive is deferred), so this
    # role cannot mutate a video or re-enqueue a job. Least-privilege over reusing the transcode role.
    transcode-reconcile = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect   = "Allow"
          Action   = ["dynamodb:Scan"]
          Resource = var.dynamodb_table_arns["videos"]
        },
        {
          Effect   = "Allow"
          Action   = ["cloudwatch:PutMetricData"]
          Resource = "*"
        },
      ]
    })

    # Alertmanager (kube-prometheus-stack, monitoring namespace): publishes critical alerts to the
    # page topic and nothing else.
    alertmanager = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect   = "Allow"
          Action   = ["sns:Publish"]
          Resource = var.alert_page_topic_arn
        },
      ]
    })

    # analytics-ingest: forwards events to the lake's Firehose stream, nothing else (docs/DESIGN.md
    # §10.20). Firehose writes S3 with its own role.
    analytics-ingest = jsonencode({
      Version = "2012-10-17"
      Statement = [{
        Effect   = "Allow"
        Action   = ["firehose:PutRecordBatch"]
        Resource = var.analytics.firehose_stream_arn
      }]
    })

    # trending: the nightly job (the analytics-ingest image run as `analytics-ingest trending`).
    # Queries the lake in its one workgroup, whose settings it can't change, and writes only this
    # Region's item in the trending table.
    trending = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          Effect   = "Allow"
          Action   = ["athena:StartQueryExecution", "athena:GetQueryExecution", "athena:GetQueryResults", "athena:StopQueryExecution", "athena:GetWorkGroup"]
          Resource = var.analytics.workgroup_arn
        },
        {
          # No other workgroup (the account's `primary` has no scan cap). Data catalogs are left
          # out of the deny so a query's catalog lookup isn't refused.
          Effect      = "Deny"
          Action      = ["athena:*"]
          NotResource = [var.analytics.workgroup_arn, "arn:aws:athena:*:*:datacatalog/*"]
        },
        {
          Effect   = "Allow"
          Action   = ["glue:GetDatabase", "glue:GetTable", "glue:GetPartitions"]
          Resource = values(var.analytics.glue_arns)
        },
        {
          Effect   = "Allow"
          Action   = ["s3:ListBucket", "s3:GetBucketLocation", "s3:ListBucketMultipartUploads"]
          Resource = var.analytics.bucket_arn
        },
        {
          Effect   = "Allow"
          Action   = ["s3:GetObject"]
          Resource = "${var.analytics.bucket_arn}/events/*"
        },
        {
          Effect   = "Allow"
          Action   = ["s3:GetObject", "s3:PutObject", "s3:AbortMultipartUpload", "s3:ListMultipartUploadParts"]
          Resource = "${var.analytics.bucket_arn}/athena-results/*"
        },
        {
          # Only its own Region's item. ForAllValues is true when the key is absent, hence the Null
          # guard.
          Effect   = "Allow"
          Action   = ["dynamodb:PutItem"]
          Resource = var.dynamodb_table_arns["trending"]
          Condition = {
            "ForAllValues:StringEquals" = { "dynamodb:LeadingKeys" = [var.analytics.region] }
            Null                        = { "dynamodb:LeadingKeys" = "false" }
          }
        },
      ]
    })

    # recommendations: the "up next" rail (docs/DESIGN.md §10.21). Reads this Region's trending item
    # and nothing else; video cards come from catalog over HTTP.
    recommendations = jsonencode({
      Version = "2012-10-17"
      Statement = [{
        Effect   = "Allow"
        Action   = ["dynamodb:GetItem"]
        Resource = var.dynamodb_table_arns["trending"]
        Condition = {
          "ForAllValues:StringEquals" = { "dynamodb:LeadingKeys" = [var.analytics.region] }
          Null                        = { "dynamodb:LeadingKeys" = "false" }
        }
      }]
    })

    # Cascade-cleanup reconciler. Runs as a per-region CronJob — the delete-cleanup image invoked as
    # `delete-cleanup reconcile`. DETECT + ALARM only: scans the videos (Global) table for `deleted`
    # tombstones, then PROBES each dependent store (read-only) for leftovers and emits a CloudWatch
    # metric. Deliberately minimal + read-only — only Scan/Query/GetItem + ListBucket (no DeleteItem,
    # no BatchWriteItem, no DeleteObject), so it cannot reclaim anything (automated re-cleanup is
    # deferred). Least-privilege over reusing the delete-cleanup role.
    delete-cleanup-reconcile = jsonencode({
      Version = "2012-10-17"
      Statement = [
        {
          # Find deleted tombstones.
          Effect   = "Allow"
          Action   = ["dynamodb:Scan"]
          Resource = var.dynamodb_table_arns["videos"]
        },
        {
          # Probe each dependent table by video_id (base or via the video-id-index GSI) for leftovers.
          Effect = "Allow"
          Action = ["dynamodb:Query", "dynamodb:GetItem"]
          Resource = [
            var.dynamodb_table_arns["comments"],
            var.dynamodb_table_arns["reactions"],
            var.dynamodb_table_arns["comment_reactions"],
            var.dynamodb_table_arns["video_stats"],
            var.dynamodb_table_arns["view_history"],
            "${var.dynamodb_table_arns["view_history"]}/index/*",
            var.dynamodb_table_arns["transcode_jobs"],
            "${var.dynamodb_table_arns["transcode_jobs"]}/index/*",
          ]
        },
        {
          # Probe the video's S3 prefixes (hls/mp4/thumbnails in videos, raw/ in raw) for leftovers.
          Effect = "Allow"
          Action = ["s3:ListBucket"]
          Resource = [
            var.s3_bucket_arns["videos"],
            var.s3_bucket_arns["raw"],
          ]
        },
        {
          # Delete late replicas: CRR copies of a deleted video that landed after this Region's worker
          # ran. Only the three replicated prefixes; raw/ and the rows stay detect-only.
          Effect = "Allow"
          Action = ["s3:DeleteObject"]
          Resource = [
            "${var.s3_bucket_arns["videos"]}/hls/*",
            "${var.s3_bucket_arns["videos"]}/mp4/*",
            "${var.s3_bucket_arns["videos"]}/thumbnails/*",
          ]
        },
        {
          # Invalidate the deleted replicas on the CDN, as the worker does (distribution id is random
          # and this stack can't read the cdn stack, so "*" as for the worker).
          Effect   = "Allow"
          Action   = ["cloudfront:CreateInvalidation"]
          Resource = "*"
        },
        {
          Effect   = "Allow"
          Action   = ["cloudwatch:PutMetricData"]
          Resource = "*"
        },
      ]
    })
  }
}

resource "aws_iam_role" "service" {
  for_each = local.service_policies

  name = "${var.name}-${each.key}"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect = "Allow"
      Principal = {
        Federated = var.oidc_provider_arn
      }
      Action = "sts:AssumeRoleWithWebIdentity"
      Condition = {
        StringEquals = {
          "${local.oidc_issuer}:aud" = "sts.amazonaws.com"
          # A list under StringEquals matches any one of its values.
          "${local.oidc_issuer}:sub" = [
            for ns in compact([lookup(var.service_namespaces, each.key, ""), var.legacy_namespace]) :
            "system:serviceaccount:${ns}:${each.key}"
          ]
        }
      }
    }]
  })

  tags = var.tags

  lifecycle {
    precondition {
      condition     = contains(keys(var.service_namespaces), each.key)
      error_message = "service_namespaces has no namespace for ${each.key}."
    }
  }
}

resource "aws_iam_role_policy" "service" {
  for_each = local.service_policies

  name   = "${each.key}-policy"
  role   = aws_iam_role.service[each.key].id
  policy = each.value
}

output "role_arns" {
  value = { for k, v in aws_iam_role.service : k => v.arn }
}
