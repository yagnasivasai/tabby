use super::{DEADLINE, Handler, SshOptions};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    client::{AuthResult, Handle, KeyboardInteractiveAuthResponse, Prompt},
    keys::{
        PrivateKeyWithHashAlg,
        agent::{AgentIdentity, client::AgentClient},
        load_secret_key,
    },
};
use std::{sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::timeout};

use zeroize::Zeroizing;

pub trait SavedPassword: Send + Sync {
    fn load(&self) -> Result<Option<Zeroizing<String>>>;
    fn save(&self, password: &str) -> Result<()>;
}

struct AuthReply {
    answers: Vec<String>,
    remember: bool,
}

pub struct AuthChallenge {
    pub title: String,
    pub instructions: String,
    pub prompts: Vec<russh::client::Prompt>,
    pub can_remember: bool,
    reply: oneshot::Sender<AuthReply>,
}

impl AuthChallenge {
    pub fn respond(self, answers: Vec<String>) {
        self.respond_with_remember(answers, false);
    }

    pub fn respond_with_remember(self, answers: Vec<String>, remember: bool) {
        let _ = self.reply.send(AuthReply {
            answers,
            remember: remember && self.can_remember,
        });
    }
}

pub(super) async fn authenticate(
    peer: &mut Handle<Handler>,
    options: &SshOptions,
    sender: Option<async_channel::Sender<AuthChallenge>>,
) -> Result<Option<String>> {
    if let Some(ec2) = &options.ec2_instance_connect {
        let key = timeout(Duration::from_secs(45), ec2.ephemeral_key(&options.user))
            .await
            .context("AWS Instance Connect timed out")??;
        let result = timeout(
            DEADLINE,
            peer.authenticate_publickey(
                &options.user,
                PrivateKeyWithHashAlg::new(Arc::new(key), None),
            ),
        )
        .await
        .context("EC2 SSH authentication timed out")??;
        ensure!(result.success(), "EC2 rejected the temporary SSH key");
        return Ok(None);
    }
    if let Some(store) = &options.saved_password {
        return password_login(peer, options, store.as_ref(), sender).await;
    }
    if let (Some(identity), Some(store)) = (&options.identity_file, &options.saved_key_passphrase) {
        return key_login(peer, options, identity, store.as_ref(), sender).await;
    }
    let primary = timeout(DEADLINE, authenticate_primary(peer, options))
        .await
        .context("SSH authentication timed out")?;
    match primary {
        Ok(true) => return Ok(None),
        Err(error) if !options.keyboard_interactive => return Err(error),
        _ if !options.keyboard_interactive => bail!("SSH authentication was rejected"),
        _ => {}
    }
    interactive_login(peer, &options.user, sender).await?;
    Ok(None)
}

async fn interactive_login(
    peer: &mut Handle<Handler>,
    user: &str,
    sender: Option<async_channel::Sender<AuthChallenge>>,
) -> Result<()> {
    let sender =
        sender.context("Keyboard-interactive SSH needs an authentication prompt handler")?;
    timeout(Duration::from_secs(300), interactive(peer, user, sender))
        .await
        .context("Keyboard-interactive SSH timed out")?
}

async fn password_login(
    peer: &mut Handle<Handler>,
    options: &SshOptions,
    store: &dyn SavedPassword,
    sender: Option<async_channel::Sender<AuthChallenge>>,
) -> Result<Option<String>> {
    let loaded = tokio::task::block_in_place(|| store.load());
    let mut notice = loaded
        .as_ref()
        .err()
        .map(|_| "Could not read the saved SSH password".to_owned());
    let saved_status = if let Ok(Some(password)) = loaded {
        let status = timeout(
            DEADLINE,
            peer.authenticate_password(&options.user, password.as_str()),
        )
        .await??;
        if status.success() {
            return Ok(notice);
        }
        if matches!(
            status,
            AuthResult::Failure {
                partial_success: true,
                ..
            }
        ) {
            ensure!(
                options.keyboard_interactive,
                "The server requires another authentication factor"
            );
            interactive_login(peer, &options.user, sender).await?;
            return Ok(notice);
        }
        Some(status)
    } else {
        None
    };
    if let Some(AuthResult::Failure {
        remaining_methods, ..
    }) = saved_status
        && !remaining_methods
            .iter()
            .any(|method| <&str>::from(method) == "password")
    {
        ensure!(
            options.keyboard_interactive,
            "The server rejected the saved SSH password"
        );
        interactive_login(peer, &options.user, sender).await?;
        return Ok(notice);
    }
    let (password, remember) = prompt_secret(
        sender.as_ref(),
        "SSH password",
        "Password",
        format!(
            "{}@{}:{}",
            display_text(&options.user, 128),
            display_text(&options.host, 255),
            options.port
        ),
    )
    .await?;
    let status = timeout(
        DEADLINE,
        peer.authenticate_password(&options.user, password.as_str()),
    )
    .await??;
    let accepted = status.success()
        || matches!(
            status,
            AuthResult::Failure {
                partial_success: true,
                ..
            }
        );
    if !status.success() {
        ensure!(
            options.keyboard_interactive,
            "The server rejected password authentication or requires another factor"
        );
        interactive_login(peer, &options.user, sender).await?;
    }
    if remember && accepted && tokio::task::block_in_place(|| store.save(&password)).is_err() {
        notice = Some("Connected, but Windows could not save the SSH password".to_owned());
    }
    Ok(notice)
}

