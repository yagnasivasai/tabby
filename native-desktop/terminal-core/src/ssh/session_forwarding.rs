use super::{DEADLINE, SshOptions};
use anyhow::{Context, Result, ensure};
use russh::keys::agent::client::AgentClient;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    net::TcpStream,
    time::timeout,
};
use zeroize::Zeroizing;

pub struct X11Options {
    pub port: u16,
    pub screen: u32,
    pub cookie_env: String,
}

pub(super) struct SessionForwarding {
    pub requested: AtomicBool,
    pub agent: bool,
    pub pageant: bool,
    pub x11: Option<X11Route>,
}

impl SessionForwarding {
    pub fn new(options: &SshOptions) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            requested: AtomicBool::new(false),
            agent: options.agent_forward,
            pageant: options.pageant,
            x11: options.x11.as_ref().map(X11Route::new).transpose()?,
        }))
    }

    pub fn active(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

pub(super) async fn proxy_agent(
    channel: impl AsyncRead + AsyncWrite + Unpin,
    pageant: bool,
) -> Result<()> {
    #[cfg(windows)]
    let agent = if pageant {
        timeout(DEADLINE, AgentClient::connect_pageant())
            .await??
            .into_inner()
    } else {
        timeout(
            DEADLINE,
            AgentClient::connect_named_pipe(
                std::env::var_os("SSH_AUTH_SOCK")
                    .unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into()),
            ),
        )
        .await??
        .into_inner()
    };
    #[cfg(unix)]
    let agent = {
        let _ = pageant;
        timeout(DEADLINE, AgentClient::connect_env())
            .await??
            .into_inner()
    };
    filter_agent(channel, agent).await
}

