variable "aws_profile" {
  description = "AWS CLI profile name"
  type        = string
  default     = "rewind"
}

variable "region" {
  description = "AWS region"
  type        = string
  default     = "us-east-2"
}

variable "environment" {
  description = "Environment name"
  type        = string
  default     = "dev"
}

variable "admin_role_arn" {
  description = "IAM role ARN for EKS cluster admin access. Set in terraform.tfvars (account-specific)."
  type        = string
}

variable "readonly_role_arn" {
  description = "IAM role ARN for read-only EKS cluster access (no Secrets). Set in terraform.tfvars; empty to omit."
  type        = string
  default     = ""
}

variable "alert_email" {
  description = "Email address that receives CloudWatch alarm notifications (SNS). Set in terraform.tfvars."
  type        = string
}

# Web ACL default action for this region's ALB. `allow` is normal serving. `block` makes the edge
# deny-by-default, which withdraws the environment from anonymous public access without recreating
# the ALB (its scheme is immutable, so switching internal/internet-facing forces a replacement and
# orphans the DNS alias, WAF association, and the CloudWatch LoadBalancer dimension the alarms use).
# Defaults to `allow` so a routine apply never withdraws a live environment; set in terraform.tfvars
# when an environment should be closed off, and remove that override to reopen it.
variable "waf_default_action" {
  description = "WAF web ACL default action: \"allow\" (normal) or \"block\" (deny-by-default at the edge)."
  type        = string
  default     = "allow"
}

# Whether bidirectional S3 CRR is enabled for this region. The CRR *peer* itself is derived from the
# region topology in locals (not set here), so it can never be wrong. Defaults to true so a routine
# `terraform apply` always preserves replication — there is no way to silently disable it. Set false
# ONLY for the one-time cold bootstrap of a region before its peer's buckets exist,
# then restore via a reviewed commit.
variable "enable_replication" {
  description = "Enable bidirectional S3 CRR for this region (peer derived from topology). Set false only for initial cold bootstrap before the peer region exists."
  type        = bool
  default     = true
}

# By default the platform's public records point at the load balancer the Ingress creates. Set this to
# serve the platform from a different load balancer instead — for example one that authenticates every
# request at the edge, which has to be managed outside the Ingress because the Auto Mode load balancer
# controller does not support configuring authentication on an Ingress. Empty keeps the Ingress one.
variable "public_alb_name" {
  description = "Name of an existing load balancer the public DNS records should target. Empty (the default) targets the load balancer created by the Ingress."
  type        = string
  default     = ""
}

# The wildcard record is what makes the per-service hostnames resolve, giving each backend service its
# own public address. Set false when the platform is served from a single hostname and the services are
# reached through it, so they are not addressable from outside at all.
variable "publish_wildcard_dns_record" {
  description = "Whether to publish the wildcard record covering the per-service hostnames."
  type        = bool
  default     = true
}

# The Ingress is what provisions the in-cluster-managed load balancer. Set false when the platform is
# served by a load balancer managed outside the cluster: the Ingress one would otherwise keep serving
# the application at its own address, reachable directly and bypassing the intended entry point.
variable "create_ingress" {
  description = "Whether to create the Kubernetes Ingress, and therefore the load balancer it provisions."
  type        = bool
  default     = true
}

# Secret holding the private key that signs content-delivery viewer policies. Empty (the default)
# means the CDN is served unsigned and the streaming service is granted no secret access.
variable "cdn_signing_secret_name" {
  description = "Name of the secret holding the CDN policy-signing private key. Empty to disable signed delivery."
  type        = string
  default     = ""
}

variable "mesh_mtls_mode" {
  description = "Mesh-wide and cache mutual TLS mode. PERMISSIVE only while workloads join the mesh."
  type        = string
  default     = "STRICT"
}

variable "mesh_authorization_dry_run" {
  description = "Log, but don't enforce, the mesh's deny-by-default and cache policies (while a rollout is checked)."
  type        = bool
  default     = false
}

variable "messaging_mtls_mode" {
  description = "Mutual TLS mode for the messaging and rabbitmq-system namespaces. PERMISSIVE only while their pods join the mesh."
  type        = string
  default     = "STRICT"
}

variable "messaging_authorization_dry_run" {
  description = "Log, but don't enforce, the messaging and rabbitmq-system authorization policies (while a rollout is checked)."
  type        = bool
  default     = false
}

variable "messaging_enforce_pod_security" {
  description = "Enforce the restricted Pod Security level in messaging and rabbitmq-system (warn and audit only while checking)."
  type        = bool
  default     = true
}

# Off only while the data namespace's first pods are checked against the restricted level.
variable "data_enforce_pod_security" {
  description = "Enforce the restricted Pod Security level in the data namespace"
  type        = bool
  default     = true
}
