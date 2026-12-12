use crate::{
    legacy_ssh::Import,
    profiles::{Profile, SshProfile, Transport},
};
use gpui_kit::Result;
use relay_terminal_core::ssh::ProxyCommand;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

#[derive(Default)]
struct Config {
    blocks: Vec<Block>,
    aliases: BTreeSet<String>,
}

struct Block {
    selector: Selector,
    options: Vec<(String, Vec<String>)>,
}

enum Selector {
    Host(Vec<String>),
    Match(Vec<Criterion>),
}

enum Criterion {
    Final(bool),
    Field {
        name: String,
        patterns: Vec<String>,
        negate: bool,
    },
}

impl Selector {
    fn applies(
        &self,
        original: &str,
        host: &str,
        user: &str,
        localuser: &str,
        final_pass: bool,
    ) -> bool {
        match self {
            Self::Host(patterns) => host_matches(patterns, original),
            Self::Match(criteria) => criteria.iter().all(|criterion| match criterion {
                Criterion::Final(wanted) => *wanted == final_pass,
                Criterion::Field {
                    name,
                    patterns,
                    negate,
                } => {
                    let (value, case_sensitive) = match name.as_str() {
                        "host" => (host, false),
                        "originalhost" => (original, false),
                        "user" => (user, true),
                        _ => (localuser, true),
                    };
                    match_patterns(patterns, value, case_sensitive) != *negate
                }
            }),
        }
    }
}

fn match_selector(values: &[String]) -> std::io::Result<Selector> {
    let mut criteria = Vec::new();
    let mut tokens = values.iter();
    while let Some(value) = tokens.next() {
        let (negate, name) = value
            .strip_prefix('!')
            .map_or((false, value.as_str()), |name| (true, name));
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "all"
                if !negate
                    && (values.len() == 1
                        || values.len() == 2 && values[0].eq_ignore_ascii_case("final")) => {}
            "final" => criteria.push(Criterion::Final(!negate)),
            "canonical" if !negate => {
                return Err(io::Error::other(
                    "Match canonical requires DNS canonicalization",
                ));
            }
            "host" | "originalhost" | "user" | "localuser" => {
                let patterns = tokens
                    .next()
                    .ok_or_else(|| io::Error::other("Missing OpenSSH Match pattern"))?
                    .split(',')
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if patterns.iter().any(|pattern| pattern.is_empty()) {
                    return Err(io::Error::other("Empty OpenSSH Match pattern"));
                }
                criteria.push(Criterion::Field {
                    name,
                    patterns,
                    negate,
                });
            }
            _ => {
                return Err(io::Error::other(format!(
                    "OpenSSH Match criterion '{name}' requires manual translation"
                )));
            }
        }
    }
    if values.is_empty() {
        return Err(io::Error::other("Missing OpenSSH Match criteria"));
    }
    Ok(Selector::Match(criteria))
}

pub fn read(path: &Path) -> Result<Import> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("Could not locate the OpenSSH home directory"))?;
    let user = std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default();
    import(path, &home, &user)
}

fn import(path: &Path, home: &Path, user: &str) -> Result<Import> {
    let mut config = Config::default();
    config.blocks.push(Block {
        selector: Selector::Host(vec!["*".into()]),
        options: vec![],
    });
    let mut files = 0;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    config.load(path, base, home, 0, &mut files)?;
    let mut profiles = BTreeMap::new();
    let mut skipped = 0;
    for alias in &config.aliases {
        let mut branch = BTreeMap::new();
        let mut stack = Vec::new();
        if config
            .make_profile(alias, home, user, &mut stack, &mut branch)
            .is_ok()
        {
            profiles.extend(branch);
        } else {
            skipped += 1;
        }
    }
    Ok(Import {
        logins: profiles.into_values().collect(),
        skipped,
    })
}

