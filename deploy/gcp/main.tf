locals {
  labels = { brender-deployment = var.deployment }

  database = "${var.deployment}-state"
  # Derived from the managed bucket so a manually typed project number cannot point elsewhere.
  project_number   = google_storage_bucket.data.project_number
  cloud_run_domain = join(".", ["run", "app"])
  api_url          = "https://${var.deployment}-api-${local.project_number}.${var.region}.${local.cloud_run_domain}"

  slots = merge([
    for pool, spec in var.pools : {
      for slot in ["1", "2", "3", "4"] :
      "${pool}-${slot}" => merge(spec, { pool = pool, region = coalesce(spec.region, var.region) })
    } if spec.backend == "cloudrun" # EC2 and local Metal pools do not use Cloud Run jobs.
  ]...)

  requested_pool_order = var.pool_order == null ? [] : var.pool_order
  pool_names = concat(
    local.requested_pool_order,
    [for name in sort(keys(var.pools)) : name if !contains(local.requested_pool_order, name)],
  )

  # Environment variables matching crates/brender-core/src/settings.rs (BRENDER_SERVER_*).
  api_settings = { for name, value in merge(local.billing_settings, local.aws_settings, {
    DEPLOYMENT_NAME        = var.deployment
    PUBLIC_URL             = local.api_url
    STATE_BACKEND          = "firestore"
    BLOB_BACKEND           = "gcs"
    GCP_PROJECT            = var.project_id
    FIRESTORE_DATABASE     = local.database
    BUCKET                 = google_storage_bucket.data.name
    WORKER_SERVICE_ACCOUNT = local.account.worker
    TICK_SERVICE_ACCOUNT   = local.account.tick
    FIRST_ADMIN_KEY_ID     = var.first_admin_key_id
    FIRST_ADMIN_KEY_HASH   = trimprefix(var.first_admin_key_hash, "sha256:")
    DAILY_LIMIT_USD        = tostring(var.daily_limit_usd)
    MONTHLY_LIMIT_USD      = tostring(var.monthly_limit_usd)
    POOLS = jsonencode([
      for name in local.pool_names : merge(
        {
          pool_id     = name
          backend     = var.pools[name].backend
          region      = coalesce(var.pools[name].region, var.region)
          gpu         = var.pools[name].gpu
          cpu         = var.pools[name].cpu
          memory_gib  = var.pools[name].memory_gib
          max_workers = var.pools[name].max_workers
          enabled     = var.pools[name].enabled
        },
        var.pools[name].allow_auto == false ? { allow_auto = false } : {},
        # Emit usd_per_hour as text so exact decimal parsing avoids float rounding.
        { for key, value in {
          machine_type = var.pools[name].machine_type
          usd_per_hour = var.pools[name].usd_per_hour == null ? null : tostring(var.pools[name].usd_per_hour)
        } : key => value if value != null },
      )
    ])
  }) : "BRENDER_SERVER_${name}" => value }

  # No static AWS credentials: AWS IAM trusts the API service account's OIDC identity.
  aws_settings = var.aws == null ? {} : merge(
    {
      AWS_ROLE_ARN       = var.aws.role_arn
      AWS_SUBNETS        = jsonencode(var.aws.subnets)
      AWS_SECURITY_GROUP = jsonencode(var.aws.security_group)
    },
    length(var.aws.vcpus) == 0 ? {} : {
      AWS_VCPUS = jsonencode(var.aws.vcpus)
    },
  )

  # Points to the filtered deployment view, never the raw billing export table.
  billing_settings = var.billing_export == null ? {} : {
    BILLING_EXPORT_PROJECT = var.project_id
    BILLING_EXPORT_DATASET = google_bigquery_table.billing_view[0].dataset_id
    BILLING_EXPORT_TABLE   = google_bigquery_table.billing_view[0].table_id
    BILL_GAP_USD           = tostring(var.bill_gap_usd)
  }
}

resource "google_project_service" "needed" {
  for_each = toset(concat(var.billing_export == null ? [] : ["bigquery.googleapis.com"], [
    "artifactregistry.googleapis.com",
    "billingbudgets.googleapis.com",
    "cloudscheduler.googleapis.com",
    "firestore.googleapis.com",
    "iam.googleapis.com",
    "iamcredentials.googleapis.com",
    "run.googleapis.com",
    "secretmanager.googleapis.com",
    "storage.googleapis.com",
  ]))

  project = var.project_id
  service = each.key
  # Keep shared project APIs enabled if this configuration is torn down.
  disable_on_destroy = false
}
