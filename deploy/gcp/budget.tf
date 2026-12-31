# Billing budget alert notifies billing administrators by email; it does not enforce hard stops.
resource "google_billing_budget" "monthly" {
  billing_account = var.billing_account
  display_name    = "${var.deployment}-monthly"

  budget_filter {
    projects        = ["projects/${local.project_number}"]
    labels          = var.dedicated_project ? null : local.labels
    calendar_period = "MONTH"
    # Track gross usage even when promotional or committed credits offset charges.
    credit_types_treatment = "EXCLUDE_ALL_CREDITS"
  }

  amount {
    specified_amount {
      currency_code = var.budget_currency
      units         = tostring(coalesce(var.budget_amount, var.monthly_limit_usd))
    }
  }

  dynamic "threshold_rules" {
    for_each = [0.5, 0.9, 1.0]
    content {
      threshold_percent = threshold_rules.value
    }
  }

  depends_on = [google_project_service.needed]
}
