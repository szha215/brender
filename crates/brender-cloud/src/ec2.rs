use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Debug, Formatter, Write as _};
use std::sync::OnceLock;
use std::time::Duration;

use aws_lc_rs::hmac::{self, HMAC_SHA256};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use brender_core::models::{ProviderTimes, UtcTime};
use brender_core::settings::{Backend, Settings};
use brender_protocol::types::{Secret, SecretString, WorkerId};
use regex_lite::Regex;
use reqwest::Client;
use tokio::sync::RwLock;
use url::Url;

use crate::google_auth::DEFAULT_METADATA_BASE;
use crate::hex::{encode_lower, sha256_hex, uri_encode};
use crate::http::{build_client, read_bounded, read_text_bounded, validate_endpoint};
use crate::ports::{
    BoxFuture, CloudError, Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError,
    Listing, Machine, MachineFields, MachineState, what_matters_first,
};
use crate::xml::{self, XmlNode};

pub const DEPLOYMENT_TAG: &str = "brender-deployment";
pub const IMAGE_TAG: &str = "brender-image";
pub const DEFAULT_AUDIENCE: &str = "brender-aws";
const POOL_TAG: &str = "brender-pool";
const WORKER_TAG: &str = "brender-worker";
const FORGETS_AFTER: Duration = Duration::from_mins(15);
const RENEW_BEFORE_SECONDS: i64 = 600;
const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
const AWS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const AWS_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_AUTH_XML_BYTES: usize = 256 * 1024;
const MAX_EC2_XML_BYTES: usize = 16 * 1024 * 1024;
const EC2_API_VERSION: &str = "2016-11-15";
const STS_API_VERSION: &str = "2011-06-15";

const NO_ROOM_CODES: &[&str] = &[
    "InsufficientInstanceCapacity",
    "InsufficientFreeAddressesInSubnet",
    "Unsupported",
];

const REFUSAL_CODES: &[&str] = &[
    "AuthFailure",
    "Blocked",
    "InstanceLimitExceeded",
    "InvalidAMIID.Malformed",
    "InvalidAMIID.NotFound",
    "InvalidAMIID.Unavailable",
    "InvalidGroup.NotFound",
    "InvalidParameterCombination",
    "InvalidParameterValue",
    "InvalidSubnetID.NotFound",
    "MissingParameter",
    "OptInRequired",
    "PendingVerification",
    "RequestLimitExceeded",
    "UnauthorizedOperation",
    "VcpuLimitExceeded",
];

const KNOWN_TRANSIENT_AWS_CODES: &[&str] = &[
    "AccessDenied",
    "ExpiredToken",
    "ExpiredTokenException",
    "InternalError",
    "InvalidIdentityToken",
    "InvalidInstanceID.Malformed",
    "InvalidInstanceID.NotFound",
    "RequestExpired",
    "RequestTimeout",
    "ServiceUnavailable",
    "Throttling",
    "ThrottlingException",
];

const NEVER_RAN_CODES: &[&str] = &[
    "Client.InternalError",
    "Client.InvalidSnapshot.NotFound",
    "Client.VolumeLimitExceeded",
    "Server.InsufficientInstanceCapacity",
    "Server.InternalError",
];

#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: SecretString,
    pub session_token: Option<SecretString>,
}

impl Debug for AwsCredentials {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct SigV4Headers {
    pub authorization: String,
    pub amz_date: String,
    pub security_token: Option<String>,
    pub signed_headers: String,
    pub canonical_request_hash: String,
    pub signature: String,
}

impl Debug for SigV4Headers {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigV4Headers")
            .field("authorization", &"[REDACTED]")
            .field("amz_date", &self.amz_date)
            .field(
                "security_token",
                &self.security_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("signed_headers", &self.signed_headers)
            .field("canonical_request_hash", &self.canonical_request_hash)
            .field("signature", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone)]
pub struct SigV4Request<'a> {
    pub method: &'a str,
    pub url: &'a Url,
    pub payload: &'a [u8],
    pub content_type: Option<&'a str>,
    pub creds: &'a AwsCredentials,
    pub region: &'a str,
    pub service: &'a str,
    pub now: UtcTime,
}

impl Debug for SigV4Request<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let redacted_url = format!(
            "{}://{}{}",
            self.url.scheme(),
            self.url.host_str().unwrap_or(""),
            self.url.path()
        );
        f.debug_struct("SigV4Request")
            .field("method", &self.method)
            .field("url", &redacted_url)
            .field("payload", &"[REDACTED]")
            .field("content_type", &self.content_type)
            .field("creds", &"[REDACTED]")
            .field("region", &self.region)
            .field("service", &self.service)
            .field("now", &self.now)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Ec2Endpoints {
    pub metadata_base: String,
    pub sts_endpoint: String,
    pub ec2_endpoint: String,
}

struct CachedAwsCreds {
    creds: AwsCredentials,
    renew_at: UtcTime,
}

struct ResolvedAmi {
    image_id: String,
    ebs_devices: Vec<String>,
}

struct Ec2Error {
    code: String,
    is_aws_error: bool,
}

impl Ec2Error {
    fn aws(raw_code: &str) -> Self {
        Self {
            code: sanitize_aws_code(raw_code).to_owned(),
            is_aws_error: true,
        }
    }

