terraform {
  # 1.11+: write-only arguments keep the cache passwords out of state (modules/cache).
  required_version = ">= 1.11"

  backend "s3" {
    bucket         = "rewind-terraform-state"
    key            = "dev/us-east-2/terraform.tfstate"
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
    kubernetes = {
      source  = "hashicorp/kubernetes"
      version = "~> 2.0"
    }
    helm = {
      source  = "hashicorp/helm"
      version = "~> 3.0"
    }
  }
}

provider "aws" {
  region  = var.region
  profile = var.aws_profile

  default_tags {
    tags = {
      Project     = "rewind"
      ManagedBy   = "terraform"
      Environment = var.environment
      Region      = var.region
    }
  }
}

locals {
  name = "rewind-${var.environment}"
  # Region-qualified prefix for IAM roles (account-global namespace) so two regions don't collide.
  regional_name = "rewind-${var.environment}-${var.region}"
  azs           = ["${var.region}a", "${var.region}b", "${var.region}c"]
  domain        = data.terraform_remote_state.global.outputs.domain
  cdn_domain    = "cdn.${local.domain}"

  # Active/active CRR topology: each region's replication peer, derived (not an operator input) so
  # the peer identity can never be forgotten or mistyped — adding a region means extending this map.
  peer_region_map = {
    "us-west-2" = "us-east-2"
    "us-east-2" = "us-west-2"
  }
  # Effective CRR peer passed to the modules (which gate on a non-empty peer): the derived peer when
  # replication is enabled, else "" to disable CRR. var.enable_replication defaults to true, so a
  # bare apply always preserves replication; it's set false only for the one-time cold bootstrap of
  # a region before its peer's buckets exist, then restored via a reviewed commit.
  peer_region = var.enable_replication ? local.peer_region_map[var.region] : ""

  # The Kubernetes namespace each workload runs in, one per owning team, the way a company with
  # several teams would split one cluster. Every workload with an IRSA role must be listed (the irsa
  # module checks). deploy.sh and the operational scripts read this from the `service_namespaces`
  # output, so this map is the one place a workload's namespace is set. Keep it the same in every
  # region.
  service_namespaces = {
    identity                 = "accounts"
    video-catalog            = "discovery"
    recommendations          = "discovery"
    search                   = "discovery"
    social                   = "engagement"
    upload                   = "media"
    transcode                = "media"
    streaming                = "media"
    delete-cleanup           = "media"
    transcode-reconcile      = "media"
    delete-cleanup-reconcile = "media"
    frontend                 = "web"
    canary                   = "monitoring"
    kube-prometheus-stack    = "monitoring"
    alertmanager             = "monitoring"
    valkey                   = "cache"
    analytics-ingest         = "data"
    trending                 = "data"
  }

  # The canary's private and unlisted test videos in this Region (docs/DESIGN.md §10.21). Fixed ids,
  # different per Region because the canary user is: the deep run writes them, and every run checks
  # catalog and the rail never hand them out. Never deleted.
  canary_fixtures = {
    private  = "a5b5132b-ab82-4cff-a0b0-79588b6b2cc8"
    unlisted = "bb952c3e-48db-4d69-acfb-ae0de9866cdd"
  }

  # Namespaces whose pods all run an Istio sidecar (docs/DESIGN.md §10.18). monitoring stays out:
  # the Prometheus Operator's admission webhook is called by the API server, which can't do mutual
  # TLS, and node-exporter uses the host network. The canary and Prometheus pods join one by one.
  meshed_namespaces = ["accounts", "discovery", "engagement", "media", "web", "cache", "data"]

  # Pod Security labels per namespace. data runs at the restricted level (docs/DESIGN.md §10.20):
  # warn and audit always, enforce once its pods are shown to pass (data_enforce_pod_security).
  namespace_pod_security = {
    # discovery reports restricted-level violations without refusing pods: catalog and search
    # don't pass yet, recommendations does.
    discovery = {
      "pod-security.kubernetes.io/warn"  = "restricted"
      "pod-security.kubernetes.io/audit" = "restricted"
    }
    data = merge(
      {
        "pod-security.kubernetes.io/warn"  = "restricted"
        "pod-security.kubernetes.io/audit" = "restricted"
      },
      var.data_enforce_pod_security ? { "pod-security.kubernetes.io/enforce" = "restricted" } : {},
    )
  }

  # The 12 DynamoDB tables are Global Tables owned by the region-neutral infra/data stack. Their ARNs
  # are region-qualified, so this region's pods must be granted access to THIS region's replica ARNs
  # (arn:aws:dynamodb:us-east-2:...), NOT the home stack's us-west-2 ARNs. The table NAMES are
  # region-free (a Global Table shares one name), so we derive the local replica ARNs by convention.
  table_names = [
    "users", "sessions", "videos", "comments", "reactions", "video_stats",
    "comment_reactions", "view_history", "invite_codes", "verification_tokens", "transcode_jobs",
    "trending",
  ]
  dynamodb_table_arns = {
    for t in local.table_names :
    t => "arn:aws:dynamodb:${var.region}:${data.aws_caller_identity.current.account_id}:table/${local.name}-${t}"
  }
}

