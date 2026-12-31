resource "google_storage_bucket" "data" {
  project                     = var.project_id
  name                        = "${var.project_id}-${var.deployment}-data"
  location                    = var.region
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"

  # Object expiration is managed by brender; only clean up abandoned multipart uploads here.
  lifecycle_rule {
    condition {
      age = 1
    }
    action {
      type = "AbortIncompleteMultipartUpload"
    }
  }

  # Retain deleted objects for 7 days to allow recovery from accidental deletion.
  soft_delete_policy {
    retention_duration_seconds = 604800
  }

  lifecycle {
    prevent_destroy = true
  }

  depends_on = [google_project_service.needed]
}

# Dedicated named database; never use "(default)" which may belong to another workload.
resource "google_firestore_database" "state" {
  project                           = var.project_id
  name                              = local.database
  location_id                       = var.region
  type                              = "FIRESTORE_NATIVE"
  concurrency_mode                  = "PESSIMISTIC"
  delete_protection_state           = "DELETE_PROTECTION_ENABLED"
  point_in_time_recovery_enablement = "POINT_IN_TIME_RECOVERY_ENABLED"

  lifecycle {
    prevent_destroy = true
  }

  depends_on = [google_project_service.needed]
}

# Weekly backups outlive the 7-day point-in-time recovery window and database deletion.
resource "google_firestore_backup_schedule" "weekly" {
  project   = var.project_id
  database  = google_firestore_database.state.name
  retention = "${var.backup_weeks * 604800}s"

  weekly_recurrence {
    day = "SUNDAY"
  }
}

locals {
  index_needs = jsondecode(file("${path.module}/firestore_indexes.json"))
}

resource "google_firestore_index" "needed" {
  for_each = { for index in local.index_needs.indexes : join("-", index[*].field) => index }

  project    = var.project_id
  database   = google_firestore_database.state.name
  collection = local.index_needs.collection

  dynamic "fields" {
    for_each = each.value
    content {
      field_path = fields.value.field
      order      = fields.value.order
    }
  }
}

# Exempt large document payload fields from automatic single-field indexing limits.
resource "google_firestore_field" "not_indexed" {
  for_each = toset(local.index_needs.not_indexed)

  project    = var.project_id
  database   = google_firestore_database.state.name
  collection = local.index_needs.collection
  field      = each.key

  index_config {}
}

resource "google_artifact_registry_repository" "images" {
  project       = var.project_id
  repository_id = "${var.deployment}-images"
  location      = var.region
  format        = "DOCKER"

  docker_config {
    immutable_tags = true
  }

  depends_on = [google_project_service.needed]
}

# Provision the secret container only; populate secret versions out-of-band so values stay out of state.
resource "google_secret_manager_secret" "admin_key" {
  project   = var.project_id
  secret_id = "${var.deployment}-admin-key"

  replication {
    auto {}
  }

  depends_on = [google_project_service.needed]
}
