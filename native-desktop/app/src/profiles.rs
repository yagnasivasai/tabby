use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub color_scheme: Option<PathBuf>,
    #[serde(default = "default_history")]
    pub scrollback: u32,
    pub transport: Transport,
}

fn default_history() -> u32 {
    25_000
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Transport {
    Local {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Ssh(SshProfile),
    Serial {
        port: String,
        baud_rate: u32,
    },
    Telnet {
        host: String,
        #[serde(default = "telnet_port")]
        port: u16,
    },
}

fn telnet_port() -> u16 {
    23
}

fn default_port() -> u16 {
    22
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SshProfile {
    #[serde(default)]
    pub ec2_key_pair: bool,
    #[serde(default)]
    pub trust_on_first_use: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec2_instance_connect: Option<tabby_terminal_core::ssh::Ec2InstanceConnect>,
    pub host: String,
    pub user: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub jump_hosts: Vec<String>,
    pub outbound_proxy: Option<ProxyProfile>,
    pub proxy_command: Option<tabby_terminal_core::ssh::ProxyCommand>,
    #[serde(skip)]
    route: Option<Result<Vec<(String, SshProfile)>, String>>,
    pub host_key_sha256: Option<String>,
    pub known_hosts: Option<PathBuf>,
    #[serde(default)]
    agent: bool,
    #[serde(default)]
    pub pageant: bool,
    #[serde(default)]
    pub agent_forward: bool,
    pub x11: Option<X11Profile>,
    #[serde(default)]
    pub reuse_session: bool,
    #[serde(default)]
    pub login_script: Vec<tabby_terminal_core::ssh::LoginStep>,
    #[serde(default)]
    keyboard_interactive: bool,
    #[serde(default)]
    socks_ports: Vec<u16>,
    pub identity_file: Option<PathBuf>,
    pub passphrase_env: Option<String>,
    pub password_env: Option<String>,
    #[serde(default)]
    pub password_prompt: bool,
    #[serde(default)]
    local_forwards: Vec<LocalForward>,
    #[serde(default)]
    remote_forwards: Vec<RemoteForward>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct X11Profile {
    pub port: u16,
    #[serde(default)]
    pub screen: u32,
    pub cookie_env: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyProfile {
    pub kind: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password_env: Option<String>,
}

impl ProxyProfile {
    pub fn address(&self) -> String {
        let scheme = match self.kind {
            ProxyType::HttpConnect => "http",
            ProxyType::Socks5 => "socks5",
        };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{scheme}://{host}:{}", self.port)
    }

    pub fn parse_address(value: &str) -> gpui_kit::Result<Option<Self>> {
        if value.is_empty() {
            return Ok(None);
        }
        let bad = || std::io::Error::other("Enter http://host:port or socks5://host:port");
        let (scheme, address) = value.split_once("://").ok_or_else(bad)?;
        let kind = match scheme {
            "http" => ProxyType::HttpConnect,
            "socks5" => ProxyType::Socks5,
            _ => return Err(bad().into()),
        };
        let (host, port) = address.rsplit_once(':').ok_or_else(bad)?;
        let host = if let Some(inner) = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
        {
            inner.parse::<std::net::Ipv6Addr>().map_err(|_| bad())?;
            inner
        } else {
            if host.is_empty()
                || !host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            {
                return Err(bad().into());
            }
            host
        };
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(bad)?;
        Ok(Some(Self {
            kind,
            host: host.to_owned(),
            port,
            username: None,
            password_env: None,
        }))
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyType {
    HttpConnect,
    Socks5,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalForward {
    listen_port: u16,
    target_host: String,
    target_port: u16,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RemoteForward {
    listen_port: u16,
    target_port: u16,
}

impl SshProfile {
    pub(crate) fn validate(&self) -> gpui_kit::Result<()> {
        let valid_pin = self
            .host_key_sha256
            .as_deref()
            .and_then(|pin| pin.strip_prefix("SHA256:"))
            .is_some_and(|key| {
                key.len() == 43
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
            });
        if self.host.is_empty()
            || self.host.starts_with('-')
            || self.host.chars().any(char::is_whitespace)
            || self.host.contains(['\0', '@'])
            || self.user.trim().is_empty()
            || self.user.contains('\0')
            || self.port == 0
            || !matches!(
                (
                    self.host_key_sha256.is_some(),
                    self.known_hosts.is_some(),
                    valid_pin,
                    self.trust_on_first_use
                ),
                (true, false, true, false)
                    | (false, true, false, false)
                    | (false, false, false, true)
            )
        {
            return Err(std::io::Error::other(
                "SSH requires a host, username, port, and a host verification mode",
            )
            .into());
        }
        let primary = usize::from(self.identity_file.is_some())
            + usize::from(self.password_env.is_some())
            + usize::from(self.password_prompt)
            + usize::from(self.agent)
            + usize::from(self.ec2_instance_connect.is_some());
        if let Some(ec2) = &self.ec2_instance_connect {
            ec2.validate()?;
            anyhow::ensure!(
                !self.keyboard_interactive,
                "EC2 Instance Connect uses temporary key authentication"
            );
        }
        if self.pageant && !self.agent
            || primary > 1
            || primary == 0 && !self.keyboard_interactive
            || self.passphrase_env.is_some() && self.identity_file.is_none()
        {
            return Err(std::io::Error::other(
                "Choose an SSH identity_file, password_env, password_prompt, agent, or keyboard_interactive; keyboard_interactive can supplement one primary method",
            ).into());
        }
        if self.jump_hosts.len() > 8
            || self.jump_hosts.iter().any(|id| id.trim().is_empty())
            || self.outbound_proxy.as_ref().is_some_and(|proxy| {
                proxy.port == 0
                    || proxy.host.is_empty()
                    || proxy.host.chars().any(char::is_whitespace)
            })
        {
            return Err(std::io::Error::other("Invalid SSH jump list or outbound proxy").into());
        }
        if self
            .x11
            .as_ref()
            .is_some_and(|x11| x11.port == 0 || x11.cookie_env.trim().is_empty())
        {
            return Err(std::io::Error::other(
                "X11 forwarding requires a local port and cookie environment variable",
            )
            .into());
        }
        if let Some(command) = &self.proxy_command {
            command.validate()?;
            if self.outbound_proxy.is_some() {
                return Err(
                    std::io::Error::other("Choose an outbound proxy or ProxyCommand").into(),
                );
            }
        }
        if let Some(proxy) = &self.outbound_proxy {
            let valid_auth = match (&proxy.username, &proxy.password_env) {
                (None, None) => true,
                (Some(user), Some(variable)) => {
                    !user.trim().is_empty() && !variable.trim().is_empty()
                }
                _ => false,
            };
            if !valid_auth {
                return Err(std::io::Error::other(
                    "Set both the proxy username and password_env, or leave both unset",
                )
                .into());
            }
        }
        let mut ports = std::collections::HashSet::new();
        for forward in &self.local_forwards {
            if forward.listen_port == 0
                || forward.target_port == 0
                || forward.target_host.trim().is_empty()
                || !ports.insert(forward.listen_port)
            {
                return Err(std::io::Error::other("Invalid or duplicate local SSH forward").into());
            }
        }
        for &port in &self.socks_ports {
            if port == 0 || !ports.insert(port) {
                return Err(
                    std::io::Error::other("Invalid or duplicate SSH SOCKS listener port").into(),
                );
            }
        }
        ports.clear();
        for forward in &self.remote_forwards {
            if forward.listen_port == 0
                || forward.target_port == 0
                || !ports.insert(forward.listen_port)
            {
                return Err(
                    std::io::Error::other("Invalid or duplicate remote SSH forward").into(),
                );
            }
        }
        Ok(())
    }

    pub fn add_imported_forward(
        &mut self,
        kind: &str,
        listen_port: u16,
        host: Option<String>,
        port: Option<u16>,
    ) -> Option<()> {
        match kind {
            "Local" => self.local_forwards.push(LocalForward {
                listen_port,
                target_host: host?,
                target_port: port?,
            }),
            "Remote"
                if host
                    .as_deref()
                    .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1")) =>
            {
                self.remote_forwards.push(RemoteForward {
                    listen_port,
                    target_port: port?,
                })
            }
            "Dynamic" => self.socks_ports.push(listen_port),
            _ => return None,
        }
        Some(())
    }

    pub fn uses_agent(&self) -> bool {
        self.agent
    }

    pub fn uses_interactive(&self) -> bool {
        self.keyboard_interactive
    }

    pub fn trust_text(&self) -> String {
        self.host_key_sha256
            .clone()
            .or_else(|| {
                self.known_hosts
                    .as_ref()
                    .map(|path| path.display().to_string())
            })
            .unwrap_or_default()
    }

    pub fn update_login(
        &mut self,
        host: String,
        user: String,
        port: u16,
        trust: String,
        identity: String,
        agent: bool,
        interactive: bool,
    ) -> gpui_kit::Result<()> {
        let mut updated = Self::password_login(host, user, port, trust);
        updated.ec2_key_pair = self.ec2_key_pair;
        updated.trust_on_first_use = self.trust_on_first_use
            && updated.host_key_sha256.is_none()
            && updated.known_hosts.is_none();
        if let Some(path) = updated.known_hosts.as_mut() {
            *path = std::path::absolute(&*path)?;
        }
        updated.identity_file = (!identity.is_empty())
            .then(|| std::path::absolute(identity))
            .transpose()?;
        updated.agent = agent;
        updated.pageant = agent && self.pageant;
        updated.jump_hosts.clone_from(&self.jump_hosts);
        updated.outbound_proxy.clone_from(&self.outbound_proxy);
        updated.proxy_command.clone_from(&self.proxy_command);
        updated.agent_forward = self.agent_forward;
        updated.x11.clone_from(&self.x11);
        updated.reuse_session = self.reuse_session;
        updated.login_script.clone_from(&self.login_script);
        updated.keyboard_interactive = interactive;
        updated.password_prompt = !agent && updated.identity_file.is_none() && !interactive;
        updated.local_forwards = std::mem::take(&mut self.local_forwards);
        updated.remote_forwards = std::mem::take(&mut self.remote_forwards);
        updated.socks_ports = std::mem::take(&mut self.socks_ports);
        if updated.identity_file == self.identity_file {
            updated.passphrase_env = self.passphrase_env.clone();
        }
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    pub fn password_store(&self, profile: &str) -> crate::credentials::WindowsPassword {
        crate::credentials::WindowsPassword::new(
            profile,
            &self.host,
            self.port,
            &self.user,
            self.host_key_sha256.as_deref(),
        )
    }

    pub fn password_login(host: String, user: String, port: u16, trust: String) -> Self {
        let (host_key_sha256, known_hosts) = if trust.starts_with("SHA256:") {
            (Some(trust), None)
        } else {
            (None, (!trust.is_empty()).then(|| PathBuf::from(trust)))
        };
        Self {
            ec2_instance_connect: None,
            ec2_key_pair: false,
            trust_on_first_use: false,
            host,
            user,
            port,
            host_key_sha256,
            known_hosts,
            jump_hosts: Vec::new(),
            outbound_proxy: None,
            proxy_command: None,
            route: None,
            password_prompt: true,
            agent: false,
            pageant: false,
            agent_forward: false,
            x11: None,
            reuse_session: false,
            login_script: Vec::new(),
            keyboard_interactive: false,
            socks_ports: Vec::new(),
            local_forwards: Vec::new(),
            remote_forwards: Vec::new(),
            identity_file: None,
            passphrase_env: None,
            password_env: None,
        }
    }

    pub fn key_passphrase_store(
        &self,
        profile: &str,
    ) -> Option<crate::credentials::WindowsPassword> {
        if self.passphrase_env.is_some() {
            return None;
        }
        self.identity_file
            .as_ref()
            .map(|path| crate::credentials::WindowsPassword::for_key(profile, path))
    }

    pub fn connection_options(
        &self,
        id: &str,
    ) -> gpui_kit::Result<tabby_terminal_core::ssh::SshOptions> {
        if !self.jump_hosts.is_empty() {
            match &self.route {
                Some(Ok(_)) => {}
                Some(Err(message)) => return Err(std::io::Error::other(message.clone()).into()),
                None => {
                    return Err(
                        std::io::Error::other("SSH jump profiles have not been resolved").into(),
                    );
                }
            }
        }
        let mut options = self.options(id);
        if let Some(first) = options.jump_hosts.first_mut() {
            if options.outbound_proxy.is_none() && options.proxy_command.is_none() {
                options.outbound_proxy = first.outbound_proxy.take();
                options.proxy_command = first.proxy_command.take();
            }
        }
        if self.reuse_session {
            // Include the full destination and jump profile settings, so a changed
            // trust policy, account, or forward list cannot hit an old pool entry.
            let hops = self.route.as_ref().and_then(|route| route.as_ref().ok());
            options.reuse_key = Some(serde_json::to_string(&(id, self, hops))?);
        }
        Ok(options)
    }

    pub fn options(&self, profile: &str) -> tabby_terminal_core::ssh::SshOptions {
        use tabby_terminal_core::ssh::{LocalForward, RemoteForward, SshOptions};
        SshOptions {
            ec2_instance_connect: self.ec2_instance_connect.clone(),
            tofu_directory: self.trust_on_first_use.then(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("Tabby Native")
                    .join("ec2-host-keys")
            }),
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            jump_hosts: self
                .route
                .as_ref()
                .and_then(|route| route.as_ref().ok())
                .map(|hops| hops.iter().map(|(id, ssh)| ssh.options(id)).collect())
                .unwrap_or_default(),
            outbound_proxy: self.outbound_proxy.as_ref().map(|proxy| {
                tabby_terminal_core::ssh::OutboundProxy {
                    kind: match proxy.kind {
                        ProxyType::HttpConnect => tabby_terminal_core::ssh::ProxyKind::HttpConnect,
                        ProxyType::Socks5 => tabby_terminal_core::ssh::ProxyKind::Socks5,
                    },
                    host: proxy.host.clone(),
                    port: proxy.port,
                    auth: proxy
                        .username
                        .as_ref()
                        .zip(proxy.password_env.as_ref())
                        .map(|(username, password_env)| {
                            tabby_terminal_core::ssh::ProxyAuthentication {
                                username: username.clone(),
                                password_env: password_env.clone(),
                            }
                        }),
                }
            }),
            proxy_command: self.proxy_command.clone(),
            host_key_sha256: self.host_key_sha256.clone(),
            known_hosts: self.known_hosts.clone(),
            agent: self.agent,
            reuse_key: None,
            login_script: self.login_script.clone(),
            pageant: self.pageant,
            agent_forward: self.agent_forward,
            x11: self
                .x11
                .as_ref()
                .map(|x11| tabby_terminal_core::ssh::X11Options {
                    port: x11.port,
                    screen: x11.screen,
                    cookie_env: x11.cookie_env.clone(),
                }),
            keyboard_interactive: self.keyboard_interactive,
            socks_ports: self.socks_ports.clone(),
            identity_file: self.identity_file.clone(),
            passphrase_env: self.passphrase_env.clone(),
            password_env: self.password_env.clone(),
            saved_password: self.password_prompt.then(|| {
                std::sync::Arc::new(self.password_store(profile))
                    as std::sync::Arc<dyn tabby_terminal_core::ssh::SavedPassword>
            }),
            saved_key_passphrase: self.key_passphrase_store(profile).map(|store| {
                std::sync::Arc::new(store)
                    as std::sync::Arc<dyn tabby_terminal_core::ssh::SavedPassword>
            }),
            local_forwards: self
                .local_forwards
                .iter()
                .map(|forward| LocalForward {
                    listen_port: forward.listen_port,
                    target_host: forward.target_host.clone(),
                    target_port: forward.target_port,
                })
                .collect(),
            remote_forwards: self
                .remote_forwards
                .iter()
                .map(|forward| RemoteForward {
                    listen_port: forward.listen_port,
                    target_port: forward.target_port,
                })
                .collect(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles {
    pub default_profile: String,
    pub profiles: Vec<Profile>,
}

impl Default for Profiles {
    fn default() -> Self {
        let id = String::from("cmd");
        Self {
            default_profile: id.clone(),
            profiles: vec![Profile {
                id,
                name: "Command Prompt".into(),
                cwd: None,
                env: HashMap::new(),
                color_scheme: None,
                scrollback: default_history(),
                transport: Transport::Local {
                    command: std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into()),
                    args: vec!["/d".into()],
                },
            }],
        }
    }
}

impl Profiles {
    pub fn load(path: &Path) -> gpui_kit::Result<Self> {
        let source = std::fs::read_to_string(path)?;
        let mut config: Self = match path.extension().and_then(|extension| extension.to_str()) {
            Some("yaml" | "yml") => serde_saphyr::from_str(&source)?,
            _ => toml::from_str(&source)?,
        };
        let mut ids = std::collections::HashSet::new();
        for profile in &mut config.profiles {
            if profile.id.trim().is_empty()
                || profile.name.trim().is_empty()
                || !ids.insert(&profile.id)
            {
                return Err(std::io::Error::other(
                    "Profile ids must be unique and ids and names must be nonempty",
                )
                .into());
            }
            if profile.scrollback > 25_000 {
                return Err(std::io::Error::other(format!(
                    "Profile {} exceeds the 25,000-line scrollback limit",
                    profile.id
                ))
                .into());
            }
            match &mut profile.transport {
                Transport::Ssh(ssh) => {
                    ssh.validate()?;
                    for file in [&mut ssh.identity_file, &mut ssh.known_hosts]
                        .into_iter()
                        .flatten()
                    {
                        *file = path.parent().unwrap_or_else(|| Path::new(".")).join(&*file);
                    }
                }
                Transport::Serial { port, baud_rate } => {
                    if port.trim().is_empty() || *baud_rate == 0 {
                        return Err(std::io::Error::other(format!(
                            "Invalid serial port or baud rate in profile {}",
                            profile.id
                        ))
                        .into());
                    }
                }
                Transport::Telnet { host, port } => {
                    if host.trim().is_empty() || *port == 0 {
                        return Err(std::io::Error::other(format!(
                            "Invalid Telnet endpoint in profile {}",
                            profile.id
                        ))
                        .into());
                    }
                }
                Transport::Local { command, .. } if command.trim().is_empty() => {
                    return Err(
                        std::io::Error::other("Local profile command cannot be empty").into(),
                    );
                }
                Transport::Local { .. } => {}
            }
            if let Some(scheme) = &mut profile.color_scheme {
                *scheme = path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(&*scheme);
            }
            profile.palette()?;
        }
        if !ids.contains(&config.default_profile) {
            return Err(
                std::io::Error::other("default_profile must name a configured profile").into(),
            );
        }
        Ok(config)
    }

    pub fn default_profile(&self) -> &Profile {
        self.profiles
            .iter()
            .find(|profile| profile.id == self.default_profile)
            .expect("the default profile was validated")
    }
}

impl Profile {
    pub fn resolve_route<'a>(&mut self, registry: impl Clone + Iterator<Item = &'a Profile>) {
        let Transport::Ssh(ssh) = &mut self.transport else {
            return;
        };
        fn visit<'a>(
            id: &str,
            registry: impl Clone + Iterator<Item = &'a Profile>,
            visited: &mut std::collections::HashSet<String>,
            ordered: &mut Vec<(String, SshProfile)>,
            outer_socket_override: bool,
        ) -> Result<(), String> {
            if visited.len() > 8 || !visited.insert(id.to_owned()) {
                return Err(format!("Repeated or excessive SSH jump profile '{id}'"));
            }
            let profile = registry
                .clone()
                .find(|candidate| candidate.id == id)
                .ok_or_else(|| format!("Unknown SSH jump profile '{id}'"))?;
            let Transport::Ssh(mut hop) = profile.transport.clone() else {
                return Err(format!("Jump profile '{id}' must use SSH"));
            };
            let nested = std::mem::take(&mut hop.jump_hosts);
            let socket_override = hop.outbound_proxy.is_some() || hop.proxy_command.is_some();
            if socket_override
                && (outer_socket_override || !ordered.is_empty() || !nested.is_empty())
            {
                return Err(format!(
                    "Jump profile '{id}' specifies a proxy after the initial connection"
                ));
            }
            for ancestor in nested {
                visit(
                    &ancestor,
                    registry.clone(),
                    visited,
                    ordered,
                    outer_socket_override,
                )?;
            }
            hop.route = None;
            ordered.push((id.to_owned(), hop));
            Ok(())
        }
        let mut visited = std::collections::HashSet::from([self.id.clone()]);
        let mut ordered = Vec::new();
        let outer_socket_override = ssh.outbound_proxy.is_some() || ssh.proxy_command.is_some();
        ssh.route = Some(
            ssh.jump_hosts
                .iter()
                .try_for_each(|id| {
                    visit(
                        id,
                        registry.clone(),
                        &mut visited,
                        &mut ordered,
                        outer_socket_override,
                    )
                })
                .map(|()| ordered),
        );
    }

    pub fn palette(&self) -> gpui_kit::Result<tabby_terminal_core::Palette> {
        let Some(path) = &self.color_scheme else {
            return Ok(crate::appearance::palette());
        };
        let source = std::fs::read_to_string(path)?;
        let scheme: ColorScheme = match path.extension().and_then(|extension| extension.to_str()) {
            Some("yaml" | "yml") => serde_saphyr::from_str(&source)?,
            _ => serde_json::from_str(&source)?,
        };
        let mut palette = tabby_terminal_core::Palette {
            foreground: Some(parse_color(&scheme.foreground)?),
            background: Some(parse_color(&scheme.background)?),
            cursor: scheme.cursor.as_deref().map(parse_color).transpose()?,
            ..Default::default()
        };
        for (target, value) in palette.ansi.iter_mut().zip(&scheme.colors) {
            *target = Some(parse_color(value)?);
        }
        Ok(palette)
    }

    pub fn command(&self) -> gpui_kit::Result<(String, Vec<String>)> {
        match &self.transport {
            Transport::Local { command, args } if !command.trim().is_empty() => {
                Ok((command.clone(), args.clone()))
            }
            _ => Err(
                std::io::Error::other(format!("Invalid transport in profile {}", self.id)).into(),
            ),
        }
    }
}

#[derive(Deserialize)]
struct ColorScheme {
    foreground: String,
    background: String,
    cursor: Option<String>,
    colors: [String; 16],
}

fn parse_color(text: &str) -> gpui_kit::Result<u32> {
    let Some(hex) = text
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return Err(std::io::Error::other(format!("Expected a #RRGGBB color, got {text}")).into());
    };
    Ok(u32::from_str_radix(hex, 16)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_profiles_resolve_a_relative_tabby_palette() {
        let dir = tempfile::tempdir().unwrap();
        let profile_path = dir.path().join("profiles.yaml");
        let scheme_path = dir.path().join("scheme.json");
        let scheme = serde_json::json!({
            "name": "Sample",
            "background": "#001122",
            "foreground": "#ddeeff",
            "cursor": "#ff0000",
            "colors": vec!["#123456"; 16],
        });
        std::fs::write(scheme_path, scheme.to_string()).unwrap();
        std::fs::write(
            &profile_path,
            r#"
default_profile: local
profiles:
  - id: local
    name: Local
    color_scheme: scheme.json
    transport:
      type: local
      command: cmd.exe
"#,
        )
        .unwrap();
        let profiles = Profiles::load(&profile_path).unwrap();
        let palette = profiles.default_profile().palette().unwrap();
        assert_eq!(palette.background, Some(0x001122));
        assert_eq!(palette.ansi, [Some(0x123456); 16]);
    }

    #[test]
    fn toml_profiles_support_ssh_and_reject_option_like_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.toml");
        let source = r#"
default_profile = "remote"
[[profiles]]
id = "remote"
name = "Remote"
[profiles.transport]
type = "ssh"
host = "host.example"
user = "tester"
port = 2222
host_key_sha256 = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
identity_file = "id_ed25519"
"#;
        std::fs::write(&path, source).unwrap();
        let profiles = Profiles::load(&path).unwrap();
        let Transport::Ssh(profile) = &profiles.default_profile().transport else {
            panic!("Expected SSH profile")
        };
        assert_eq!(profile.options("test").port, 2222);
        assert_eq!(profile.options("test").user, "tester");
        assert_eq!(
            profile.options("test").identity_file,
            Some(dir.path().join("id_ed25519"))
        );
        std::fs::write(
            &path,
            source.replace("host.example", "-oProxyCommand=invalid"),
        )
        .unwrap();
        assert!(Profiles::load(&path).is_err());
    }
}
