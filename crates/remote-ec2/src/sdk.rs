//! The real [`Ec2Api`] over `aws-sdk-ec2` (feature `aws`; harness RFC R1, R-02). Laptop only: the box never holds an
//! AWS credential.
//!
//! Credentials come from one of two places and no other:
//! * [`Ec2Sdk::from_keychain`]: an access key pair in the laptop's login Keychain (services
//!   [`KEYCHAIN_KEY_ID`] and [`KEYCHAIN_SECRET`], stored with `make key` or `security add-generic-password`);
//! * [`Ec2Sdk::from_sso`]: short-lived IAM Identity Center credentials from the person's own `aws sso login` for a named
//!   profile (preferred). Cordata stores nothing.
//!
//! The client is built from explicit settings: no environment variable or `~/.aws/credentials` file is read on the
//! Keychain path.

use std::collections::HashMap;
use std::sync::Mutex;

use aws_sdk_ec2::Client;
use aws_sdk_ec2::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_ec2::types::{
    BlockDeviceMapping, EbsBlockDevice, Filter, HttpTokensState, InstanceMetadataEndpointState, InstanceMetadataOptionsRequest, InstanceStateName,
    InstanceType, ResourceType, ShutdownBehavior, SummaryStatus, Tag, TagSpecification, VolumeType,
};
use harness_security::credentials::{CredentialSource, CredentialUri, ProcessCredentials};

use crate::{AmiFilter, BoxFuture, Ec2Api, Instance, InstanceState, LaunchRequest};

/// Keychain service names for the provisioner principal's access key pair.
pub const KEYCHAIN_KEY_ID: &str = "cordata-aws-provisioner-key-id";
pub const KEYCHAIN_SECRET: &str = "cordata-aws-provisioner-secret";

/// The SDK adapter.
pub struct Ec2Sdk {
    client: Client,
    /// Each image's root device, learned when the image is found, so the encrypted gp3 root replaces it.
    roots: Mutex<HashMap<String, String>>,
}

/// The SDK error with its context (the service's code and message: `UnauthorizedOperation`, an expired session…). It
/// carries no credential.
fn err<E: std::error::Error>(e: E) -> String {
    aws_sdk_ec2::error::DisplayErrorContext(&e).to_string()
}

impl Ec2Sdk {
    /// From the access key pair in the laptop's Keychain.
    pub fn from_keychain(region: &str) -> Result<Self, String> {
        let source = ProcessCredentials;
        let get = |service: &'static str| source.get(&CredentialUri::Keychain(service)).map_err(|_| format!("no {service} in the login Keychain"));
        let (id, secret) = (get(KEYCHAIN_KEY_ID)?, get(KEYCHAIN_SECRET)?);
        let credentials = Credentials::new(id.expose(), secret.expose(), None, None, "cordata-keychain");
        let config = aws_sdk_ec2::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .credentials_provider(credentials)
            .build();
        Ok(Self::with_client(Client::from_conf(config)))
    }

    /// From the person's own IAM Identity Center login for `profile` (`aws sso login --profile …`). Only that profile
    /// is read (no environment variable, no other provider in a chain), and only short-lived credentials are accepted:
    /// a profile that resolves to static keys (no session token or no expiry) is refused.
    pub async fn from_sso(region: &str, profile: &str) -> Result<Self, String> {
        use aws_credential_types::provider::ProvideCredentials as _;
        let provider = aws_config::profile::ProfileFileCredentialsProvider::builder().profile_name(profile).build();
        let credentials = provider.provide_credentials().await.map_err(|e| format!("profile {profile}: {}", err(e)))?;
        if credentials.session_token().is_none() || credentials.expiry().is_none() {
            return Err(format!("profile {profile} gives long-lived keys; use an IAM Identity Center (SSO) profile or the Keychain"));
        }
        let config = aws_sdk_ec2::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .credentials_provider(provider)
            .build();
        Ok(Self::with_client(Client::from_conf(config)))
    }

    pub fn with_client(client: Client) -> Self {
        Self { client, roots: Mutex::new(HashMap::new()) }
    }
}

/// Standard base64 for the user data, which EC2 wants encoded.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= chunk.len() { ALPHABET[(n >> shift & 63) as usize] as char } else { '=' });
        }
    }
    out
}

