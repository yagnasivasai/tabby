use crate::{RemoteResize, Session, Size, TransportIo};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    Channel, ChannelMsg, ChannelOpenFailure, Disconnect, client, keys::PublicKeyOrCertificate,
};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use std::{
    collections::HashMap,
    io::{self, Cursor, Read, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, copy_bidirectional},
    net::TcpStream,
    runtime::Runtime,
    sync::{Semaphore, watch},
    time::timeout,
};

mod authentication;
mod ec2;
pub use ec2::Ec2InstanceConnect;
mod forwarding;
mod known_hosts;
mod login_script;
mod outbound;
mod proxy_command;
mod session_forwarding;
mod sftp_delete;
mod sftp_transfer;
pub use sftp_transfer::{TransferProgress, TransferSnapshot, local_name as sftp_local_name};

pub use authentication::{AuthChallenge, SavedPassword};
use known_hosts::HostTrust;
pub use login_script::LoginStep;
pub use outbound::{OutboundProxy, ProxyAuthentication, ProxyKind};
pub use proxy_command::ProxyCommand;
use session_forwarding::SessionForwarding;
pub use session_forwarding::X11Options;

#[cfg(test)]
mod tests;

const DEADLINE: Duration = Duration::from_secs(15);

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<std::result::Result<Runtime, io::Error>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("tabby-ssh")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("Could not start the SSH runtime: {error}"))
}

pub struct SshOptions {
    pub ec2_instance_connect: Option<Ec2InstanceConnect>,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub jump_hosts: Vec<SshOptions>,
    pub outbound_proxy: Option<OutboundProxy>,
    pub proxy_command: Option<ProxyCommand>,
    pub host_key_sha256: Option<String>,
    pub known_hosts: Option<PathBuf>,
    pub tofu_directory: Option<PathBuf>,
    pub agent: bool,
    pub pageant: bool,
    pub agent_forward: bool,
    pub x11: Option<X11Options>,
    pub reuse_key: Option<String>,
    pub login_script: Vec<LoginStep>,
    pub keyboard_interactive: bool,
    pub socks_ports: Vec<u16>,
    pub identity_file: Option<PathBuf>,
    pub passphrase_env: Option<String>,
    pub password_env: Option<String>,
    pub saved_password: Option<Arc<dyn SavedPassword>>,
    pub saved_key_passphrase: Option<Arc<dyn SavedPassword>>,
    pub local_forwards: Vec<LocalForward>,
    pub remote_forwards: Vec<RemoteForward>,
}

pub struct LocalForward {
    pub listen_port: u16,
    pub target_host: String,
    pub target_port: u16,
}

pub struct RemoteForward {
    pub listen_port: u16,
    pub target_port: u16,
}

struct Handler {
    session_forwarding: Arc<SessionForwarding>,
    trust: HostTrust,
    // Populated only after the authenticated server confirms each listener.
    remote: Arc<std::sync::Mutex<HashMap<u16, u16>>>,
    cancellation: watch::Receiver<bool>,
    capacity: Arc<Semaphore>,
}

