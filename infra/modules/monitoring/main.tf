# In-cluster metrics: kube-prometheus-stack (Prometheus Operator, two Prometheus replicas, two
# Alertmanager replicas, Grafana, kube-state-metrics, node-exporter) plus the storage class its
# volumes use and the Rewind service dashboard. One instance per region, scraping only its own
# cluster. See docs/DESIGN.md §10.16.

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

variable "cluster_name" {
  description = "EKS cluster name; also the `cluster` label on every series and alert"
  type        = string
}

variable "region" {
  description = "AWS region of the cluster (SNS SigV4 region for Alertmanager)"
  type        = string
}

variable "namespace" {
  description = "Namespace the stack runs in (must already exist)"
  type        = string
}

variable "chart_version" {
  description = "kube-prometheus-stack chart version. A major bump needs the CRD steps in the chart's UPGRADE.md first."
  type        = string
  default     = "94.5.0"
}

variable "alertmanager_role_arn" {
  description = "IRSA role Alertmanager assumes to publish to SNS"
  type        = string
}

variable "alertmanager_service_account" {
  description = "Alertmanager's service account name; must match the subject the IRSA role trusts"
  type        = string
  default     = "alertmanager"
}

variable "page_topic_arn" {
  description = "SNS topic critical alerts are sent to"
  type        = string
}

variable "mesh_tag" {
  description = "Istio revision tag Prometheus joins the mesh through, to get the certificates for mutual TLS scrapes and to scrape the mesh itself (docs/DESIGN.md §10.18). Empty: no mesh."
  type        = string
  default     = ""
}

# Auto Mode ships the EBS CSI driver but creates no StorageClass. WaitForFirstConsumer so each
# volume is created in the zone its pod was scheduled to (Prometheus replicas are spread by zone).
resource "kubernetes_storage_class_v1" "gp3_encrypted" {
  metadata {
    name = "gp3-encrypted"
  }

  storage_provisioner    = "ebs.csi.eks.amazonaws.com"
  volume_binding_mode    = "WaitForFirstConsumer"
  reclaim_policy         = "Delete"
  allow_volume_expansion = true

  parameters = {
    type      = "gp3"
    encrypted = "true"
  }
}

resource "kubernetes_config_map_v1" "rewind_dashboard" {
  metadata {
    name      = "rewind-services-dashboard"
    namespace = var.namespace
    labels = {
      # The Grafana sidecar loads every ConfigMap with this label in the stack's namespace.
      grafana_dashboard = "1"
    }
  }

  data = {
    "rewind-services.json" = file("${path.module}/dashboards/rewind-services.json")
  }
}

# Istio's own dashboards (mesh, service, workload, control plane), from the Istio release's
# manifests/addons/dashboards. They pick the Prometheus data source through a variable.
resource "kubernetes_config_map_v1" "istio_dashboards" {
  for_each = var.mesh_tag == "" ? toset([]) : fileset("${path.module}/dashboards/istio", "*.json")

  metadata {
    name      = "istio-${replace(trimsuffix(trimsuffix(each.key, ".json"), ".gen"), "istio-", "")}"
    namespace = var.namespace
    labels = {
      grafana_dashboard = "1"
    }
  }

  data = {
    (each.key) = file("${path.module}/dashboards/istio/${each.key}")
  }
}

# RabbitMQ's own dashboards (overview, quorum queues, Erlang distribution), from the
# rabbitmq-server v4.4.1 tag (deps/rabbitmq_prometheus/docker/grafana/dashboards). They pick the
# Prometheus data source through a variable.
resource "kubernetes_config_map_v1" "rabbitmq_dashboards" {
  for_each = fileset("${path.module}/dashboards/rabbitmq", "*.json")

  metadata {
    name      = "rabbitmq-${lower(trimsuffix(each.key, ".json"))}"
    namespace = var.namespace
    labels = {
      grafana_dashboard = "1"
    }
  }

  data = {
    (each.key) = file("${path.module}/dashboards/rabbitmq/${each.key}")
  }
}

resource "helm_release" "kube_prometheus_stack" {
  name       = "kube-prometheus-stack"
  repository = "oci://ghcr.io/prometheus-community/charts"
  chart      = "kube-prometheus-stack"
  version    = var.chart_version
  namespace  = var.namespace

  values = [templatefile("${path.module}/values.yaml.tftpl", {
    cluster_name                 = var.cluster_name
    region                       = var.region
    page_topic_arn               = var.page_topic_arn
    alertmanager_role_arn        = var.alertmanager_role_arn
    alertmanager_service_account = var.alertmanager_service_account
    storage_class                = kubernetes_storage_class_v1.gp3_encrypted.metadata[0].name
    mesh_tag                     = var.mesh_tag
  })]

  # First install creates the CRDs and waits for two zone-spread Prometheus volumes, which can mean
  # Auto Mode launching a node first.
  timeout = 900
  wait    = true
}

output "storage_class" {
  description = "Encrypted gp3 StorageClass for other stateful workloads in this cluster"
  value       = kubernetes_storage_class_v1.gp3_encrypted.metadata[0].name
}

output "release_name" {
  value = helm_release.kube_prometheus_stack.name
}
