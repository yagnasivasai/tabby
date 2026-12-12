use crate::{
    profiles::{Profile, SshProfile, Transport},
    saved_logins::SavedLogins,
};
use gpui_kit::Result;
use serde::Deserialize;
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    profiles: Vec<serde_json::Value>,
    ssh: Option<KnownHosts>,
}

#[derive(Deserialize)]
struct KnownHosts {
    #[serde(rename = "knownHosts", default)]
    entries: Vec<KnownHost>,
}

#[derive(Deserialize)]
struct KnownHost {
    host: String,
    port: u16,
    digest: String,
}

#[derive(Deserialize)]
struct LegacyProfile {
    id: String,
    name: String,
    options: LegacyOptions,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyOptions {
    host: String,
    user: String,
    port: Option<u16>,
    auth: Option<String>,
    #[serde(default)]
    private_keys: Vec<PathBuf>,
    #[serde(default)]
    forwarded_ports: Vec<LegacyForward>,
    jump_host: Option<String>,
    proxy_command: Option<String>,
    socks_proxy_host: Option<String>,
    http_proxy_host: Option<String>,
    x11: Option<bool>,
    agent_forward: Option<bool>,
    #[serde(default)]
    scripts: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyForward {
    #[serde(rename = "type")]
    kind: String,
    host: String,
    port: u16,
    target_address: Option<String>,
    target_port: Option<u16>,
}

pub struct Import {
    pub logins: Vec<Profile>,
    pub skipped: usize,
}

pub fn read(path: &Path) -> Result<Import> {
    let text = zeroize::Zeroizing::new(std::fs::read_to_string(path)?);
    let root: Config = serde_saphyr::from_str(&*text)
        .map_err(|_| io::Error::other("Could not parse the selected Tabby configuration"))?;
    let hosts = root.ssh.map_or_else(Vec::new, |known| known.entries);
    let openssh_hosts = std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join(".ssh").join("known_hosts"))
        .filter(|file| file.is_file());
    let mut logins = Vec::new();
    let mut skipped = 0;
    for mut record in root.profiles {
        if record.get("type").and_then(|v| v.as_str()) != Some("ssh") {
            continue;
        }
        // Files from original Tabby can carry a plaintext password. Strip it
        // before decoding the supported fields and never copy it to our store.
        if let Some(options) = record
            .get_mut("options")
            .and_then(|value| value.as_object_mut())
            && let Some(serde_json::Value::String(password)) = options.remove("password")
        {
            drop(zeroize::Zeroizing::new(password));
        }
        let profile = serde_json::from_value::<LegacyProfile>(record)
            .ok()
            .and_then(|profile| convert(profile, &hosts, openssh_hosts.as_deref(), path.parent()));
        match profile {
            Some(profile) => logins.push(profile),
            None => skipped += 1,
        }
    }
    Ok(Import { logins, skipped })
}

fn convert(
    profile: LegacyProfile,
    hosts: &[KnownHost],
    fallback: Option<&Path>,
    parent: Option<&Path>,
) -> Option<Profile> {
    let LegacyProfile { id, name, options } = profile;
    if name.trim().is_empty()
        || id.trim().is_empty()
        || [
            &options.jump_host,
            &options.proxy_command,
            &options.socks_proxy_host,
            &options.http_proxy_host,
        ]
        .into_iter()
        .any(|value| value.as_deref().is_some_and(|value| !value.is_empty()))
        || options.x11.unwrap_or(false)
        || options.agent_forward.unwrap_or(false)
        || !options.scripts.is_empty()
        || options.private_keys.len() > 1
    {
        return None;
    }
    let port = options.port.unwrap_or(22);
    let mut pins = hosts
        .iter()
        .filter(|key| key.host.eq_ignore_ascii_case(&options.host) && key.port == port)
        .map(|key| key.digest.trim_end_matches('='));
    let pin = pins.next().filter(|first| pins.all(|pin| pin == *first));
    let trust = match pin {
        Some(pin) => format!("SHA256:{pin}"),
        None => fallback?.to_str()?.to_owned(),
    };
    let identity = options
        .private_keys
        .first()
        .map(|key| {
            parent
                .unwrap_or_else(|| Path::new("."))
                .join(key)
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_default();
    let (agent, interactive) = match options.auth.as_deref() {
        Some("agent") => (true, false),
        Some("keyboardInteractive") => (false, true),
        Some("password") | Some("publicKey") | None => (false, false),
        _ => return None,
    };
    let identity = if agent || interactive || options.auth.as_deref() == Some("password") {
        String::new()
    } else {
        identity
    };
    if options.auth.as_deref() == Some("publicKey") && identity.is_empty() {
        return None;
    }
    let mut ssh = SshProfile::password_login(
        options.host.clone(),
        options.user.clone(),
        port,
        trust.clone(),
    );
    ssh.update_login(
        options.host,
        options.user,
        port,
        trust,
        identity,
        agent,
        interactive,
    )
    .ok()?;
    for forward in options.forwarded_ports {
        if !matches!(forward.host.as_str(), "127.0.0.1" | "localhost") {
            return None;
        }
        ssh.add_imported_forward(
            &forward.kind,
            forward.port,
            forward.target_address,
            forward.target_port,
        )?;
    }
    ssh.validate().ok()?;
    let id = id
        .bytes()
        .fold(String::from("imported-ssh-"), |mut target, byte| {
            use std::fmt::Write;
            let _ = write!(target, "{byte:02x}");
            target
        });
    Some(Profile {
        id,
        name,
        cwd: None,
        env: Default::default(),
        color_scheme: None,
        scrollback: 25_000,
        transport: Transport::Ssh(ssh),
    })
}

impl Import {
    pub fn save(self, saved: &mut SavedLogins) -> Result<String> {
        if self.logins.is_empty() && self.skipped == 0 {
            return Ok("No SSH host aliases found in this file.".into());
        }
        let (added, duplicates) = saved.extend(self.logins)?;
        Ok(format!(
            "Imported {added} SSH logins. {duplicates} already exist. {} require manual setup.",
            self.skipped
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_preserves_trust_and_forwards_without_passwords() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            r#"
profiles:
  - id: ssh:first
    name: Test SSH
    type: ssh
    options:
      host: example.test
      port: 2222
      user: alice
      auth: password
      password: test-secret-never-copy
      forwardedPorts:
        - type: Dynamic
          host: 127.0.0.1
          port: 1080
  - id: ssh:proxied
    name: Proxied SSH
    type: ssh
    options:
      host: example.test
      user: alice
      jumpHost: another-profile
ssh:
  knownHosts:
    - host: example.test
      port: 2222
      digest: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
"#,
        )?;
        let imported = read(file.path())?;
        assert_eq!(imported.skipped, 1);
        assert_eq!(imported.logins.len(), 1);
        let login = &imported.logins[0];
        let Transport::Ssh(ssh) = &login.transport else {
            panic!("Expected an SSH profile");
        };
        assert_eq!(ssh.options(&login.id).socks_ports, vec![1080]);
        assert!(ssh.options(&login.id).saved_password.is_some());
        let serialized = toml::to_string(&SavedLogins {
            profiles: imported.logins,
        })?;
        assert!(!serialized.contains("test-secret-never-copy"));
        assert!(serialized.contains("SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        Ok(())
    }
}