impl client::Handler for Handler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        self.trust.verify(key)?;
        Ok(true)
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        channel: Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<()> {
        let config = &self.session_forwarding;
        if !config.active() || !config.agent || *self.cancellation.borrow() {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }
        let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
            return Ok(());
        };
        let mut cancel = self.cancellation.clone();
        let pageant = config.pageant;
        reply.accept().await;
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = cancel.changed() => {},
                _ = session_forwarding::proxy_agent(channel.into_stream(), pageant) => {},
            }
        });
        Ok(())
    }

    async fn server_channel_open_x11(
        &mut self,
        channel: Channel<client::Msg>,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<()> {
        let config = self.session_forwarding.clone();
        if !config.active() || config.x11.is_none() || *self.cancellation.borrow() {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }
        let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
            return Ok(());
        };
        let mut cancel = self.cancellation.clone();
        reply.accept().await;
        tokio::spawn(async move {
            let _permit = permit;
            if let Some(x11) = &config.x11 {
                tokio::select! {
                    _ = cancel.changed() => {},
                    _ = x11.proxy(channel.into_stream()) => {},
                }
            }
        });
        Ok(())
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        address: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<()> {
        let target = u16::try_from(port)
            .ok()
            .and_then(|port| self.remote.lock().unwrap().get(&port).copied());
        if address != "127.0.0.1" || *self.cancellation.borrow() {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }
        let (Some(target), Ok(permit)) = (target, self.capacity.clone().try_acquire_owned()) else {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        let mut cancellation = self.cancellation.clone();
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = cancellation.changed() => {}
                _ = async move {
                    let Ok(Ok(mut socket)) = timeout(DEADLINE, TcpStream::connect((Ipv4Addr::LOCALHOST, target))).await else {
                        reply.reject(ChannelOpenFailure::ConnectFailed).await;
                        return;
                    };
                    reply.accept().await;
                    let _ = copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
                } => {}
            }
        });
        Ok(())
    }
}

struct Connection {
    login_script: Vec<LoginStep>,
    pool_entry: Option<Arc<tokio::sync::Mutex<std::sync::Weak<Connection>>>>,
    session_forwarding: Arc<SessionForwarding>,
    authentication_notice: Option<String>,
    jumps: Vec<SshConnection>,
    peer: Arc<client::Handle<Handler>>,
    cancel: watch::Sender<bool>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Connection {
    fn disconnect(&self) {
        if self.cancel.send_replace(true) {
            return;
        }
        for jump in self.jumps.iter().rev() {
            jump.disconnect();
        }
        let peer = self.peer.clone();
        if let Ok(runtime) = runtime() {
            runtime.spawn(async move {
                let _ = timeout(
                    Duration::from_secs(2),
                    peer.disconnect(Disconnect::ByApplication, "", "en"),
                )
                .await;
            });
        }
    }
}

#[derive(Clone)]
pub struct SshConnection(Arc<Connection>);

trait SshStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> SshStream for T {}

pub struct SftpDirectory {
    pub path: String,
    pub entries: Vec<SftpEntry>,
}

pub struct SftpEntry {
    pub name: String,
    pub path: Option<String>,
    pub directory: bool,
    pub symlink: bool,
    pub file: bool,
    pub bytes: u64,
    pub permissions: Option<u32>,
    pub modified: Option<u32>,
}

impl SshConnection {
    async fn connect_or_share(
        options: SshOptions,
        prompts: Option<async_channel::Sender<AuthChallenge>>,
    ) -> Result<Self> {
        type Entry = tokio::sync::Mutex<std::sync::Weak<Connection>>;
        static POOL: OnceLock<std::sync::Mutex<HashMap<String, std::sync::Weak<Entry>>>> =
            OnceLock::new();
        let Some(key) = &options.reuse_key else {
            return Self::connect_route(options, prompts).await;
        };
        let slot = {
            let mut pool = POOL.get_or_init(Default::default).lock().unwrap();
            pool.retain(|_, entry| entry.strong_count() > 0);
            if let Some(slot) = pool.get(key).and_then(std::sync::Weak::upgrade) {
                slot
            } else {
                let slot = Arc::new(Entry::default());
                pool.insert(key.clone(), Arc::downgrade(&slot));
                slot
            }
        };
        let mut cached = slot.lock().await;
        if let Some(existing) = cached.upgrade()
            && !existing.peer.is_closed()
            && !*existing.cancel.borrow()
        {
            return Ok(Self(existing));
        }
        let mut connection = Self::connect_route(options, prompts).await?;
        Arc::get_mut(&mut connection.0)
            .context("SSH connection published before sharing")?
            .pool_entry = Some(slot.clone());
        *cached = Arc::downgrade(&connection.0);
        Ok(connection)
    }

