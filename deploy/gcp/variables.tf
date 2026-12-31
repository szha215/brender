variable "project_id" {
  description = "ID of the Google Cloud project. A dedicated project is recommended."
  type        = string

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,28}[a-z0-9]$", var.project_id))
    error_message = "Must be a valid Google Cloud project ID."
  }
}

variable "billing_account" {
  description = "ID of the billing account that owns the monthly budget alert."
  type        = string
}

variable "region" {
  description = "Primary region for the API service, Firestore database, storage bucket, and image registry."
  type        = string
}

variable "placeholder_image" {
  description = "Container image by digest used for the API and worker slots until the first deploy."
  type        = string

  validation {
    condition     = can(regex("@sha256:[0-9a-f]{64}$", var.placeholder_image))
    error_message = "Specify the image by digest: ...@sha256:<64 hex digits>."
  }
}

variable "deployment" {
  description = "Prefix for resource names and value of the brender-deployment label."
  type        = string
  default     = "brender"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,13}[a-z0-9]$", var.deployment))
    error_message = "Use 3 to 15 lowercase letters, digits, and hyphens, starting with a letter."
  }
}

variable "dedicated_project" {
  description = "Set to false when sharing the GCP project with other workloads so the budget alert filters by the deployment label."
  type        = bool
  default     = true
}

variable "deployers" {
  description = "Principals allowed to impersonate the deploy service account, such as \"user:someone@example.com\"."
  type        = set(string)
  default     = []

  validation {
    condition = alltrue([
      for who in var.deployers :
      can(regex("^(user|group):[^@A-Z]+@[^@A-Z]+$", who)) && !endswith(who, "gserviceaccount.com")
    ])
    error_message = "List lowercase user: or group: principals only. Service accounts are rejected."
  }
}

# Intentionally without defaults so a deployment cannot start with unreviewed spending limits.
variable "daily_limit_usd" {
  description = "Initial daily GPU spend limit in USD at first start; subsequent changes use `brender admin limits`."
  type        = number

  validation {
    condition     = var.daily_limit_usd > 0 && can(regex("^[0-9]+([.][0-9]{1,2})?$", tostring(var.daily_limit_usd)))
    error_message = "Use a positive USD amount with at most two decimal places."
  }
}

variable "monthly_limit_usd" {
  description = "Initial monthly GPU spend limit in USD, and budget alert amount when budget_currency is USD."
  type        = number

  validation {
    condition     = var.monthly_limit_usd >= 1 && floor(var.monthly_limit_usd) == var.monthly_limit_usd
    error_message = "Use a whole dollar amount of at least 1."
  }
}

variable "budget_currency" {
  description = "Currency code of the billing account."
  type        = string
  default     = "USD"
}

variable "budget_amount" {
  description = "Monthly budget alert amount when budget_currency is not USD. Alerts notify only and do not stop workloads."
  type        = number
  default     = null

  validation {
    condition     = (var.budget_amount == null) == (var.budget_currency == "USD")
    error_message = "Set budget_amount if and only if budget_currency is not USD."
  }
  validation {
    condition     = var.budget_amount == null ? true : var.budget_amount >= 1 && floor(var.budget_amount) == var.budget_amount
    error_message = "Use a whole amount of at least 1."
  }
}

variable "first_admin_key_id" {
  description = "Key ID portion of the initial admin API key."
  type        = string

  validation {
    condition     = can(regex("^[a-z2-7]{12}$", var.first_admin_key_id))
    error_message = "Expected 12 lowercase base32 characters (a-z and 2-7)."
  }
}

variable "first_admin_key_hash" {
  description = "\"sha256:\" followed by the SHA-256 hex digest of the initial admin key secret, never the secret itself."
  type        = string

  validation {
    # The prefix prevents pasting a raw key secret in place of its hash.
    condition     = can(regex("^sha256:[0-9a-f]{64}$", var.first_admin_key_hash))
    error_message = "Write sha256: followed by 64 lowercase hexadecimal digits."
  }
}

