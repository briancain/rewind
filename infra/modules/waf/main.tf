# Regional WAFv2 web ACL associated with this region's ALB (the one the EKS Auto Mode ALB controller
# creates from the Ingress). Association is done in Terraform against the discovered ALB ARN rather
# than via an Ingress annotation, so it doesn't depend on EKS-Auto annotation support and is explicit
# in state. REGIONAL scope (ALB); the provider region is inherited from the calling env root.
#
# Default action is allow; the rules below block abusive/known-bad traffic. The dedicated paid
# AWSManagedRulesBotControlRuleSet is intentionally NOT included (cost vs. value for an invite-only
# demo); rules 2-4 are free AWS managed groups and the rate-based rules cover volumetric abuse.
#
# Rule order matters: BLOCK terminates evaluation, so any COUNT-only rule must precede the blocking
# rules to see all traffic.

variable "name" {
  description = "Region-free resource name prefix (e.g. rewind-dev). REGIONAL WAF names may repeat across regions."
  type        = string
}

variable "alb_arn" {
  description = "ARN of the load balancer to associate the web ACL with. Optional: leave empty when something else owns the association — for example a load balancer module that associates this ACL itself — since a second association for the same resource is rejected."
  type        = string
  default     = ""
}

variable "rate_limit" {
  description = "Max requests per 5-minute window per source IP before the rate-based rule blocks."
  type        = number
  default     = 2000
}

variable "default_action" {
  description = "Web ACL default action for requests no rule matched: `allow` (normal serving) or `block`. Setting `block` turns the ACL into a deny-by-default gate, so every request the rules don't explicitly allow gets a 403 at the edge. Intended as a deliberate, reversible way to withdraw a deployed environment from anonymous public access without recreating the ALB or touching DNS — the ALB's scheme is immutable, so flipping internal/internet-facing would force a replacement and orphan the DNS, WAF, and CloudWatch-dimension wiring. Defaults to `allow` so a bare apply never withdraws a live environment by accident; set it per-environment."
  type        = string
  default     = "allow"

  validation {
    condition     = contains(["allow", "block"], var.default_action)
    error_message = "default_action must be either \"allow\" or \"block\"."
  }
}

variable "auth_rate_limit" {
  description = "Max POSTs to /login + /register per 5-minute window per source IP before the auth rate-based rule blocks. Deliberately far below var.rate_limit: that limit is sized for volumetric abuse and is roughly an order of magnitude above what one IP needs to run an effective credential / invite-code guessing loop, so auth needs its own much tighter budget. Kept as a SEPARATE rule rather than lowering the global limit, because the global limit also governs ordinary read traffic arriving from behind a shared NAT or corporate egress IP."
  type        = number
  default     = 100
}

variable "scanner_signature_uri_patterns" {
  description = "Regexes matched against the lowercased URI path by the scanner-signature rule; WAF allows at most 10 (9 used). Every entry must be a stack this platform does not run (PHP, ASP/JSP, WordPress, Spring actuator, Livewire) or a file type it never serves (dotfiles, backups, editor swap files, config/log files), so a match is definitionally hostile and there is no legitimate population to false-positive on. Rewind serves only extensionless API/page routes plus /_next static assets and a handful of images. Generic auth/admin paths (/admin, /signin, /signup, /dashboard, /auth/callback) are deliberately EXCLUDED even though scanners probe them heavily: the same sweep also probes the real /login, /register and /account, and /admin is a planned route (see the content-moderation item in TASKS.md), so they are not definitionally hostile."
  type        = list(string)
  default = [
    # Stacks this platform doesn't run. The CMS pattern covers both the classic /wp-* probes
    # (/wp-login.php, /wp-json/...) and the bare directory sweeps (/wp, /wordpress, /blog, /wp/v2/*).
    "\\.(php|aspx?|jsp|cgi)",
    "/(wp|wordpress|blog)(/|-|$)",
    "/(cgi-bin|phpmyadmin|vendor)(/|$)",
    "/actuator",
    "/livewire",
    # File types this platform never serves.
    "/\\.(git|svn|env|ssh|aws)",
    "\\.(ini|ya?ml|conf|cfg|inc|properties|toml|log)",
    "\\.(bak|backup|save|old|orig|copy|swp|swo|sql|dump|rar|tgz)",
    "(~|\\.tmp|\\.temp)(/|$|\\.)",
  ]

  validation {
    condition     = length(var.scanner_signature_uri_patterns) <= 10
    error_message = "AWS WAF allows at most 10 regular_expression entries per regex pattern set."
  }
}

# Patterns for the scanner-signature rule, held in a regex pattern set so the list is editable
# without touching the rule.
resource "aws_wafv2_regex_pattern_set" "scanner_signature" {
  name        = "${var.name}-scanner-signature"
  scope       = "REGIONAL"
  description = "URI paths only a vulnerability scanner would request on this platform."

  dynamic "regular_expression" {
    for_each = var.scanner_signature_uri_patterns
    content {
      regex_string = regular_expression.value
    }
  }

  tags = {
    Name = "${var.name}-scanner-signature"
  }
}