async fn filter_agent(
    mut channel: impl AsyncRead + AsyncWrite + Unpin,
    mut agent: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<()> {
    loop {
        let request = agent_frame(&mut channel).await?;
        let answer = if allowed_agent_request(&request) {
            timeout(Duration::from_secs(120), async {
                send_agent_frame(&mut agent, &request).await?;
                agent_frame(&mut agent).await
            })
            .await??
        } else {
            vec![5] // SSH_AGENT_FAILURE
        };
        timeout(DEADLINE, send_agent_frame(&mut channel, &answer)).await??;
    }
}

fn allowed_agent_request(request: &[u8]) -> bool {
    const SESSION_BIND: &[u8] = b"session-bind@openssh.com";
    match request {
        [11] | [13, ..] => true, // identity enumeration and signing
        [27, 0, 0, 0, length, rest @ ..] => {
            usize::from(*length) == SESSION_BIND.len() && rest.starts_with(SESSION_BIND)
        }
        _ => false,
    }
}

async fn agent_frame(stream: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let length = stream.read_u32().await?;
    ensure!(
        (1..=256 * 1024).contains(&length),
        "Invalid forwarded agent frame size"
    );
    let mut bytes = vec![0; length as usize];
    timeout(DEADLINE, stream.read_exact(&mut bytes)).await??;
    Ok(bytes)
}

async fn send_agent_frame(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(bytes).await?;
    Ok(())
}

const X11_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";

pub(super) struct X11Route {
    port: u16,
    pub screen: u32,
    fake: [u8; 16],
    real: Zeroizing<[u8; 16]>,
}

impl X11Route {
    fn new(options: &X11Options) -> Result<Self> {
        ensure!(options.port != 0, "Set a local X11 TCP port");
        let hex = Zeroizing::new(
            std::env::var(&options.cookie_env)
                .context("Reading local X11 cookie from environment")?,
        );
        ensure!(
            hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Expected a 32-digit MIT-MAGIC-COOKIE-1 in the configured environment variable"
        );
        let mut real = Zeroizing::new([0; 16]);
        for (index, byte) in real.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
        }
        let mut fake = [0; 16];
        getrandom::fill(&mut fake)
            .map_err(|error| anyhow::anyhow!("Could not make X11 forwarding cookie: {error}"))?;
        Ok(Self {
            port: options.port,
            screen: options.screen,
            fake,
            real,
        })
    }

    pub fn remote_cookie(&self) -> String {
        use std::fmt::Write;
        let mut result = String::with_capacity(32);
        for byte in self.fake {
            let _ = write!(result, "{byte:02x}");
        }
        result
    }

    pub async fn proxy(&self, mut channel: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        let (header, setup) = timeout(DEADLINE, self.setup(&mut channel)).await??;
        let mut socket = timeout(DEADLINE, TcpStream::connect(("127.0.0.1", self.port))).await??;
        timeout(DEADLINE, async {
            socket.write_all(&header).await?;
            socket.write_all(&setup).await
        })
        .await??;
        let _ = copy_bidirectional(&mut channel, &mut socket).await?;
        Ok(())
    }

    async fn setup(
        &self,
        channel: &mut (impl AsyncRead + Unpin),
    ) -> Result<([u8; 12], Zeroizing<Vec<u8>>)> {
        use subtle::ConstantTimeEq;
        let mut header = [0; 12];
        channel.read_exact(&mut header).await?;
        let u16_at = |at| {
            let bytes = [header[at], header[at + 1]];
            if header[0] == b'l' {
                u16::from_le_bytes(bytes)
            } else {
                u16::from_be_bytes(bytes)
            }
        };
        ensure!(
            matches!(header[0], b'l' | b'B') && u16_at(2) == 11,
            "Invalid X11 setup header"
        );
        let name_len = usize::from(u16_at(6));
        let cookie_len = usize::from(u16_at(8));
        ensure!(
            name_len == X11_PROTOCOL.len() && cookie_len == self.fake.len(),
            "Unexpected X11 authentication data"
        );
        let cookie_start = (name_len + 3) & !3;
        let mut setup = Zeroizing::new(vec![0; cookie_start + cookie_len]);
        channel.read_exact(&mut setup).await?;
        ensure!(
            &setup[..name_len] == X11_PROTOCOL
                && bool::from(setup[cookie_start..].ct_eq(&self.fake)),
            "X11 forwarding cookie mismatch"
        );
        setup[cookie_start..].copy_from_slice(self.real.as_ref());
        Ok((header, setup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_agent_rejects_mutation_and_unknown_extensions() {
        assert!(allowed_agent_request(&[11]));
        assert!(allowed_agent_request(&[13, 0]));
        assert!(!allowed_agent_request(&[17, 0])); // add key
        assert!(!allowed_agent_request(&[19])); // remove all keys
        assert!(!allowed_agent_request(&[27, 0, 0, 0, 1, b'x']));
    }

    #[tokio::test]
    async fn agent_relay_keeps_mutation_off_the_local_agent() -> Result<()> {
        let (mut remote, channel) = tokio::io::duplex(128);
        let (agent, mut local) = tokio::io::duplex(128);
        let relay = tokio::spawn(filter_agent(channel, agent));
        send_agent_frame(&mut remote, &[19]).await?;
        assert_eq!(agent_frame(&mut remote).await?, [5]);
        send_agent_frame(&mut remote, &[11]).await?;
        assert_eq!(agent_frame(&mut local).await?, [11]);
        send_agent_frame(&mut local, &[12, 0, 0, 0, 0]).await?;
        assert_eq!(agent_frame(&mut remote).await?, [12, 0, 0, 0, 0]);
        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn x11_relay_authenticates_to_local_loopback() -> Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let route = X11Route {
            port: listener.local_addr()?.port(),
            screen: 0,
            fake: [7; 16],
            real: Zeroizing::new([8; 16]),
        };
        let (mut remote, channel) = tokio::io::duplex(128);
        let relay = tokio::spawn(async move { route.proxy(channel).await });
        let mut setup = vec![b'B', 0, 0, 11, 0, 0, 0, 18, 0, 16, 0, 0];
        setup.extend(X11_PROTOCOL);
        setup.extend([0, 0]);
        setup.extend([7; 16]);
        remote.write_all(&setup).await?;
        let (mut local, _) = timeout(DEADLINE, listener.accept()).await??;
        let mut credentials = [0; 48];
        local.read_exact(&mut credentials).await?;
        assert_eq!(&credentials[..32], &setup[..32]);
        assert_eq!(&credentials[32..], &[8; 16]);
        local.write_all(b"X").await?;
        assert_eq!(remote.read_u8().await?, b'X');
        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn x11_setup_replaces_only_the_matching_cookie() -> Result<()> {
        let route = X11Route {
            port: 6000,
            screen: 0,
            fake: [7; 16],
            real: Zeroizing::new([8; 16]),
        };
        for cookie in [[7; 16], [9; 16]] {
            let mut setup = vec![b'l', 0, 11, 0, 0, 0, 18, 0, 16, 0, 0, 0];
            setup.extend(X11_PROTOCOL);
            setup.extend([0, 0]);
            setup.extend(cookie);
            let result = route.setup(&mut &setup[..]).await;
            if cookie == route.fake {
                let (_, credentials) = result?;
                assert_eq!(&credentials[20..], &[8; 16]);
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }
}
