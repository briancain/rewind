# analytics: the per-Region analytics lake (docs/DESIGN.md §10.20). analytics-ingest sends one
# allowlisted record per event to a Firehose stream, which converts it to Parquet with the Glue
# table's schema and writes it to the lake bucket under events/dt=YYYY-MM-DD/ (Firehose arrival
# time, UTC). Athena reads the table through partition projection, so no partitions are ever
# registered; queries run in one workgroup whose settings clients can't override.

variable "name" {
  description = "Region-free name prefix for regional resources, e.g. rewind-dev"
  type        = string
}

variable "iam_name" {
  description = "Region-qualified prefix for IAM roles (account-global namespace), e.g. rewind-dev-us-west-2"
  type        = string
}

variable "region" {
  description = "AWS region"
  type        = string
}

variable "page_topic_arn" {
  description = "SNS topic for alarms that page (the lake stopped receiving or delivering)"
  type        = string
}

variable "ticket_topic_arn" {
  description = "SNS topic for alarms that open a ticket (conversion failures, throttling)"
  type        = string
}

variable "tags" {
  description = "Additional tags"
  type        = map(string)
  default     = {}
}

data "aws_caller_identity" "current" {}
data "aws_partition" "current" {}

locals {
  account_id = data.aws_caller_identity.current.account_id
  schema     = jsondecode(file("${path.module}/schema.json"))
  # Glue and Athena names avoid hyphens; the catalog is regional, so the name is the same in every
  # Region.
  database  = "${replace(var.name, "-", "_")}_analytics"
  table     = "events"
  stream    = "${var.name}-events"
  workgroup = "${var.name}-analytics"

  glue_catalog_arn  = "arn:${data.aws_partition.current.partition}:glue:${var.region}:${local.account_id}:catalog"
  glue_database_arn = "arn:${data.aws_partition.current.partition}:glue:${var.region}:${local.account_id}:database/${local.database}"
  glue_table_arn    = "arn:${data.aws_partition.current.partition}:glue:${var.region}:${local.account_id}:table/${local.database}/${local.table}"
}

# --- Lake bucket ---

resource "aws_s3_bucket" "lake" {
  bucket = "${var.name}-lake-${var.region}"
  tags   = var.tags
}

resource "aws_s3_bucket_public_access_block" "lake" {
  bucket = aws_s3_bucket.lake.id

  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_ownership_controls" "lake" {
  bucket = aws_s3_bucket.lake.id
  rule {
    object_ownership = "BucketOwnerEnforced"
  }
}

# SSE-S3, set explicitly. A customer managed key would add a key policy as a second gate, at the
# cost of KMS permissions for Firehose, Athena and every reader; the lake holds ids only.
resource "aws_s3_bucket_server_side_encryption_configuration" "lake" {
  bucket = aws_s3_bucket.lake.id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

resource "aws_s3_bucket_policy" "lake" {
  bucket = aws_s3_bucket.lake.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Sid       = "DenyInsecureTransport"
      Effect    = "Deny"
      Principal = "*"
      Action    = "s3:*"
      Resource  = [aws_s3_bucket.lake.arn, "${aws_s3_bucket.lake.arn}/*"]
      Condition = { Bool = { "aws:SecureTransport" = "false" } }
    }]
  })

  depends_on = [aws_s3_bucket_public_access_block.lake]
}

# events/ holds the table's data (trending reads 30 days for deletes, 7 for views); errors/ holds
# records Firehose couldn't convert, raw, so it is kept briefly; athena-results/ is read within
# minutes of a query. No storage-class transitions: small objects pay a 128 KB minimum in the
# infrequent-access classes.
resource "aws_s3_bucket_lifecycle_configuration" "lake" {
  bucket = aws_s3_bucket.lake.id

  rule {
    id     = "events-30-days"
    status = "Enabled"
    filter {
      prefix = "events/"
    }
    expiration {
      days = 30
    }
  }

  rule {
    id     = "errors-7-days"
    status = "Enabled"
    filter {
      prefix = "errors/"
    }
    expiration {
      days = 7
    }
  }

  rule {
    id     = "athena-results-1-day"
    status = "Enabled"
    filter {
      prefix = "athena-results/"
    }
    expiration {
      days = 1
    }
  }

  rule {
    id     = "abort-incomplete-multipart-uploads"
    status = "Enabled"
    filter {}
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }
}

# --- Glue table ---

resource "aws_glue_catalog_database" "analytics" {
  name        = local.database
  description = "Rewind analytics lake (ids only, no user data)"
}