module "vpc" {
  source = "../../../modules/vpc"

  name   = local.name
  region = var.region
  azs    = local.azs
  # Distinct CIDR from us-west-2 (10.0.0.0/16) — no peering in this design, but distinct ranges are
  # free future-proofing.
  cidr = "10.1.0.0/16"

  public_subnets  = ["10.1.1.0/24", "10.1.2.0/24", "10.1.3.0/24"]
  private_subnets = ["10.1.10.0/24", "10.1.11.0/24", "10.1.12.0/24"]
}

module "eks" {
  source = "../../../modules/eks"

  name           = local.name
  iam_name       = local.regional_name
  subnet_ids     = module.vpc.private_subnet_ids
  admin_role_arn = var.admin_role_arn

  readonly_role_arn = var.readonly_role_arn
}

module "ecr" {
  source = "../../../modules/ecr"

  name_prefix = local.name
  services = [
    "identity",
    "video-catalog",
    "upload",
    "transcode",
    "streaming",
    "social",
    "search",
    "delete-cleanup",
    "canary",
    "frontend",
    "analytics-ingest",
    "recommendations",
  ]
}

data "aws_caller_identity" "current" {}

data "terraform_remote_state" "global" {
  backend = "s3"
  config = {
    bucket  = "rewind-terraform-state"
    key     = "global/terraform.tfstate"
    region  = "us-west-2"
    profile = var.aws_profile
  }
}

# This region's LOCAL replica of the videos Global Table. The home infra/data stack's `replica`
# blocks create it; the home table resource does NOT expose per-replica stream ARNs, so we look the
# replica up here (in this region's provider) to feed its stream to the regional Pipes. This lookup
# REQUIRES the replica to already exist — apply infra/data with replica_regions including this region
# FIRST. It also avoids a remote-state dependency on the home
# env and is the natural ordering guard.
data "aws_dynamodb_table" "videos" {
  name = "${local.name}-videos"
}

module "regional_data" {
  source = "../../../modules/regional-data"

  name               = local.name
  iam_name           = local.regional_name
  region             = var.region
  vpc_id             = module.vpc.vpc_id
  private_subnet_ids = module.vpc.private_subnet_ids
  search_role_arn    = "arn:aws:iam::${data.aws_caller_identity.current.account_id}:role/${local.regional_name}-search"
  videos_stream_arn  = data.aws_dynamodb_table.videos.stream_arn

  # Bidirectional S3 CRR back to the home region. Empty by default (set at expansion).
  peer_region = local.peer_region
}

# --- ALB ACM certificate (regional) ---
# ACM certs are regional and an ALB can only use a cert in its own region, so this region needs its
# own wildcard cert (the global stack's cert is us-west-2-only). Same domain + wildcard, DNS-validated
# against the shared hosted zone. allow_overwrite on the validation records because they share the
# same names as the us-west-2 global cert's validation records for this domain (ACM reuses the CNAME
# per domain across certs in an account) — overwriting an identical record is idempotent.
resource "aws_acm_certificate" "alb" {
  domain_name               = local.domain
  subject_alternative_names = ["*.${local.domain}"]
  validation_method         = "DNS"

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_route53_record" "cert_validation" {
  for_each = {
    for dvo in aws_acm_certificate.alb.domain_validation_options : dvo.domain_name => {
      name   = dvo.resource_record_name
      record = dvo.resource_record_value
      type   = dvo.resource_record_type
    }
  }

  zone_id         = data.terraform_remote_state.global.outputs.hosted_zone_id
  name            = each.value.name
  type            = each.value.type
  records         = [each.value.record]
  ttl             = 60
  allow_overwrite = true
}

