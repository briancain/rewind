# A public ALB that terminates SSO at the edge before any request reaches a pod.
#
# Why this module exists rather than an Ingress annotation: the EKS Auto Mode load-balancer
# controller does not implement the OIDC auth annotation, and its controller flags aren't
# customer-configurable, so there is no way to express an authenticating listener through an
# Ingress on this cluster. Auto Mode *does* support `TargetGroupBinding`, which lets a target
# group created outside the cluster be wired to an in-cluster Service. So this module owns the
# load balancer, its listener and the auth action outright, and the caller binds the target group
# to a Service. That avoids running a second load-balancer controller purely to get one annotation.
#
# This is deliberately additive: it creates a NEW load balancer alongside whatever already serves
# the environment, so the authenticated path can be validated on its own hostname and cut over by
# DNS, and rolled back the same way. Nothing here mutates an existing load balancer.
#
# The module is provider-agnostic about *which* identity provider is used — every OIDC value is a
# required input with no default, so the endpoints live with the caller.

variable "name" {
  description = "Resource name prefix for the load balancer and its target group."
  type        = string
}

variable "vpc_id" {
  type = string
}

variable "public_subnet_ids" {
  description = "Public subnets for the internet-facing load balancer (at least two, in different AZs)."
  type        = list(string)
}

variable "certificate_arn" {
  description = "ACM certificate covering every hostname this load balancer serves. Must be issued in the same region as the load balancer — certificates are regional and cannot be borrowed across regions."
  type        = string
}

variable "hostname" {
  description = "Fully-qualified hostname to publish as an alias record for this load balancer. Must match the OIDC redirect URI registered with the provider, which is always https://<hostname>/oauth2/idpresponse. Optional: leave empty when the caller already owns the public records — for example latency-routed records across several regions, which a single alias here cannot express — and this module will create no DNS at all."
  type        = string
  default     = ""
}

variable "hosted_zone_id" {
  description = "Route 53 zone in which to create the alias record for var.hostname. Unused when var.hostname is empty."
  type        = string
  default     = ""
}

variable "target_port" {
  description = "Container port the target group forwards to."
  type        = number
}

variable "cluster_security_group_id" {
  description = "Security group attached to the pods being targeted. The module opens it to the load balancer's own security group on var.target_port. This is done here because Auto Mode's TargetGroupBinding does not support the `networking.ingress.from` field that would otherwise let the controller manage this rule, and with IP-mode targets the load balancer health-checks pods directly — without this rule every target reports unhealthy."
  type        = string
}

variable "cluster_name" {
  description = "EKS cluster name, applied as the `eks:eks-cluster-name` tag on the target group so the in-cluster controller is permitted to register targets into a group it did not create."
  type        = string
}

# --- OIDC ---------------------------------------------------------------------------------------
#
# No defaults: the provider's endpoints are deployment-specific and are supplied by the caller.
# PKCE is deliberately not referenced — the ALB does not implement it, so the client registered with
# the identity provider must have PKCE disabled or the code exchange fails.

variable "oidc_issuer" {
  type = string
}

variable "oidc_authorization_endpoint" {
  type = string
}

variable "oidc_token_endpoint" {
  type = string
}

variable "oidc_user_info_endpoint" {
  type = string
}

variable "oidc_client_id" {
  type = string
}

variable "oidc_client_secret" {
  type      = string
  sensitive = true
}

variable "oidc_scope" {
  description = "OIDC scopes requested. Keep to what the provider advertises in its discovery document; anything else is rejected at the authorize step."
  type        = string
  default     = "openid"
}

variable "session_timeout" {
  description = "Lifetime of the load balancer's auth session cookie, in seconds. The cookie is host-scoped, so a request to a *different* hostname is unauthenticated regardless of this value — which is why the environment serves one public host rather than one per service."
  type        = number
  default     = 43200
}

variable "unauthenticated_paths" {
  description = "Path patterns served WITHOUT authentication, as a higher-priority listener rule. Intended for machine health probes that cannot complete an interactive login: an external DNS health check has no browser and no cookie jar, and while it would treat the auth redirect as a healthy 3xx, that only proves the load balancer redirects — not that the application is serving. Keep this list to unauthenticated-by-design endpoints that expose no data."
  type        = list(string)
  default     = []
}

variable "web_acl_arn" {
  description = "Optional regional WAFv2 web ACL to associate with this load balancer. Authentication and a web ACL solve different problems and neither replaces the other: the gate decides *who* may reach the application, while the web ACL applies rate limits and managed rule groups to the requests that arrive — including the unauthenticated probe paths and the auth callback itself, which sit in front of the gate. Leaving this empty means requests reach the listener with no rate limiting and no request logging."
  type        = string
  default     = ""
}

variable "tags" {
  type    = map(string)
  default = {}
}

# --- Load balancer ------------------------------------------------------------------------------

resource "aws_security_group" "alb" {
  name        = "${var.name}-alb"
  description = "Ingress for the ${var.name} authenticating load balancer."
  vpc_id      = var.vpc_id

  tags = merge(var.tags, { Name = "${var.name}-alb" })
}

# Internet-facing is correct even though the site is for internal users only: the load balancer must
# reach the identity provider's token and userinfo endpoints over the public internet to complete the
# code exchange, and it uses a public address to do so. An internal-scheme load balancer cannot
# complete the flow and returns 500s instead.
resource "aws_vpc_security_group_ingress_rule" "https" {
  security_group_id = aws_security_group.alb.id
  description       = "HTTPS from clients"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_ingress_rule" "http" {
  security_group_id = aws_security_group.alb.id
  description       = "HTTP from clients (redirected to HTTPS)"
  ip_protocol       = "tcp"
  from_port         = 80
  to_port           = 80
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_egress_rule" "all" {
  security_group_id = aws_security_group.alb.id
  description       = "To targets, and to the identity provider for the OIDC code exchange"
  ip_protocol       = "-1"
  cidr_ipv4         = "0.0.0.0/0"
}