    fn transport(kind: &str) -> Self {
        Self {
            code: kind.to_owned(),
            is_aws_error: false,
        }
    }
}

pub struct Ec2Compute {
    deployment: String,
    role_arn: String,
    region: String,
    subnets: Vec<String>,
    security_group: String,
    kinds: BTreeMap<String, String>,
    pool_by_kind: BTreeMap<String, String>,
    metadata_base: String,
    sts_endpoint: String,
    ec2_endpoint: String,
    metadata_http: Client,
    aws_http: Client,
    creds: RwLock<Option<CachedAwsCreds>>,
}

impl Ec2Compute {
    pub fn new(settings: &Settings, region: &str) -> Result<Self, CloudError> {
        let endpoints = Ec2Endpoints {
            metadata_base: DEFAULT_METADATA_BASE.to_owned(),
            sts_endpoint: format!("https://sts.{region}.amazonaws.com"),
            ec2_endpoint: format!("https://ec2.{region}.amazonaws.com"),
        };
        Self::with_endpoints(settings, region, &endpoints)
    }

    pub fn with_endpoints(
        settings: &Settings,
        region: &str,
        endpoints: &Ec2Endpoints,
    ) -> Result<Self, CloudError> {
        let pools: Vec<_> = settings
            .pools
            .iter()
            .filter(|p| p.backend == Backend::Ec2 && p.region == region)
            .collect();
        let role_arn = settings
            .aws_role_arn
            .as_deref()
            .filter(|r| !r.is_empty())
            .ok_or_else(|| CloudError::Config("an ec2 pool and aws_role_arn are needed".into()))?;
        if pools.is_empty() {
            return Err(CloudError::Config(
                "an ec2 pool and aws_role_arn are needed".into(),
            ));
        }
        let subnets = settings
            .aws_subnets
            .get(region)
            .filter(|s| !s.is_empty())
            .cloned()
            .ok_or_else(|| CloudError::Config("aws_subnets missing for region".into()))?;
        let security_group = settings
            .aws_security_group
            .get(region)
            .filter(|g| !g.is_empty())
            .cloned()
            .ok_or_else(|| CloudError::Config("aws_security_group missing for region".into()))?;
        validate_endpoint(&endpoints.metadata_base, true)?;
        validate_endpoint(&endpoints.sts_endpoint, false)?;
        validate_endpoint(&endpoints.ec2_endpoint, false)?;
        let mut kinds = BTreeMap::new();
        let mut pool_by_kind = BTreeMap::new();
        for pool in pools {
            let machine_type = pool
                .machine_type
                .clone()
                .ok_or_else(|| CloudError::Config("ec2 pool missing machine_type".into()))?;
            pool_by_kind.insert(machine_type.clone(), pool.pool_id.clone());
            kinds.insert(pool.pool_id.clone(), machine_type);
        }
        Ok(Self {
            deployment: settings.deployment_name.clone(),
            role_arn: role_arn.to_owned(),
            region: region.to_owned(),
            subnets,
            security_group,
            kinds,
            pool_by_kind,
            metadata_base: endpoints.metadata_base.trim_end_matches('/').to_owned(),
            sts_endpoint: endpoints.sts_endpoint.trim_end_matches('/').to_owned(),
            ec2_endpoint: endpoints.ec2_endpoint.trim_end_matches('/').to_owned(),
            metadata_http: build_client(METADATA_CONNECT_TIMEOUT, METADATA_TIMEOUT)?,
            aws_http: build_client(AWS_CONNECT_TIMEOUT, AWS_TIMEOUT)?,
            creds: RwLock::new(None),
        })
    }

    async fn launch_impl(&self, request: &LaunchRequest) -> LaunchOutcome {
        let Some(kind) = self.kinds.get(&request.pool_id) else {
            return LaunchOutcome::NotAccepted {
                message: format!(
                    "there is no ec2 pool {} in {}",
                    request.pool_id, self.region
                ),
                allowance_full: false,
            };
        };
        let ami = match self.resolve_ami(request.image_digest.as_ref()).await {
            Ok(resolved) => resolved,
            Err(message) => {
                return LaunchOutcome::NotAccepted {
                    message,
                    allowance_full: false,
                };
            }
        };
        let user_data = build_user_data(request);
        for (index, subnet) in self.subnets.iter().enumerate() {
            let params = self.build_run_params(&ami, kind, (subnet, index), &user_data, request);
            match self.call_ec2(&params).await {
                Ok(root) => return parse_run_instances_root(&root),
                Err(err) if err.is_aws_error && NO_ROOM_CODES.contains(&err.code.as_str()) => {}
                Err(err) => return classify_run_error(&err),
            }
        }
        LaunchOutcome::NotAccepted {
            message: "no machine is free in any zone".into(),
            allowance_full: false,
        }
    }

    fn build_describe_images_params(&self, hex: &str, next_token: &str) -> Vec<(String, String)> {
        let mut params = vec![
            ("Action".to_owned(), "DescribeImages".to_owned()),
            ("Version".to_owned(), EC2_API_VERSION.to_owned()),
            ("Owner.1".to_owned(), "self".to_owned()),
            ("MaxResults".to_owned(), "1000".to_owned()),
            ("Filter.1.Name".to_owned(), format!("tag:{DEPLOYMENT_TAG}")),
            ("Filter.1.Value.1".to_owned(), self.deployment.clone()),
            ("Filter.2.Name".to_owned(), format!("tag:{IMAGE_TAG}")),
            ("Filter.2.Value.1".to_owned(), hex.to_owned()),
            ("Filter.3.Name".to_owned(), "state".to_owned()),
            ("Filter.3.Value.1".to_owned(), "available".to_owned()),
        ];
        if !next_token.is_empty() {
            params.push(("NextToken".to_owned(), next_token.to_owned()));
        }
        params
    }