resource "aws_acm_certificate_validation" "alb" {
  certificate_arn         = aws_acm_certificate.alb.arn
  validation_record_fqdns = [for r in aws_route53_record.cert_validation : r.fqdn]
}

# --- DNS Records (created after ALB exists from Ingress) ---

data "aws_lb" "ingress" {
  count = var.create_ingress ? 1 : 0

  tags = {
    "eks:eks-cluster-name" = local.name
  }

  depends_on = [kubernetes_manifest.ingress]
}

# Resolved only when the caller names one; otherwise the Ingress load balancer above is used.
data "aws_lb" "public" {
  count = var.public_alb_name == "" ? 0 : 1

  name = var.public_alb_name
}

locals {
  # `one()` rather than `[0]`: it yields null for an absent lookup, where indexing an empty list is an
  # error even in the branch the condition does not take.
  public_alb = var.public_alb_name == "" ? one(data.aws_lb.ingress) : one(data.aws_lb.public)

  public_alb_dns_name   = local.public_alb.dns_name
  public_alb_zone_id    = local.public_alb.zone_id
  public_alb_arn        = local.public_alb.arn
  public_alb_arn_suffix = local.public_alb.arn_suffix
}

# Region-pinned hostname (NOT latency-routed) → this region's ALB, probed by the Route 53 health check.
resource "aws_route53_record" "region_pinned" {
  zone_id = data.terraform_remote_state.global.outputs.hosted_zone_id
  name    = "${var.region}.${local.domain}"
  type    = "A"

  alias {
    name                   = local.public_alb_dns_name
    zone_id                = local.public_alb_zone_id
    evaluate_target_health = true
  }
}

# Health check for THIS region's stack (HTTPS GET /api/health on the region-pinned frontend host).
# A regional outage fails this check, removing this region from the latency records so Route 53
# directs users to the surviving region.
resource "aws_route53_health_check" "regional" {
  type              = "HTTPS"
  fqdn              = "${var.region}.${local.domain}"
  port              = 443
  resource_path     = "/api/health"
  failure_threshold = 3
  request_interval  = 30

  tags = { Name = "${local.regional_name}-health" }
}

# Latency-routed apex + wildcard → this region's ALB. `set_identifier` per region makes these purely
# additive to the us-west-2 records already in the shared zone, and the health check enables
# automatic fail-away.
resource "aws_route53_record" "alb" {
  zone_id        = data.terraform_remote_state.global.outputs.hosted_zone_id
  name           = local.domain
  type           = "A"
  set_identifier = var.region

  latency_routing_policy {
    region = var.region
  }

  health_check_id = aws_route53_health_check.regional.id

  alias {
    name                   = local.public_alb_dns_name
    zone_id                = local.public_alb_zone_id
    evaluate_target_health = true
  }
}

resource "aws_route53_record" "alb_wildcard" {
  count = var.publish_wildcard_dns_record ? 1 : 0

  zone_id        = data.terraform_remote_state.global.outputs.hosted_zone_id
  name           = "*.${local.domain}"
  type           = "A"
  set_identifier = var.region

  latency_routing_policy {
    region = var.region
  }

  health_check_id = aws_route53_health_check.regional.id

  alias {
    name                   = local.public_alb_dns_name
    zone_id                = local.public_alb_zone_id
    evaluate_target_health = true
  }
}

# --- WAF on the regional ALB (rate limiting + AWS managed protections) ---
module "waf" {
  source = "../../../modules/waf"

  name           = local.name
  alb_arn        = var.public_alb_name == "" ? local.public_alb_arn : ""
  default_action = var.waf_default_action
}