# Lets the load balancer health-check and reach the pods. See var.cluster_security_group_id.
resource "aws_vpc_security_group_ingress_rule" "targets" {
  security_group_id            = var.cluster_security_group_id
  description                  = "${var.name} authenticating ALB to pods"
  ip_protocol                  = "tcp"
  from_port                    = var.target_port
  to_port                      = var.target_port
  referenced_security_group_id = aws_security_group.alb.id
}

resource "aws_lb" "this" {
  name               = "${var.name}-alb"
  load_balancer_type = "application"
  internal           = false
  subnets            = var.public_subnet_ids
  security_groups    = [aws_security_group.alb.id]

  # Every earlier X-Forwarded-For entry is caller-supplied; appending keeps the peer address this
  # load balancer actually observed as the last entry, which is the only one that can be trusted.
  xff_header_processing_mode = "append"

  tags = merge(var.tags, { Name = "${var.name}-alb" })
}

# Target group is created here but populated by the cluster: the caller binds it to a Service with a
# TargetGroupBinding. `eks:eks-cluster-name` is required for the in-cluster controller to be allowed
# to register targets into a group it did not create.
resource "aws_lb_target_group" "this" {
  name        = "${var.name}-tg"
  port        = var.target_port
  protocol    = "HTTP"
  target_type = "ip"
  vpc_id      = var.vpc_id

  health_check {
    path                = "/health"
    matcher             = "200"
    interval            = 15
    healthy_threshold   = 2
    unhealthy_threshold = 3
  }

  # Deregistration delay short enough that a rolling deploy or node rotation drains quickly, long
  # enough that in-flight requests finish rather than being cut.
  deregistration_delay = 30

  tags = merge(var.tags, {
    Name                   = "${var.name}-tg"
    "eks:eks-cluster-name" = var.cluster_name
  })
}

resource "aws_lb_listener" "http" {
  load_balancer_arn = aws_lb.this.arn
  port              = 80
  protocol          = "HTTP"

  default_action {
    type = "redirect"

    redirect {
      port        = "443"
      protocol    = "HTTPS"
      status_code = "HTTP_301"
    }
  }

  tags = var.tags
}

resource "aws_lb_listener" "https" {
  load_balancer_arn = aws_lb.this.arn
  port              = 443
  protocol          = "HTTPS"
  certificate_arn   = var.certificate_arn
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"

  # Authenticate first, forward second. `authenticate` (rather than deny) is what makes this usable
  # from a browser: an unauthenticated navigation is redirected to the provider and comes back with a
  # session cookie. Note this only works for top-level navigations — a cross-origin fetch cannot
  # follow the provider redirect, which is why the application must be served from this one host
  # rather than calling separate per-service hosts.
  default_action {
    type  = "authenticate-oidc"
    order = 1

    authenticate_oidc {
      issuer                              = var.oidc_issuer
      authorization_endpoint              = var.oidc_authorization_endpoint
      token_endpoint                      = var.oidc_token_endpoint
      user_info_endpoint                  = var.oidc_user_info_endpoint
      client_id                           = var.oidc_client_id
      client_secret                       = var.oidc_client_secret
      scope                               = var.oidc_scope
      session_timeout                     = var.session_timeout
      on_unauthenticated_request          = "authenticate"
      authentication_request_extra_params = {}
    }
  }

  default_action {
    type             = "forward"
    order            = 2
    target_group_arn = aws_lb_target_group.this.arn
  }

  tags = var.tags
}

# Unauthenticated probe paths, evaluated before the authenticating default action.
resource "aws_lb_listener_rule" "unauthenticated" {
  count = length(var.unauthenticated_paths) > 0 ? 1 : 0

  listener_arn = aws_lb_listener.https.arn
  priority     = 1

  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.this.arn
  }

  condition {
    path_pattern {
      values = var.unauthenticated_paths
    }
  }

  tags = var.tags
}

# One web ACL can front several load balancers; each association is keyed by the protected resource,
# so this coexists with any association the ACL's own module already makes for a different balancer.
resource "aws_wafv2_web_acl_association" "this" {
  count = var.web_acl_arn == "" ? 0 : 1

  resource_arn = aws_lb.this.arn
  web_acl_arn  = var.web_acl_arn
}

# Optional: only when this module is asked to own the hostname. A multi-region deployment generally
# publishes its own latency-routed records instead, which a single alias cannot express.
resource "aws_route53_record" "this" {
  count = var.hostname == "" ? 0 : 1

  zone_id = var.hosted_zone_id
  name    = var.hostname
  type    = "A"

  alias {
    name                   = aws_lb.this.dns_name
    zone_id                = aws_lb.this.zone_id
    evaluate_target_health = true
  }
}

output "alb_arn" {
  value = aws_lb.this.arn
}

output "alb_arn_suffix" {
  description = "CloudWatch `LoadBalancer` dimension for this load balancer's metrics."
  value       = aws_lb.this.arn_suffix
}

output "alb_dns_name" {
  description = "The load balancer's own DNS name. Useful for validating before any hostname is pointed at it."
  value       = aws_lb.this.dns_name
}

output "target_group_arn" {
  description = "Bind this to an in-cluster Service with a TargetGroupBinding."
  value       = aws_lb_target_group.this.arn
}

output "security_group_id" {
  value = aws_security_group.alb.id
}

output "hostname" {
  value = var.hostname
}
