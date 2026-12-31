terraform {
  required_version = "~> 1.13.0"

  # Private state bucket configured at `init` (see README.md).
  backend "gcs" {}

  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "8.12.0"
    }
  }
}

provider "google" {
  project = var.project_id
  region  = var.region

  # Billing Budgets API requires a quota/billing project header.
  billing_project       = var.project_id
  user_project_override = true

  default_labels                  = local.labels
  add_terraform_attribution_label = false
}