# Looked up by name so each region resolves its own replica of the secret; a replicated secret is a
# separate resource per region with its own ARN.
data "aws_secretsmanager_secret" "cdn_signing" {
  count = var.cdn_signing_secret_name == "" ? 0 : 1

  name = var.cdn_signing_secret_name
}

# The analytics lake (docs/DESIGN.md §10.20): Firehose to S3 as Parquet, a Glue table with
# partition projection, and an Athena workgroup with a scan cap.
module "analytics" {
  source = "../../../modules/analytics"

  name             = local.name
  iam_name         = local.regional_name
  region           = var.region
  page_topic_arn   = module.observability.page_topic_arn
  ticket_topic_arn = module.observability.sns_topic_arn
}

module "irsa" {
  source = "../../../modules/irsa"

  name              = local.regional_name
  oidc_provider_arn = module.eks.oidc_provider_arn
  oidc_provider_url = module.eks.oidc_provider_url
  # Region-local replica ARNs (see local.dynamodb_table_arns) so pods are granted access to THIS
  # region's table replicas, not the home region's.
  dynamodb_table_arns    = local.dynamodb_table_arns
  s3_bucket_arns         = module.regional_data.s3_bucket_arns
  sqs_queue_arn          = module.regional_data.sqs_queue_arn
  search_index_queue_arn = module.regional_data.search_index_queue_arn

  cdn_signing_secret_arn = try(one(data.aws_secretsmanager_secret.cdn_signing).arn, "")

  mediaconvert_role_arn           = module.regional_data.mediaconvert_role_arn
  transcode_completions_queue_arn = module.regional_data.transcode_completions_queue_arn
  delete_cleanup_queue_arn        = module.regional_data.delete_cleanup_queue_arn

  service_namespaces   = local.service_namespaces
  alert_page_topic_arn = module.observability.page_topic_arn

  canary_fixture_video_ids = values(local.canary_fixtures)

  analytics = {
    firehose_stream_arn = module.analytics.stream_arn
    bucket_arn          = module.analytics.bucket_arn
    workgroup_arn       = module.analytics.workgroup_arn
    glue_arns           = module.analytics.glue_arns
    region              = var.region
  }
}

module "observability" {
  source = "../../../modules/observability"

  name                       = local.name
  region                     = var.region
  alb_arn_suffix             = local.public_alb_arn_suffix
  alert_email                = var.alert_email
  web_acl_name               = module.waf.web_acl_name
  sqs_queue_name             = "${local.name}-transcode-jobs"
  search_index_queue_name    = "${local.name}-search-index-events.fifo"
  search_index_dlq_name      = "${local.name}-search-index-events-dlq.fifo"
  videos_to_search_pipe_name = "${local.name}-videos-to-search"
  delete_cleanup_dlq_name    = "${local.name}-delete-cleanup-dlq.fifo"
  opensearch_domain_name     = "${local.name}-search"
  log_group_prefix           = "/aws/containerinsights/${local.name}/application"
  monitoring_namespace       = local.service_namespaces["kube-prometheus-stack"]

  transcode_completions_eventbridge_dlq_name = "${local.name}-transcode-completions-eventbridge-dlq"

  # S3 CRR replication alarms — created only when replication is enabled (mirrors regional-data).
  crr_peer_region = local.peer_region

  # Canary freshness ("is it running?") alarms, one per scheduled tier: a suspended tier emits
  # nothing and its freshness alarm would fire forever. Interval seconds = the cadence.
  canary_freshness = { shallow = 3600, deep = 86400 }
}

provider "kubernetes" {
  host                   = module.eks.cluster_endpoint
  cluster_ca_certificate = base64decode(module.eks.cluster_ca_certificate)

  exec {
    api_version = "client.authentication.k8s.io/v1beta1"
    command     = "aws"
    args        = ["eks", "get-token", "--cluster-name", module.eks.cluster_name, "--region", var.region, "--profile", var.aws_profile]
  }
}

provider "helm" {
  kubernetes = {
    host                   = module.eks.cluster_endpoint
    cluster_ca_certificate = base64decode(module.eks.cluster_ca_certificate)

    exec = {
      api_version = "client.authentication.k8s.io/v1beta1"
      command     = "aws"
      args        = ["eks", "get-token", "--cluster-name", module.eks.cluster_name, "--region", var.region, "--profile", var.aws_profile]
    }
  }
}