    async fn resolve_ami(&self, digest: &str) -> Result<ResolvedAmi, String> {
        let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        let mut next_token = String::new();
        let mut seen = BTreeSet::new();
        let mut found: Vec<ResolvedAmi> = Vec::new();
        loop {
            let params = self.build_describe_images_params(hex, &next_token);
            let root = self
                .call_ec2(&params)
                .await
                .map_err(|err| format!("EC2 could not be asked for the image: {}", err.code))?;
            if root.name != "DescribeImagesResponse" {
                return Err("EC2 could not be asked for the image: UnexpectedRoot".into());
            }
            let images = root.child("imagesSet").ok_or_else(|| {
                "EC2 could not be asked for the image: MissingImagesSet".to_owned()
            })?;
            for item in images.children_named("item") {
                let id = item
                    .child_text("imageId")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "EC2 could not be asked for the image: InvalidXml".to_owned())?;
                found.push(ResolvedAmi {
                    image_id: id.to_owned(),
                    ebs_devices: extract_ebs_devices(item)?,
                });
            }
            let next = root.child_text("nextToken").unwrap_or("").to_owned();
            if next.is_empty() {
                break;
            }
            if !seen.insert(next.clone()) {
                return Err("EC2 could not be asked for the image: PaginationLoop".into());
            }
            next_token = next;
        }
        if found.len() != 1 {
            return Err(format!(
                "{} AMIs hold the pinned image, not exactly one",
                found.len()
            ));
        }
        found
            .into_iter()
            .next()
            .ok_or_else(|| "0 AMIs hold the pinned image, not exactly one".into())
    }

    fn build_run_params(
        &self,
        ami: &ResolvedAmi,
        kind: &str,
        subnet: (&str, usize),
        user_data: &str,
        request: &LaunchRequest,
    ) -> Vec<(String, String)> {
        let mut params = vec![
            ("Action".into(), "RunInstances".into()),
            ("Version".into(), EC2_API_VERSION.into()),
            ("ImageId".into(), ami.image_id.clone()),
            ("InstanceType".into(), kind.into()),
            ("MinCount".into(), "1".into()),
            ("MaxCount".into(), "1".into()),
            (
                "ClientToken".into(),
                self.client_token(request.worker_id.as_ref(), subnet.1),
            ),
            ("UserData".into(), user_data.into()),
            (
                "InstanceInitiatedShutdownBehavior".into(),
                "terminate".into(),
            ),
            ("MetadataOptions.HttpEndpoint".into(), "enabled".into()),
            ("MetadataOptions.HttpTokens".into(), "required".into()),
            ("MetadataOptions.HttpPutResponseHopLimit".into(), "1".into()),
            ("NetworkInterface.1.DeviceIndex".into(), "0".into()),
            ("NetworkInterface.1.SubnetId".into(), subnet.0.into()),
            (
                "NetworkInterface.1.SecurityGroupId.1".into(),
                self.security_group.clone(),
            ),
            (
                "NetworkInterface.1.AssociatePublicIpAddress".into(),
                "true".into(),
            ),
        ];
        for (idx, device) in ami.ebs_devices.iter().enumerate() {
            let n = idx + 1;
            params.push((format!("BlockDeviceMapping.{n}.DeviceName"), device.clone()));
            params.push((
                format!("BlockDeviceMapping.{n}.Ebs.DeleteOnTermination"),
                "true".into(),
            ));
        }
        append_tag_specs(
            &mut params,
            &self.deployment,
            &request.pool_id,
            request.worker_id.as_ref(),
        );
        params
    }