impl Ec2Api for Ec2Sdk {
    fn find_image<'a>(&'a self, filter: &'a AmiFilter) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let out = self
                .client
                .describe_images()
                .owners(&filter.owner)
                .filters(Filter::builder().name("name").values(&filter.name).build())
                .filters(Filter::builder().name("state").values("available").build())
                .send()
                .await
                .map_err(err)?;
            // The newest image that matches.
            let newest = out.images().iter().filter(|i| i.image_id().is_some()).max_by(|a, b| a.creation_date().cmp(&b.creation_date()));
            Ok(newest.map(|image| {
                let id = image.image_id().unwrap_or_default().to_owned();
                if let Some(root) = image.root_device_name() {
                    self.roots.lock().unwrap().insert(id.clone(), root.to_owned());
                }
                id
            }))
        })
    }

    fn run_instance<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            // The trait's request already says what the box is; this only spells it in the SDK's terms.
            if request.iam_instance_profile.is_some() {
                return Err("refused: a Cordata box has no instance profile".into());
            }
            let root = self.roots.lock().unwrap().get(&request.image_id).cloned().unwrap_or_else(|| "/dev/xvda".into());
            let tags: Vec<Tag> = request.tags.iter().map(|(k, v)| Tag::builder().key(k).value(v).build()).collect();
            let tagged = |kind: ResourceType| TagSpecification::builder().resource_type(kind).set_tags(Some(tags.clone())).build();
            let out = self
                .client
                .run_instances()
                .image_id(&request.image_id)
                .instance_type(InstanceType::from(request.instance_type.as_str()))
                .min_count(1)
                .max_count(1)
                .set_security_group_ids(Some(request.security_group_ids.clone()))
                .set_subnet_id(request.subnet_id.clone())
                .metadata_options(
                    InstanceMetadataOptionsRequest::builder()
                        .http_tokens(if request.metadata.http_tokens_required { HttpTokensState::Required } else { HttpTokensState::Optional })
                        .http_put_response_hop_limit(i32::from(request.metadata.hop_limit))
                        .http_endpoint(if request.metadata.endpoint_enabled { InstanceMetadataEndpointState::Enabled } else { InstanceMetadataEndpointState::Disabled })
                        .build(),
                )
                .instance_initiated_shutdown_behavior(if request.shutdown_behavior == "stop" { ShutdownBehavior::Stop } else { ShutdownBehavior::Terminate })
                .block_device_mappings(
                    BlockDeviceMapping::builder()
                        .device_name(root)
                        .ebs(
                            EbsBlockDevice::builder()
                                .volume_size(i32::try_from(request.disk_gb).unwrap_or(30))
                                .volume_type(VolumeType::from(request.disk_type.as_str()))
                                .encrypted(request.disk_encrypted)
                                .delete_on_termination(true)
                                .build(),
                        )
                        .build(),
                )
                .tag_specifications(tagged(ResourceType::Instance))
                .tag_specifications(tagged(ResourceType::Volume))
                .tag_specifications(tagged(ResourceType::NetworkInterface))
                .user_data(base64(request.user_data.as_bytes()))
                .send()
                .await
                .map_err(err)?;
            out.instances().first().and_then(|i| i.instance_id()).map(str::to_owned).ok_or_else(|| "RunInstances returned no instance".into())
        })
    }

    fn describe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Instance>, String>> {
        Box::pin(async move {
            // Right after a launch EC2 may not know the id yet (eventual consistency): that is "not there yet", not a failure.
            let out = match self.client.describe_instances().instance_ids(id).send().await {
                Ok(out) => out,
                Err(e) if e.as_service_error().and_then(aws_sdk_ec2::error::ProvideErrorMetadata::code) == Some("InvalidInstanceID.NotFound") => return Ok(None),
                Err(e) => return Err(err(e)),
            };
            let Some(found) = out.reservations().iter().flat_map(|r| r.instances()).find(|i| i.instance_id() == Some(id)) else { return Ok(None) };
            let state = match found.state().and_then(|s| s.name()) {
                Some(InstanceStateName::Running) => InstanceState::Running,
                Some(InstanceStateName::Stopping) => InstanceState::Stopping,
                Some(InstanceStateName::Stopped) => InstanceState::Stopped,
                Some(InstanceStateName::Terminated | InstanceStateName::ShuttingDown) => InstanceState::Terminated,
                _ => InstanceState::Pending,
            };
            let tags = found.tags().iter().filter_map(|t| Some((t.key()?.to_owned(), t.value()?.to_owned()))).collect();
            let healthy = if state == InstanceState::Running {
                let status = self.client.describe_instance_status().instance_ids(id).send().await.map_err(err)?;
                status.instance_statuses().first().is_some_and(|s| {
                    s.instance_status().and_then(|x| x.status()) == Some(&SummaryStatus::Ok) && s.system_status().and_then(|x| x.status()) == Some(&SummaryStatus::Ok)
                })
            } else {
                false
            };
            Ok(Some(Instance { id: id.to_owned(), state, tags, healthy }))
        })
    }

    fn start<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.client.start_instances().instance_ids(id).send().await.map(drop).map_err(err) })
    }

    fn terminate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.client.terminate_instances().instance_ids(id).send().await.map(drop).map_err(err) })
    }

    fn disable_metadata<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.client.modify_instance_metadata_options().instance_id(id).http_endpoint(InstanceMetadataEndpointState::Disabled).send().await.map(drop).map_err(err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::base64;

    #[test]
    fn user_data_is_standard_base64() {
        for (input, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("#!/bin/sh\n", "IyEvYmluL3NoCg==")] {
            assert_eq!(base64(input.as_bytes()), want, "{input:?}");
        }
    }
}