resource "kubernetes_namespace" "team" {
  for_each = toset(values(local.service_namespaces))

  metadata {
    name   = each.key
    labels = lookup(local.namespace_pod_security, each.key, null)
  }

  # The mesh label is set by kubernetes_labels.meshed_namespace, once the mesh exists.
  lifecycle {
    ignore_changes = [metadata[0].labels["istio.io/rev"]]
  }
}

# Prometheus, Alertmanager and Grafana for this cluster (docs/DESIGN.md §10.16).
module "monitoring" {
  source = "../../../modules/monitoring"

  cluster_name          = local.name
  region                = var.region
  namespace             = kubernetes_namespace.team[local.service_namespaces["kube-prometheus-stack"]].metadata[0].name
  alertmanager_role_arn = module.irsa.role_arns["alertmanager"]
  page_topic_arn        = module.observability.page_topic_arn
  mesh_tag              = module.mesh.tag
}

# Valkey for the apps that cache (docs/DESIGN.md §10.17). Each app gets its own user, limited to
# its own key prefix.
module "cache" {
  source = "../../../modules/cache"

  name          = local.name
  namespace     = kubernetes_namespace.team[local.service_namespaces["valkey"]].metadata[0].name
  storage_class = module.monitoring.storage_class
  clients = {
    identity = {
      namespace  = kubernetes_namespace.team[local.service_namespaces["identity"]].metadata[0].name
      key_prefix = "session:"
    }
    video-catalog = {
      namespace  = kubernetes_namespace.team[local.service_namespaces["video-catalog"]].metadata[0].name
      key_prefix = "feed:"
    }
  }
  mesh = {
    mtls_mode             = var.mesh_mtls_mode
    authorization_dry_run = var.mesh_authorization_dry_run
    metrics_callers       = ["${local.service_namespaces["kube-prometheus-stack"]}/kps-prometheus"]
  }

  # The cache's Istio policies need the mesh's CRDs.
  depends_on = [module.mesh]
}

# Istio in sidecar mode (docs/DESIGN.md §10.18).
module "mesh" {
  source = "../../../modules/mesh"

  meshed_namespaces     = [for ns in local.meshed_namespaces : kubernetes_namespace.team[ns].metadata[0].name]
  mtls_mode             = var.mesh_mtls_mode
  authorization_dry_run = var.mesh_authorization_dry_run
}

# RabbitMQ for events between Rewind's own services (docs/DESIGN.md §10.19). Its two namespaces
# have their own mesh settings, so they can join PERMISSIVE and in dry-run while the rest of the
# mesh stays enforced. Each client is a broker user limited to the routing keys it publishes and
# the queues it reads; the same map admits its service account on the AMQP port.
module "messaging" {
  source = "../../../modules/messaging"

  name                  = local.name
  mesh_tag              = module.mesh.tag
  mtls_mode             = var.messaging_mtls_mode
  authorization_dry_run = var.messaging_authorization_dry_run
  enforce_pod_security  = var.messaging_enforce_pod_security
  storage_class         = module.monitoring.storage_class
  metrics_callers       = ["${local.service_namespaces["kube-prometheus-stack"]}/kps-prometheus"]