    async fn list_active_impl(&self) -> Result<Listing, ListError> {
        let looked_at = UtcTime::now();
        let filters = vec![(
            format!("tag:{DEPLOYMENT_TAG}"),
            vec![self.deployment.clone()],
        )];
        let mut machines: BTreeMap<String, Machine> = BTreeMap::new();
        let mut shutting_down: BTreeMap<String, Machine> = BTreeMap::new();
        let mut over: Vec<Ec2Instance> = Vec::new();
        let mut next_token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = match self.describe_instances_page(&filters, &next_token).await {
                Ok(page) => page,
                Err(err) => {
                    return Err(self.build_list_error(
                        &format!("incomplete list: {}", err.code),
                        machines,
                        over,
                    ));
                }
            };
            if let Err(err) = self
                .ingest_active_page(page.items, &mut machines, &mut shutting_down, &mut over)
                .await
            {
                return Err(self.build_list_error(&err, machines, over));
            }
            if page.next_token.is_empty() {
                break;
            }
            if !seen.insert(page.next_token.clone()) {
                return Err(self.build_list_error(
                    "incomplete list: PaginationLoop",
                    machines,
                    over,
                ));
            }
            next_token = page.next_token;
        }
        Ok(Listing {
            machines: machines.into_values().collect(),
            looked_at,
            shutting_down: shutting_down.into_values().collect(),
        })
    }

    async fn ingest_active_page(
        &self,
        items: Vec<Result<Ec2Instance, Ec2Error>>,
        machines: &mut BTreeMap<String, Machine>,
        shutting_down: &mut BTreeMap<String, Machine>,
        over: &mut Vec<Ec2Instance>,
    ) -> Result<(), String> {
        for item in items {
            let inst = item.map_err(|err| format!("incomplete list: {}", err.code))?;
            if !self.has_deployment_tag(&inst) {
                return Err(format!("without our tag: {}", inst.instance_id));
            }
            if inst.state == "terminated" {
                if self.to_machine(&inst, None).is_ok() {
                    machines.remove(&inst.instance_id);
                    shutting_down.remove(&inst.instance_id);
                    over.push(inst);
                }
                continue;
            }
            if matches!(inst.state.as_str(), "stopping" | "stopped")
                && let Err(err) = self.terminate_instance(&inst.instance_id).await
            {
                eprintln!(
                    "brender-cloud: ec2 active-list terminate failed: {}",
                    err.code
                );
            }
            let Ok(machine) = self.to_machine(&inst, None) else {
                return Err("incomplete list: ValueError".into());
            };
            if inst.state == "shutting-down" {
                machines.remove(&inst.instance_id);
                shutting_down.insert(inst.instance_id.clone(), machine);
                over.push(inst);
            } else {
                shutting_down.remove(&inst.instance_id);
                machines.insert(inst.instance_id.clone(), machine);
            }
        }
        Ok(())
    }

    async fn find_impl(&self, worker_id: &WorkerId) -> ComputeLookup {
        let looked_at = UtcTime::now();
        let mut found: BTreeMap<String, Machine> = BTreeMap::new();
        let mut saw = false;
        if let Err(reason) = self.find_by_tags(worker_id, &mut found, &mut saw).await {
            return ComputeLookup::CouldNotLook {
                reason,
                saw_a_machine: saw,
            };
        }
        if let Err(reason) = self.find_by_tokens(worker_id, &mut found, &mut saw).await {
            return ComputeLookup::CouldNotLook {
                reason,
                saw_a_machine: saw,
            };
        }
        if let Some(best) = found.into_values().min_by_key(what_matters_first) {
            return ComputeLookup::Found(best);
        }
        ComputeLookup::NotThere { looked_at }
    }

    async fn find_by_tags(
        &self,
        worker_id: &WorkerId,
        found: &mut BTreeMap<String, Machine>,
        saw: &mut bool,
    ) -> Result<(), String> {
        let filters = vec![
            (
                format!("tag:{DEPLOYMENT_TAG}"),
                vec![self.deployment.clone()],
            ),
            (
                format!("tag:{WORKER_TAG}"),
                vec![worker_id.as_ref().to_owned()],
            ),
        ];
        let mut next_token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = self
                .describe_instances_page(&filters, &next_token)
                .await
                .map_err(|err| format!("incomplete list: {}", err.code))?;
            for item in page.items {
                let inst = item.map_err(|err| format!("incomplete list: {}", err.code))?;
                *saw = true;
                if !self.has_deployment_tag(&inst) {
                    return Err(format!("without our tag: {}", inst.instance_id));
                }
                let machine = self
                    .to_machine(&inst, None)
                    .map_err(|_| "incomplete list: ValueError".to_owned())?;
                found.insert(inst.instance_id, machine);
            }
            if page.next_token.is_empty() {
                return Ok(());
            }
            if !seen.insert(page.next_token.clone()) {
                return Err("incomplete list: PaginationLoop".into());
            }
            next_token = page.next_token;
        }
    }

    async fn find_by_tokens(
        &self,
        worker_id: &WorkerId,
        found: &mut BTreeMap<String, Machine>,
        saw: &mut bool,
    ) -> Result<(), String> {
        let tokens: Vec<String> = (0..self.subnets.len())
            .map(|n| self.client_token(worker_id.as_ref(), n))
            .collect();
        let filters = vec![("client-token".to_owned(), tokens)];
        let mut next_token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = self
                .describe_instances_page(&filters, &next_token)
                .await
                .map_err(|err| format!("incomplete list: {}", err.code))?;
            for item in page.items {
                let inst = item.map_err(|err| format!("incomplete list: {}", err.code))?;
                *saw = true;
                let ours = self.has_deployment_tag(&inst);
                if !ours && !matches!(inst.state.as_str(), "shutting-down" | "terminated") {
                    return Err(format!("without our tag: {}", inst.instance_id));
                }
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    found.entry(inst.instance_id.clone())
                {
                    let machine = self
                        .to_machine(&inst, Some(worker_id))
                        .map_err(|_| "incomplete list: ValueError".to_owned())?;
                    slot.insert(machine);
                }
            }
            if page.next_token.is_empty() {
                return Ok(());
            }
            if !seen.insert(page.next_token.clone()) {
                return Err("incomplete list: PaginationLoop".into());
            }
            next_token = page.next_token;
        }
    }

    async fn cancel_impl(&self, execution_id: &str) {
        let filters = vec![("instance-id".to_owned(), vec![execution_id.to_owned()])];
        let mut next_token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = match self.describe_instances_page(&filters, &next_token).await {
                Ok(page) => page,
                Err(err) => {
                    eprintln!("brender-cloud: ec2 cancel failed: {}", err.code);
                    return;
                }
            };
            let owned = page.items.into_iter().any(|item| {
                item.is_ok_and(|inst| inst.instance_id == execution_id && self.is_ours(&inst))
            });
            if owned {
                if let Err(err) = self.terminate_instance(execution_id).await {
                    eprintln!("brender-cloud: ec2 cancel failed: {}", err.code);
                }
                return;
            }
            if page.next_token.is_empty() {
                eprintln!("brender-cloud: ec2 cancel skipped: instance not owned by deployment");
                return;
            }
            if !seen.insert(page.next_token.clone()) {
                eprintln!("brender-cloud: ec2 cancel failed: PaginationLoop");
                return;
            }
            next_token = page.next_token;
        }
    }

    async fn terminate_instance(&self, instance_id: &str) -> Result<(), Ec2Error> {
        let params = vec![
            ("Action".to_owned(), "TerminateInstances".to_owned()),
            ("Version".to_owned(), EC2_API_VERSION.to_owned()),
            ("InstanceId.1".to_owned(), instance_id.to_owned()),
        ];
        let _ = self.call_ec2(&params).await?;
        Ok(())
    }

    async fn describe_instances_page(
        &self,
        filters: &[(String, Vec<String>)],
        next_token: &str,
    ) -> Result<InstancesPage, Ec2Error> {
        let mut params = vec![
            ("Action".to_owned(), "DescribeInstances".to_owned()),
            ("Version".to_owned(), EC2_API_VERSION.to_owned()),
            ("MaxResults".to_owned(), "1000".to_owned()),
        ];
        for (idx, (name, values)) in filters.iter().enumerate() {
            let n = idx + 1;
            params.push((format!("Filter.{n}.Name"), name.clone()));
            for (v_idx, val) in values.iter().enumerate() {
                let vn = v_idx + 1;
                params.push((format!("Filter.{n}.Value.{vn}"), val.clone()));
            }
        }
        if !next_token.is_empty() {
            params.push(("NextToken".to_owned(), next_token.to_owned()));
        }
        let root = self.call_ec2(&params).await?;
        parse_instances_page(&root)
    }

    async fn call_ec2(&self, params: &[(String, String)]) -> Result<XmlNode, Ec2Error> {
        let creds = self.aws_credentials().await?;
        let body = encode_form_params(params);
        let url = format!("{}/", self.ec2_endpoint);
        let parsed = Url::parse(&url).map_err(|_| Ec2Error::transport("InvalidUrl"))?;
        let now = UtcTime::now();
        let signed = sign_aws_v4(&SigV4Request {
            method: "POST",
            url: &parsed,
            payload: body.as_bytes(),
            content_type: Some("application/x-www-form-urlencoded; charset=utf-8"),
            creds: &creds,
            region: &self.region,
            service: "ec2",
            now,
        })
        .map_err(|_| Ec2Error::transport("SigningError"))?;
        let mut req = self
            .aws_http
            .post(url)
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .header("X-Amz-Date", &signed.amz_date)
            .header("Authorization", &signed.authorization);
        if let Some(tok) = &signed.security_token {
            req = req.header("X-Amz-Security-Token", tok);
        }
        let resp = req
            .body(body)
            .send()
            .await
            .map_err(|err| Ec2Error::transport(classify_reqwest_error(&err)))?;
        let status = resp.status();
        let raw = read_bounded(resp, MAX_EC2_XML_BYTES)
            .await
            .map_err(Ec2Error::transport)?;
        let root = xml::parse_bytes(&raw).map_err(|_| Ec2Error::transport("XmlParseError"))?;
        if !status.is_success() {
            if let Some(code) = extract_aws_error_code(&root) {
                return Err(Ec2Error::aws(&code));
            }
            return Err(Ec2Error::transport(&format!("HTTP {}", status.as_u16())));
        }
        Ok(root)
    }

    async fn aws_credentials(&self) -> Result<AwsCredentials, Ec2Error> {
        let now = UtcTime::now();
        {
            let guard = self.creds.read().await;
            if let Some(cached) = guard.as_ref()
                && now < cached.renew_at
            {
                return Ok(cached.creds.clone());
            }
        }
        let mut guard = self.creds.write().await;
        let now = UtcTime::now();
        if let Some(cached) = guard.as_ref()
            && now < cached.renew_at
        {
            return Ok(cached.creds.clone());
        }
        let oidc = self.fetch_metadata_identity().await?;
        let fetched = self.assume_role_with_web_identity(&oidc).await?;
        let creds = fetched.creds.clone();
        *guard = Some(fetched);
        Ok(creds)
    }

    async fn fetch_metadata_identity(&self) -> Result<String, Ec2Error> {
        let url = format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/identity?audience={}&format=full",
            self.metadata_base,
            uri_encode(DEFAULT_AUDIENCE, true)
        );
        let resp = self
            .metadata_http
            .get(url)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|err| Ec2Error::transport(classify_reqwest_error(&err)))?;
        if !resp.status().is_success() {
            return Err(Ec2Error::transport(&format!(
                "HTTP {}",
                resp.status().as_u16()
            )));
        }
        let text = read_text_bounded(resp, MAX_AUTH_XML_BYTES)
            .await
            .map_err(Ec2Error::transport)?
            .trim()
            .to_owned();
        if text.is_empty() {
            return Err(Ec2Error::transport("EmptyIdentityToken"));
        }
        Ok(text)
    }

    async fn assume_role_with_web_identity(&self, token: &str) -> Result<CachedAwsCreds, Ec2Error> {
        let params = vec![
            ("Action".to_owned(), "AssumeRoleWithWebIdentity".to_owned()),
            ("Version".to_owned(), STS_API_VERSION.to_owned()),
            ("RoleArn".to_owned(), self.role_arn.clone()),
            (
                "RoleSessionName".to_owned(),
                format!("{}-api", self.deployment),
            ),
            ("WebIdentityToken".to_owned(), token.to_owned()),
        ];
        let body = encode_form_params(&params);
        let resp = self
            .aws_http
            .post(format!("{}/", self.sts_endpoint))
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .body(body)
            .send()
            .await
            .map_err(|err| Ec2Error::transport(classify_reqwest_error(&err)))?;
        let status = resp.status();
        let raw = read_bounded(resp, MAX_AUTH_XML_BYTES)
            .await
            .map_err(Ec2Error::transport)?;
        let root = xml::parse_bytes(&raw).map_err(|_| Ec2Error::transport("XmlParseError"))?;
        if !status.is_success() {
            if let Some(code) = extract_aws_error_code(&root) {
                return Err(Ec2Error::aws(&code));
            }
            return Err(Ec2Error::transport(&format!("HTTP {}", status.as_u16())));
        }
        parse_sts_credentials(&root)
    }

    fn has_deployment_tag(&self, inst: &Ec2Instance) -> bool {
        inst.tags
            .get(DEPLOYMENT_TAG)
            .is_some_and(|v| v == &self.deployment)
    }

    fn is_ours(&self, inst: &Ec2Instance) -> bool {
        static TOKEN_SUFFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
        if self.has_deployment_tag(inst) {
            return true;
        }
        let prefix = format!("{}-", self.deployment);
        let Some(suffix) = inst.client_token.strip_prefix(&prefix) else {
            return false;
        };
        TOKEN_SUFFIX_RE
            .get_or_init(|| Regex::new(r"^wrk-[a-z2-7]{20}-[0-9]+$").ok())
            .as_ref()
            .is_some_and(|re| re.is_match(suffix))
    }

    fn client_token(&self, worker_id: &str, subnet_index: usize) -> String {
        format!("{}-{worker_id}-{subnet_index}", self.deployment)
    }

    fn to_machine(
        &self,
        inst: &Ec2Instance,
        fallback_worker: Option<&WorkerId>,
    ) -> Result<Machine, &'static str> {
        let fallback_pool = self
            .pool_by_kind
            .get(&inst.instance_type)
            .map_or("", String::as_str);
        instance_to_machine(inst, fallback_worker, fallback_pool)
    }

    fn build_list_error(
        &self,
        message: &str,
        machines: BTreeMap<String, Machine>,
        over: Vec<Ec2Instance>,
    ) -> ListError {
        let mut seen: Vec<Machine> = machines.into_values().collect();
        for inst in over {
            if let Ok(m) = self.to_machine(&inst, None) {
                seen.push(m);
            }
        }
        if seen.is_empty() {
            ListError::CouldNotLook(message.to_owned())
        } else {
            ListError::Partial {
                machines: seen,
                message: message.to_owned(),
            }
        }
    }
}

