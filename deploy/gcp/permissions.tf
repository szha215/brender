# All service accounts, custom least-privilege IAM roles, and bindings for the deployment.

resource "google_service_account" "own" {
  for_each = {
    api    = "the API and its scheduler"
    worker = "GPU workers; holds zero IAM permissions"
    tick   = "Cloud Scheduler OIDC caller; holds zero IAM permissions"
    deploy = "deploys new API and worker images; cannot modify IAM"
  }

  project      = var.project_id
  account_id   = "${var.deployment}-${each.key}"
  display_name = "${var.deployment}: ${each.value}"

  depends_on = [google_project_service.needed]
}

locals {
  account      = { for key, account in google_service_account.own : key => account.email }
  account_name = { for key, email in local.account : key => "projects/${var.project_id}/serviceAccounts/${email}" }
  role         = { for key, role in google_project_iam_custom_role.own : key => "projects/${var.project_id}/roles/${role.role_id}" }
}

# Custom minimal roles avoid broad predefined roles that allow deleting resources or editing IAM.
resource "google_project_iam_custom_role" "own" {
  for_each = merge(var.billing_export == null ? {} : { queries = ["bigquery.jobs.create"] }, {
    launcher = [
      "run.executions.cancel",
      "run.executions.list",
      # Each launch verifies the pinned image digest in the target slot before running it.
      "run.jobs.get",
      "run.jobs.run",
      "run.jobs.runWithOverrides",
    ]
    # storage.objects.list distinguishes missing objects from permission errors.
    blobs = [
      "storage.objects.create",
      "storage.objects.delete",
      "storage.objects.get",
      "storage.objects.list",
    ]
    signer = ["iam.serviceAccounts.signBlob"]
    deployer = [
      "run.jobs.get",
      "run.jobs.update",
      "run.revisions.get",
      "run.revisions.list",
      "run.services.get",
      "run.services.update",
    ]
  })

  project     = var.project_id
  role_id     = "${replace(var.deployment, "-", "_")}_${each.key}"
  title       = "${var.deployment} ${each.key}"
  permissions = each.value

  depends_on = [google_project_service.needed]
}

# --- API service account ---

resource "google_cloud_run_v2_job_iam_member" "api_launches" {
  for_each = google_cloud_run_v2_job.slot

  project  = var.project_id
  name     = each.value.name
  location = each.value.location
  role     = local.role.launcher
  member   = "serviceAccount:${local.account.api}"
}

# Authoritative bucket policy removes default projectViewer/projectEditor object access.
resource "google_storage_bucket_iam_policy" "data" {
  bucket = google_storage_bucket.data.name
  policy_data = jsonencode({
    bindings = [
      {
        role    = local.role.blobs
        members = ["serviceAccount:${local.account.api}"]
      },
      {
        role    = "roles/storage.legacyBucketOwner"
        members = ["projectOwner:${var.project_id}"]
      },
    ]
  })
}

# Restrict Firestore access strictly to this deployment's named database.
resource "google_project_iam_member" "api_database" {
  project = var.project_id
  role    = "roles/datastore.user"
  member  = "serviceAccount:${local.account.api}"

  condition {
    title      = "${var.deployment}-database-only"
    expression = "resource.name == \"projects/${var.project_id}/databases/${local.database}\""
  }
}

# Allows the API to sign single-use GCS upload and download URLs.
resource "google_service_account_iam_member" "api_signs" {
  service_account_id = local.account_name.api
  role               = local.role.signer
  member             = "serviceAccount:${local.account.api}"
}

# Only the deploy identity reads the admin key secret; the API stores only its hash.
resource "google_secret_manager_secret_iam_member" "admin_key" {
  project   = var.project_id
  secret_id = google_secret_manager_secret.admin_key.secret_id
  role      = "roles/secretmanager.secretAccessor"
  member    = "serviceAccount:${local.account.deploy}"
}

resource "google_cloud_run_v2_service_iam_member" "public" {
  project  = var.project_id
  name     = google_cloud_run_v2_service.api.name
  location = google_cloud_run_v2_service.api.location
  role     = "roles/run.invoker"
  member   = "allUsers"
}

resource "google_project_iam_member" "api_queries" {
  count = var.billing_export == null ? 0 : 1

  project = var.project_id
  role    = local.role.queries
  member  = "serviceAccount:${local.account.api}"
}

resource "google_bigquery_table_iam_member" "api_reads_bill" {
  count = var.billing_export == null ? 0 : 1

  project    = var.project_id
  dataset_id = google_bigquery_table.billing_view[0].dataset_id
  table_id   = google_bigquery_table.billing_view[0].table_id
  role       = "roles/bigquery.dataViewer"
  member     = "serviceAccount:${local.account.api}"
}

# --- Deploy service account ---

resource "google_cloud_run_v2_service_iam_member" "deploy" {
  project  = var.project_id
  name     = google_cloud_run_v2_service.api.name
  location = google_cloud_run_v2_service.api.location
  role     = local.role.deployer
  member   = "serviceAccount:${local.account.deploy}"
}

resource "google_cloud_run_v2_job_iam_member" "deploy" {
  for_each = google_cloud_run_v2_job.slot

  project  = var.project_id
  name     = each.value.name
  location = each.value.location
  role     = local.role.deployer
  member   = "serviceAccount:${local.account.deploy}"
}

resource "google_artifact_registry_repository_iam_member" "deploy" {
  project    = var.project_id
  repository = google_artifact_registry_repository.images.repository_id
  location   = google_artifact_registry_repository.images.location
  role       = "roles/artifactregistry.writer"
  member     = "serviceAccount:${local.account.deploy}"
}

# Required by Cloud Run when updating revisions/jobs that run as the api or worker service accounts.
resource "google_service_account_iam_member" "deploy_uses" {
  for_each = toset(["api", "worker"])

  service_account_id = local.account_name[each.key]
  role               = "roles/iam.serviceAccountUser"
  member             = "serviceAccount:${local.account.deploy}"
}

resource "google_service_account_iam_member" "deployers" {
  for_each = var.deployers

  service_account_id = local.account_name.deploy
  role               = "roles/iam.serviceAccountTokenCreator"
  member             = each.key
}
