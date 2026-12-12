use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::net::IpAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub enum ProxyKind {
    HttpConnect,
    Socks5,
}

pub struct OutboundProxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub auth: Option<ProxyAuthentication>,
}

pub struct ProxyAuthentication {
    pub username: String,
    pub password_env: String,
}

struct Credentials<'a> {
    username: &'a str,
    password: Zeroizing<String>,
}

impl ProxyAuthentication {
    fn load(&self, kind: ProxyKind) -> Result<Credentials<'_>> {
        let password = Zeroizing::new(
            std::env::var(&self.password_env)
                .context("Could not read the outbound proxy password environment variable")?,
        );
        ensure!(!self.username.is_empty(), "Set a proxy username");
        match kind {
            ProxyKind::HttpConnect => ensure!(
                !self.username.contains(':')
                    && !self.username.chars().any(char::is_control)
                    && !password.chars().any(char::is_control)
                    && self.username.len() + password.len() <= 4096,
                "Invalid HTTP Basic proxy credentials"
            ),
            ProxyKind::Socks5 => ensure!(
                self.username.len() <= 255 && (1..=255).contains(&password.len()),
                "SOCKS5 credentials must each be 1 to 255 bytes"
            ),
        }
        Ok(Credentials {
            username: &self.username,
            password,
        })
    }
}

pub(super) async fn dial(
    proxy: Option<&OutboundProxy>,
    host: &str,
    port: u16,
) -> Result<TcpStream> {
    let Some(proxy) = proxy else {
        return Ok(TcpStream::connect((host, port)).await?);
    };
    ensure!(
        proxy.port != 0 && !proxy.host.is_empty(),
        "Invalid outbound proxy endpoint"
    );
    let credentials = proxy
        .auth
        .as_ref()
        .map(|auth| auth.load(proxy.kind))
        .transpose()?;
    // The destination is passed to the proxy for DNS resolution.
    let mut socket = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .context("Connecting to outbound proxy")?;
    match proxy.kind {
        ProxyKind::HttpConnect => {
            http_connect(&mut socket, host, port, credentials.as_ref()).await?
        }
        ProxyKind::Socks5 => socks_connect(&mut socket, host, port, credentials.as_ref()).await?,
    }
    Ok(socket)
}

fn valid_dns_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

async fn http_connect(
    socket: &mut TcpStream,
    host: &str,
    port: u16,
    auth: Option<&Credentials<'_>>,
) -> Result<()> {
    let authority = match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]:{port}"),
        Ok(IpAddr::V4(ip)) => format!("{ip}:{port}"),
        Err(_) if valid_dns_name(host) => format!("{host}:{port}"),
        Err(_) => bail!("Invalid HTTP CONNECT destination"),
    };
    let mut request = Zeroizing::new(format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"
    ));
    if let Some(auth) = auth {
        let secret = Zeroizing::new(format!("{}:{}", auth.username, auth.password.as_str()));
        request.push_str("Proxy-Authorization: Basic ");
        STANDARD.encode_string(secret.as_bytes(), &mut request);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await?;
    drop(request);
    // Read through the end of the headers without consuming a coalesced SSH banner.
    let mut headers = Vec::new();
    while headers.len() < 16 * 1024 {
        headers.push(socket.read_u8().await?);
        if headers.ends_with(b"\r\n\r\n") {
            let status = headers
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            let mut fields = status.split(|byte| *byte == b' ');
            ensure!(
                matches!(fields.next(), Some(b"HTTP/1.1" | b"HTTP/1.0")),
                "Invalid HTTP proxy response"
            );
            let status = fields
                .next()
                .and_then(|value| std::str::from_utf8(value).ok())
                .filter(|value| value.len() == 3)
                .and_then(|value| value.parse::<u16>().ok())
                .context("Invalid HTTP proxy status")?;
            ensure!(
                (200..300).contains(&status),
                "HTTP proxy rejected CONNECT (status {status})"
            );
            return Ok(());
        }
    }
    bail!("HTTP proxy response headers are too large")
}