impl Config {
    fn load(
        &mut self,
        path: &Path,
        base: &Path,
        home: &Path,
        depth: usize,
        files: &mut usize,
    ) -> Result<()> {
        if depth > 8 || *files >= 64 || std::fs::metadata(path)?.len() > 1024 * 1024 {
            return Err(io::Error::other("OpenSSH Include or config size limit exceeded").into());
        }
        *files += 1;
        let input = std::fs::read_to_string(path)?;
        for (index, line) in input.lines().enumerate() {
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let end = line
                .find(|ch: char| ch == '=' || ch.is_ascii_whitespace())
                .unwrap_or(line.len());
            let key = line[..end].to_ascii_lowercase();
            let args = line[end..]
                .trim_start()
                .trim_start_matches('=')
                .trim_start();
            let (values, shell) = words(args).map_err(|error| {
                io::Error::other(format!("OpenSSH config line {}: {error}", index + 1))
            })?;
            match key.as_str() {
                "host" => {
                    self.aliases.extend(
                        values
                            .iter()
                            .filter(|value| valid_host(value))
                            .map(|value| value.to_ascii_lowercase()),
                    );
                    self.blocks.push(Block {
                        selector: Selector::Host(values),
                        options: vec![],
                    });
                }
                "match" => self.blocks.push(Block {
                    selector: match_selector(&values)?,
                    options: Vec::new(),
                }),
                "include" => {
                    // Relative includes are relative to the selected config's directory.
                    if self
                        .blocks
                        .last()
                        .is_some_and(|b| !matches!(&b.selector, Selector::Host(patterns) if patterns.as_slice() == ["*"]))
                    {
                        return Err(io::Error::other(
                            "An Include inside a Host block requires manual translation",
                        )
                        .into());
                    }
                    for value in values {
                        let pattern = user_path(&value, home, base)?;
                        let pattern = pattern
                            .to_str()
                            .ok_or_else(|| io::Error::other("Invalid OpenSSH Include path"))?;
                        for included in glob::glob(pattern)? {
                            self.blocks.push(Block {
                                selector: Selector::Host(vec!["*".into()]),
                                options: vec![],
                            });
                            self.load(&included?, base, home, depth + 1, files)?;
                        }
                    }
                    self.blocks.push(Block {
                        selector: Selector::Host(vec!["*".into()]),
                        options: vec![],
                    });
                }
                _ => {
                    let values = if key == "proxycommand" && shell {
                        vec![String::new(), shell_text(args).trim().to_owned()]
                    } else {
                        values
                    };
                    self.blocks
                        .last_mut()
                        .ok_or_else(|| io::Error::other("OpenSSH parser has no active block"))?
                        .options
                        .push((key, values));
                }
            }
        }
        Ok(())
    }

