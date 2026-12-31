# Optional BigQuery view for reconciling brender's spend ledger with GCP billing export lines.
# When var.billing_export is null, no BigQuery resources are created and spend stays estimated.

resource "google_bigquery_dataset" "billing" {
  count = var.billing_export == null ? 0 : 1

  project    = var.project_id
  dataset_id = "${replace(var.deployment, "-", "_")}_billing"
  # A BigQuery view must reside in the same location as the exported billing dataset.
  location = var.billing_export.location

  # Restrict dataset modification to project owners so editors cannot widen the view query.
  access {
    role          = "OWNER"
    special_group = "projectOwners"
  }

  depends_on = [google_project_service.needed]
}

resource "google_bigquery_table" "billing_view" {
  count = var.billing_export == null ? 0 : 1

  project    = var.project_id
  dataset_id = google_bigquery_dataset.billing[0].dataset_id
  table_id   = "lines"

  view {
    use_legacy_sql = false
    query          = <<-SQL
      SELECT usage_start_time, usage_end_time, export_time, service, sku, usage,
        cost_type, cost, cost_at_list, currency, currency_conversion_rate,
        -- Strip unrelated labels so only deployment and pool metadata are exposed.
        ARRAY(
          SELECT AS STRUCT key, value FROM UNNEST(labels) WHERE key IN ('brender-deployment', 'brender-pool')
        ) AS labels,
        ARRAY(SELECT AS STRUCT amount FROM UNNEST(credits)) AS credits,
        IF(
          service.description IN ('App Engine', 'Cloud Firestore')
            AND REGEXP_CONTAINS(resource.name, r'^(.*/databases/)?${local.database}$'),
          STRUCT(resource.name AS name), NULL
        ) AS resource
      FROM `${var.billing_export.project}.${var.billing_export.dataset}.${var.billing_export.table}`
      WHERE _PARTITIONTIME >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 60 DAY)
      AND project.id = '${var.project_id}' AND (
        EXISTS (
          SELECT 1 FROM UNNEST(labels)
          WHERE key = 'brender-deployment' AND value = '${var.deployment}'
        )
        OR service.description
          IN ('App Engine', 'Cloud Build', 'Cloud Firestore', 'Cloud Scheduler')
      )
    SQL
  }
}

# Authorize this filtered view to read the billing export dataset.
resource "google_bigquery_dataset_access" "billing_export" {
  count = var.billing_export == null ? 0 : 1

  project    = var.billing_export.project
  dataset_id = var.billing_export.dataset

  view {
    project_id = var.project_id
    dataset_id = google_bigquery_dataset.billing[0].dataset_id
    table_id   = google_bigquery_table.billing_view[0].table_id
  }
}