    pub fn authentication_notice(&self) -> Option<&str> {
        self.0.authentication_notice.as_deref()
    }

    pub fn disconnect(&self) {
        self.0.disconnect();
    }

    /// Call from a background worker, outside the GUI and Tokio executors.
    pub fn connect(options: SshOptions) -> Result<Self> {
        runtime()?.block_on(Self::connect_with_prompts(options, None))
    }

    pub async fn connect_with_prompts(
        options: SshOptions,
        prompts: Option<async_channel::Sender<AuthChallenge>>,
    ) -> Result<Self> {
        ensure!(!options.user.trim().is_empty(), "Set an SSH username");
        let (result, receiver) = async_channel::bounded(1);
        runtime()?.spawn(async move {
            tokio::select! {
                _ = result.closed() => {},
                outcome = async {
                    Self::connect_or_share(options, prompts).await
                } => {
                    let _ = result.try_send(outcome);
                }
            }
        });
        receiver
            .recv()
            .await
            .context("SSH connection worker stopped")?
    }

    async fn connect_route(
        mut options: SshOptions,
        prompts: Option<async_channel::Sender<AuthChallenge>>,
    ) -> Result<Self> {
        ensure!(
            options.jump_hosts.len() <= 8,
            "At most eight SSH jump hosts are supported"
        );
        let route = std::mem::take(&mut options.jump_hosts);
        let proxy = options.outbound_proxy.take();
        let command = options.proxy_command.take();
        ensure!(
            proxy.is_none() || command.is_none(),
            "Choose an outbound proxy or ProxyCommand"
        );
        if let Some(command) = &command {
            command.validate()?;
        }
        let mut hops = Vec::<SshConnection>::with_capacity(route.len());
        for (index, mut hop) in route.into_iter().enumerate() {
            ensure!(
                hop.jump_hosts.is_empty()
                    && hop.outbound_proxy.is_none()
                    && hop.proxy_command.is_none(),
                "Set the proxy and ordered SSH jump list on the destination profile"
            );
            hop.socks_ports.clear();
            hop.agent_forward = false;
            hop.x11 = None;
            hop.login_script.clear();
            hop.local_forwards.clear();
            hop.remote_forwards.clear();
            let peer = Self::open_hop(
                hop,
                hops.last(),
                proxy.as_ref(),
                command.as_ref(),
                prompts.clone(),
                Vec::new(),
            )
            .await
            .with_context(|| format!("SSH jump host {}", index + 1))?;
            hops.push(peer);
        }
        let prior = hops.last().cloned();
        Self::open_hop(
            options,
            prior.as_ref(),
            proxy.as_ref(),
            command.as_ref(),
            prompts,
            hops,
        )
        .await
    }