    fn make_profile(
        &self,
        endpoint: &str,
        home: &Path,
        fallback_user: &str,
        stack: &mut Vec<String>,
        built: &mut BTreeMap<String, Profile>,
    ) -> Result<String> {
        let (alias, explicit_user, explicit_port) = endpoint_parts(endpoint)?;
        let normalized = format!(
            "{}@{}:{}",
            explicit_user.unwrap_or_default(),
            alias.to_ascii_lowercase(),
            explicit_port.unwrap_or_default()
        );
        let id = format!(
            "openssh-{}",
            normalized
                .bytes()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        if built.contains_key(&id) {
            return Ok(id);
        }
        if stack.contains(&id) || stack.len() > 8 || built.len() >= 64 {
            return Err(io::Error::other("Cyclic or excessive OpenSSH jump chain").into());
        }
        stack.push(id.clone());
        let mut identity_files = Vec::new();
        let mut options = BTreeMap::<&str, &[String]>::new();
        let needs_final = self.blocks.iter().any(|block| {
            matches!(&block.selector, Selector::Match(criteria)
                if criteria.iter().any(|criterion| matches!(criterion, Criterion::Final(_))))
        });
        for final_pass in [false, true].into_iter().take(1 + usize::from(needs_final)) {
            for block in &self.blocks {
                let configured = |name| {
                    options
                        .get(name)
                        .and_then(|values| values.first())
                        .map(String::as_str)
                };
                let host = configured("hostname").unwrap_or(alias).replace("%h", alias);
                let user = explicit_user
                    .or_else(|| configured("user"))
                    .unwrap_or(fallback_user);
                if !block
                    .selector
                    .applies(alias, &host, user, fallback_user, final_pass)
                {
                    continue;
                }
                for (key, values) in &block.options {
                    if key == "identityfile" {
                        for value in values {
                            if !identity_files.contains(value) {
                                identity_files.push(value.clone());
                            }
                        }
                    }
                    if key == "proxyjump" && options.contains_key("proxycommand")
                        || key == "proxycommand" && options.contains_key("proxyjump")
                    {
                        continue;
                    }
                    options.entry(key).or_insert(values);
                }
            }
        }
        let first = |name| {
            options
                .get(name)
                .and_then(|values| values.first())
                .map(String::as_str)
        };
        if [
            "hostkeyalias",
            "knownhostscommand",
            "canonicalizehostname",
            "certificatefile",
        ]
        .iter()
        .any(|name| {
            first(*name)
                .is_some_and(|value| !matches!(value.to_ascii_lowercase().as_str(), "none" | "no"))
        }) || identity_files.len() > 1
        {
            return Err(
                io::Error::other("OpenSSH alias needs manual trust or identity setup").into(),
            );
        }
        let host = first("hostname").unwrap_or(alias).replace("%h", alias);
        if !valid_host(&host) {
            return Err(io::Error::other("Invalid OpenSSH destination").into());
        }
        let user = explicit_user
            .or_else(|| first("user"))
            .unwrap_or(fallback_user);
        let port = explicit_port
            .or_else(|| first("port"))
            .unwrap_or("22")
            .parse::<u16>()?;
        let ssh_home = home.join(".ssh");
        let known_hosts = match options.get("userknownhostsfile") {
            Some([file]) if !file.eq_ignore_ascii_case("none") => user_path(file, home, &ssh_home)?,
            Some(_) => {
                return Err(io::Error::other("OpenSSH alias needs one known_hosts file").into());
            }
            None => ssh_home.join("known_hosts"),
        };
        let identity = identity_files
            .first()
            .filter(|file| !file.eq_ignore_ascii_case("none"))
            .map(|file| user_path(file, home, &ssh_home))
            .transpose()?;
        let mut ssh = SshProfile::password_login(
            host.clone(),
            user.into(),
            port,
            known_hosts.to_string_lossy().into_owned(),
        );
        let disabled = |key| first(key).is_some_and(|value| value.eq_ignore_ascii_case("no"));
        let interactive = !disabled("kbdinteractiveauthentication");
        let preference =
            first("preferredauthentications").and_then(|value| value.split(',').next());
        let use_key = !disabled("pubkeyauthentication")
            && !matches!(preference, Some("password" | "keyboard-interactive"));
        let batch = first("batchmode") == Some("yes");
        let password = !disabled("passwordauthentication") && !batch;
        let key_path = use_key.then_some(identity).flatten();
        let agent = use_key
            && key_path.is_none()
            && first("identitiesonly") != Some("yes")
            && first("identityagent") != Some("none")
            && (!password
                || preference == Some("publickey")
                || std::env::var_os("SSH_AUTH_SOCK").is_some());
        let interactive = !batch && interactive && preference != Some("password");
        ssh.update_login(
            host,
            user.into(),
            port,
            known_hosts.to_string_lossy().into_owned(),
            key_path
                .as_ref()
                .map(|key| key.to_string_lossy().into_owned())
                .unwrap_or_default(),
            agent,
            interactive,
        )?;
        ssh.password_prompt = password
            && !agent
            && key_path.is_none()
            && (preference != Some("keyboard-interactive") || !interactive);
        ssh.agent_forward = first("forwardagent") == Some("yes");
        if let Some(values) = options.get("proxycommand") {
            if !matches!(*values, [only] if only.eq_ignore_ascii_case("none")) {
                ssh.proxy_command = Some(command(values, alias, home, &ssh_home)?);
            }
        }
        if let Some(jumps) = first("proxyjump").filter(|value| !value.eq_ignore_ascii_case("none"))
        {
            for jump in jumps.split(',') {
                let hop_id = self.make_profile(jump, home, fallback_user, stack, built)?;
                ssh.jump_hosts.push(hop_id);
            }
        }
        ssh.validate()?;
        stack.pop();
        built.insert(
            id.clone(),
            Profile {
                id: id.clone(),
                name: endpoint.to_owned(),
                cwd: None,
                env: Default::default(),
                color_scheme: None,
                scrollback: 25_000,
                transport: Transport::Ssh(ssh),
            },
        );
        Ok(id)
    }
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && (host.parse::<std::net::IpAddr>().is_ok()
            || host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
}

fn endpoint_parts(endpoint: &str) -> Result<(&str, Option<&str>, Option<&str>)> {
    let (user, host) = endpoint
        .rsplit_once('@')
        .map_or((None, endpoint), |(user, host)| (Some(user), host));
    let (host, port) = if let Some(host) = host.strip_prefix('[') {
        let (address, suffix) = host
            .split_once(']')
            .ok_or_else(|| io::Error::other("Unclosed ProxyJump IPv6 address"))?;
        if !suffix.is_empty() && !suffix.starts_with(':') {
            return Err(io::Error::other("Invalid ProxyJump IPv6 suffix").into());
        }
        (address, suffix.strip_prefix(':'))
    } else if host.matches(':').count() == 1 {
        let (name, port) = host.split_once(':').unwrap_or((host, ""));
        (name, Some(port))
    } else {
        (host, None)
    };
    if !valid_host(host) || user.is_some_and(str::is_empty) {
        return Err(io::Error::other("Unsupported ProxyJump destination").into());
    }
    Ok((host, user, port))
}

fn host_matches(patterns: &[String], alias: &str) -> bool {
    match_patterns(patterns, alias, false)
}

fn match_patterns(patterns: &[String], alias: &str, case_sensitive: bool) -> bool {
    let options = glob::MatchOptions {
        case_sensitive,
        ..Default::default()
    };
    let mut positive = false;
    for pattern in patterns {
        let (negative, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern.as_str()), |rest| (true, rest));
        if glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches_with(alias, options)) {
            if negative {
                return false;
            }
            positive = true;
        }
    }
    positive
}