async fn prompt_secret(
    sender: Option<&async_channel::Sender<AuthChallenge>>,
    title: &'static str,
    label: &'static str,
    instructions: String,
) -> Result<(Zeroizing<String>, bool)> {
    let prompts = sender.context("SSH authentication needs a prompt handler")?;
    let (reply, response) = oneshot::channel();
    prompts
        .send(AuthChallenge {
            title: title.into(),
            instructions,
            prompts: vec![Prompt {
                prompt: label.into(),
                echo: false,
            }],
            can_remember: true,
            reply,
        })
        .await
        .map_err(|_| anyhow::anyhow!("SSH authentication was cancelled"))?;
    let AuthReply {
        mut answers,
        remember,
    } = timeout(Duration::from_secs(120), response)
        .await
        .context("SSH credential prompt timed out")?
        .context("SSH authentication was cancelled")?;
    ensure!(
        answers.len() == 1,
        "Incorrect number of SSH credential responses"
    );
    Ok((
        Zeroizing::new(answers.pop().context("SSH credential response missing")?),
        remember,
    ))
}

async fn key_login(
    peer: &mut Handle<Handler>,
    options: &SshOptions,
    identity: &std::path::Path,
    store: &dyn SavedPassword,
    sender: Option<async_channel::Sender<AuthChallenge>>,
) -> Result<Option<String>> {
    let decode = |passphrase: Option<&str>| {
        tokio::task::block_in_place(|| load_secret_key(identity, passphrase))
    };
    let mut to_save = None;
    let mut notice = None;
    let key = match decode(None) {
        Ok(key) => key,
        Err(russh::keys::Error::KeyIsEncrypted) => {
            let cached = tokio::task::block_in_place(|| store.load());
            if cached.is_err() {
                notice = Some("Could not read the saved key passphrase".to_owned());
            }
            if let Some(key) = cached
                .ok()
                .flatten()
                .and_then(|secret| decode(Some(secret.as_str())).ok())
            {
                key
            } else {
                let (passphrase, remember) = prompt_secret(
                    sender.as_ref(),
                    "SSH private key",
                    "Passphrase",
                    display_text(&identity.display().to_string(), 512),
                )
                .await?;
                let key = decode(Some(passphrase.as_str()))
                    .context("Could not unlock the SSH private key")?;
                if remember {
                    to_save = Some(passphrase);
                }
                key
            }
        }
        Err(error) => return Err(error).context("Loading SSH private key"),
    };
    let algorithm = timeout(DEADLINE, peer.best_supported_rsa_hash())
        .await??
        .flatten();
    let status = timeout(
        DEADLINE,
        peer.authenticate_publickey(
            &options.user,
            PrivateKeyWithHashAlg::new(Arc::new(key), algorithm),
        ),
    )
    .await??;
    let accepted = status.success()
        || matches!(
            status,
            AuthResult::Failure {
                partial_success: true,
                ..
            }
        );
    if !status.success() {
        ensure!(
            options.keyboard_interactive,
            "The server rejected this SSH key or requires another factor"
        );
        interactive_login(peer, &options.user, sender).await?;
    }
    if accepted
        && let Some(passphrase) = to_save
        && tokio::task::block_in_place(|| store.save(&passphrase)).is_err()
    {
        notice = Some("Connected, but Windows could not save the SSH key passphrase".to_owned());
    }
    Ok(notice)
}

