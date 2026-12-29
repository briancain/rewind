# --- Cluster IAM Role ---

resource "aws_iam_role" "cluster" {
  name = "${var.iam_name}-cluster"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "eks.amazonaws.com" }
      Action    = ["sts:AssumeRole", "sts:TagSession"]
    }]
  })

  tags = var.tags
}

resource "aws_iam_role_policy_attachment" "cluster_policy" {
  role       = aws_iam_role.cluster.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSClusterPolicy"
}

resource "aws_iam_role_policy_attachment" "compute_policy" {
  role       = aws_iam_role.cluster.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSComputePolicy"
}

resource "aws_iam_role_policy_attachment" "block_storage_policy" {
  role       = aws_iam_role.cluster.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSBlockStoragePolicy"
}

resource "aws_iam_role_policy_attachment" "lb_policy" {
  role       = aws_iam_role.cluster.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSLoadBalancingPolicy"
}

resource "aws_iam_role_policy_attachment" "networking_policy" {
  role       = aws_iam_role.cluster.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSNetworkingPolicy"
}

# --- Node IAM Role ---

resource "aws_iam_role" "node" {
  name = "${var.iam_name}-node"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "ec2.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })

  tags = var.tags
}

resource "aws_iam_role_policy_attachment" "node_worker" {
  role       = aws_iam_role.node.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEKSWorkerNodeMinimalPolicy"
}

resource "aws_iam_role_policy_attachment" "node_ecr" {
  role       = aws_iam_role.node.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonEC2ContainerRegistryPullOnly"
}

resource "aws_iam_role_policy_attachment" "node_cloudwatch" {
  role       = aws_iam_role.node.name
  policy_arn = "arn:aws:iam::aws:policy/CloudWatchAgentServerPolicy"
}

# --- CloudWatch Observability Add-on ---

resource "aws_eks_addon" "cloudwatch_observability" {
  cluster_name = aws_eks_cluster.this.name
  addon_name   = "amazon-cloudwatch-observability"

  # Pinned so a Kubernetes upgrade never meets an add-on version EKS no longer supports for it
  # (1.37 needs v6.6.0 or later). PRESERVE keeps any setting changed on the cluster.
  addon_version               = var.cloudwatch_addon_version
  resolve_conflicts_on_update = "PRESERVE"

  # v8 adds an OTLP receiver on host ports 4317/4318 of every node and can scrape every
  # ServiceMonitor. Nothing here sends OTLP to the node (Application Signals uses the agent's own
  # 4315/4316 Service), and scraping would hit the mesh's STRICT mTLS metrics ports and copy the
  # in-cluster Prometheus series into CloudWatch at a cost, so both stay off.
  configuration_values = jsonencode({
    otlp                  = { enabled = false }
    otelPrometheusMonitor = { enabled = false }
  })
}

# --- EKS Cluster (Auto Mode) ---

resource "aws_eks_cluster" "this" {
  name     = var.name
  role_arn = aws_iam_role.cluster.arn
  version  = var.kubernetes_version

  bootstrap_self_managed_addons = false

  # Set explicitly rather than left to the API default. STANDARD would auto-upgrade the cluster at the
  # end of standard support, possibly to a version the pinned Istio doesn't support; EXTENDED keeps
  # the version through extended support (at extra cost after standard support ends), so we upgrade
  # on our own schedule before then.
  upgrade_policy {
    support_type = "EXTENDED"
  }

  vpc_config {
    subnet_ids              = var.subnet_ids
    endpoint_private_access = true
    endpoint_public_access  = true
  }

  access_config {
    authentication_mode = "API"
  }

  compute_config {
    enabled       = true
    node_pools    = ["general-purpose"]
    node_role_arn = aws_iam_role.node.arn
  }

  kubernetes_network_config {
    elastic_load_balancing {
      enabled = true
    }
  }

  storage_config {
    block_storage {
      enabled = true
    }
  }

  tags = var.tags

  depends_on = [
    aws_iam_role_policy_attachment.cluster_policy,
    aws_iam_role_policy_attachment.compute_policy,
    aws_iam_role_policy_attachment.block_storage_policy,
    aws_iam_role_policy_attachment.lb_policy,
    aws_iam_role_policy_attachment.networking_policy,
  ]
}

# --- OIDC Provider (for IRSA) ---

data "tls_certificate" "cluster" {
  url = aws_eks_cluster.this.identity[0].oidc[0].issuer
}

resource "aws_iam_openid_connect_provider" "cluster" {
  client_id_list  = ["sts.amazonaws.com"]
  thumbprint_list = [data.tls_certificate.cluster.certificates[0].sha1_fingerprint]
  url             = aws_eks_cluster.this.identity[0].oidc[0].issuer

  tags = var.tags
}

# --- Cluster Admin Access Entry ---

resource "aws_eks_access_entry" "admin" {
  cluster_name  = aws_eks_cluster.this.name
  principal_arn = var.admin_role_arn
}

resource "aws_eks_access_policy_association" "admin" {
  cluster_name  = aws_eks_cluster.this.name
  principal_arn = var.admin_role_arn
  policy_arn    = "arn:aws:eks::aws:cluster-access-policy/AmazonEKSClusterAdminPolicy"

  access_scope {
    type = "cluster"
  }

  depends_on = [aws_eks_access_entry.admin]
}

# Read-only access for day-to-day inspection, so reads don't need the admin role.
# AmazonEKSViewPolicy leaves out Secrets on purpose; AmazonEKSAdminViewPolicy would
# expose them. The Kubernetes group lets the env root bind a narrow read-only
# ClusterRole for what the view policy can't read (RBAC objects, nodes).
resource "aws_eks_access_entry" "readonly" {
  count = var.readonly_role_arn == "" ? 0 : 1

  cluster_name      = aws_eks_cluster.this.name
  principal_arn     = var.readonly_role_arn
  kubernetes_groups = [var.readonly_kubernetes_group]
}

resource "aws_eks_access_policy_association" "readonly" {
  count = var.readonly_role_arn == "" ? 0 : 1

  cluster_name  = aws_eks_cluster.this.name
  principal_arn = var.readonly_role_arn
  policy_arn    = "arn:aws:eks::aws:cluster-access-policy/AmazonEKSViewPolicy"

  access_scope {
    type = "cluster"
  }

  depends_on = [aws_eks_access_entry.readonly]
}