  clients = {
    transcode = {
      namespace       = kubernetes_namespace.team[local.service_namespaces["transcode"]].metadata[0].name
      service_account = "transcode"
      publish         = "^video\\.published$"
      read            = "^$"
    }
    video-catalog = {
      namespace       = kubernetes_namespace.team[local.service_namespaces["video-catalog"]].metadata[0].name
      service_account = "video-catalog"
      publish         = "^video\\.(published|deleted)$"
      read            = "^video-catalog\\.feed-invalidation$"
    }
    social = {
      namespace       = kubernetes_namespace.team[local.service_namespaces["social"]].metadata[0].name
      service_account = "social"
      publish         = "^(video\\.viewed|comment\\.created)$"
      read            = "^$"
    }
    # Publishes its own ping and reads the event log, to check the broker end to end.
    canary = {
      namespace       = kubernetes_namespace.team[local.service_namespaces["canary"]].metadata[0].name
      service_account = "canary"
      publish         = "^canary\\.ping$"
      read            = "^rewind\\.events\\.log$"
    }
    # Run by hand only (scripts/rabbitmq-drill.sh): node loss and poison-message drills.
    drill = {
      namespace              = kubernetes_namespace.team[local.service_namespaces["canary"]].metadata[0].name
      service_account        = "rabbitmq-drill"
      publish                = "^drill\\..+$"
      read                   = "^(drill\\..+|video-catalog\\.feed-invalidation\\.dlq)$"
      create_service_account = true
    }
    # Reads its own queue and forwards to the analytics lake; publishes nothing.
    analytics-ingest = {
      namespace       = kubernetes_namespace.team[local.service_namespaces["analytics-ingest"]].metadata[0].name
      service_account = "analytics-ingest"
      publish         = "^$"
      read            = "^analytics-ingest\\.events$"
    }
  }

  depends_on = [module.mesh, module.monitoring]
}

# A pod gets its sidecar when it is created, from the revision tag its namespace names. Labelled
# only once the tag's webhook exists, so no pod is created there without one.
resource "kubernetes_labels" "meshed_namespace" {
  for_each = toset(local.meshed_namespaces)

  api_version = "v1"
  kind        = "Namespace"
  metadata {
    name = kubernetes_namespace.team[each.key].metadata[0].name
  }
  labels = {
    "istio.io/rev" = module.mesh.tag
  }
}

# Identity verifies the service account tokens other services present when they ask it about a
# session (TokenReview). system:auth-delegator allows exactly that and nothing else.
resource "kubernetes_cluster_role_binding_v1" "identity_token_review" {
  metadata {
    name = "identity-token-review"
  }
  role_ref {
    api_group = "rbac.authorization.k8s.io"
    kind      = "ClusterRole"
    name      = "system:auth-delegator"
  }
  subject {
    kind      = "ServiceAccount"
    name      = "identity"
    namespace = local.service_namespaces["identity"]
  }
}

# Lets the read-only role inspect what AmazonEKSViewPolicy leaves out: RBAC objects, and
# the cluster-scoped nodes and Auto Mode node claims needed to watch an upgrade replace
# nodes. Read only; Secrets stay out of reach.
resource "kubernetes_cluster_role_v1" "cluster_reader" {
  count = var.readonly_role_arn == "" ? 0 : 1

  metadata {
    name = "cluster-reader"
  }

  rule {
    api_groups = ["rbac.authorization.k8s.io"]
    resources  = ["roles", "rolebindings", "clusterroles", "clusterrolebindings"]
    verbs      = ["get", "list"]
  }

  rule {
    api_groups = [""]
    resources  = ["nodes"]
    verbs      = ["get", "list"]
  }

  rule {
    api_groups = ["karpenter.sh"]
    resources  = ["nodeclaims", "nodepools"]
    verbs      = ["get", "list"]
  }

  rule {
    api_groups = ["eks.amazonaws.com"]
    resources  = ["nodeclasses"]
    verbs      = ["get", "list"]
  }
}

resource "kubernetes_cluster_role_binding_v1" "cluster_reader" {
  count = var.readonly_role_arn == "" ? 0 : 1

  metadata {
    name = "cluster-reader"
  }

  role_ref {
    api_group = "rbac.authorization.k8s.io"
    kind      = "ClusterRole"
    name      = kubernetes_cluster_role_v1.cluster_reader[0].metadata[0].name
  }

  subject {
    kind      = "Group"
    name      = module.eks.readonly_kubernetes_group
    api_group = "rbac.authorization.k8s.io"
  }
}

resource "kubernetes_manifest" "ingress_class_params" {
  manifest = {
    apiVersion = "eks.amazonaws.com/v1"
    kind       = "IngressClassParams"
    metadata = {
      name = "alb"
    }
    spec = {
      scheme = "internet-facing"
      # This region's own regional ACM cert (NOT the us-west-2 global cert).
      certificateARNs = [aws_acm_certificate_validation.alb.certificate_arn]
    }
  }
}