async fn socks_connect(
    socket: &mut TcpStream,
    host: &str,
    port: u16,
    auth: Option<&Credentials<'_>>,
) -> Result<()> {
    let expected = if auth.is_some() { 2 } else { 0 };
    socket.write_all(&[5, 1, expected]).await?;
    let mut method = [0; 2];
    socket.read_exact(&mut method).await?;
    ensure!(
        method == [5, expected],
        "SOCKS5 proxy rejected the configured authentication method"
    );
    if let Some(auth) = auth {
        let mut request = Zeroizing::new(Vec::with_capacity(
            3 + auth.username.len() + auth.password.len(),
        ));
        request.extend([1, auth.username.len() as u8]);
        request.extend(auth.username.as_bytes());
        request.push(auth.password.len() as u8);
        request.extend(auth.password.as_bytes());
        socket.write_all(&request).await?;
        drop(request);
        let mut status = [0; 2];
        socket.read_exact(&mut status).await?;
        ensure!(
            status == [1, 0],
            "SOCKS5 proxy rejected the username or password"
        );
    }

    let mut request = vec![5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend(ip.octets());
        }
        Err(_) if valid_dns_name(host) => {
            request.extend([3, host.len() as u8]);
            request.extend(host.as_bytes());
        }
        Err(_) => bail!("Invalid SOCKS5 destination"),
    }
    request.extend(port.to_be_bytes());
    socket.write_all(&request).await?;
    let mut header = [0; 4];
    socket.read_exact(&mut header).await?;
    ensure!(
        header[0] == 5 && header[2] == 0,
        "Invalid SOCKS5 proxy response"
    );
    ensure!(
        header[1] == 0,
        "SOCKS5 proxy rejected CONNECT (status {})",
        header[1]
    );
    let address_length = match header[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(socket.read_u8().await?),
        _ => bail!("Unknown SOCKS5 response address type"),
    };
    let mut bound_address = [0; 257];
    socket
        .read_exact(&mut bound_address[..address_length + 2])
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn proxies_preserve_tunnel_bytes_and_resolve_dns_remotely() -> Result<()> {
        for kind in [ProxyKind::HttpConnect, ProxyKind::Socks5] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let proxy = OutboundProxy {
                kind,
                auth: None,
                host: "127.0.0.1".into(),
                port: listener.local_addr()?.port(),
            };
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await?;
                match kind {
                    ProxyKind::HttpConnect => {
                        let expected = b"CONNECT ssh.example.invalid:2222 HTTP/1.1\r\nHost: ssh.example.invalid:2222\r\n\r\n";
                        let mut bytes = vec![0; expected.len()];
                        socket.read_exact(&mut bytes).await?;
                        assert_eq!(bytes, expected);
                        socket
                            .write_all(
                                b"HTTP/1.1 200 Connection Established\r\n\r\nSSH-2.0-fixture\r\n",
                            )
                            .await?;
                    }
                    ProxyKind::Socks5 => {
                        let mut greeting = [0; 3];
                        socket.read_exact(&mut greeting).await?;
                        assert_eq!(greeting, [5, 1, 0]);
                        socket.write_all(&[5, 0]).await?;
                        let mut request = [0; 5];
                        socket.read_exact(&mut request).await?;
                        assert_eq!(request, [5, 1, 0, 3, 19]);
                        let mut address = [0; 19];
                        socket.read_exact(&mut address).await?;
                        assert_eq!(&address, b"ssh.example.invalid");
                        assert_eq!(socket.read_u16().await?, 2222);
                        let mut reply = vec![5, 0, 0, 1, 127, 0, 0, 1, 0, 22];
                        reply.extend(b"SSH-2.0-fixture\r\n");
                        socket.write_all(&reply).await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            });
            let mut tunnel = tokio::time::timeout(
                super::super::DEADLINE,
                dial(Some(&proxy), "ssh.example.invalid", 2222),
            )
            .await??;
            let mut banner = [0; 17];
            tunnel.read_exact(&mut banner).await?;
            assert_eq!(&banner, b"SSH-2.0-fixture\r\n");
            server.await??;
        }
        Ok(())
    }
    #[tokio::test]
    async fn http_basic_auth_preserves_the_ssh_banner() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let expected = b"CONNECT example.invalid:22 HTTP/1.1\r\nHost: example.invalid:22\r\nProxy-Authorization: Basic dGVzdDpmaXh0dXJl\r\n\r\n";
            let mut request = vec![0; expected.len()];
            stream.read_exact(&mut request).await?;
            assert_eq!(request, expected);
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nSSH").await
        });
        let mut client = TcpStream::connect(address).await?;
        let credentials = Credentials {
            username: "test",
            password: Zeroizing::new("fixture".into()),
        };
        http_connect(&mut client, "example.invalid", 22, Some(&credentials)).await?;
        let mut banner = [0; 3];
        client.read_exact(&mut banner).await?;
        assert_eq!(&banner, b"SSH");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn socks5_requires_the_configured_method_and_checks_auth_status() -> Result<()> {
        for (method, status, accepted) in [(0, 0, false), (2, 1, false), (2, 0, true)] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let address = listener.local_addr()?;
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                let mut greeting = [0; 3];
                stream.read_exact(&mut greeting).await?;
                assert_eq!(greeting, [5, 1, 2]);
                stream.write_all(&[5, method]).await?;
                if method == 2 {
                    let expected = b"\x01\x04test\x07fixture";
                    let mut request = vec![0; expected.len()];
                    stream.read_exact(&mut request).await?;
                    assert_eq!(request, expected);
                    stream.write_all(&[1, status]).await?;
                    if status == 0 {
                        let mut connect = [0; 10];
                        stream.read_exact(&mut connect).await?;
                        assert_eq!(connect, [5, 1, 0, 1, 127, 0, 0, 1, 0, 22]);
                        stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            });
            let mut client = TcpStream::connect(address).await?;
            let credentials = Credentials {
                username: "test",
                password: Zeroizing::new("fixture".into()),
            };
            assert_eq!(
                socks_connect(&mut client, "127.0.0.1", 22, Some(&credentials))
                    .await
                    .is_ok(),
                accepted
            );
            server.await??;
        }
        Ok(())
    }
}