fn user_path(value: &str, home: &Path, base: &Path) -> Result<PathBuf> {
    if value.contains(['%', '$'])
        || value.starts_with('~')
            && !value
                .strip_prefix('~')
                .is_some_and(|rest| rest.starts_with(['/', '\\']))
    {
        return Err(io::Error::other("Unsupported OpenSSH path expansion").into());
    }
    let path = if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        home.join(relative)
    } else {
        base.join(value)
    };
    Ok(std::path::absolute(path)?)
}

fn command(values: &[String], alias: &str, home: &Path, ssh_home: &Path) -> Result<ProxyCommand> {
    let (program, args) = values
        .split_first()
        .ok_or_else(|| io::Error::other("Shell ProxyCommand requires manual translation"))?;
    if program.is_empty() {
        let shell = args
            .first()
            .ok_or_else(|| io::Error::other("Missing shell ProxyCommand"))?;
        #[cfg(windows)]
        let program = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32/cmd.exe"))
            .ok_or_else(|| io::Error::other("Windows command shell unavailable"))?;
        #[cfg(not(windows))]
        let program = PathBuf::from("/bin/sh");
        let command = ProxyCommand {
            program,
            args: Vec::new(),
            shell: Some(expand_alias(shell, alias)?),
        };
        command.validate()?;
        return Ok(command);
    }
    let program = if matches!(program.to_ascii_lowercase().as_str(), "ssh" | "ssh.exe") {
        #[cfg(windows)]
        let path = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32/OpenSSH/ssh.exe"))
            .ok_or_else(|| io::Error::other("System OpenSSH executable unavailable"))?;
        #[cfg(not(windows))]
        let path = PathBuf::from("/usr/bin/ssh");
        path
    } else if Path::new(program).is_absolute()
        || program
            .strip_prefix('~')
            .is_some_and(|rest| rest.starts_with(['/', '\\']))
    {
        user_path(program, home, ssh_home)?
    } else {
        return Err(
            io::Error::other("OpenSSH ProxyCommand requires an absolute executable path").into(),
        );
    };
    let args = args
        .iter()
        .map(|arg| expand_alias(arg, alias))
        .collect::<std::io::Result<Vec<_>>>()?;
    let command = ProxyCommand {
        program,
        args,
        shell: None,
    };
    command.validate()?;
    Ok(command)
}

