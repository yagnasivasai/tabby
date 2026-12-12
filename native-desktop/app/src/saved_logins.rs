use crate::profiles::{Profile, ProxyProfile, SshProfile, Transport};
use gpui_kit::component::input::InputState;
use gpui_kit::{App, AppContext, Context, Entity, Result, Window};
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf, time::SystemTime};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedLogins {
    pub profiles: Vec<Profile>,
}

impl SavedLogins {
    fn path() -> Result<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(|directory| {
                PathBuf::from(directory)
                    .join("Tabby Native")
                    .join("ssh-logins.toml")
            })
            .ok_or_else(|| {
                io::Error::other("Windows local application data path is unavailable").into()
            })
    }

    pub fn load() -> Result<Self> {
        let config: Self = match std::fs::read_to_string(Self::path()?) {
            Ok(text) => toml::from_str(&text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error.into()),
        };
        let mut ids = std::collections::HashSet::new();
        for profile in &config.profiles {
            if profile.name.trim().is_empty() || profile.id.is_empty() || !ids.insert(&profile.id) {
                return Err(io::Error::other("Invalid or duplicate saved SSH login").into());
            }
            if let Transport::Ssh(ssh) = &profile.transport {
                ssh.validate()?;
            } else {
                return Err(io::Error::other("Saved logins must use SSH").into());
            }
        }
        Ok(config)
    }

    pub fn upsert(&mut self, profile: Profile) -> Result<()> {
        let mut updated = Self {
            profiles: self.profiles.clone(),
        };
        if let Some(existing) = updated
            .profiles
            .iter_mut()
            .find(|existing| existing.id == profile.id)
        {
            *existing = profile;
        } else {
            updated.profiles.push(profile);
        }
        self.commit(updated)
    }

    pub fn extend(&mut self, profiles: Vec<Profile>) -> Result<(usize, usize)> {
        let mut updated = Self {
            profiles: self.profiles.clone(),
        };
        let mut added = 0;
        let mut duplicates = 0;
        for profile in profiles {
            if updated.profiles.iter().any(|p| p.id == profile.id) {
                duplicates += 1;
            } else {
                updated.profiles.push(profile);
                added += 1;
            }
        }
        if added > 0 {
            self.commit(updated)?;
        }
        Ok((added, duplicates))
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return Ok(());
        };
        if let Transport::Ssh(ssh) = &profile.transport {
            if ssh.password_prompt {
                ssh.password_store(id).forget()?;
            }
            if let Some(store) = ssh.key_passphrase_store(id) {
                store.forget()?;
            }
        }
        let profiles = self
            .profiles
            .iter()
            .filter(|profile| profile.id != id)
            .cloned()
            .collect();
        self.commit(Self { profiles })
    }

    fn commit(&mut self, updated: Self) -> Result<()> {
        let path = Self::path()?;
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other("Invalid saved login path"))?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        use io::Write;
        file.write_all(toml::to_string_pretty(&updated)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        *self = updated;
        Ok(())
    }
}

pub struct LoginEditor {
    original: Option<Profile>,
    pub ec2: bool,
    pub iam: bool,
    pub advanced: bool,
    pub require_known_hosts: bool,
    pub passphrase: Entity<InputState>,
    pub fields: [Entity<InputState>; 10],
    pub agent: bool,
    pub interactive: bool,
    pub pageant: bool,
    pub password_first: bool,
    pub agent_forward: bool,
    pub reuse_session: bool,
}

pub const LOGIN_FIELDS: [&str; 10] = [
    "Name",
    "Host",
    "Username",
    "Port",
    "SHA256 fingerprint or known_hosts path",
    "Private key path (optional)",
    "Jump profile IDs, comma separated (optional)",
    "Outbound proxy URL (optional)",
    "Proxy username (optional)",
    "Proxy password environment variable (optional)",
];

