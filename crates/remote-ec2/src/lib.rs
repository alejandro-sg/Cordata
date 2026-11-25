//! `remote-ec2` (L3): a Cordata box on EC2 (harness RFC R1; R-01, R-02, R-07).
//!
//! * [`plan`] is pure: from a [`BoxSpec`] it gives every resource, its tags, the request that would launch it, and the
//!   cost per running hour and per stopped month. It calls nothing.
//! * [`ProvisionPlan::confirm`] is the person's yes, after seeing the cost; [`Ec2Provisioner::apply`] takes only a
//!   [`ConfirmedPlan`], so nothing is spent before the cost was shown.
//! * The instance has no instance profile, IMDSv2 with hop limit 1 and then no metadata endpoint at all, encrypted
//!   gp3, and `InstanceInitiatedShutdownBehavior=stop` (the box stops itself; it never needs an AWS credential).
//! * Everything it manages carries the tag `cordata=harness`; [`iam::policy`] is the tag-fenced policy for the
//!   provisioner principal (to check against the Service Authorization Reference before R1 ships).
//! * [`Ec2Api`] is the seam: `sdk::Ec2Sdk` (feature `aws`) is the AWS SDK adapter, with credentials from the laptop
//!   Keychain or SSO, never the box; the tests drive a fake.

pub mod iam;
pub mod launch;
mod provisioner;
pub mod wake;
#[cfg(feature = "aws")]
pub mod sdk;

pub use provisioner::{BoxRecord, Ec2Provisioner, ProvisionError};

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The tag every resource carries, and the only one the provisioner may act on.
pub const TAG_KEY: &str = "cordata";
pub const TAG_VALUE: &str = "harness";

/// USD per hour on demand, by region and type, with the AMI architecture each type needs (third-party trackers; to
/// be confirmed against the account's price list). A region or type not listed is refused: no cost, no plan.
const PRICES: &[(&str, &str, f64, &str)] = &[("us-east-1", "t4g.medium", 0.0336, "arm64"), ("us-east-1", "t3a.medium", 0.0376, "amd64")];
/// A public IPv4 address, per hour while running.
pub const IPV4_PER_HOUR: f64 = 0.005;
/// gp3, per GB-month.
pub const GP3_PER_GB_MONTH: f64 = 0.08;

/// How the AMI is chosen: by owner and name, never a hard-coded id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmiFilter {
    pub owner: String,
    pub name: String,
}

impl Default for AmiFilter {
    /// Debian 13 arm64 (owner id unverified until R1's manual check).
    fn default() -> Self {
        Self { owner: "136693071363".into(), name: "debian-13-arm64-*".into() }
    }
}

/// What the person asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxSpec {
    pub name: String,
    pub region: String,
    pub instance_type: String,
    pub disk_gb: u32,
    /// Created once by the person with admin credentials, with no inbound rules.
    pub security_group_id: String,
    pub subnet_id: Option<String>,
    pub ami: AmiFilter,
    pub idle_stop_min: u32,
    /// Where the box fetches Cordata's musl binaries, and their pinned SHA-256.
    pub binaries_url: String,
    pub binaries_sha256: String,
}

impl BoxSpec {
    pub fn new(name: &str, region: &str, security_group_id: &str, binaries_url: &str, binaries_sha256: &str) -> Self {
        Self {
            name: name.into(),
            region: region.into(),
            instance_type: "t4g.medium".into(),
            disk_gb: 30,
            security_group_id: security_group_id.into(),
            subnet_id: None,
            ami: AmiFilter::default(),
            idle_stop_min: 15,
            binaries_url: binaries_url.into(),
            binaries_sha256: binaries_sha256.into(),
        }
    }
}

/// IMDS settings at launch: tokens required, one hop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetadataOptions {
    pub http_tokens_required: bool,
    pub hop_limit: u8,
    pub endpoint_enabled: bool,
}

/// What `RunInstances` is asked for: everything the box is, and nothing it may not have.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaunchRequest {
    pub image_id: String,
    pub instance_type: String,
    pub security_group_ids: Vec<String>,
    pub subnet_id: Option<String>,
    /// Always `None`: the box has no AWS identity.
    pub iam_instance_profile: Option<String>,
    pub metadata: MetadataOptions,
    pub shutdown_behavior: String,
    pub disk_gb: u32,
    pub disk_encrypted: bool,
    pub disk_type: String,
    pub tags: Vec<(String, String)>,
    pub user_data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cost {
    pub per_running_hour: f64,
    pub per_stopped_month: f64,
    /// A month with 100 running hours, the estimate `remote init` leads with.
    pub at_100_hours: f64,
}