fn expand_alias(arg: &str, alias: &str) -> std::io::Result<String> {
    let mut output = String::new();
    let mut chars = arg.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => output.push_str(alias),
            Some(next @ ('h' | 'p' | 'r' | '%')) => {
                output.push('%');
                output.push(next);
            }
            _ => return Err(io::Error::other("Unsupported OpenSSH ProxyCommand token")),
        }
    }
    Ok(output)
}

fn shell_text(args: &str) -> &str {
    // A comment starts outside quotes and at a token boundary.
    let mut quote = None;
    let mut escaped = false;
    let mut boundary = true;
    for (index, ch) in args.char_indices() {
        if escaped {
            escaped = false;
            boundary = false;
            continue;
        }
        match ch {
            '\\' if quote != Some('\'') => escaped = true,
            '"' | '\'' if quote == Some(ch) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            '#' if quote.is_none() && boundary => return &args[..index],
            _ => {}
        }
        boundary = quote.is_none() && ch.is_whitespace();
    }
    args
}

fn words(input: &str) -> std::io::Result<(Vec<String>, bool)> {
    let mut values = Vec::new();
    let mut value = String::new();
    let mut quote = None;
    let mut started = false;
    let mut shell = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' | '\'' if quote == Some(ch) => quote = None,
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                started = true;
            }
            '\\' if quote != Some('\'')
                && chars.peek().is_some_and(|next| {
                    *next == '"'
                        || quote.is_none()
                            && (next.is_whitespace()
                                || *next == '#'
                                || *next == '\\'
                                || *next == '\'')
                }) =>
            {
                value.push(chars.next().unwrap_or(ch));
                started = true;
            }
            '#' if quote.is_none() && !started => break,
            ch if ch.is_ascii_whitespace() && quote.is_none() => {
                if started {
                    values.push(std::mem::take(&mut value));
                    started = false;
                }
            }
            ch => {
                shell |= matches!(ch, '|' | '&' | ';' | '<' | '>') && quote.is_none()
                    || matches!(ch, '\u{60}' | '$') && quote != Some('\'');
                value.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(io::Error::other("Unclosed quote"));
    }
    if started {
        values.push(value);
    }
    Ok((values, shell))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_aliases_includes_nested_jumps_and_native_proxy_arguments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config");
        let helper = dir.path().join("proxy helper.exe");
        std::fs::write(
            dir.path().join("aliases.conf"),
            format!(
                r#"
Host edge
  HostName edge.example
  ProxyCommand "{}" --remote "%h:%p" --alias %n
Host middle
  HostName middle.example
  ProxyJump edge
Host work
  HostName work.example
  ProxyJump middle,deployer@last.example:2222
  ProxyCommand "{}" overwritten
Host ignored
  ProxyCommand "{}" | shell
Host !ignored *
  User defaults
  UserKnownHostsFile ~/test-known-hosts
"#,
                helper.display(),
                helper.display(),
                helper.display()
            ),
        )?;
        std::fs::write(
            &path,
            "Host *
  PreferredAuthentications password
Include aliases.conf
",
        )?;
        let imported = import(&path, dir.path(), "localuser")?;
        assert_eq!(imported.skipped, 0);
        let mut profile = imported
            .logins
            .iter()
            .find(|profile| profile.name == "work")
            .expect("destination alias")
            .clone();
        profile.resolve_route(imported.logins.iter());
        let Transport::Ssh(ssh) = &profile.transport else {
            panic!("Expected SSH profile");
        };
        let options = ssh.connection_options(&profile.id)?;
        assert_eq!(options.host, "work.example");
        assert_eq!(options.user, "defaults");
        let route = options
            .jump_hosts
            .iter()
            .map(|hop| hop.host.as_str())
            .collect::<Vec<_>>();
        assert_eq!(route, ["edge.example", "middle.example", "last.example"]);
        assert_eq!(options.jump_hosts[2].port, 2222);
        assert_eq!(options.jump_hosts[2].user, "deployer");
        let command = options
            .proxy_command
            .expect("first hop has a native helper");
        assert_eq!(command.program, helper);
        assert_eq!(command.args, ["--remote", "%h:%p", "--alias", "edge"]);
        assert!(
            options
                .jump_hosts
                .iter()
                .all(|hop| hop.proxy_command.is_none())
        );
        Ok(())
    }

    #[test]
    fn match_final_preserves_first_values_and_honors_negation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            r#"