impl Compute for Ec2Compute {
    fn forgets_after(&self) -> Option<Duration> {
        Some(FORGETS_AFTER)
    }

    fn launch<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, LaunchOutcome> {
        Box::pin(self.launch_impl(request))
    }

    fn list_active(&self) -> BoxFuture<'_, Result<Listing, ListError>> {
        Box::pin(self.list_active_impl())
    }

    fn find<'a>(&'a self, worker_id: &'a WorkerId) -> BoxFuture<'a, ComputeLookup> {
        Box::pin(self.find_impl(worker_id))
    }

    fn cancel<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(self.cancel_impl(execution_id))
    }
}

struct InstancesPage {
    items: Vec<Result<Ec2Instance, Ec2Error>>,
    next_token: String,
}

struct Ec2Instance {
    instance_id: String,
    instance_type: String,
    state: String,
    launch_time: Option<String>,
    state_reason_code: String,
    transition_reason: String,
    client_token: String,
    tags: BTreeMap<String, String>,
}

fn parse_instances_page(root: &XmlNode) -> Result<InstancesPage, Ec2Error> {
    if root.name != "DescribeInstancesResponse" {
        return Err(Ec2Error::transport("UnexpectedRoot"));
    }
    let res_set = root
        .child("reservationSet")
        .ok_or_else(|| Ec2Error::transport("MissingReservationSet"))?;
    let mut items = Vec::new();
    for reservation in res_set.children_named("item") {
        let Some(inst_set) = reservation.child("instancesSet") else {
            items.push(Err(Ec2Error::transport("MissingInstancesSet")));
            continue;
        };
        for item in inst_set.children_named("item") {
            items.push(parse_instance_node(item));
        }
    }
    let next_token = root.child_text("nextToken").unwrap_or("").to_owned();
    Ok(InstancesPage { items, next_token })
}

