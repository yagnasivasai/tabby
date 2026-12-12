use super::{Connection, DEADLINE};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};

pub(super) enum Target {
    Fixed(String, u16),
    Socks,
}

pub(super) async fn listen(
    connection: &Connection,
    port: u16,
    target: Target,
    capacity: Arc<Semaphore>,
) -> Result<()> {
    ensure!(port != 0, "SSH forward listener port must be nonzero");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("Could not bind SSH forward on 127.0.0.1:{port}"))?;
    let mut cancellation = connection.cancel.subscribe();
    let peer = connection.peer.clone();
    let target = Arc::new(target);
    tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.changed() => break,
                _ = clients.join_next(), if !clients.is_empty() => {},
                result = listener.accept() => {
                    let Ok((mut socket, origin)) = result else { break };
                    let Ok(permit) = capacity.clone().try_acquire_owned() else { continue };
                    let peer = peer.clone();
                    let target = target.clone();
                    clients.spawn(async move {
                        let _permit = permit;
                        let (host, port) = match &*target {
                            Target::Fixed(host, port) => (host.clone(), *port),
                            Target::Socks => {
                                let Ok(Ok(destination)) = timeout(DEADLINE, socks_destination(&mut socket)).await else { return };
                                destination
                            }
                        };
                        let channel = timeout(DEADLINE, peer.channel_open_direct_tcpip(
                            host, u32::from(port), origin.ip().to_string(), u32::from(origin.port()),
                        )).await;
                        if matches!(&*target, Target::Socks) &&
                            !matches!(timeout(DEADLINE, socks_status(&mut socket, if matches!(&channel, Ok(Ok(_))) { 0 } else { 1 })).await, Ok(Ok(()))) {
                            return;
                        }
                        if let Ok(Ok(channel)) = channel {
                            let _ = copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
                        }
                    });
                }
            }
        }
    });
    Ok(())
}

async fn socks_destination(socket: &mut TcpStream) -> io::Result<(String, u16)> {
    let mut greeting = [0; 2];
    socket.read_exact(&mut greeting).await?;
    if greeting[0] != 5 {
        return Err(io::Error::other("Expected SOCKS5 greeting"));
    }
    let mut methods = vec![0; usize::from(greeting[1])];
    socket.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        socket.write_all(&[5, 0xff]).await?;
        return Err(io::Error::other(
            "SOCKS5 requires the no-authentication method",
        ));
    }
    socket.write_all(&[5, 0]).await?;
    let mut request = [0; 4];
    socket.read_exact(&mut request).await?;
    let status = match request {
        [5, 1, 0, 1 | 3 | 4] => 0,
        [5, 1, 0, _] => 8,
        [5, _, 0, _] => 7,
        _ => 1,
    };
    if status != 0 {
        socks_status(socket, status).await?;
        return Err(io::Error::other("Unsupported SOCKS5 request"));
    }
    let host = match request[3] {
        1 => {
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).await?;
            Ipv4Addr::from(bytes).to_string()
        }
        4 => {
            let mut bytes = [0; 16];
            socket.read_exact(&mut bytes).await?;
            Ipv6Addr::from(bytes).to_string()
        }
        _ => {
            let len = socket.read_u8().await?;
            let mut bytes = vec![0; usize::from(len)];
            socket.read_exact(&mut bytes).await?;
            if bytes.is_empty() || !bytes.iter().all(|byte| byte.is_ascii_graphic()) {
                socks_status(socket, 8).await?;
                return Err(io::Error::other("Invalid SOCKS5 domain"));
            }
            String::from_utf8(bytes).expect("ASCII domain")
        }
    };
    let port = socket.read_u16().await?;
    if port == 0 {
        socks_status(socket, 1).await?;
        return Err(io::Error::other("Invalid SOCKS5 target port"));
    }
    Ok((host, port))
}

async fn socks_status(socket: &mut TcpStream, status: u8) -> io::Result<()> {
    socket.write_all(&[5, status, 0, 1, 0, 0, 0, 0, 0, 0]).await
}
