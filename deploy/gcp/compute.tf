resource "google_cloud_run_v2_service" "api" {
  project  = var.project_id
  name     = "${var.deployment}-api"
  location = var.region
  # Workers and remote hosts connect over HTTPS; the API authenticates every route itself.
  ingress = "INGRESS_TRAFFIC_ALL"

  # Service-level scaling bounds total instances across all revisions.
  scaling {
    min_instance_count = 0
    max_instance_count = var.api_max_instances
  }

  template {
    service_account                  = local.account.api
    timeout                          = "${local.request_seconds}s"
    labels                           = local.labels
    max_instance_request_concurrency = 80

    containers {
      image = var.placeholder_image

      dynamic "env" {
        for_each = local.api_settings
        content {
          name  = env.key
          value = env.value
        }
      }
    }
  }

  # Deployments own the live container image digest and traffic split.
  lifecycle {
    ignore_changes = [
      client,
      client_version,
      template[0].containers[0].image,
      traffic,
    ]
  }

  depends_on = [google_project_service.needed, google_firestore_index.needed, google_firestore_field.not_indexed]
}

# Four fixed Cloud Run job slots per Cloud Run GPU pool allow atomic image rollouts and rollbacks.
resource "google_cloud_run_v2_job" "slot" {
  for_each = local.slots

  project  = var.project_id
  name     = "${var.deployment}-${each.key}"
  location = each.value.region
  labels   = { brender-pool = each.value.pool }

  template {
    task_count  = 1
    parallelism = 1
    labels      = merge(local.labels, { brender-pool = each.value.pool })

    template {
      service_account = local.account.worker
      # The brender scheduler controls retries, never Cloud Run.
      max_retries = 0
      # Each launch overrides timeout to match its spend reservation; keep the fallback short.
      timeout                       = "600s"
      gpu_zonal_redundancy_disabled = true

      node_selector {
        accelerator = each.value.gpu
      }

      containers {
        image = var.placeholder_image
        resources {
          limits = {
            "cpu"            = tostring(each.value.cpu)
            "memory"         = "${each.value.memory_gib}Gi"
            "nvidia.com/gpu" = "1"
          }
        }
      }
    }
  }

  # Deployments own the container image digest pinned to each slot.
  lifecycle {
    ignore_changes = [
      client,
      client_version,
      template[0].template[0].containers[0].image,
    ]
  }

  depends_on = [google_project_service.needed]
}

locals {
  # Exceeds the worst-case tick + cleanup cycle; Scheduler will not overlap in-flight runs.
  request_seconds = 600

  # Each entry posts to /internal/<name> with an OIDC token from the tick service account.
  clocks = merge(
    { tick = { schedule = "* * * * *", time_zone = "Etc/UTC" } },
    var.billing_export == null ? {} : { bill = { schedule = "0 21 * * *", time_zone = "America/Los_Angeles" } },
  )
}

resource "google_cloud_scheduler_job" "clock" {
  for_each = local.clocks

  project          = var.project_id
  name             = "${var.deployment}-${each.key}"
  region           = var.region
  schedule         = each.value.schedule
  time_zone        = each.value.time_zone
  attempt_deadline = "${local.request_seconds}s"

  http_target {
    http_method = "POST"
    uri         = "${local.api_url}/internal/${each.key}"

    oidc_token {
      service_account_email = local.account.tick
      audience              = local.api_url
    }
  }

  depends_on = [google_project_service.needed]
}
