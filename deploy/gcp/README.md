# Deployment on Google Cloud

OpenTofu configuration for a cloud deployment of `brender`. It provisions least-privilege service accounts and custom IAM roles, a GCS blob bucket, a dedicated Firestore Native database with weekly backups and required composite indexes, an Artifact Registry Docker repository, the Cloud Run API service, four Cloud Run job image slots per Cloud Run GPU pool, Cloud Scheduler jobs for `/internal/tick` and optional `/internal/bill`, an empty Secret Manager secret for the initial admin key, and a monthly billing budget alert.

Image digests and traffic splits are ignored in Terraform lifecycle blocks so re-applying infrastructure settings never rolls back a live deploy.

**Use a dedicated Google Cloud project** whenever possible (`dedicated_project = true`, the default). Shared projects are supported with `dedicated_project = false`, which scopes the billing budget alert by the `brender-deployment` label.

| File | Purpose |
| --- | --- |
| `versions.tf` | Pinned OpenTofu (`~> 1.13.0`), GCS backend, and Google provider (`8.12.0`) |
| `variables.tf` | Validated inputs for project, limits, pools, AWS federation, and billing export |
| `main.tf` | Required GCP APIs and `BRENDER_SERVER_*` environment map matching `crates/brender-core/src/settings.rs` |
| `permissions.tf` | Service accounts, minimal custom roles, and resource-scoped IAM bindings |
| `storage.tf` | Blob bucket, named Firestore database, backup schedule, indexes, registry, and empty secret |
| `compute.tf` | Cloud Run API service, four worker job slots per Cloud Run pool, and Cloud Scheduler jobs |
| `budget.tf` | Monthly billing budget alert (50%, 90%, 100% thresholds) |
| `billing_export.tf` | Optional filtered BigQuery view over detailed GCP billing export |
| `firestore_indexes.json` | Composite index definitions and unindexed payload fields for Firestore |
| `settings.tfvars.example` | Public template with placeholder values |
| `tofu.sh` | SHA-256 verified pinned OpenTofu wrapper (downloads into gitignored `local/`) |

## Settings

Copy `settings.tfvars.example` to `local.tfvars` (gitignored) and fill in your deployment values. To obtain a pinned placeholder image digest:

```sh
docker buildx imagetools inspect us-docker.pkg.dev/cloudrun/container/hello
```

- **Spending limits are required:** `daily_limit_usd` and `monthly_limit_usd` have no defaults. They seed the initial limits on first start; subsequent changes are made through `brender admin limits`.
- **Initial admin key:** store only `first_admin_key_id` and `first_admin_key_hash` (`sha256:<64 hex digits>`) in `local.tfvars`. Add the actual secret out-of-band to Secret Manager so the key never enters OpenTofu state.
- **Pool pricing and routing:** built-in Cloud Run prices cover `l4` and `pro6000` in `us-central1` and `l4-east` in `us-east4`. Any other Cloud Run or AWS EC2 pool requires `usd_per_hour`; local Apple Silicon Metal pools use `backend = "metal"`, `gpu = "metal"`, `max_workers = 1`, and `usd_per_hour = 0`. Use `pool_order` to control automatic routing priority and `allow_auto = false` to require explicit selection for expensive pools.
- **BigQuery billing export:** leave `billing_export` unset until detailed billing export is active. The source export table must be day-partitioned on arrival time (`_PARTITIONTIME`).

## State bucket

Store OpenTofu state in a dedicated private GCS bucket with versioning, uniform bucket-level access, public access prevention, and legacy project viewer/editor bindings removed. Enable the bootstrap APIs once before creating the state bucket:

```sh
gcloud services enable serviceusage.googleapis.com cloudresourcemanager.googleapis.com storage.googleapis.com --project=PROJECT
```

## Plan and apply

Use a short-lived access token in the current shell rather than static service-account keys:

```sh
export GOOGLE_OAUTH_ACCESS_TOKEN="$(gcloud auth print-access-token)"
deploy/gcp/tofu.sh -chdir=deploy/gcp init -backend-config=bucket=STATE_BUCKET -backend-config=prefix=brender
deploy/gcp/tofu.sh -chdir=deploy/gcp plan -var-file=local.tfvars -out=plan.tfplan
deploy/gcp/tofu.sh -chdir=deploy/gcp show plan.tfplan
deploy/gcp/tofu.sh -chdir=deploy/gcp apply plan.tfplan
unset GOOGLE_OAUTH_ACCESS_TOKEN
```

After the first apply, populate the initial admin key secret version out-of-band:

```sh
gcloud secrets versions add DEPLOYMENT-admin-key --project=PROJECT --data-file=PATH_TO_KEY_FILE
```

## Backups and recovery

Firestore point-in-time recovery covers the last 7 days, and `google_firestore_backup_schedule.weekly` retains weekly Sunday backups for `backup_weeks` (default 8, maximum 14). Restoring a backup always creates a new database and restores historical keys, limits, and spend state:

1. Pause worker launches with `brender admin pause --now` and wait for active workers to exit.
2. Restore the chosen backup into a new database name with `gcloud firestore databases restore`.
3. Point the API at the restored database with all pools disabled (`enabled = false`), re-revoke any revoked keys, reconcile spend limits against billing, and then re-enable pools.