    async fn open_hop(
        options: SshOptions,
        prior: Option<&SshConnection>,
        proxy: Option<&OutboundProxy>,
        command: Option<&ProxyCommand>,
        prompts: Option<async_channel::Sender<AuthChallenge>>,
        jumps: Vec<SshConnection>,
    ) -> Result<Self> {
        ensure!(
            options.port > 0 && !options.user.trim().is_empty(),
            "Set SSH port and username"
        );
        let trust = tokio::task::block_in_place(|| HostTrust::load(&options))?;
        let stream: Box<dyn SshStream> = timeout(DEADLINE, async {
            if let Some(prior) = prior {
                let channel = prior
                    .0
                    .peer
                    .channel_open_direct_tcpip(
                        &options.host,
                        u32::from(options.port),
                        "127.0.0.1",
                        0,
                    )
                    .await
                    .context("Opening tunnel from SSH jump host")?;
                Ok::<Box<dyn SshStream>, anyhow::Error>(Box::new(channel.into_stream()))
            } else if let Some(command) = command {
                Ok::<Box<dyn SshStream>, anyhow::Error>(Box::new(command.spawn(
                    &options.host,
                    options.port,
                    &options.user,
                )?))
            } else {
                Ok::<Box<dyn SshStream>, anyhow::Error>(Box::new(
                    outbound::dial(proxy, &options.host, options.port).await?,
                ))
            }
        })
        .await
        .with_context(|| {
            let route = if prior.is_some() {
                "through the SSH jump host"
            } else if proxy.is_some() {
                "through the outbound proxy"
            } else if command.is_some() {
                "through ProxyCommand"
            } else {
                "over TCP"
            };
            format!(
                "Could not reach SSH at {}:{} {route} before authentication",
                options.host, options.port
            )
        })??;
        let (cancel, cancellation) = watch::channel(false);
        let remote = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let capacity = Arc::new(Semaphore::new(64));
        let session_forwarding = SessionForwarding::new(&options)?;
        let mut config = client::Config::default();
        if trust.has_authorities() {
            config.preferred.host_key_certificates = config.preferred.key.clone();
        }
        let mut peer = timeout(
            DEADLINE,
            client::connect_stream(
                Arc::new(config),
                stream,
                Handler {
                    session_forwarding: session_forwarding.clone(),
                    trust,
                    remote: remote.clone(),
                    cancellation,
                    capacity: capacity.clone(),
                },
            ),
        )
        .await
        .context("SSH handshake timed out")?
        .context("SSH handshake failed")?;
        let authentication_notice = authentication::authenticate(&mut peer, &options, prompts)
            .await?
            .or_else(|| {
                jumps
                    .iter()
                    .find_map(|jump| jump.authentication_notice().map(str::to_owned))
            });
        let connection = Self(Arc::new(Connection {
            authentication_notice,
            login_script: options.login_script,
            pool_entry: None,
            session_forwarding,
            jumps,
            peer: Arc::new(peer),
            cancel,
        }));
        for forward in options.remote_forwards {
            ensure!(
                forward.listen_port > 0 && forward.target_port > 0,
                "Remote forward ports must be nonzero"
            );
            ensure!(
                !remote.lock().unwrap().contains_key(&forward.listen_port),
                "Duplicate remote forward port"
            );
            timeout(
                DEADLINE,
                connection
                    .0
                    .peer
                    .tcpip_forward("127.0.0.1", u32::from(forward.listen_port)),
            )
            .await??;
            remote
                .lock()
                .unwrap()
                .insert(forward.listen_port, forward.target_port);
        }
        for forward in options.local_forwards {
            ensure!(
                forward.listen_port > 0
                    && forward.target_port > 0
                    && !forward.target_host.trim().is_empty(),
                "Local forward requires a listener and target"
            );
            forwarding::listen(
                &connection.0,
                forward.listen_port,
                forwarding::Target::Fixed(forward.target_host, forward.target_port),
                capacity.clone(),
            )
            .await?;
        }
        for port in options.socks_ports {
            forwarding::listen(
                &connection.0,
                port,
                forwarding::Target::Socks,
                capacity.clone(),
            )
            .await?;
        }
        Ok(connection)
    }