Match final originalhost work host !ignored,name.example localuser operator
  Port 2222
  User overridden
Host work
  HostName name.example
  User deploy
Host ignored
  HostName ignored
Match all
  PreferredAuthentications password
"#,
        )?;
        let imported = import(&path, dir.path(), "operator")?;
        assert_eq!(imported.skipped, 0);
        for profile in imported.logins {
            let Transport::Ssh(ssh) = &profile.transport else {
                panic!("Expected SSH profile");
            };
            let options = ssh.connection_options(&profile.id)?;
            if profile.name == "work" {
                assert_eq!((options.port, options.user.as_str()), (2222, "deploy"));
            } else {
                assert_eq!((options.port, options.user.as_str()), (22, "operator"));
            }
        }
        Ok(())
    }

    #[test]
    fn cyclic_jump_is_rejected_and_shell_text_is_preserved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config");
        let helper = dir.path().join("proxy.exe");
        std::fs::write(
            &path,
            format!(
                "Host one
 ProxyJump two
Host two
 ProxyJump one
Host shell
 ProxyCommand \"{}\" \"$VARIABLE\"
",
                helper.display()
            ),
        )?;
        let imported = import(&path, dir.path(), "local")?;
        assert_eq!(imported.skipped, 2);
        let Transport::Ssh(ssh) = &imported.logins[0].transport else {
            panic!("Expected SSH profile");
        };
        assert!(
            ssh.proxy_command
                .as_ref()
                .and_then(|command| command.shell.as_deref())
                .is_some_and(|shell| shell.contains("$VARIABLE"))
        );
        Ok(())
    }
}

