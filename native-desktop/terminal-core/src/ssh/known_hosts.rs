use super::SshOptions;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{HashAlg, PublicKey, PublicKeyOrCertificate, parse_public_key_base64};
use sha1::Sha1;

pub(super) enum HostTrust {
    Pin(String),
    Tofu(std::path::PathBuf),
    KnownHosts {
        hostname: String,
        authorities: Vec<PublicKey>,
        trusted: Vec<PublicKey>,
        revoked: Vec<PublicKey>,
    },
}

impl HostTrust {
    pub(super) fn load(options: &SshOptions) -> Result<Self> {
        match (
            &options.host_key_sha256,
            &options.known_hosts,
            &options.tofu_directory,
        ) {
            (Some(pin), None, None) if pin.starts_with("SHA256:") => Ok(Self::Pin(pin.clone())),
            (None, Some(path), None) => {
                let text = std::fs::read_to_string(path).context("Reading OpenSSH known_hosts")?;
                let host = if options.port == 22 {
                    options.host.to_ascii_lowercase()
                } else {
                    format!("[{}]:{}", options.host.to_ascii_lowercase(), options.port)
                };
                Self::parse_host(&text, &host, &options.host)
            }
            (None, None, Some(directory)) => {
                use sha2::{Digest, Sha256};
                let name = format!("[{}]:{}", options.host.to_ascii_lowercase(), options.port);
                Ok(Self::Tofu(directory.join(
                    format!("{}.pin", base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(Sha256::digest(name.as_bytes()))),
                )))
            }
            _ => bail!("Choose one SSH host verification mode"),
        }
    }

    #[cfg(test)]
    fn parse(text: &str, host: &str) -> Result<Self> {
        Self::parse_host(text, host, host)
    }

    fn parse_host(text: &str, host: &str, hostname: &str) -> Result<Self> {
        let mut authorities = Vec::new();
        let mut trusted = Vec::new();
        let mut revoked = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let mut fields = line.split_whitespace();
            let Some(first) = fields.next() else { continue };
            if first.starts_with('#') {
                continue;
            }
            let (patterns, keys) = match first {
                "@revoked" => (fields.next().unwrap_or_default(), &mut revoked),
                "@cert-authority" => (fields.next().unwrap_or_default(), &mut authorities),
                marker if marker.starts_with('@') => continue,
                patterns => (patterns, &mut trusted),
            };
            if !matches_host(patterns, host) {
                continue;
            }
            let key = match (fields.next(), fields.next()) {
                (Some(algorithm), Some(encoded)) => {
                    let key = parse_public_key_base64(encoded).with_context(|| {
                        format!("Invalid known_hosts key on line {}", index + 1)
                    })?;
                    ensure!(
                        key.algorithm().as_str() == algorithm,
                        "Mismatched known_hosts key type on line {}",
                        index + 1
                    );
                    key
                }
                _ => bail!("Missing known_hosts key on line {}", index + 1),
            };
            keys.push(key);
        }
        ensure!(
            !trusted.is_empty() || !authorities.is_empty(),
            "No trusted OpenSSH known_hosts entry for {host}"
        );
        Ok(Self::KnownHosts {
            hostname: hostname.to_owned(),
            authorities,
            trusted,
            revoked,
        })
    }

    pub(super) fn has_authorities(&self) -> bool {
        matches!(self, Self::KnownHosts { authorities, .. } if !authorities.is_empty())
    }

    pub(super) fn verify(&self, presented: &PublicKeyOrCertificate) -> Result<()> {
        let key = presented.public_key();
        match self {
            Self::Pin(pin) => ensure!(
                key.fingerprint(HashAlg::Sha256).to_string() == *pin,
                "SSH host key does not match the pinned fingerprint"
            ),
            Self::Tofu(path) => {
                let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
                remember_first_key(path, &fingerprint)?;
            }
            Self::KnownHosts {
                hostname,
                authorities,
                trusted,
                revoked,
            } => {
                ensure!(
                    !revoked
                        .iter()
                        .any(|entry| entry.key_data() == key.key_data()),
                    "SSH host key is revoked by known_hosts"
                );
                if let PublicKeyOrCertificate::Certificate(certificate) = presented {
                    use russh::keys::ssh_key::certificate::CertType;
                    ensure!(
                        certificate.cert_type() == CertType::Host,
                        "Expected an SSH host certificate"
                    );
                    ensure!(
                        certificate.critical_options().is_empty(),
                        "SSH host certificate contains unsupported critical options"
                    );
                    ensure!(
                        certificate
                            .valid_principals()
                            .iter()
                            .any(|principal| principal.eq_ignore_ascii_case(hostname)),
                        "SSH host certificate does not name the destination"
                    );
                    ensure!(
                        !revoked
                            .iter()
                            .any(|entry| entry.key_data() == certificate.signature_key()),
                        "SSH host certificate authority is revoked"
                    );
                    let fingerprints = authorities
                        .iter()
                        .map(|authority| authority.fingerprint(HashAlg::Sha256))
                        .collect::<Vec<_>>();
                    certificate.validate(&fingerprints).context(
                        "SSH host certificate expired or signed by an untrusted authority",
                    )?;
                    return Ok(());
                }
                ensure!(
                    trusted
                        .iter()
                        .any(|entry| entry.key_data() == key.key_data()),
                    "SSH host key does not match known_hosts"
                );
            }
        }
        Ok(())
    }
}