resource "aws_wafv2_web_acl" "this" {
  name        = "${var.name}-alb"
  scope       = "REGIONAL"
  description = "Rate limiting + AWS managed protections for the ${var.name} regional ALB."

  # Normally `allow` — the rules below block abusive traffic against an otherwise-open site. Flipping
  # var.default_action to `block` inverts that into deny-by-default, which withdraws the environment
  # from anonymous access at the edge. Exactly one of allow/block is ever rendered.
  default_action {
    dynamic "allow" {
      for_each = var.default_action == "allow" ? [1] : []
      content {}
    }

    dynamic "block" {
      for_each = var.default_action == "block" ? [1] : []
      content {}
    }
  }

  # 0. Scanner signature — COUNT only, for dashboard attribution of scan traffic.
  #
  # Must run before the blocking rules. COUNT doesn't terminate but BLOCK does, so a request stopped
  # earlier is never evaluated here — placed last, this counts only the probes the blocking rules let
  # through. Going first changes no blocking outcome.
  #
  # Not promoted to block{}: that would also block authorized DAST scanners.
  rule {
    name     = "scanner-signature"
    priority = 0

    action {
      count {}
    }

    statement {
      regex_pattern_set_reference_statement {
        arn = aws_wafv2_regex_pattern_set.scanner_signature.arn

        field_to_match {
          uri_path {}
        }

        text_transformation {
          priority = 0
          type     = "LOWERCASE"
        }
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-scanner-signature"
      sampled_requests_enabled   = true
    }
  }

  # 1. Rate limiting — block a source IP exceeding rate_limit requests per 5-minute window.
  rule {
    name     = "rate-limit"
    priority = 1

    action {
      block {}
    }

    statement {
      rate_based_statement {
        limit              = var.rate_limit
        aggregate_key_type = "IP"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-rate-limit"
      sampled_requests_enabled   = true
    }
  }

  # 2. Amazon IP reputation list — known malicious / bot source IPs + reconnaissance (free).
  rule {
    name     = "ip-reputation"
    priority = 2

    override_action {
      none {}
    }

    statement {
      managed_rule_group_statement {
        vendor_name = "AWS"
        name        = "AWSManagedRulesAmazonIpReputationList"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-ip-reputation"
      sampled_requests_enabled   = true
    }
  }

  # 3. Core rule set — common exploit protections, OWASP-style (free).
  rule {
    name     = "common"
    priority = 3

    override_action {
      none {}
    }

    statement {
      managed_rule_group_statement {
        vendor_name = "AWS"
        name        = "AWSManagedRulesCommonRuleSet"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-common"
      sampled_requests_enabled   = true
    }
  }

  # 4. Known bad inputs — request patterns tied to known vulns/exploits (free).
  rule {
    name     = "known-bad-inputs"
    priority = 4

    override_action {
      none {}
    }

    statement {
      managed_rule_group_statement {
        vendor_name = "AWS"
        name        = "AWSManagedRulesKnownBadInputsRuleSet"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-known-bad-inputs"
      sampled_requests_enabled   = true
    }
  }

  # 5. Auth-scoped rate limiting — a much tighter per-IP budget for the two credential endpoints.
  #
  # Rule 1's 2000/5-min is sized for volumetric abuse, so a single IP can guess invite codes or
  # passwords at a few hundred requests per window and never come close to it — invisible to every
  # block-based alarm and only visible after the fact as an auth-4xx spike. This caps that specific
  # behaviour without touching read traffic, which is why it is a separate rule instead of a lower
  # global limit (many legitimate users can share one NAT/corporate egress IP).
  #
  # The scope-down MUST require POST. The frontend serves `GET /login` as a page, so matching the
  # path alone would count ordinary page views toward the budget and could 403 real users behind a
  # shared egress IP. Only the JSON POSTs that actually attempt a credential are counted.
  #
  # Kept last: a request blocked by an earlier rule never reaches this one and isn't counted, which is
  # fine — the managed groups almost never match a well-formed auth POST.
  #
  # Both path matches use a LOWERCASE transformation so a cased variant can't slip the rule; such a
  # request 404s at the service anyway, and rate-limiting it is harmless.
  rule {
    name     = "auth-rate-limit"
    priority = 5

    action {
      block {}
    }

    statement {
      rate_based_statement {
        limit              = var.auth_rate_limit
        aggregate_key_type = "IP"

        scope_down_statement {
          and_statement {
            statement {
              byte_match_statement {
                search_string         = "post"
                positional_constraint = "EXACTLY"

                field_to_match {
                  method {}
                }

                text_transformation {
                  priority = 0
                  type     = "LOWERCASE"
                }
              }
            }

            statement {
              or_statement {
                statement {
                  byte_match_statement {
                    search_string         = "/login"
                    positional_constraint = "EXACTLY"

                    field_to_match {
                      uri_path {}
                    }

                    text_transformation {
                      priority = 0
                      type     = "LOWERCASE"
                    }
                  }
                }

                statement {
                  byte_match_statement {
                    search_string         = "/register"
                    positional_constraint = "EXACTLY"

                    field_to_match {
                      uri_path {}
                    }

                    text_transformation {
                      priority = 0
                      type     = "LOWERCASE"
                    }
                  }
                }
              }
            }
          }
        }
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "${var.name}-auth-rate-limit"
      sampled_requests_enabled   = true
    }
  }

  visibility_config {
    cloudwatch_metrics_enabled = true
    metric_name                = "${var.name}-alb-waf"
    sampled_requests_enabled   = true
  }

  tags = {
    Name = "${var.name}-alb-waf"
  }
}

resource "aws_wafv2_web_acl_association" "this" {
  count = var.alb_arn == "" ? 0 : 1

  resource_arn = var.alb_arn
  web_acl_arn  = aws_wafv2_web_acl.this.arn
}

# --- Request logging ---------------------------------------------------------------------------
#
# Without this, the only record of who sent a request is `wafv2:GetSampledRequests`, which returns a
# *sample* and retains just 3 hours — so any abuse investigation started more than a few hours after
# the fact cannot attribute traffic to a source at all. Logging every evaluated request (not only
# blocked ones: the traffic worth attributing is usually what the default-allow action let through)
# gives client IP, method, URI, headers, country and rule matches, queryable in Logs Insights for the
# retention window.
#
# Volume note: this logs health checks too (Route 53 probes are the bulk of steady-state traffic).
# WAF's logging_filter can only match on action or rule label, not URI, so they can't be excluded;
# retention is kept short instead to bound the cost rather than sampling and losing the signal.

variable "log_retention_days" {
  description = "Retention for the WAF request log group. Long enough to investigate an incident found days later; short enough to bound the cost of logging every request."
  type        = number
  default     = 14
}

data "aws_caller_identity" "current" {}
data "aws_region" "current" {}

resource "aws_cloudwatch_log_group" "waf" {
  # WAFv2 requires a CloudWatch destination log group name to begin with `aws-waf-logs-`.
  name              = "aws-waf-logs-${var.name}-alb"
  retention_in_days = var.log_retention_days

  tags = {
    Name = "aws-waf-logs-${var.name}-alb"
  }
}

# WAF delivers through the CloudWatch Logs delivery service, which needs an explicit resource policy
# when the logging configuration is created via the API (the console writes one implicitly). Scoped
# to this log group, and confused-deputy-guarded on the source account/ARN.
data "aws_iam_policy_document" "waf_logs" {
  statement {
    effect = "Allow"

    principals {
      type        = "Service"
      identifiers = ["delivery.logs.amazonaws.com"]
    }

    actions   = ["logs:CreateLogStream", "logs:PutLogEvents"]
    resources = ["${aws_cloudwatch_log_group.waf.arn}:*"]

    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [data.aws_caller_identity.current.account_id]
    }

    condition {
      test     = "ArnLike"
      variable = "aws:SourceArn"
      values   = ["arn:aws:logs:${data.aws_region.current.name}:${data.aws_caller_identity.current.account_id}:*"]
    }
  }
}

resource "aws_cloudwatch_log_resource_policy" "waf_logs" {
  policy_name     = "${var.name}-waf-logs"
  policy_document = data.aws_iam_policy_document.waf_logs.json
}

resource "aws_wafv2_web_acl_logging_configuration" "this" {
  resource_arn = aws_wafv2_web_acl.this.arn
  # WAF rejects the `:*` stream suffix on a log group destination. The AWS provider already strips it
  # from `.arn`; trimming is belt-and-braces so a provider change can't break the apply.
  log_destination_configs = [trimsuffix(aws_cloudwatch_log_group.waf.arn, ":*")]

  # WAF logs full request headers. Redact the two that carry credentials so a session bearer token
  # can never be replayed out of CloudWatch Logs — the log is for attribution, not for secrets.
  redacted_fields {
    single_header {
      name = "authorization"
    }
  }

  redacted_fields {
    single_header {
      name = "cookie"
    }
  }

  depends_on = [aws_cloudwatch_log_resource_policy.waf_logs]
}

output "web_acl_arn" {
  value = aws_wafv2_web_acl.this.arn
}

output "web_acl_name" {
  value = aws_wafv2_web_acl.this.name
}

output "log_group_name" {
  description = "CloudWatch log group holding this region's WAF request logs."
  value       = aws_cloudwatch_log_group.waf.name
}
