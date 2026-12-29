variable "name" {
  description = "Cluster name (region-free; EKS cluster names live in a regional namespace)"
  type        = string
}

variable "iam_name" {
  description = "Region-qualified prefix for the cluster/node IAM roles (account-global namespace)"
  type        = string
}

variable "kubernetes_version" {
  description = "Kubernetes version"
  type        = string
  default     = "1.37"
}

variable "cloudwatch_addon_version" {
  description = "amazon-cloudwatch-observability add-on version. Check it supports kubernetes_version before an upgrade."
  type        = string
  default     = "v8.0.1-eksbuild.1"
}

variable "subnet_ids" {
  description = "Subnet IDs for the EKS cluster (private subnets)"
  type        = list(string)
}

variable "tags" {
  description = "Additional tags"
  type        = map(string)
  default     = {}
}

variable "admin_role_arn" {
  description = "IAM role ARN to grant cluster admin access"
  type        = string
}

variable "readonly_role_arn" {
  description = "IAM role ARN to grant read-only cluster access (no Secrets). Empty to omit."
  type        = string
  default     = ""
}

variable "readonly_kubernetes_group" {
  description = "Kubernetes group the read-only role joins, for reads the view policy leaves out"
  type        = string
  default     = "cluster-readers"
}