fn matches_host(patterns: &str, host: &str) -> bool {
    if let Some(hash) = patterns.strip_prefix("|1|") {
        return hash.split_once('|').is_some_and(|(salt, hash)| {
            let (Ok(salt), Ok(hash)) = (STANDARD.decode(salt), STANDARD.decode(hash)) else {
                return false;
            };
            Hmac::<Sha1>::new_from_slice(&salt)
                .is_ok_and(|mac| mac.chain_update(host).verify_slice(&hash).is_ok())
        });
    }
    let mut matched = false;
    for pattern in patterns.split(',') {
        if let Some(negative) = pattern.strip_prefix('!') {
            if glob(negative.as_bytes(), host.as_bytes()) {
                return false;
            }
        } else {
            matched |= glob(pattern.as_bytes(), host.as_bytes());
        }
    }
    matched
}

fn glob(mut pattern: &[u8], mut host: &[u8]) -> bool {
    let mut retry = None;
    while let Some((&byte, rest)) = host.split_first() {
        match pattern.split_first() {
            Some((&b'*', tail)) => {
                retry = Some((tail, host));
                pattern = tail;
            }
            Some((&expected, tail)) if expected == b'?' || expected.eq_ignore_ascii_case(&byte) => {
                pattern = tail;
                host = rest;
            }
            _ => {
                let Some((tail, previous)) = retry else {
                    return false;
                };
                host = &previous[1..];
                retry = Some((tail, host));
                pattern = tail;
            }
        }
    }
    pattern.iter().all(|byte| *byte == b'*')
}

fn remember_first_key(path: &std::path::Path, fingerprint: &str) -> Result<()> {
    use std::io::{ErrorKind, Write};
    match std::fs::read_to_string(path) {
        Ok(existing) => {
            ensure!(
                existing.trim() == fingerprint,
                "SSH host key changed since first use"
            );
            return Ok(());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Reading the trusted SSH host key"),
    }
    let parent = path.parent().context("Missing trust store directory")?;
    std::fs::create_dir_all(parent).context("Creating the SSH trust store")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(file, "{fingerprint}")?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            let existing =
                std::fs::read_to_string(path).context("Reading the first trusted SSH host key")?;
            ensure!(
                existing.trim() == fingerprint,
                "SSH host key changed since first use"
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[test]
fn trust_on_first_use_pins_and_rejects_key_changes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("trust").join("fixture.pin");
    remember_first_key(&path, "SHA256:first")?;
    remember_first_key(&path, "SHA256:first")?;
    assert!(remember_first_key(&path, "SHA256:changed").is_err());
    assert_eq!(std::fs::read_to_string(&path)?.trim(), "SHA256:first");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{Algorithm, PrivateKey};

    #[test]
    fn openssh_patterns_hashes_and_host_ports() {
        assert!(matches_host(
            "*.example.test,!blocked.example.test",
            "OK.example.test"
        ));
        assert!(!matches_host(
            "*.example.test,!blocked.example.test",
            "blocked.example.test"
        ));
        assert!(!matches_host("example.test", "[example.test]:2222"));
        let hashed = "|1|MTIzNDU2Nzg5MDEyMzQ1Njc4OTA=|aSSf7QDyDHVOS21iqF3NSakjM5I=";
        assert!(matches_host(hashed, "[example.test]:2222"));
        assert!(!matches_host(hashed, "[example.test]:2223"));
    }

    #[test]
    fn known_hosts_requires_the_recorded_key() -> Result<()> {
        let expected = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let entry = format!("example.test {}", expected.public_key().to_openssh()?);
        let trust = HostTrust::parse(&entry, "example.test")?;
        assert!(trust.verify(&expected.public_key().clone().into()).is_ok());
        assert!(trust.verify(&other.public_key().clone().into()).is_err());
        assert!(HostTrust::parse(&entry, "unknown.test").is_err());
        let ca_only = HostTrust::parse(&format!("@cert-authority {entry}"), "example.test")?;
        assert!(
            ca_only
                .verify(&expected.public_key().clone().into())
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn host_certificates_require_a_trusted_ca_and_matching_principal() -> Result<()> {
        use russh::keys::ssh_key::certificate::{Builder, CertType};
        let ca = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let line = format!("example.test {}", ca.public_key().to_openssh()?);
        let trust = HostTrust::parse(&format!("@cert-authority {line}"), "example.test")?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let cert = |principal: &str, end| -> Result<PublicKeyOrCertificate> {
            let mut cert = Builder::new(
                vec![1; 16],
                host.public_key().key_data().clone(),
                now - 300,
                end,
            )?;
            cert.cert_type(CertType::Host)?.valid_principal(principal)?;
            Ok(cert.sign(&ca)?.into())
        };
        let accepted = cert("example.test", now + 300)?;
        trust.verify(&accepted)?;
        assert!(trust.verify(&cert("other.test", now + 300)?).is_err());
        assert!(trust.verify(&cert("example.test", now - 1)?).is_err());
        assert!(
            HostTrust::parse(
                &format!("@cert-authority {line}\n@revoked {line}"),
                "example.test"
            )?
            .verify(&accepted)
            .is_err()
        );
        Ok(())
    }
}