resource "kubernetes_manifest" "ingress_class" {
  manifest = {
    apiVersion = "networking.k8s.io/v1"
    kind       = "IngressClass"
    metadata = {
      name = "alb"
      annotations = {
        "ingressclass.kubernetes.io/is-default-class" = "true"
      }
    }
    spec = {
      controller = "eks.amazonaws.com/alb"
      parameters = {
        apiGroup = "eks.amazonaws.com"
        kind     = "IngressClassParams"
        name     = "alb"
      }
    }
  }
}

resource "kubernetes_manifest" "ingress" {
  count = var.create_ingress ? 1 : 0

  manifest = {
    apiVersion = "networking.k8s.io/v1"
    kind       = "Ingress"
    metadata = {
      name      = "rewind"
      namespace = "rewind"
      annotations = {
        # All services (8 backends + frontend) serve /health -> 200. Without this the ALB target
        # groups default to checking "/" (matcher 200), which the Rust backends answer with 404, so
        # every backend target sits permanently "unhealthy" and only works via ALB fail-open.
        "alb.ingress.kubernetes.io/healthcheck-path" = "/health"
      }
    }
    spec = {
      ingressClassName = "alb"
      rules = [
        {
          host = "identity.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "identity"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "catalog.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "video-catalog"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "upload.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "upload"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "streaming.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "streaming"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "social.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "social"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "search.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "search"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = "transcode.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "transcode"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          host = local.domain
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "frontend"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
        {
          # Region-pinned host → frontend, so the Route 53 health check can probe /api/health on a
          # stable per-region address (see aws_route53_health_check.regional).
          host = "${var.region}.${local.domain}"
          http = {
            paths = [{
              path     = "/*"
              pathType = "ImplementationSpecific"
              backend = {
                service = {
                  name = "frontend"
                  port = { number = 3000 }
                }
              }
            }]
          }
        },
      ]
    }
  }
}

resource "kubernetes_manifest" "nodepool_arm64" {
  manifest = {
    apiVersion = "karpenter.sh/v1"
    kind       = "NodePool"
    metadata = {
      name = "arm64"
    }
    spec = {
      template = {
        spec = {
          # A new node stays tainted until istio-cni runs on it (istiod removes the taint), so no
          # pod starts before its traffic can be redirected into its sidecar.
          startupTaints = [
            {
              key    = "cni.istio.io/not-ready"
              effect = "NoSchedule"
            },
          ]
          nodeClassRef = {
            group = "eks.amazonaws.com"
            kind  = "NodeClass"
            name  = "default"
          }
          requirements = [
            {
              key      = "kubernetes.io/arch"
              operator = "In"
              values   = ["arm64"]
            },
            {
              key      = "karpenter.sh/capacity-type"
              operator = "In"
              values   = ["on-demand"]
            },
            {
              key      = "eks.amazonaws.com/instance-category"
              operator = "In"
              values   = ["c", "m", "r"]
            },
            {
              key      = "eks.amazonaws.com/instance-generation"
              operator = "Gt"
              values   = ["4"]
            },
          ]
        }
      }
      disruption = {
        consolidationPolicy = "WhenEmptyOrUnderutilized"
        # Less aggressive than 30s to cut consolidation churn, and cap voluntary disruption to ONE
        # node at a time (drift + consolidation) so a node rotation can't drain multiple nodes' pods
        # at once. With per-service PodDisruptionBudgets this keeps node rotations graceful.
        consolidateAfter = "5m"
        budgets = [
          { nodes = "1" }
        ]
      }
      # Headroom for a temporary replacement node during a graceful rotation. limits is a cap, not a
      # request — Karpenter still launches only what's needed, so raising it adds no steady-state cost.
      # Nodes are mostly 2-vCPU c6g.large, which fill on memory first: 32 vCPU allows 16 of them,
      # room for RabbitMQ's three 1.5 GiB nodes plus a rolling deploy's surge pods.
      limits = {
        cpu = "32"
      }
    }
  }

  # istiod removes the startup taint once istio-cni is ready on a node; both must exist before any
  # node carries it.
  depends_on = [module.mesh]
}