    pub fn terminal(&self, size: Size, history: u32) -> Result<Session> {
        let mut script = login_script::compile(&self.0.login_script)?;
        let channel = runtime()?.block_on(async {
            timeout(DEADLINE, async {
                let mut channel = self.0.peer.channel_open_session().await?;
                channel
                    .request_pty(
                        true,
                        "xterm-256color",
                        u32::from(size.columns),
                        u32::from(size.rows),
                        0,
                        0,
                        &[],
                    )
                    .await?;
                confirmed(&mut channel, "PTY").await?;
                let forwarding = &self.0.session_forwarding;
                forwarding
                    .requested
                    .store(true, std::sync::atomic::Ordering::Release);
                let requested = async {
                    if forwarding.agent {
                        channel.agent_forward(true).await?;
                        confirmed(&mut channel, "agent forwarding").await?;
                    }
                    if let Some(x11) = &forwarding.x11 {
                        channel
                            .request_x11(
                                true,
                                false,
                                "MIT-MAGIC-COOKIE-1",
                                x11.remote_cookie(),
                                x11.screen,
                            )
                            .await?;
                        confirmed(&mut channel, "X11 forwarding").await?;
                    }
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if let Err(error) = requested {
                    forwarding
                        .requested
                        .store(false, std::sync::atomic::Ordering::Release);
                    return Err(error);
                }
                channel.request_shell(true).await?;
                confirmed(&mut channel, "shell").await?;
                Ok::<_, anyhow::Error>(channel)
            })
            .await?
        })?;
        let (mut read, write) = channel.split();
        let (outbound, input) = async_channel::bounded::<Vec<u8>>(32);
        let (output, inbound) = async_channel::bounded::<Vec<u8>>(32);
        let (geometry, mut sizes) = watch::channel(size);
        let (stop, mut stopped) = watch::channel(false);
        runtime()?.spawn(async move {
            tokio::select! {
                _ = stopped.changed() => {}
                _ = async {
                    for command in script.feed(&[]) {
                        if write.data_bytes(command).await.is_err() { return; }
                    }
                    while let Some(event) = read.wait().await {
                        match event {
                            ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                                if output.send(data.to_vec()).await.is_err() { break }
                                for command in script.feed(&data) {
                                    if write.data_bytes(command).await.is_err() { return; }
                                }
                            }
                            ChannelMsg::Eof | ChannelMsg::Close => break,
                            _ => {}
                        }
                    }
                } => {}
                _ = async {
                    loop {
                        tokio::select! {
                            Ok(()) = sizes.changed() => {
                                let size = *sizes.borrow_and_update();
                                if write.window_change(u32::from(size.columns), u32::from(size.rows), 0, 0).await.is_err() { break }
                            }
                            bytes = input.recv() => {
                                let Ok(bytes) = bytes else { break };
                                if write.data_bytes(bytes).await.is_err() { break }
                            }
                        }
                    }
                } => {}
            }
            input.close();
            output.close();
            let _ = timeout(Duration::from_secs(2), write.close()).await;
        });
        let remote_resize: RemoteResize = Box::new(move |size| {
            geometry
                .send(size)
                .map_err(|_| io::ErrorKind::BrokenPipe.into())
        });
        let keep_alive = self.clone();
        Session::start(
            size,
            history,
            TransportIo {
                reader: Box::new(Reader {
                    inbound,
                    buffer: Cursor::new(Vec::new()),
                }),
                writer: Box::new(Writer(outbound)),
                master: None,
                killer: None,
                remote_resize: Some(remote_resize),
                shutdown: Some(Box::new(move || {
                    stop.send_replace(true);
                    drop(keep_alive);
                })),
            },
        )
    }

    pub fn list_directory(&self, path: String) -> Result<SftpDirectory> {
        runtime()?.block_on(async {
            timeout(DEADLINE, async {
                let sftp = self.sftp().await?;
                let canonical = sftp.canonicalize(path).await?;
                let path = String::from_utf8(canonical.as_bytes().to_vec())
                    .context("SFTP directory path is not UTF-8")?;
                let mut entries = sftp
                    .read_dir(canonical)
                    .await?
                    .map(|entry| {
                        let metadata = entry.metadata();
                        let filename = entry.file_name();
                        let safe_basename = !matches!(filename.as_bytes(), b"" | b"." | b"..")
                            && !filename
                                .as_bytes()
                                .iter()
                                .any(|byte| matches!(byte, b'/' | 0));
                        SftpEntry {
                            name: filename.to_string(),
                            path: safe_basename
                                .then(|| String::from_utf8(entry.path().as_bytes().to_vec()).ok())
                                .flatten(),
                            directory: metadata.is_dir(),
                            symlink: metadata.is_symlink(),
                            file: metadata.file_type().is_file(),
                            bytes: metadata.len(),
                            permissions: metadata.permissions,
                            modified: metadata.mtime,
                        }
                    })
                    .collect::<Vec<_>>();
                entries.sort_by(|a, b| {
                    b.directory
                        .cmp(&a.directory)
                        .then_with(|| a.name.cmp(&b.name))
                });
                sftp.close().await?;
                Ok(SftpDirectory { path, entries })
            })
            .await
            .context("SFTP directory request timed out")?
        })
    }