#[cfg(all(test, windows))]
#[test]
fn imported_multihop_uses_both_windows_jump_servers() -> Result<()> {
    use relay_terminal_core::{Size, ssh::SshConnection};
    use russh::{
        Channel, ChannelOpenFailure, Pty,
        keys::{Algorithm, PrivateKey, PublicKey},
        server::{self, Server},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::{TcpListener, TcpStream};
    struct Peer {
        identity: PublicKey,
        next: Option<(&'static str, u16)>,
        forwards: Arc<AtomicUsize>,
    }
    impl Server for Peer {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            Self {
                identity: self.identity.clone(),
                next: self.next,
                forwards: self.forwards.clone(),
            }
        }
    }
    impl server::Handler for Peer {
        type Error = anyhow::Error;
        async fn auth_publickey(
            &mut self,
            user: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth> {
            Ok(if user == "fixture" && key.public_key == &self.identity {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            })
        }
        async fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<server::Msg>,
            host: &str,
            port: u32,
            _: &str,
            _: u32,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<()> {
            match self.next {
                Some((name, next)) if name == host && u32::from(next) == port => {
                    let mut socket = TcpStream::connect(("127.0.0.1", next)).await?;
                    self.forwards.fetch_add(1, Ordering::SeqCst);
                    reply.accept().await;
                    tokio::spawn(async move {
                        let _ =
                            tokio::io::copy_bidirectional(&mut socket, &mut channel.into_stream())
                                .await;
                    });
                }
                _ => {
                    reply
                        .reject(ChannelOpenFailure::AdministrativelyProhibited)
                        .await
                }
            }
            Ok(())
        }
        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<()> {
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _: &str,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            _: &[(Pty, u32)],
            session: &mut server::Session,
        ) -> Result<()> {
            session.channel_success(channel)?;
            Ok(())
        }
        async fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut server::Session,
        ) -> Result<()> {
            session.channel_success(channel)?;
            session.data(channel, b"IMPORTED-MULTIHOP".to_vec())?;
            Ok(())
        }
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let base = tempfile::tempdir()?;
    let key_path = base.path().join("identity");
    let known_path = base.path().join("known_hosts");
    let cfg_path = base.path().join("config");
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    std::fs::write(
        &key_path,
        identity.to_openssh(Default::default())?.as_bytes(),
    )?;
    let forwards = Arc::new(AtomicUsize::new(0));
    let mut servers = Vec::new();
    let mut ports = BTreeMap::new();
    let mut known_hosts = String::new();
    let mut next = None;
    for (alias, host) in [
        ("work", "work.fixture.invalid"),
        ("inner", "inner.fixture.invalid"),
        ("edge", "127.0.0.1"),
    ] {
        let listener = runtime.block_on(async { TcpListener::bind(("127.0.0.1", 0)).await })?;
        let port = listener.local_addr()?.port();
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        known_hosts.push_str(&format!(
            "[{host}]:{port} {}\n",
            key.public_key().to_openssh()?
        ));
        ports.insert(alias, port);
        let mut peer = Peer {
            identity: identity.public_key().clone(),
            next,
            forwards: forwards.clone(),
        };
        servers.push(runtime.spawn(async move {
            peer.run_on_socket(
                Arc::new(server::Config {
                    keys: vec![key],
                    auth_rejection_time: std::time::Duration::ZERO,
                    ..Default::default()
                }),
                &listener,
            )
            .await
        }));
        next = Some((host, port));
    }
    std::fs::write(&known_path, known_hosts)?;
    std::fs::write(
        &cfg_path,
        format!(
            r#"
Host *
 User fixture
 IdentityFile "{}"
 UserKnownHostsFile "{}"
Host edge
 HostName 127.0.0.1
 Port {}
Host inner
 HostName inner.fixture.invalid
 Port {}
 ProxyJump edge
Host work
 HostName work.fixture.invalid
 Port {}
Match host work.fixture.invalid user fixture
 ProxyJump inner
"#,
            key_path.display(),
            known_path.display(),
            ports["edge"],
            ports["inner"],
            ports["work"]
        ),
    )?;
    let imported = import(&cfg_path, base.path(), "fixture")?;
    assert_eq!(imported.skipped, 0);
    let mut work = imported
        .logins
        .iter()
        .find(|profile| profile.name == "work")
        .expect("work alias")
        .clone();
    work.resolve_route(imported.logins.iter());
    let Transport::Ssh(ssh) = work.transport else {
        panic!("Expected imported SSH profile")
    };
    let options = ssh.connection_options(&work.id)?;
    assert_eq!(options.jump_hosts.len(), 2);
    let connected = SshConnection::connect(options)?;
    let terminal = connected.terminal(Size::checked(80, 24)?, 200)?;
    let mut cells = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(view) = terminal.try_snapshot(None, &mut cells)? {
            let text = cells
                .iter()
                .take(view.columns)
                .map(|cell| cell.character)
                .collect::<String>();
            if text.starts_with("IMPORTED-MULTIHOP") {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Destination shell output missing"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(forwards.load(Ordering::SeqCst), 2);
    connected.disconnect();
    for server in servers {
        server.abort();
    }
    assert!(!ssh.host.is_empty());

    Ok(())
}