fn parse_instance_node(item: &XmlNode) -> Result<Ec2Instance, Ec2Error> {
    let instance_id = item
        .child_text("instanceId")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Ec2Error::transport("MissingInstanceId"))?
        .to_owned();
    let instance_type = item.child_text("instanceType").unwrap_or("").to_owned();
    let state = item
        .child("instanceState")
        .and_then(|s| s.child_text("name"))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Ec2Error::transport("MissingInstanceState"))?
        .to_owned();
    let launch_time = item
        .child_text("launchTime")
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let state_reason_code = item
        .child("stateReason")
        .and_then(|r| r.child_text("code"))
        .unwrap_or("")
        .to_owned();
    let transition_reason = item
        .child_text("reason")
        .or_else(|| item.child_text("stateTransitionReason"))
        .unwrap_or("")
        .to_owned();
    let client_token = item.child_text("clientToken").unwrap_or("").to_owned();
    let mut tags = BTreeMap::new();
    if let Some(tag_set) = item.child("tagSet") {
        for tag in tag_set.children_named("item") {
            if let (Some(k), Some(v)) = (tag.child_text("key"), tag.child_text("value")) {
                tags.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    Ok(Ec2Instance {
        instance_id,
        instance_type,
        state,
        launch_time,
        state_reason_code,
        transition_reason,
        client_token,
        tags,
    })
}

fn instance_to_machine(
    inst: &Ec2Instance,
    fallback_worker: Option<&WorkerId>,
    fallback_pool: &str,
) -> Result<Machine, &'static str> {
    let launched = inst
        .launch_time
        .as_deref()
        .ok_or("missing LaunchTime")?
        .parse::<UtcTime>()
        .map_err(|_| "invalid LaunchTime")?;
    let mut times = ProviderTimes::new();
    times.insert("LaunchTime".into(), launched);
    let never_ran = NEVER_RAN_CODES.contains(&inst.state_reason_code.as_str());
    let halted = matches!(inst.state.as_str(), "stopping" | "stopped");
    let over = matches!(inst.state.as_str(), "shutting-down" | "terminated");
    let (state, started_at, ended_at) = if inst.state == "pending" || (halted && never_ran) {
        (MachineState::Pending, None, None)
    } else if inst.state == "running" || halted {
        (MachineState::Running, Some(launched), None)
    } else if over {
        let parsed = parse_transition_time(&inst.transition_reason);
        if let Some(t) = parsed {
            times.insert("StateTransitionReason".into(), t);
        }
        let ended = parsed.unwrap_or_else(UtcTime::now).max(launched);
        let started = if never_ran { None } else { Some(launched) };
        (MachineState::Ended, started, Some(ended))
    } else {
        return Err("unknown EC2 state");
    };
    let worker_id = match inst.tags.get(WORKER_TAG) {
        Some(raw) => WorkerId::try_from(raw.as_str()).ok(),
        None => fallback_worker.cloned(),
    };
    let pool_id = inst
        .tags
        .get(POOL_TAG)
        .filter(|v| !v.is_empty())
        .map_or(fallback_pool, String::as_str)
        .to_owned();
    Machine::new(MachineFields {
        execution_id: inst.instance_id.clone(),
        worker_id,
        pool_id,
        state,
        created_at: launched,
        started_at,
        ended_at,
        provider_times: times,
    })
    .map_err(|_| "invalid machine invariant")
}

fn parse_transition_time(reason: &str) -> Option<UtcTime> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"\((\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) (?:GMT|UTC)\)").ok())
        .as_ref()?;
    let caps = re.captures(reason)?;
    let raw = caps.get(1)?.as_str();
    let iso = format!("{}Z", raw.replace(' ', "T"));
    iso.parse::<UtcTime>().ok()
}