    pub fn rename_entry(&self, parent: String, old: String, new: String) -> Result<()> {
        let source = remote_child(&parent, &old)?;
        let target = remote_child(&parent, &new)?;
        ensure!(source != target, "Enter a different SFTP entry name");
        runtime()?.block_on(async {
            timeout(DEADLINE, async {
                let sftp = self.sftp().await?;
                // SFTP v3 RENAME is the non-replacing operation. Do not use
                // the POSIX rename extension, which can overwrite a target.
                sftp.rename(source, target)
                    .await
                    .context("Renaming SFTP entry")?;
                let _ = sftp.close().await;
                Ok(())
            })
            .await
            .context("SFTP rename timed out")?
        })
    }

    pub fn delete_entry(&self, parent: String, name: String) -> Result<()> {
        let path = remote_child(&parent, &name)?;
        runtime()?.block_on(async {
            timeout(DEADLINE, async {
                let sftp = self.sftp().await?;
                let metadata = sftp
                    .symlink_metadata(&path)
                    .await
                    .context("Reading SFTP entry type")?;
                if metadata.is_dir() && !metadata.is_symlink() {
                    sftp.remove_dir(path)
                        .await
                        .context("Removing empty SFTP directory")?;
                } else {
                    sftp.remove_file(path)
                        .await
                        .context("Removing SFTP entry")?;
                }
                let _ = sftp.close().await;
                Ok(())
            })
            .await
            .context("SFTP deletion timed out")?
        })
    }

    pub fn delete_directory_tree(&self, parent: String, name: String) -> Result<usize> {
        remote_child(&parent, &name)?;
        runtime()?.block_on(async {
            let sftp = timeout(DEADLINE, self.sftp()).await??;
            let result = timeout(
                Duration::from_secs(180),
                sftp_delete::delete_tree(&sftp, &parent, &name),
            )
            .await
            .context("Recursive SFTP deletion timed out. Some entries may have been deleted")?;
            let _ = timeout(Duration::from_secs(2), sftp.close()).await;
            result
        })
    }

    pub fn create_directory(&self, parent: String, name: String) -> Result<()> {
        let path = remote_child(&parent, &name)?;
        runtime()?.block_on(async {
            timeout(DEADLINE, async {
                let sftp = self.sftp().await?;
                sftp.create_dir(path)
                    .await
                    .context("Creating SFTP folder")?;
                let _ = sftp.close().await;
                Ok(())
            })
            .await
            .context("SFTP folder creation timed out")?
        })
    }

    async fn sftp(&self) -> Result<SftpSession> {
        let mut channel = self.0.peer.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        confirmed(&mut channel, "SFTP subsystem").await?;
        Ok(SftpSession::new(channel.into_stream()).await?)
    }

    pub fn download_directory(&self, parent: String, name: String, local: PathBuf) -> Result<u64> {
        self.download_directory_with_progress(parent, name, local, &TransferProgress::default())
    }

    pub fn download_directory_with_progress(
        &self,
        parent: String,
        name: String,
        local: PathBuf,
        progress: &TransferProgress,
    ) -> Result<u64> {
        runtime()?.block_on(async {
            let session = timeout(DEADLINE, self.sftp()).await??;
            let result =
                sftp_transfer::download_tree(&session, &parent, &name, &local, progress).await;
            let _ = timeout(Duration::from_secs(2), session.close()).await;
            result
        })
    }