resource "aws_glue_catalog_table" "events" {
  name          = local.table
  database_name = aws_glue_catalog_database.analytics.name
  table_type    = "EXTERNAL_TABLE"

  # Partition projection: Athena works out dt values from these settings instead of the catalog,
  # so nothing registers partitions. The range covers the 30-day expiry with a few days to spare;
  # a dt outside it, or mistyped, returns no rows rather than an error.
  parameters = {
    EXTERNAL                      = "TRUE"
    "parquet.compression"         = "SNAPPY"
    "projection.enabled"          = "true"
    "projection.dt.type"          = "date"
    "projection.dt.format"        = "yyyy-MM-dd"
    "projection.dt.range"         = "NOW-35DAYS,NOW"
    "projection.dt.interval"      = "1"
    "projection.dt.interval.unit" = "DAYS"
    "storage.location.template"   = "s3://${aws_s3_bucket.lake.bucket}/events/dt=$${dt}/"
  }

  partition_keys {
    name = "dt"
    type = "string"
  }

  storage_descriptor {
    location      = "s3://${aws_s3_bucket.lake.bucket}/events/"
    input_format  = "org.apache.hadoop.hive.ql.io.parquet.MapredParquetInputFormat"
    output_format = "org.apache.hadoop.hive.ql.io.parquet.MapredParquetOutputFormat"

    ser_de_info {
      serialization_library = "org.apache.hadoop.hive.ql.io.parquet.serde.ParquetHiveSerDe"
      parameters = {
        "serialization.format" = "1"
      }
    }

    dynamic "columns" {
      for_each = local.schema.columns
      content {
        name = columns.value.name
        type = columns.value.type
      }
    }
  }
}

# --- Firehose ---

resource "aws_cloudwatch_log_group" "firehose" {
  name              = "/aws/kinesisfirehose/${local.stream}"
  retention_in_days = 14
  tags              = var.tags
}

resource "aws_cloudwatch_log_stream" "firehose_s3" {
  name           = "DestinationDelivery"
  log_group_name = aws_cloudwatch_log_group.firehose.name
}

resource "aws_iam_role" "firehose" {
  name = "${var.iam_name}-firehose-lake"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "firehose.amazonaws.com" }
      Action    = "sts:AssumeRole"
      Condition = { StringEquals = { "sts:ExternalId" = local.account_id } }
    }]
  })

  tags = var.tags
}

resource "aws_iam_role_policy" "firehose" {
  name = "firehose-lake"
  role = aws_iam_role.firehose.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect   = "Allow"
        Action   = ["s3:GetBucketLocation", "s3:ListBucket", "s3:ListBucketMultipartUploads"]
        Resource = aws_s3_bucket.lake.arn
      },
      {
        # errors/ too: if writing a failed record there fails, Firehose retries it forever and
        # delivery stops.
        Effect   = "Allow"
        Action   = ["s3:PutObject", "s3:GetObject", "s3:AbortMultipartUpload"]
        Resource = ["${aws_s3_bucket.lake.arn}/events/*", "${aws_s3_bucket.lake.arn}/errors/*"]
      },
      {
        Effect   = "Allow"
        Action   = ["glue:GetTable", "glue:GetTableVersion", "glue:GetTableVersions"]
        Resource = [local.glue_catalog_arn, local.glue_database_arn, local.glue_table_arn]
      },
      {
        Effect   = "Allow"
        Action   = ["logs:PutLogEvents"]
        Resource = "${aws_cloudwatch_log_group.firehose.arn}:log-stream:${aws_cloudwatch_log_stream.firehose_s3.name}"
      },
    ]
  })
}

resource "aws_kinesis_firehose_delivery_stream" "events" {
  name        = local.stream
  destination = "extended_s3"

  # Encryption at rest inside the stream with an AWS-owned key: producers need no KMS permissions.
  server_side_encryption {
    enabled  = true
    key_type = "AWS_OWNED_CMK"
  }

  extended_s3_configuration {
    role_arn   = aws_iam_role.firehose.arn
    bucket_arn = aws_s3_bucket.lake.arn

    # With format conversion the buffer can't be under 64 MiB, so at Rewind's volume the interval
    # decides: 300 s keeps "in S3 within about 15 minutes" with room to spare.
    buffering_size     = 128
    buffering_interval = 300

    prefix              = "events/dt=!{timestamp:yyyy-MM-dd}/"
    error_output_prefix = "errors/!{firehose:error-output-type}/dt=!{timestamp:yyyy-MM-dd}/"
    custom_time_zone    = "UTC"

    cloudwatch_logging_options {
      enabled         = true
      log_group_name  = aws_cloudwatch_log_group.firehose.name
      log_stream_name = aws_cloudwatch_log_stream.firehose_s3.name
    }

    data_format_conversion_configuration {
      enabled = true

      input_format_configuration {
        deserializer {
          open_x_json_ser_de {}
        }
      }

      output_format_configuration {
        serializer {
          parquet_ser_de {}
        }
      }

      schema_configuration {
        role_arn      = aws_iam_role.firehose.arn
        database_name = aws_glue_catalog_database.analytics.name
        table_name    = aws_glue_catalog_table.events.name
        region        = var.region
      }
    }
  }

  tags = var.tags

  depends_on = [aws_iam_role_policy.firehose]
}

