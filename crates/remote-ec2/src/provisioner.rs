//! Applying a confirmed plan through an [`Ec2Api`], and acting only on instances that carry the Cordata tag.

use crate::{BoxFuture, ConfirmedPlan, Ec2Api, Instance, InstanceState, TAG_KEY, TAG_VALUE, launch, plan};

/// What `remote init` keeps: enough to start, reach and destroy the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxRecord {
    pub name: String,
    pub region: String,
    pub instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisionError {
    NoImage(String),
    Api(String),
    /// Something failed after the instance was launched; it was terminated (or the terminate failed too, and the id
    /// is here so it can be cleaned up by hand).
    Launched { instance_id: String, error: String, terminated: bool },
    /// The instance never passed its status checks; it was terminated so it costs nothing.
    NeverHealthy(String),
    /// The instance is not one of ours (no `cordata=harness` tag), or it is gone.
    NotOurs(String),
    /// The key for the first boot is missing or malformed.
    Key(String),
    /// The confirmed plan is not what `plan` gives for its spec: something changed after the cost was shown.
    Tampered,
}

impl std::fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoImage(filter) => write!(f, "no AMI matches {filter}"),
            Self::Api(e) => write!(f, "EC2: {e}"),
            Self::Launched { instance_id, error, terminated: true } => write!(f, "{instance_id} failed after launch ({error}) and was terminated"),
            Self::Launched { instance_id, error, terminated: false } => write!(f, "{instance_id} failed after launch ({error}) and could NOT be terminated: terminate it by hand"),
            Self::NeverHealthy(id) => write!(f, "{id} never passed its status checks and was terminated"),
            Self::NotOurs(id) => write!(f, "{id} is not a Cordata box (no {TAG_KEY}={TAG_VALUE} tag)"),
            Self::Key(why) => write!(f, "{why}"),
            Self::Tampered => write!(f, "the plan changed after its cost was shown: plan again"),
        }
    }
}

impl std::error::Error for ProvisionError {}

pub struct Ec2Provisioner<A: Ec2Api> {
    api: A,
    /// How many times `apply` checks for a healthy instance before giving up.
    pub health_checks: u32,
    /// Waits between checks: 10 s by default (status checks take minutes); tests pass a no-op.
    pub wait: Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
}

fn tagged(instance: &Instance) -> bool {
    instance.tags.iter().any(|(k, v)| k == TAG_KEY && v == TAG_VALUE)
}

impl<A: Ec2Api> Ec2Provisioner<A> {
    pub fn new(api: A) -> Self {
        Self { api, health_checks: 60, wait: Box::new(|| Box::pin(tokio::time::sleep(std::time::Duration::from_secs(10)))) }
    }

    pub fn api(&self) -> &A {
        &self.api
    }

    /// Launch what the person confirmed. `tailscale_key` is the one-time key, from the laptop's Keychain.
    pub async fn apply(&self, confirmed: &ConfirmedPlan, tailscale_key: &str) -> Result<BoxRecord, ProvisionError> {
        if tailscale_key.len() < 16 || !tailscale_key.bytes().all(|b| b.is_ascii_graphic() && b != b'\'') {
            return Err(ProvisionError::Key("a one-time Tailscale key (16+ printable characters) is needed for the first boot".into()));
        }
        let confirmed = confirmed.plan();
        // What launches is exactly what `plan` gives for the spec, and that is what was shown: re-plan and compare.
        let fresh = plan(&confirmed.spec).map_err(|_| ProvisionError::Tampered)?;
        if fresh != *confirmed {
            return Err(ProvisionError::Tampered);
        }
        let image = self.api.find_image(&fresh.spec.ami).await.map_err(ProvisionError::Api)?.ok_or_else(|| ProvisionError::NoImage(format!("{} {}", fresh.spec.ami.owner, fresh.spec.ami.name)))?;
        let mut request = fresh.launch.clone();
        request.image_id = image;
        request.user_data = launch::script(&fresh.spec, tailscale_key);
        let id = self.api.run_instance(&request).await.map_err(ProvisionError::Api)?;
        match self.settle(&id).await {
            Ok(()) => Ok(BoxRecord { name: fresh.spec.name.clone(), region: fresh.spec.region.clone(), instance_id: id }),
            Err(error) => {
                let terminated = self.api.terminate(&id).await.is_ok();
                Err(match error {
                    None if terminated => ProvisionError::NeverHealthy(id),
                    None => ProvisionError::Launched { instance_id: id, error: "never passed its status checks".into(), terminated },
                    Some(error) => ProvisionError::Launched { instance_id: id, error, terminated },
                })
            }
        }
    }

    /// Wait for status checks, then shut the metadata endpoint (R-07). `Err(None)`: never healthy.
    async fn settle(&self, id: &str) -> Result<(), Option<String>> {
        let mut healthy = false;
        for _ in 0..self.health_checks.max(1) {
            match self.api.describe(id).await.map_err(Some)? {
                Some(i) if i.state == InstanceState::Running && i.healthy => {
                    healthy = true;
                    break;
                }
                Some(i) if matches!(i.state, InstanceState::Terminated | InstanceState::Stopped) => break,
                _ => (self.wait)().await,
            }
        }
        if !healthy {
            return Err(None);
        }
        self.api.disable_metadata(id).await.map_err(Some)
    }

    async fn ours(&self, record: &BoxRecord) -> Result<Instance, ProvisionError> {
        match self.api.describe(&record.instance_id).await.map_err(ProvisionError::Api)? {
            Some(i) if tagged(&i) && i.state != InstanceState::Terminated => Ok(i),
            _ => Err(ProvisionError::NotOurs(record.instance_id.clone())),
        }
    }

    /// Wake a stopped box (from the laptop only). There is no `stop`: the box stops itself.
    pub async fn start(&self, record: &BoxRecord) -> Result<(), ProvisionError> {
        let instance = self.ours(record).await?;
        if instance.state == InstanceState::Running {
            return Ok(());
        }
        self.api.start(&record.instance_id).await.map_err(ProvisionError::Api)
    }

    /// Terminate the box and its disk.
    pub async fn destroy(&self, record: &BoxRecord) -> Result<(), ProvisionError> {
        self.ours(record).await?;
        self.api.terminate(&record.instance_id).await.map_err(ProvisionError::Api)
    }
}