async fn authenticate_primary(peer: &mut Handle<Handler>, options: &SshOptions) -> Result<bool> {
    if let Some(identity) = &options.identity_file {
        let passphrase = options
            .passphrase_env
            .as_ref()
            .map(std::env::var)
            .transpose()
            .context("Reading SSH key passphrase from environment")?;
        let key =
            load_secret_key(identity, passphrase.as_deref()).context("Loading SSH identity")?;
        let algorithm = peer.best_supported_rsa_hash().await?.flatten();
        return Ok(peer
            .authenticate_publickey(
                &options.user,
                PrivateKeyWithHashAlg::new(Arc::new(key), algorithm),
            )
            .await?
            .success());
    }
    if let Some(variable) = &options.password_env {
        let password = std::env::var(variable).context("Reading SSH password from environment")?;
        return Ok(peer
            .authenticate_password(&options.user, password)
            .await?
            .success());
    }
    if !options.agent {
        return Ok(false);
    }
    #[cfg(windows)]
    if options.pageant {
        let mut agent = AgentClient::connect_pageant()
            .await
            .context("Connecting to Pageant")?;
        return authenticate_agent(peer, &options.user, &mut agent).await;
    }
    #[cfg(windows)]
    let mut agent = AgentClient::connect_named_pipe(
        std::env::var_os("SSH_AUTH_SOCK").unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into()),
    )
    .await
    .context("Connecting to the Windows SSH agent")?;
    #[cfg(unix)]
    let mut agent = AgentClient::connect_env()
        .await
        .context("Connecting to SSH_AUTH_SOCK")?;
    authenticate_agent(peer, &options.user, &mut agent).await
}

pub(super) async fn authenticate_agent<S>(
    peer: &mut Handle<Handler>,
    user: &str,
    agent: &mut AgentClient<S>,
) -> Result<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let algorithm = peer.best_supported_rsa_hash().await?.flatten();
    for identity in agent
        .request_identities()
        .await
        .context("Reading SSH agent identities")?
    {
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                peer.authenticate_publickey_with(user, key, algorithm, agent)
                    .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                peer.authenticate_certificate_with(user, certificate, algorithm, agent)
                    .await
            }
        };
        match result {
            Ok(result) if result.success() => return Ok(true),
            Ok(russh::client::AuthResult::Failure {
                partial_success: true,
                ..
            }) => return Ok(false),
            Ok(_) => {}
            Err(error) => {
                return Err(error).context("SSH agent could not sign the authentication request");
            }
        }
    }
    Ok(false)
}

async fn interactive(
    peer: &mut Handle<Handler>,
    user: &str,
    sender: async_channel::Sender<AuthChallenge>,
) -> Result<()> {
    let mut response = timeout(
        DEADLINE,
        peer.authenticate_keyboard_interactive_start(user, None::<String>),
    )
    .await??;
    for _ in 0..16 {
        let answers = match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(()),
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                bail!("Keyboard-interactive SSH authentication was rejected")
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                mut prompts,
            } => {
                ensure!(
                    prompts.len() <= 32,
                    "SSH server sent too many authentication prompts"
                );
                if prompts.is_empty() && name.is_empty() && instructions.is_empty() {
                    Vec::new()
                } else {
                    for prompt in &mut prompts {
                        prompt.prompt = display_text(&prompt.prompt, 512);
                    }
                    let count = prompts.len();
                    let (reply, answers) = oneshot::channel();
                    sender
                        .send(AuthChallenge {
                            title: display_text(&name, 256),
                            instructions: display_text(&instructions, 2048),
                            prompts,
                            can_remember: false,
                            reply,
                        })
                        .await
                        .map_err(|_| anyhow::anyhow!("SSH authentication was cancelled"))?;
                    let AuthReply { answers, .. } = timeout(Duration::from_secs(120), answers)
                        .await
                        .context("SSH prompt timed out")?
                        .context("SSH authentication was cancelled")?;
                    ensure!(
                        answers.len() == count,
                        "Incorrect number of SSH authentication responses"
                    );
                    answers
                }
            }
        };
        response = timeout(
            DEADLINE,
            peer.authenticate_keyboard_interactive_respond(answers),
        )
        .await??;
    }
    ensure!(
        matches!(response, KeyboardInteractiveAuthResponse::Success),
        "Too many keyboard-interactive SSH rounds"
    );
    Ok(())
}

fn display_text(value: &str, maximum: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(maximum)
        .collect()
}