variable "bill_gap_usd" {
  description = "Threshold in USD for flagging discrepancies between estimated spend and exported billing lines."
  type        = number
  default     = 1
  nullable    = false

  validation {
    condition     = can(regex("^[0-9]+([.][0-9]{1,2})?$", tostring(var.bill_gap_usd)))
    error_message = "Use a non-negative USD amount with at most two decimal places."
  }
}

variable "billing_export" {
  description = "Optional BigQuery detailed billing export table. Leave null to keep spend figures as estimates."
  type = object({
    project  = string
    dataset  = string
    table    = string
    location = string
  })
  default = null

  # Interpolated into a BigQuery view SQL query.
  validation {
    condition = var.billing_export == null ? true : alltrue([
      can(regex("^[a-z][a-z0-9-]{4,28}[a-z0-9]$", var.billing_export.project)),
      can(regex("^[A-Za-z0-9_]+$", var.billing_export.dataset)),
      can(regex("^[A-Za-z0-9_]+$", var.billing_export.table)),
    ])
    error_message = "Provide valid project ID, dataset, and table identifiers without quotes or dots."
  }
}

variable "backup_weeks" {
  description = "Retention period in weeks for weekly Firestore database backups."
  type        = number
  default     = 8

  # Firestore caps weekly backup retention at 14 weeks.
  validation {
    condition     = var.backup_weeks >= 1 && var.backup_weeks <= 14 && floor(var.backup_weeks) == var.backup_weeks
    error_message = "Use an integer between 1 and 14 weeks."
  }
}

variable "api_max_instances" {
  description = "Maximum total Cloud Run API instances across all revisions."
  type        = number
  default     = 4

  # Cloud Run treats 0 as unlimited.
  validation {
    condition     = var.api_max_instances >= 1 && floor(var.api_max_instances) == var.api_max_instances
    error_message = "Use a whole number of at least 1."
  }
}

variable "pools" {
  description = "GPU worker pool definitions. Cloud Run pools receive four image slots each; only enabled pools launch workers."
  type = map(object({
    enabled     = bool
    allow_auto  = optional(bool, true)
    backend     = optional(string, "cloudrun") # "cloudrun", "ec2" (with var.aws), or "metal"
    region      = optional(string)             # defaults to var.region
    gpu         = string
    cpu         = number
    memory_gib  = number
    max_workers = number

    machine_type = optional(string) # ec2 only: EC2 instance type
    usd_per_hour = optional(number) # whole-machine hourly rate; omit only for built-in Cloud Run prices
  }))
  default = {
    l4 = { enabled = true, gpu = "nvidia-l4", cpu = 4, memory_gib = 16, max_workers = 3 }
    pro6000 = {
      enabled = false, region = "us-central1", gpu = "nvidia-rtx-pro-6000", cpu = 20, memory_gib = 80, max_workers = 1
    }
  }

  validation {
    condition     = alltrue([for name in keys(var.pools) : can(regex("^[a-z][a-z0-9-]{0,14}$", name))])
    error_message = "Pool names must be 1 to 15 lowercase letters, digits, and hyphens, starting with a letter."
  }
  validation {
    condition = length(var.pools) > 0 && alltrue([
      for pool in values(var.pools) : alltrue([
        for number in [pool.cpu, pool.memory_gib, pool.max_workers] : number >= 1 && floor(number) == number
      ])
    ])
    error_message = "At least one pool is required, and cpu, memory_gib, and max_workers must be positive integers."
  }
  # Matches brender-core/src/settings.rs validation for cloudrun, ec2, and metal pools.
  validation {
    condition = alltrue([
      for pool in values(var.pools) : pool.backend == "ec2" ? (
        pool.machine_type != null && pool.usd_per_hour != null && pool.gpu != "metal"
        ) : pool.backend == "metal" ? (
        pool.gpu == "metal" && pool.max_workers == 1 && pool.machine_type == null && (pool.usd_per_hour == null || pool.usd_per_hour == 0)
      ) : pool.backend == "cloudrun" && pool.machine_type == null && pool.gpu != "metal"
    ])
    error_message = "Pools require backend \"cloudrun\", \"ec2\" (with machine_type and usd_per_hour), or \"metal\" (gpu=\"metal\", max_workers=1, usd_per_hour=0)."
  }
  validation {
    condition = alltrue([
      for pool in values(var.pools) : pool.usd_per_hour == null ? true : (
        pool.backend == "metal" ? pool.usd_per_hour == 0 : pool.usd_per_hour > 0
      )
    ])
    error_message = "usd_per_hour must be positive, except for metal pools where it must be 0."
  }
  # Built-in Cloud Run prices in crates/brender-core/src/settings.rs cover l4, l4-east, and pro6000 only.
  validation {
    condition = alltrue([
      for name, pool in var.pools :
      pool.backend == "metal" || pool.usd_per_hour != null ? true : lookup({ l4 = "nvidia-l4", pro6000 = "nvidia-rtx-pro-6000", l4-east = "nvidia-l4" }, name, "no price") == pool.gpu
    ])
    error_message = "Built-in prices only cover l4 and l4-east (nvidia-l4) and pro6000 (nvidia-rtx-pro-6000). Set usd_per_hour for other pools or GPUs."
  }
  validation {
    condition = alltrue([
      for name, pool in var.pools :
      pool.backend == "metal" || pool.usd_per_hour != null ? true : lookup({ l4 = "us-central1", pro6000 = "us-central1", l4-east = "us-east4" }, name, "no price") == coalesce(pool.region, var.region)
    ])
    error_message = "Built-in prices cover l4 and pro6000 in us-central1 and l4-east in us-east4. Set the pool region accordingly or provide usd_per_hour."
  }
}