fn parse_sts_credentials(root: &XmlNode) -> Result<CachedAwsCreds, Ec2Error> {
    if root.name != "AssumeRoleWithWebIdentityResponse" {
        return Err(Ec2Error::transport("UnexpectedStsRoot"));
    }
    let creds_node = root
        .child("AssumeRoleWithWebIdentityResult")
        .and_then(|r| r.child("Credentials"))
        .ok_or_else(|| Ec2Error::transport("MissingStsCredentials"))?;
    let access_key_id = creds_node
        .child_text("AccessKeyId")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Ec2Error::transport("MissingAccessKeyId"))?
        .to_owned();
    let secret = creds_node
        .child_text("SecretAccessKey")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Ec2Error::transport("MissingSecretAccessKey"))?
        .to_owned();
    let session = creds_node
        .child_text("SessionToken")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Ec2Error::transport("MissingSessionToken"))?
        .to_owned();
    let exp_raw = creds_node
        .child_text("Expiration")
        .ok_or_else(|| Ec2Error::transport("MissingExpiration"))?;
    let expiration: UtcTime = exp_raw
        .parse()
        .map_err(|_| Ec2Error::transport("InvalidExpiration"))?;
    let renew_at = expiration
        .checked_sub(Duration::from_secs(
            u64::try_from(RENEW_BEFORE_SECONDS).unwrap_or(600),
        ))
        .unwrap_or(expiration);
    Ok(CachedAwsCreds {
        creds: AwsCredentials {
            access_key_id,
            secret_access_key: Secret::new(secret),
            session_token: Some(Secret::new(session)),
        },
        renew_at,
    })
}

fn extract_aws_error_code(root: &XmlNode) -> Option<String> {
    root.child("Errors")
        .and_then(|errs| errs.child("Error"))
        .and_then(|err| err.child_text("Code"))
        .or_else(|| root.child("Error").and_then(|err| err.child_text("Code")))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn sanitize_aws_code(code: &str) -> &str {
    if NO_ROOM_CODES.contains(&code)
        || REFUSAL_CODES.contains(&code)
        || KNOWN_TRANSIENT_AWS_CODES.contains(&code)
    {
        code
    } else {
        "UnknownAwsError"
    }
}

fn extract_ebs_devices(image_item: &XmlNode) -> Result<Vec<String>, String> {
    let bdm = image_item.child("blockDeviceMapping").ok_or_else(|| {
        "EC2 could not be asked for the image: missing blockDeviceMapping".to_owned()
    })?;
    let mut devices = Vec::new();
    for item in bdm.children_named("item") {
        if item.child("ebs").is_some() {
            let name = item
                .child_text("deviceName")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "EC2 could not be asked for the image: EBS device missing deviceName".to_owned()
                })?;
            devices.push(name.to_owned());
        }
    }
    Ok(devices)
}