/// The pure result of [`plan`]: what would be launched and what it costs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProvisionPlan {
    pub spec: BoxSpec,
    pub resources: Vec<String>,
    pub tags: Vec<(String, String)>,
    pub cost: Cost,
    /// The launch, with the user data still holding the Tailscale key placeholder (filled at apply).
    pub launch: LaunchRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    UnknownPrice(String),
    Invalid(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPrice(t) => write!(f, "no price for {t}: refusing to plan a cost it cannot show"),
            Self::Invalid(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for PlanError {}

fn round(v: f64) -> f64 {
    (v * 1e4).round() / 1e4
}

/// Pure: what would be launched for `spec`, and what it costs. No API call.
pub fn plan(spec: &BoxSpec) -> Result<ProvisionPlan, PlanError> {
    let (price, arch) = PRICES
        .iter()
        .find(|(r, t, _, _)| *r == spec.region && *t == spec.instance_type)
        .map(|(_, _, p, a)| (*p, *a))
        .ok_or_else(|| PlanError::UnknownPrice(format!("{} in {}", spec.instance_type, spec.region)))?;
    if !spec.ami.name.contains(arch) {
        return Err(PlanError::Invalid(format!("{} needs an {arch} image; the AMI filter {} is not one", spec.instance_type, spec.ami.name)));
    }
    let name_ok = (1..=40).contains(&spec.name.len()) && spec.name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !name_ok {
        return Err(PlanError::Invalid("a box name is 1-40 of a-z 0-9 -".into()));
    }
    if !spec.security_group_id.starts_with("sg-") {
        return Err(PlanError::Invalid("a security group id (sg-…) created with no inbound rules is required".into()));
    }
    if spec.binaries_sha256.len() != 64 || !spec.binaries_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PlanError::Invalid("the binaries need a pinned SHA-256".into()));
    }
    if !spec.binaries_url.starts_with("https://") {
        return Err(PlanError::Invalid("the binaries are fetched over https only".into()));
    }
    if !(8..=200).contains(&spec.disk_gb) {
        return Err(PlanError::Invalid("disk: 8-200 GB".into()));
    }
    let tags = vec![(TAG_KEY.to_owned(), TAG_VALUE.to_owned()), ("Name".to_owned(), format!("cordata-{}", spec.name))];
    let per_running_hour = round(price + IPV4_PER_HOUR);
    let per_stopped_month = round(f64::from(spec.disk_gb) * GP3_PER_GB_MONTH);
    let cost = Cost { per_running_hour, per_stopped_month, at_100_hours: round(per_running_hour * 100.0 + per_stopped_month) };
    let launch = LaunchRequest {
        image_id: String::new(),
        instance_type: spec.instance_type.clone(),
        security_group_ids: vec![spec.security_group_id.clone()],
        subnet_id: spec.subnet_id.clone(),
        iam_instance_profile: None,
        metadata: MetadataOptions { http_tokens_required: true, hop_limit: 1, endpoint_enabled: true },
        shutdown_behavior: "stop".into(),
        disk_gb: spec.disk_gb,
        disk_encrypted: true,
        disk_type: "gp3".into(),
        tags: tags.clone(),
        user_data: launch::script(spec, launch::TAILSCALE_KEY_PLACEHOLDER),
    };
    let resources = vec![
        format!("ec2 {} · {} · {} GB gp3 encrypted · {}", spec.instance_type, spec.ami.name, spec.disk_gb, spec.region),
        format!("security group {} (yours, no inbound rules)", spec.security_group_id),
        "no instance profile · IMDSv2, hop limit 1, then metadata disabled".into(),
        format!("idle stop after {} min (the box shuts itself down: an EC2 stop)", spec.idle_stop_min),
    ];
    Ok(ProvisionPlan { spec: spec.clone(), resources, tags, cost, launch })
}

impl ProvisionPlan {
    /// The lines `remote init` shows before it asks.
    pub fn render(&self) -> String {
        let mut out = format!(
            "plan  {}\n      running ~${:.4}/h (instance + IPv4) · stopped ~${:.2}/mo (disk) · ~${:.2} at 100 h/mo\n",
            self.resources[0], self.cost.per_running_hour, self.cost.per_stopped_month, self.cost.at_100_hours
        );
        for line in &self.resources[1..] {
            out.push_str(&format!("      {line}\n"));
        }
        out.push_str(&format!("      tag {TAG_KEY}={TAG_VALUE}\n"));
        out
    }

    /// The person's yes, given after [`ProvisionPlan::render`] was shown. The only way to a [`ConfirmedPlan`].
    pub fn confirm(self) -> ConfirmedPlan {
        ConfirmedPlan { plan: self }
    }
}

/// A plan the person said yes to.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmedPlan {
    plan: ProvisionPlan,
}

impl ConfirmedPlan {
    pub fn plan(&self) -> &ProvisionPlan {
        &self.plan
    }
}

/// The instance states the provisioner reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceState {
    Pending,
    Running,
    Stopping,
    Stopped,
    Terminated,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub id: String,
    pub state: InstanceState,
    pub tags: Vec<(String, String)>,
    /// Status checks passed (the box is up, not just scheduled).
    pub healthy: bool,
}

/// The EC2 calls the provisioner makes, and no others. The AWS SDK adapter implements it on the laptop.
pub trait Ec2Api: Send + Sync {
    fn find_image<'a>(&'a self, filter: &'a AmiFilter) -> BoxFuture<'a, Result<Option<String>, String>>;
    fn run_instance<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, Result<String, String>>;
    fn describe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Instance>, String>>;
    fn start<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn terminate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn disable_metadata<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>>;
}