variable "pool_order" {
  description = "Priority order of pool names for automatic routing. Listed pools come first, followed by remaining pools sorted alphabetically."
  type        = list(string)
  default     = null

  validation {
    condition     = var.pool_order == null ? true : length(distinct(var.pool_order)) == length(var.pool_order)
    error_message = "pool_order must not contain duplicate pool names."
  }
  validation {
    condition = var.pool_order == null ? true : alltrue([
      for name in var.pool_order : name != null && contains(keys(var.pools), name)
    ])
    error_message = "Every entry in pool_order must be a key in pools."
  }
}

variable "aws" {
  description = "AWS EC2 pool settings (federated IAM role ARN, subnets, security groups, and optional regional vCPU quotas). Required if and only if an ec2 pool is defined."
  type = object({
    role_arn       = string
    subnets        = map(list(string))         # by AWS region
    security_group = map(string)               # by AWS region
    vcpus          = optional(map(number), {}) # by AWS region: G-instance vCPU allowance
  })
  default = null

  validation {
    condition     = (var.aws != null) == anytrue([for pool in values(var.pools) : pool.backend == "ec2"])
    error_message = "Set aws if and only if at least one pool uses backend = \"ec2\"."
  }
  validation {
    condition = var.aws == null ? true : alltrue([
      for pool in values(var.pools) : pool.backend != "ec2" || (
        length(lookup(var.aws.subnets, coalesce(pool.region, var.region), [])) > 0
        && contains(keys(var.aws.security_group), coalesce(pool.region, var.region))
      )
    ])
    error_message = "Provide at least one subnet and a security group for every ec2 pool region."
  }
  validation {
    condition = var.aws == null ? true : alltrue([
      for count in values(var.aws.vcpus) : count >= 1 && floor(count) == count
    ])
    error_message = "Each aws.vcpus limit must be a positive integer."
  }
  validation {
    condition = var.aws == null ? true : alltrue([
      for region in keys(var.aws.vcpus) : contains(
        [for pool in values(var.pools) : coalesce(pool.region, var.region) if pool.backend == "ec2"],
        region
      )
    ])
    error_message = "Every region in aws.vcpus must correspond to an ec2 pool."
  }
  validation {
    condition = var.aws == null ? true : alltrue([
      for pool in values(var.pools) : (
        pool.backend != "ec2" || !pool.enabled || !contains(keys(var.aws.vcpus), coalesce(pool.region, var.region))
        ? true
        : var.aws.vcpus[coalesce(pool.region, var.region)] >= pool.cpu
      )
    ])
    error_message = "aws.vcpus for a region must be at least the cpu count of every enabled ec2 pool in that region."
  }
}