fn extract_launched_instance_id(root: &XmlNode) -> Option<String> {
    if root.name != "RunInstancesResponse" {
        return None;
    }
    root.child("instancesSet")
        .and_then(|set| set.child("item"))
        .and_then(|item| item.child_text("instanceId"))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn build_user_data(request: &LaunchRequest) -> String {
    let raw = format!(
        "BRENDER_WORKER_ID={}\nBRENDER_START_TOKEN={}\nBRENDER_API_URL={}\nBRENDER_HARD_STOP_SECONDS={}\n",
        request.worker_id,
        request.start_token.expose(),
        request.api_url,
        request.timeout_seconds
    );
    STANDARD.encode(raw.as_bytes())
}

fn append_tag_specs(
    params: &mut Vec<(String, String)>,
    deployment: &str,
    pool_id: &str,
    worker_id: &str,
) {
    let tags = [
        (DEPLOYMENT_TAG, deployment),
        (POOL_TAG, pool_id),
        (WORKER_TAG, worker_id),
    ];
    for (spec_idx, resource_type) in ["instance", "volume"].iter().enumerate() {
        let s = spec_idx + 1;
        params.push((
            format!("TagSpecification.{s}.ResourceType"),
            (*resource_type).to_owned(),
        ));
        for (tag_idx, (key, val)) in tags.iter().enumerate() {
            let t = tag_idx + 1;
            params.push((
                format!("TagSpecification.{s}.Tag.{t}.Key"),
                (*key).to_owned(),
            ));
            params.push((
                format!("TagSpecification.{s}.Tag.{t}.Value"),
                (*val).to_owned(),
            ));
        }
    }
}

fn encode_form_params(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, true), uri_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_run_instances_root(root: &XmlNode) -> LaunchOutcome {
    match extract_launched_instance_id(root) {
        Some(id) => LaunchOutcome::Accepted(id),
        None => LaunchOutcome::Unclear("no clear answer to the start: InvalidResponse".into()),
    }
}

fn classify_run_error(err: &Ec2Error) -> LaunchOutcome {
    if err.is_aws_error && REFUSAL_CODES.contains(&err.code.as_str()) {
        return LaunchOutcome::NotAccepted {
            message: format!("EC2 refused the start: {}", err.code),
            allowance_full: err.code == "VcpuLimitExceeded",
        };
    }
    LaunchOutcome::Unclear(format!("no clear answer to the start: {}", err.code))
}

pub fn sign_aws_v4(req: &SigV4Request<'_>) -> Result<SigV4Headers, CloudError> {
    let host = format_host_header(req.url)?;
    let (date_stamp, amz_date) = format_aws_timestamps(req.now);
    let canonical_uri = canonical_uri_path(req.url.path());
    let canonical_query = canonical_query_string(req.url.query());
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    headers.insert("host".into(), host);
    headers.insert("x-amz-date".into(), amz_date.clone());
    if let Some(ct) = req.content_type {
        headers.insert("content-type".into(), normalize_header_value(ct));
    }
    if let Some(token) = &req.creds.session_token {
        headers.insert(
            "x-amz-security-token".into(),
            normalize_header_value(token.expose()),
        );
    }
    let mut canonical_headers = String::new();
    for (k, v) in &headers {
        let _ = writeln!(canonical_headers, "{k}:{v}");
    }
    let signed_headers = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let payload_hash = sha256_hex(req.payload);
    let canonical_request = format!(
        "{}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        req.method
    );
    let canonical_request_hash = sha256_hex(canonical_request.as_bytes());
    let scope = format!("{date_stamp}/{}/{}/aws4_request", req.region, req.service);
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{canonical_request_hash}");
    let signing_key = derive_signing_key(
        req.creds.secret_access_key.expose(),
        &date_stamp,
        req.region,
        req.service,
    );
    let sig_tag = hmac_sha256(&signing_key, string_to_sign.as_bytes());
    let signature = encode_lower(&sig_tag);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        req.creds.access_key_id
    );
    Ok(SigV4Headers {
        authorization,
        amz_date,
        security_token: req.creds.session_token.as_ref().map(|s| s.expose().clone()),
        signed_headers,
        canonical_request_hash,
        signature,
    })
}

fn derive_signing_key(secret: &str, date_stamp: &str, region: &str, service: &str) -> Vec<u8> {
    let k_secret = format!("AWS4{secret}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let signing_key = hmac::Key::new(HMAC_SHA256, key);
    hmac::sign(&signing_key, data).as_ref().to_vec()
}

fn format_host_header(url: &Url) -> Result<String, CloudError> {
    let host = url
        .host_str()
        .ok_or_else(|| CloudError::Config("URL missing host".into()))?;
    let default_port = match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    match url.port() {
        Some(port) if Some(port) != default_port => Ok(format!("{host}:{port}")),
        _ => Ok(host.to_owned()),
    }
}

fn format_aws_timestamps(now: UtcTime) -> (String, String) {
    let dt = jiff::tz::TimeZone::UTC.to_datetime(now);
    let date_stamp = format!("{:04}{:02}{:02}", dt.year(), dt.month(), dt.day());
    let amz_date = format!(
        "{date_stamp}T{:02}{:02}{:02}Z",
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    (date_stamp, amz_date)
}

fn canonical_uri_path(path: &str) -> String {
    if path.is_empty() {
        return "/".into();
    }
    path.split('/')
        .map(|seg| uri_encode(seg, true))
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_query_string(query: Option<&str>) -> String {
    let Some(q) = query else {
        return String::new();
    };
    if q.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = q
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (raw_k, raw_v) = part.split_once('=').unwrap_or((part, ""));
            let k = percent_decode_literal_plus(raw_k);
            let v = percent_decode_literal_plus(raw_v);
            (uri_encode(&k, true), uri_encode(&v, true))
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_decode_literal_plus(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while let Some(&b) = bytes.get(idx) {
        if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(idx + 1), bytes.get(idx + 2))
            && let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo))
        {
            out.push((h << 4) | l);
            idx += 3;
            continue;
        }
        out.push(b);
        idx += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalize_header_value(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "Timeout"
    } else if err.is_connect() {
        "ConnectError"
    } else {
        "TransportError"
    }
}