# --- Athena ---

resource "aws_athena_workgroup" "analytics" {
  name = local.workgroup

  configuration {
    enforce_workgroup_configuration    = true
    publish_cloudwatch_metrics_enabled = true
    bytes_scanned_cutoff_per_query     = 1073741824

    # Pinned: the cutoff isn't enforced on other engines.
    engine_version {
      selected_engine_version = "Athena engine version 3"
    }

    result_configuration {
      output_location       = "s3://${aws_s3_bucket.lake.bucket}/athena-results/"
      expected_bucket_owner = local.account_id
      encryption_configuration {
        encryption_option = "SSE_S3"
      }
    }
  }

  tags = var.tags
}

# --- Alarms ---

# The shallow canary publishes a ping every hour and analytics-ingest forwards it, so every hour
# has at least one record. Two hours without a delivery means the lake stopped. Missing data is
# breaching because silence is the failure; this alarm fires once at creation, before the first
# records arrive.
resource "aws_cloudwatch_metric_alarm" "no_deliveries" {
  alarm_name          = "${var.name}-lake-no-deliveries"
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 2
  metric_name         = "DeliveryToS3.Records"
  namespace           = "AWS/Firehose"
  period              = 3600
  statistic           = "Sum"
  threshold           = 1
  alarm_description   = "No records delivered to the analytics lake for 2 hours (the hourly canary ping should always arrive)"
  alarm_actions       = [var.page_topic_arn]
  treat_missing_data  = "breaching"

  dimensions = {
    DeliveryStreamName = aws_kinesis_firehose_delivery_stream.events.name
  }

  tags = var.tags
}

resource "aws_cloudwatch_metric_alarm" "data_freshness" {
  alarm_name          = "${var.name}-lake-data-freshness"
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 3
  datapoints_to_alarm = 2
  metric_name         = "DeliveryToS3.DataFreshness"
  namespace           = "AWS/Firehose"
  period              = 300
  statistic           = "Maximum"
  threshold           = 900
  alarm_description   = "The oldest record in the lake's Firehose stream is over 15 minutes old (delivery to S3 is failing or stuck)"
  alarm_actions       = [var.page_topic_arn]
  treat_missing_data  = "notBreaching"

  dimensions = {
    DeliveryStreamName = aws_kinesis_firehose_delivery_stream.events.name
  }

  tags = var.tags
}

resource "aws_cloudwatch_metric_alarm" "failed_conversion" {
  alarm_name          = "${var.name}-lake-failed-conversion"
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 1
  metric_name         = "FailedConversion.Records"
  namespace           = "AWS/Firehose"
  period              = 300
  statistic           = "Sum"
  threshold           = 0
  alarm_description   = "Records failed Parquet conversion and went to errors/ (a record no longer matches the Glue schema)"
  alarm_actions       = [var.ticket_topic_arn]
  treat_missing_data  = "notBreaching"

  dimensions = {
    DeliveryStreamName = aws_kinesis_firehose_delivery_stream.events.name
  }

  tags = var.tags
}

resource "aws_cloudwatch_metric_alarm" "throttled" {
  alarm_name          = "${var.name}-lake-throttled"
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 1
  metric_name         = "ThrottledRecords"
  namespace           = "AWS/Firehose"
  period              = 300
  statistic           = "Sum"
  threshold           = 0
  alarm_description   = "Firehose throttled records from analytics-ingest (the stream's quota is too low)"
  alarm_actions       = [var.ticket_topic_arn]
  treat_missing_data  = "notBreaching"

  dimensions = {
    DeliveryStreamName = aws_kinesis_firehose_delivery_stream.events.name
  }

  tags = var.tags
}

output "bucket_arn" {
  value = aws_s3_bucket.lake.arn
}

output "bucket_name" {
  value = aws_s3_bucket.lake.bucket
}

output "stream_name" {
  value = aws_kinesis_firehose_delivery_stream.events.name
}

output "stream_arn" {
  value = aws_kinesis_firehose_delivery_stream.events.arn
}

output "workgroup_name" {
  value = aws_athena_workgroup.analytics.name
}

output "workgroup_arn" {
  value = aws_athena_workgroup.analytics.arn
}

output "database_name" {
  value = aws_glue_catalog_database.analytics.name
}

output "table_name" {
  value = aws_glue_catalog_table.events.name
}

output "glue_arns" {
  value = {
    catalog  = local.glue_catalog_arn
    database = local.glue_database_arn
    table    = local.glue_table_arn
  }
}
