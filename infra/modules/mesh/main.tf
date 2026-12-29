# Istio service mesh in sidecar mode (docs/DESIGN.md §10.18): mutual TLS between every meshed pod,
# authorization by workload identity, and retries, timeouts and outlier detection in the proxies
# instead of the app code.
#
# One versioned control plane (revision) at a time, selected through the `prod-stable` revision tag
# that namespaces and pods name in their `istio.io/rev` label. An upgrade installs the next revision
# beside this one, restarts a few workloads onto it, then moves the tag (helm/mesh-tag) and removes
# the old revision. A patch upgrade within a minor is done in place instead: bump istio_version and
# keep `revision`, because this module holds one revision, so renaming it would delete istiod before
# the new one exists and the fail-closed injection webhook would block every new pod. Sources:
# istio.io "Install with Helm", "Canary upgrades with Helm", "Install the Istio CNI node agent", and
# the 1.32 chart values.

terraform {
  required_providers {
    helm = {
      source = "hashicorp/helm"
    }
    kubernetes = {
      source = "hashicorp/kubernetes"
    }
  }
}

variable "istio_version" {
  description = "Istio chart and image version"
  type        = string
  default     = "1.32.2"
}

variable "revision" {
  description = "Control plane revision installed by this module: the minor's first version with dashes, kept across patch upgrades (see the header)"
  type        = string
  default     = "1-32-1"
}

variable "tag" {
  description = "Revision tag namespaces and pods select with `istio.io/rev`"
  type        = string
  default     = "prod-stable"
}

variable "mtls_mode" {
  description = "Mesh-wide PeerAuthentication mode: PERMISSIVE while workloads join, STRICT after"
  type        = string
  default     = "STRICT"

  validation {
    condition     = contains(["PERMISSIVE", "STRICT"], var.mtls_mode)
    error_message = "mtls_mode must be PERMISSIVE or STRICT."
  }
}

variable "meshed_namespaces" {
  description = "Namespaces whose pods all get a sidecar and that deny every request no policy allows"
  type        = list(string)
}

variable "authorization_dry_run" {
  description = "Log, but don't enforce, each namespace's deny-by-default policy"
  type        = bool
  default     = false
}

locals {
  namespace = "istio-system"
  charts    = "oci://ghcr.io/istio/release/charts"
  # Source of the local charts this module installs.
  local_charts = "${path.module}/../../../helm"
}

resource "kubernetes_namespace" "istio_system" {
  metadata {
    name = local.namespace
  }
}

# CRDs and the cluster-wide validating webhook. defaultRevision points the webhook at this
# revision's istiod; with the chart default ("default") it would name a Service that doesn't exist.
resource "helm_release" "base" {
  name       = "istio-base"
  repository = local.charts
  chart      = "base"
  version    = var.istio_version
  namespace  = kubernetes_namespace.istio_system.metadata[0].name

  values = [yamlencode({
    defaultRevision = var.revision
  })]
}

# The CNI node agent sets up each pod's traffic redirection, so app pods don't need the NET_ADMIN
# init container. Chart defaults (/opt/cni/bin, /etc/cni/net.d, chained after the VPC CNI) match
# EKS Auto Mode nodes.
resource "helm_release" "cni" {
  name       = "istio-cni"
  repository = local.charts
  chart      = "cni"
  version    = var.istio_version
  namespace  = kubernetes_namespace.istio_system.metadata[0].name

  values = [yamlencode({
    resources = {
      requests = { cpu = "50m", memory = "64Mi" }
      limits   = { memory = "256Mi" }
    }
  })]

  depends_on = [helm_release.base]
  wait       = true
}

resource "helm_release" "istiod" {
  name       = "istiod-${var.revision}"
  repository = local.charts
  chart      = "istiod"
  version    = var.istio_version
  namespace  = kubernetes_namespace.istio_system.metadata[0].name

  values = [yamlencode({
    revision = var.revision
    # Two replicas in different zones. No autoscaler: the cluster has no metrics-server, and with
    # one replica the chart's PodDisruptionBudget would block every node replacement.
    autoscaleEnabled = false
    replicaCount     = 2
    resources = {
      requests = { cpu = "250m", memory = "512Mi" }
      limits   = { memory = "1Gi" }
    }
    nodeSelector = { "kubernetes.io/arch" = "arm64" }
    topologySpreadConstraints = [{
      maxSkew           = 1
      topologyKey       = "topology.kubernetes.io/zone"
      whenUnsatisfiable = "DoNotSchedule"
      labelSelector     = { matchLabels = { app = "istiod", "istio.io/rev" = var.revision } }
    }]
    cni = { enabled = true }
    # New nodes carry this taint (NodePool startupTaints) until istio-cni is ready on them, so no pod
    # starts there before its traffic can be redirected. istiod removes it.
    taint = { enabled = true, namespace = local.namespace }
    env = {
      # Kubernetes sidecar containers: the proxy starts before, and stops after, the app, so Jobs
      # finish on their own and init containers already have the network.
      ENABLE_NATIVE_SIDECARS = "true"
    }
    global = {
      proxy = {
        resources = {
          requests = { cpu = "50m", memory = "96Mi" }
          limits   = { memory = "512Mi" }
        }
      }
    }
    meshConfig = {
      # Pods may reach anything outside the mesh (AWS APIs, OpenSearch, the CDN). Istio documents
      # REGISTRY_ONLY as a way to find missing ServiceEntries, not a security control.
      outboundTrafficPolicy = { mode = "ALLOW_ANY" }
      defaultConfig = {
        # Envoy stats Istio leaves out by default: retries, outlier ejections, connection-pool
        # overflow and authorization (including dry-run) decisions. Read only at proxy start.
        proxyStatsMatcher = {
          inclusionRegexps = [
            ".*upstream_rq_retry.*",
            ".*outlier_detection.*",
            ".*upstream_rq_pending_overflow.*",
            ".*upstream_cx_overflow.*",
            ".*rbac.*",
          ]
        }
      }
    }
  })]

  depends_on = [helm_release.base, helm_release.cni]
  wait       = true
  timeout    = 600
}

# The revision tag namespaces select. Its own release so an upgrade can point it at the next
# revision without two istiod releases claiming the same webhook.
resource "helm_release" "tag" {
  name      = "istio-tag-${var.tag}"
  chart     = "${local.local_charts}/mesh-tag"
  namespace = kubernetes_namespace.istio_system.metadata[0].name

  values = [yamlencode({
    tag      = var.tag
    revision = var.revision
  })]

  depends_on = [helm_release.istiod]
}

# Mesh-wide mutual TLS, deny-by-default per meshed namespace, and error-only access logs.
resource "helm_release" "policy" {
  name      = "mesh-policy"
  chart     = "${local.local_charts}/mesh-policy"
  namespace = kubernetes_namespace.istio_system.metadata[0].name

  values = [yamlencode({
    mtlsMode   = var.mtls_mode
    namespaces = var.meshed_namespaces
    dryRun     = var.authorization_dry_run
  })]

  depends_on = [helm_release.istiod]
}

output "tag" {
  description = "Revision tag for `istio.io/rev` labels. Anything labelled with it waits for the tag's webhook."
  value       = var.tag
  depends_on  = [helm_release.tag]
}

output "namespace" {
  value = kubernetes_namespace.istio_system.metadata[0].name
}
