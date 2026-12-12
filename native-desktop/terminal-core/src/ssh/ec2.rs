use anyhow::{Context, Result, ensure};
use aws_sdk_ec2instanceconnect::{Client, config::Region, error::DisplayErrorContext};
use russh::keys::{Algorithm, PrivateKey};

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ec2InstanceConnect {
    pub instance_id: String,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability_zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_profile: Option<String>,
}

impl Ec2InstanceConnect {
    pub fn validate(&self) -> Result<()> {
        let id = self.instance_id.strip_prefix("i-").unwrap_or_default();
        ensure!(
            matches!(id.len(), 8 | 17)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Enter the EC2 instance ID (i- followed by lowercase hexadecimal digits)"
        );
        ensure!(
            self.region.len() <= 32
                && self.region.contains('-')
                && self
                    .region
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_lowercase)
                && self
                    .region
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_digit)
                && self
                    .region
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "Enter a valid AWS Region"
        );
        if let Some(zone) = &self.availability_zone {
            ensure!(
                zone.len() <= 32
                    && zone.starts_with(&self.region)
                    && zone.len() > self.region.len()
                    && zone
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "The Availability Zone must belong to the selected Region"
            );
        }
        if let Some(profile) = &self.aws_profile {
            ensure!(
                !profile.trim().is_empty() && !profile.chars().any(char::is_control),
                "Enter a valid AWS profile name"
            );
        }
        Ok(())
    }

    pub(super) async fn ephemeral_key(&self, user: &str) -> Result<PrivateKey> {
        self.validate()?;
        let mut config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new(self.region.clone()));
        if let Some(profile) = &self.aws_profile {
            let provider = aws_config::profile::ProfileFileCredentialsProvider::builder()
                .configure(
                    &aws_config::provider_config::ProviderConfig::default()
                        .with_region(Some(Region::new(self.region.clone()))),
                )
                .profile_name(profile)
                .build();
            config = config.profile_name(profile).credentials_provider(provider);
        }
        let client = Client::new(&config.load().await);
        self.push_key(&client, user).await
    }

    async fn push_key(&self, client: &Client, user: &str) -> Result<PrivateKey> {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .context("Generating an ephemeral EC2 SSH key")?;
        let public_key = key.public_key().to_openssh()?;
        let response = client
            .send_ssh_public_key()
            .instance_id(&self.instance_id)
            .instance_os_user(user)
            .set_availability_zone(self.availability_zone.clone())
            .ssh_public_key(public_key)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "AWS SendSSHPublicKey failed: {}",
                    DisplayErrorContext(&error)
                )
            })?;
        ensure!(response.success(), "AWS declined the temporary SSH key");
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Session, Size,
        ssh::{SshConnection, SshOptions},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn sends_signed_request_with_ephemeral_public_key() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(stream.read_u8().await?);
            }
            let headers = std::str::from_utf8(&headers)?;
            ensure!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: aws4-hmac-sha256")
            );
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then_some(value.trim())
                })
                .context("Request Content-Length")?
                .parse()?;
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await?;
            let body = String::from_utf8(body)?;
            ensure!(
                body.contains("i-0123456789abcdef0")
                    && body.contains("ec2-user")
                    && body.contains("us-east-1a")
            );
            let response = r#"{"Success":true}"#;
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-amz-json-1.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()
            ).as_bytes()).await?;
            Ok::<_, anyhow::Error>(body)
        });
        let client = Client::from_conf(
            aws_sdk_ec2instanceconnect::config::Builder::new()
                .behavior_version_latest()
                .region(Region::new("us-east-1"))
                .endpoint_url(endpoint)
                .credentials_provider(aws_sdk_ec2instanceconnect::config::Credentials::new(
                    "fixture-access-key",
                    "fixture-secret-key",
                    None,
                    None,
                    "fixture",
                ))
                .build(),
        );
        let options = Ec2InstanceConnect {
            instance_id: "i-0123456789abcdef0".into(),
            region: "us-east-1".into(),
            availability_zone: Some("us-east-1a".into()),
            aws_profile: None,
        };
        let key = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            options.push_key(&client, "ec2-user"),
        )
        .await??;
        let body = server.await??;
        assert!(body.contains(&key.public_key().to_openssh()?));
        assert!(!body.contains("fixture-secret-key"));
        Ok(())
    }

    #[test]
    #[ignore = "requires an authorized reachable EC2 instance and local AWS credentials"]
    fn live_ec2_instance_connect() -> Result<()> {
        let required =
            |name| std::env::var(name).with_context(|| format!("Set {name} for the live EC2 test"));
        let host_key_sha256 = std::env::var("TABBY_EC2_HOST_FINGERPRINT").ok();
        let known_hosts = std::env::var_os("TABBY_EC2_KNOWN_HOSTS").map(std::path::PathBuf::from);
        ensure!(
            host_key_sha256.is_some() ^ known_hosts.is_some(),
            "Set exactly one of TABBY_EC2_HOST_FINGERPRINT or TABBY_EC2_KNOWN_HOSTS"
        );
        let connection = SshConnection::connect(SshOptions {
            tofu_directory: None,
            ec2_instance_connect: Some(Ec2InstanceConnect {
                instance_id: required("TABBY_EC2_INSTANCE_ID")?,
                region: required("TABBY_EC2_REGION")?,
                availability_zone: std::env::var("TABBY_EC2_AVAILABILITY_ZONE").ok(),
                aws_profile: std::env::var("TABBY_EC2_AWS_PROFILE").ok(),
            }),
            host: required("TABBY_EC2_HOST")?,
            port: 22,
            user: required("TABBY_EC2_USER")?,
            host_key_sha256,
            known_hosts,
            identity_file: None,
            jump_hosts: vec![],
            outbound_proxy: None,
            proxy_command: None,
            agent: false,
            pageant: false,
            agent_forward: false,
            x11: None,
            reuse_key: None,
            login_script: vec![],
            keyboard_interactive: false,
            socks_ports: vec![],
            passphrase_env: None,
            password_env: None,
            saved_password: None,
            saved_key_passphrase: None,
            local_forwards: vec![],
            remote_forwards: vec![],
        })?;
        let _session: Session = connection.terminal(Size::checked(80, 24)?, 200)?;
        connection.disconnect();
        Ok(())
    }
}