    pub fn upload_directory(&self, source: PathBuf, directory: String) -> Result<u64> {
        self.upload_directory_with_progress(source, directory, &TransferProgress::default())
    }

    pub fn upload_directory_with_progress(
        &self,
        source: PathBuf,
        directory: String,
        progress: &TransferProgress,
    ) -> Result<u64> {
        runtime()?.block_on(async {
            let session = timeout(DEADLINE, self.sftp()).await??;
            let result = sftp_transfer::upload_tree(&session, &source, &directory, progress).await;
            let _ = timeout(Duration::from_secs(2), session.close()).await;
            result
        })
    }

    pub fn download(&self, remote: String, destination: PathBuf) -> Result<u64> {
        self.download_with_progress(remote, destination, &TransferProgress::default())
    }

    pub fn download_with_progress(
        &self,
        remote: String,
        destination: PathBuf,
        progress: &TransferProgress,
    ) -> Result<u64> {
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let staged = tempfile::NamedTempFile::new_in(parent)?;
        let bytes = runtime()?.block_on(async {
            let sftp = timeout(DEADLINE, self.sftp()).await??;
            let size = sftp
                .metadata(&remote)
                .await
                .ok()
                .and_then(|metadata| metadata.size);
            progress.begin(&remote, size);
            let mut source = sftp.open(remote).await?;
            let mut destination = tokio::fs::File::from_std(staged.reopen()?);
            let bytes = sftp_transfer::copy_file(&mut source, &mut destination, progress).await?;
            destination.flush().await?;
            source.close().await?;
            Ok::<_, anyhow::Error>(bytes)
        })?;
        staged.persist_noclobber(destination)?;
        progress.complete();
        Ok(bytes)
    }

    pub fn upload(&self, source: PathBuf, directory: String) -> Result<u64> {
        self.upload_with_progress(source, directory, &TransferProgress::default())
    }

    pub fn upload_with_progress(
        &self,
        source: PathBuf,
        directory: String,
        progress: &TransferProgress,
    ) -> Result<u64> {
        let file_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .context("SFTP upload requires a UTF-8 file name")?;
        let remote = remote_child(&directory, file_name)?;
        runtime()?.block_on(async {
            let mut source = tokio::fs::File::open(source).await?;
            let sftp = timeout(DEADLINE, self.sftp()).await??;
            progress.begin(&remote, Some(source.metadata().await?.len()));
            let mut destination = sftp
                .open_with_flags(
                    remote,
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                )
                .await?;
            let bytes = sftp_transfer::copy_file(&mut source, &mut destination, progress).await?;
            destination.close().await?;
            progress.complete();
            Ok(bytes)
        })
    }
}

fn remote_child(parent: &str, name: &str) -> Result<String> {
    ensure!(
        !parent.is_empty()
            && !parent.contains('\0')
            && !name.trim().is_empty()
            && !matches!(name, "." | "..")
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control),
        "Enter a single SFTP entry name"
    );
    Ok(format!("{}/{}", parent.trim_end_matches('/'), name))
}

async fn confirmed(channel: &mut Channel<client::Msg>, request: &str) -> Result<()> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure | ChannelMsg::Close | ChannelMsg::Eof) | None => {
                bail!("SSH server refused {request}");
            }
            Some(_) => continue,
        }
    }
}

struct Reader {
    inbound: async_channel::Receiver<Vec<u8>>,
    buffer: Cursor<Vec<u8>>,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let count = self.buffer.read(buffer)?;
            if count > 0 {
                return Ok(count);
            }
            let Ok(bytes) = self.inbound.recv_blocking() else {
                return Ok(0);
            };
            self.buffer = Cursor::new(bytes);
        }
    }
}

struct Writer(async_channel::Sender<Vec<u8>>);

impl Write for Writer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .send_blocking(buffer.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