impl LoginEditor {
    pub fn new(
        profile: Option<Profile>,
        window: &mut Window,
        cx: &mut Context<crate::Workspace>,
    ) -> Self {
        let ssh = profile.as_ref().and_then(|p| match &p.transport {
            Transport::Ssh(ssh) => Some(ssh),
            _ => None,
        });
        let values = [
            profile
                .as_ref()
                .map_or_else(String::new, |profile| profile.name.clone()),
            ssh.map_or_else(String::new, |ssh| ssh.host.clone()),
            ssh.map_or_else(String::new, |ssh| ssh.user.clone()),
            ssh.map_or_else(|| "22".into(), |ssh| ssh.port.to_string()),
            ssh.map(SshProfile::trust_text).unwrap_or_default(),
            ssh.and_then(|ssh| ssh.identity_file.as_ref())
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            ssh.map(|ssh| ssh.jump_hosts.join(", ")).unwrap_or_default(),
            ssh.and_then(|ssh| ssh.outbound_proxy.as_ref())
                .map(ProxyProfile::address)
                .unwrap_or_default(),
            ssh.and_then(|ssh| ssh.outbound_proxy.as_ref())
                .and_then(|proxy| proxy.username.clone())
                .unwrap_or_default(),
            ssh.and_then(|ssh| ssh.outbound_proxy.as_ref())
                .and_then(|proxy| proxy.password_env.clone())
                .unwrap_or_default(),
        ];
        let agent = ssh.is_some_and(SshProfile::uses_agent);
        let agent_forward = ssh.is_some_and(|ssh| ssh.agent_forward);
        let reuse_session = ssh.is_some_and(|ssh| ssh.reuse_session);
        let interactive = ssh.is_some_and(SshProfile::uses_interactive);
        let pageant = ssh.is_some_and(|ssh| ssh.pageant);
        let password_first = ssh.is_some_and(|ssh| ssh.password_prompt && ssh.uses_interactive());
        let fields = std::array::from_fn(|index| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(LOGIN_FIELDS[index])
                    .default_value(values[index].clone())
            })
        });
        let ec2 = ssh.is_some_and(|ssh| ssh.ec2_key_pair);
        let require_known_hosts = ec2 && ssh.is_some_and(|ssh| !ssh.trust_on_first_use);
        let iam = ssh.is_some_and(|ssh| ssh.ec2_instance_connect.is_some());
        Self {
            original: profile,
            ec2,
            iam,
            advanced: false,
            require_known_hosts,
            passphrase: cx.new(|cx| InputState::new(window, cx).masked(true)),
            fields,
            agent,
            interactive,
            pageant,
            password_first,
            agent_forward,
            reuse_session,
        }
    }

    pub fn new_ec2(window: &mut Window, cx: &mut Context<crate::Workspace>) -> Self {
        let mut editor = Self::new(None, window, cx);
        editor.ec2 = true;
        editor.fields[2].update(cx, |field, cx| field.set_value("ubuntu", window, cx));
        editor
    }

    pub fn original_id(&self) -> Option<&str> {
        self.original.as_ref().map(|profile| profile.id.as_str())
    }

    pub fn profile(&self, cx: &App) -> Result<Profile> {
        let [
            name,
            host,
            user,
            port,
            trust,
            identity,
            jumps,
            proxy,
            proxy_user,
            proxy_env,
        ] = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().trim().to_string());
        if name.is_empty() {
            return Err(io::Error::other("Enter a name for this SSH login").into());
        }
        if self.ec2 {
            anyhow::ensure!(!identity.is_empty(), "Choose the EC2 private key file");
            anyhow::ensure!(
                !self.require_known_hosts || (!trust.is_empty() && !trust.starts_with("SHA256:")),
                "Enter the OpenSSH known_hosts file path"
            );
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| io::Error::other("Enter a port from 1 to 65535"))?;
        let mut profile = self.original.clone().unwrap_or(Profile {
            id: format!(
                "saved-ssh-{}",
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_nanos()
            ),
            name: String::new(),
            cwd: None,
            env: Default::default(),
            color_scheme: None,
            scrollback: 25_000,
            transport: Transport::Ssh(SshProfile::password_login(
                host.clone(),
                user.clone(),
                port,
                trust.clone(),
            )),
        });
        profile.name = name;
        if let Transport::Ssh(ssh) = &mut profile.transport {
            let iam = ssh.ec2_instance_connect.clone();
            ssh.ec2_key_pair = self.ec2;
            ssh.trust_on_first_use = if self.ec2 {
                !self.require_known_hosts
            } else {
                ssh.trust_on_first_use && trust.is_empty()
            };
            let trust = if ssh.trust_on_first_use {
                String::new()
            } else {
                trust
            };
            ssh.update_login(
                host,
                user,
                port,
                trust,
                identity,
                self.agent,
                self.interactive,
            )?;
            ssh.pageant = self.agent && self.pageant;
            ssh.agent_forward = self.agent_forward;
            ssh.reuse_session = self.reuse_session;
            ssh.jump_hosts = jumps
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
            anyhow::ensure!(
                !self.ec2 || ssh.jump_hosts.len() <= 1,
                "Choose a single jump host for this EC2 login"
            );
            ssh.outbound_proxy = ProxyProfile::parse_address(&proxy)?;
            if let Some(proxy) = &mut ssh.outbound_proxy {
                proxy.username = (!proxy_user.is_empty()).then_some(proxy_user);
                proxy.password_env = (!proxy_env.is_empty()).then_some(proxy_env);
            } else if !proxy_user.is_empty() || !proxy_env.is_empty() {
                return Err(io::Error::other(
                    "Set a proxy URL before configuring proxy credentials",
                )
                .into());
            }
            if self.interactive && self.password_first {
                ssh.password_prompt = true;
            }
            if let Some(iam) = iam {
                ssh.ec2_instance_connect = Some(iam);
                ssh.password_prompt = false;
            }
            ssh.validate()?;
        }
        Ok(profile)
    }

    pub fn save(&self, saved: &mut SavedLogins, cx: &App) -> Result<()> {
        use relay_terminal_core::ssh::SavedPassword;
        use zeroize::Zeroizing;

        let profile = self.profile(cx)?;
        let passphrase = Zeroizing::new(self.passphrase.read(cx).value().to_string());
        if !self.ec2 || passphrase.is_empty() {
            return saved.upsert(profile);
        }
        let Transport::Ssh(ssh) = &profile.transport else {
            unreachable!("SSH login editor")
        };
        let store = ssh
            .key_passphrase_store(&profile.id)
            .ok_or_else(|| io::Error::other("No Credential Manager entry for this key"))?;
        let previous = store.load()?;
        store.save(&passphrase)?;
        if let Err(error) = saved.upsert(profile) {
            if let Some(previous) = previous {
                store.save(&previous)?;
            } else {
                store.forget()?;
            }
            return Err(error);
        }
        Ok(())
    }
}
