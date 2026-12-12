use super::*;
use russh::{
    ChannelId, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey},
    server::{self, Auth, Server, VerifiedPublicKey},
};
use russh_sftp::{
    protocol::{
        Attrs, Data, File, FileAttributes, Handle, Name, SftpHandle, SftpString, Status, StatusCode,
    },
    server::Handler as SftpHandler,
};
use std::{net::TcpListener as BlockingListener, sync::Mutex, thread, time::Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

#[derive(Default)]
struct TestPasswords {
    value: Mutex<Option<zeroize::Zeroizing<String>>>,
    writes: std::sync::atomic::AtomicUsize,
}

impl SavedPassword for TestPasswords {
    fn load(&self) -> Result<Option<zeroize::Zeroizing<String>>> {
        Ok(self.value.lock().unwrap().clone())
    }

    fn save(&self, value: &str) -> Result<()> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *self.value.lock().unwrap() = Some(zeroize::Zeroizing::new(value.into()));
        Ok(())
    }
}

struct Fixture {
    agent_probe: Option<std::sync::mpsc::Sender<server::Handle>>,
    x11_probe: Option<std::sync::mpsc::Sender<(server::Handle, String)>>,
    jump_port: u16,
    identity: PublicKey,
    channels: HashMap<ChannelId, Channel<server::Msg>>,
    files: Files,
    reverse: std::sync::mpsc::Sender<server::Handle>,
}

impl server::Server for Fixture {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Self {
            agent_probe: self.agent_probe.clone(),
            x11_probe: self.x11_probe.clone(),
            identity: self.identity.clone(),
            jump_port: self.jump_port,
            channels: HashMap::new(),
            files: self.files.clone(),
            reverse: self.reverse.clone(),
        }
    }
}

impl server::Handler for Fixture {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth> {
        Ok(if user == "tabby-test" && password == "fixture-password" {
            Auth::Accept
        } else {
            Auth::Reject {
                proceed_with_methods: Some(server::Config::default().methods),
                partial_success: false,
            }
        })
    }

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        ensure!(
            user == "tabby-test" && key.public_key == &self.identity,
            "Unexpected fixture identity"
        );
        Ok(Auth::Accept)
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth> {
        use std::borrow::Cow;
        if user != "tabby-test" {
            return Ok(Auth::reject());
        }
        Ok(match response {
            None => Auth::Partial {
                name: "Fixture login".into(),
                instructions: "Respond to both prompts".into(),
                prompts: Cow::Owned(vec![("Public label".into(), true), ("Code".into(), false)]),
            },
            Some(response) => {
                if response
                    .map(|bytes| bytes.to_vec())
                    .eq([b"label".to_vec(), b"123456".to_vec()])
                {
                    Auth::Accept
                } else {
                    Auth::reject()
                }
            }
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<()> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        columns: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut server::Session,
    ) -> Result<()> {
        ensure!(
            (term, columns, rows) == ("xterm-256color", 80, 24),
            "Unexpected PTY request"
        );
        session.channel_success(channel)?;
        Ok(())
    }

    async fn agent_request(&mut self, _: ChannelId, session: &mut server::Session) -> Result<bool> {
        let Some(probe) = &self.agent_probe else {
            return Ok(false);
        };
        probe.send(session.handle())?;
        Ok(true)
    }

    async fn x11_request(
        &mut self,
        channel: ChannelId,
        _: bool,
        protocol: &str,
        cookie: &str,
        _: u32,
        session: &mut server::Session,
    ) -> Result<()> {
        ensure!(protocol == "MIT-MAGIC-COOKIE-1", "Unexpected X11 protocol");
        self.x11_probe
            .as_ref()
            .context("Unexpected X11 request")?
            .send((session.handle(), cookie.to_owned()))?;
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<()> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        bytes: &[u8],
        session: &mut server::Session,
    ) -> Result<()> {
        if self.channels.contains_key(&channel) {
            session.data(channel, bytes.to_vec())?;
        }
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<()> {
        ensure!(name == "sftp", "Unexpected subsystem");
        let wire = self
            .channels
            .remove(&channel)
            .context("Missing session channel")?;
        session.channel_success(channel)?;
        russh_sftp::server::run(
            wire.into_stream(),
            FileServer {
                files: self.files.clone(),
                listed: false,
            },
        )
        .await;
        Ok(())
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
        if host == "jump-target.fixture.invalid" && port == u32::from(self.jump_port) {
            let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.jump_port)).await?;
            reply.accept().await;
            tokio::spawn(async move {
                let _ = copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
            });
            return Ok(());
        }
        ensure!(
            (host, port) == ("fixture.invalid", 1234),
            "Unexpected local forward target"
        );
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        });
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut server::Session,
    ) -> Result<bool> {
        ensure!(
            (address, *port) == ("127.0.0.1", 22223),
            "Unexpected reverse forward request"
        );
        self.reverse.send(session.handle())?;
        Ok(true)
    }
}

struct FileServer {
    files: Files,
    listed: bool,
}

fn status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "".into(),
        language_tag: "".into(),
    }
}

impl FileServer {
    fn metadata(path: &str, size: u64) -> FileAttributes {
        let permissions = match path {
            "/files"
            | "/files/tree"
            | "/files/tree/nested"
            | "/files/outside"
            | "/files/upload-tree"
            | "/files/upload-tree/nested" => 0o040755,
            "/files/tree/shortcut" => 0o120777,
            _ => 0o100644,
        };
        FileAttributes {
            size: Some(size),
            permissions: Some(permissions),
            ..Default::default()
        }
    }
}

impl SftpHandler for FileServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn realpath(
        &mut self,
        id: u32,
        path: SftpString,
    ) -> std::result::Result<Name, StatusCode> {
        let path = match path.to_string().as_str() {
            "." => "/files".to_owned(),
            "/files/tree/shortcut" => "/files/outside".to_owned(),
            _ => path.to_string(),
        };
        Ok(Name {
            id,
            files: vec![File::dummy(path)],
        })
    }

    async fn opendir(
        &mut self,
        id: u32,
        path: SftpString,
    ) -> std::result::Result<Handle, StatusCode> {
        self.listed = false;
        Ok(Handle {
            id,
            handle: path.to_string().into(),
        })
    }

    async fn readdir(
        &mut self,
        id: u32,
        handle: SftpHandle,
    ) -> std::result::Result<Name, StatusCode> {
        if std::mem::replace(&mut self.listed, true) {
            return Err(StatusCode::Eof);
        }
        let prefix = format!(
            "{}/",
            std::str::from_utf8(handle.as_bytes()).map_err(|_| StatusCode::Failure)?
        );
        let files = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(path, bytes)| {
                let name = path.strip_prefix(&prefix)?;
                if name.contains('/') {
                    return None;
                }
                Some(File::new(name, Self::metadata(path, bytes.len() as u64)))
            })
            .collect();
        Ok(Name { id, files })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> std::result::Result<Status, StatusCode> {
        Ok(status(id))
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> std::result::Result<Attrs, StatusCode> {
        let files = self.files.lock().unwrap();
        let path = path.to_string();
        let len = if path == "/files" {
            0
        } else {
            files.get(&path).ok_or(StatusCode::NoSuchFile)?.len() as u64
        };
        Ok(Attrs {
            id,
            attrs: Self::metadata(&path, len),
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        old: SftpString,
        new: SftpString,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().unwrap();
        let new = new.to_string();
        if files.contains_key(&new) {
            return Err(StatusCode::Failure);
        }
        let bytes = files
            .remove(&old.to_string())
            .ok_or(StatusCode::NoSuchFile)?;
        files.insert(new, bytes);
        Ok(status(id))
    }

    async fn remove(
        &mut self,
        id: u32,
        path: SftpString,
    ) -> std::result::Result<Status, StatusCode> {
        self.files
            .lock()
            .unwrap()
            .remove(&path.to_string())
            .ok_or(StatusCode::NoSuchFile)?;
        Ok(status(id))
    }

    async fn rmdir(
        &mut self,
        id: u32,
        path: SftpString,
    ) -> std::result::Result<Status, StatusCode> {
        let path = path.to_string();
        let prefix = format!("{path}/");
        let mut files = self.files.lock().unwrap();
        if files.keys().any(|key| key.starts_with(&prefix)) {
            return Err(StatusCode::Failure);
        }
        files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _: FileAttributes,
    ) -> std::result::Result<Status, StatusCode> {
        let path = path.to_string();
        match path.as_str() {
            "/files/upload-tree" | "/files/upload-tree/nested" => {
                let mut files = self.files.lock().unwrap();
                if files.contains_key(&path) {
                    return Err(StatusCode::Failure);
                }
                files.insert(path, Vec::new());
            }
            "/files/new-folder" => {}
            _ => return Err(StatusCode::PermissionDenied),
        }
        Ok(status(id))
    }

    async fn open(
        &mut self,
        id: u32,
        name: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> std::result::Result<Handle, StatusCode> {
        let path = name.to_string();
        let mut files = self.files.lock().unwrap();
        if flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE) {
            if files.contains_key(&path) {
                return Err(StatusCode::Failure);
            }
            files.insert(path, Vec::new());
        } else if !files.contains_key(&path) {
            return Err(StatusCode::NoSuchFile);
        }
        Ok(Handle {
            id,
            handle: name.into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> std::result::Result<Data, StatusCode> {
        let key = std::str::from_utf8(handle.as_bytes()).map_err(|_| StatusCode::BadMessage)?;
        let files = self.files.lock().unwrap();
        let file = files.get(key).ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        if start >= file.len() {
            return Err(StatusCode::Eof);
        }
        Ok(Data {
            id,
            data: file[start..(start + len as usize).min(file.len())].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        bytes: Vec<u8>,
    ) -> std::result::Result<Status, StatusCode> {
        let key = std::str::from_utf8(handle.as_bytes()).map_err(|_| StatusCode::BadMessage)?;
        let mut files = self.files.lock().unwrap();
        let file = files.get_mut(key).ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        file.resize(file.len().max(start + bytes.len()), 0);
        file[start..start + bytes.len()].copy_from_slice(&bytes);
        Ok(status(id))
    }
}

#[test]
fn loopback_ssh_shell_forwards_and_sftp() -> Result<()> {
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let fingerprint = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let directory = tempfile::tempdir()?;
    let identity_path = directory.path().join("identity");
    std::fs::write(
        &identity_path,
        identity.to_openssh(Default::default())?.as_bytes(),
    )?;
    let files = Arc::new(Mutex::new(HashMap::from([(
        "/files/demo.txt".into(),
        b"fixture".to_vec(),
    )])));
    let (reverse_tx, reverse_rx) = std::sync::mpsc::channel();
    let (listener, port) = runtime()?.block_on(async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        Ok::<_, io::Error>((listener, port))
    })?;
    let known_hosts = directory.path().join("known_hosts");
    let trusted_entry = format!(
        "[127.0.0.1]:{port} {}
",
        host_key.public_key().to_openssh()?
    );
    std::fs::write(&known_hosts, &trusted_entry)?;
    let mut fixture = Fixture {
        agent_probe: None,
        x11_probe: None,
        jump_port: port,
        identity: identity.public_key().clone(),
        channels: HashMap::new(),
        files: files.clone(),
        reverse: reverse_tx,
    };
    use russh::keys::ssh_key::certificate::{Builder, CertType};
    let ca = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let cert_listener = runtime()?.block_on(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))?;
    let cert_port = cert_listener.local_addr()?.port();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let mut certificate = Builder::new(
        vec![7; 16],
        host_key.public_key().key_data().clone(),
        now - 30,
        now + 300,
    )?;
    certificate
        .cert_type(CertType::Host)?
        .valid_principal("127.0.0.1")?;
    let certificate = certificate.sign(&ca)?;
    let cert_hosts = directory.path().join("certificate-known-hosts");
    std::fs::write(
        &cert_hosts,
        format!(
            "@cert-authority [127.0.0.1]:{cert_port} {}
",
            ca.public_key().to_openssh()?
        ),
    )?;
    let mut cert_fixture = fixture.new_client(None);
    let cert_key = host_key.clone();
    let cert_server = runtime()?.spawn(async move {
        cert_fixture
            .run_on_socket(
                Arc::new(server::Config {
                    keys: vec![cert_key],
                    certificates: vec![certificate],
                    auth_rejection_time: Duration::ZERO,
                    ..Default::default()
                }),
                &cert_listener,
            )
            .await
    });
    let server = runtime()?.spawn(async move {
        fixture
            .run_on_socket(
                Arc::new(server::Config {
                    keys: vec![host_key],
                    auth_rejection_time: Duration::ZERO,
                    ..Default::default()
                }),
                &listener,
            )
            .await
    });
    let local = BlockingListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let reverse_listener = BlockingListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    reverse_listener.set_nonblocking(true)?;
    let target = reverse_listener.local_addr()?.port();
    let socks_reservation = BlockingListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let socks_port = socks_reservation.local_addr()?.port();
    drop(socks_reservation);
    let options = |pin| SshOptions {
        tofu_directory: None,
        ec2_instance_connect: None,
        host: "127.0.0.1".into(),
        port,
        user: "tabby-test".into(),
        jump_hosts: Vec::new(),
        outbound_proxy: None,
        proxy_command: None,
        host_key_sha256: Some(pin),
        known_hosts: None,
        agent: false,
        pageant: false,
        agent_forward: false,
        x11: None,
        reuse_key: None,
        login_script: Vec::new(),
        keyboard_interactive: false,
        socks_ports: vec![socks_port],
        identity_file: Some(identity_path.clone()),
        passphrase_env: None,
        password_env: None,
        saved_password: None,
        saved_key_passphrase: None,
        local_forwards: vec![LocalForward {
            listen_port: local,
            target_host: "fixture.invalid".into(),
            target_port: 1234,
        }],
        remote_forwards: vec![RemoteForward {
            listen_port: 22223,
            target_port: target,
        }],
    };
    assert!(SshConnection::connect(options("SHA256:invalid".into())).is_err());
    let mut certified = options(fingerprint.clone());
    certified.port = cert_port;
    certified.host_key_sha256 = None;
    certified.known_hosts = Some(cert_hosts);
    certified.local_forwards.clear();
    certified.remote_forwards.clear();
    certified.socks_ports.clear();
    SshConnection::connect(certified)?.disconnect();
    cert_server.abort();

    let shared_options = || {
        let mut options = options(fingerprint.clone());
        options.reuse_key = Some(format!("fixture-session-{port}"));
        options.local_forwards.clear();
        options.remote_forwards.clear();
        options.socks_ports.clear();
        options
    };
    let (first, second) = runtime()?.block_on(async {
        tokio::try_join!(
            SshConnection::connect_with_prompts(shared_options(), None),
            SshConnection::connect_with_prompts(shared_options(), None),
        )
    })?;
    assert!(Arc::ptr_eq(&first.0, &second.0));
    drop(first);
    second.terminal(Size::checked(80, 24)?, 100)?;
    second.disconnect();
    let replacement = SshConnection::connect(shared_options())?;
    assert!(!Arc::ptr_eq(&second.0, &replacement.0));
    replacement.disconnect();

    let jump_options = |destination_pin| {
        let mut destination = options(destination_pin);
        destination.host = "jump-target.fixture.invalid".into();
        destination.local_forwards.clear();
        destination.remote_forwards.clear();
        destination.socks_ports.clear();
        destination.jump_hosts = vec![options(fingerprint.clone())];
        destination
    };
    let routed = SshConnection::connect(jump_options(fingerprint.clone()))?;
    assert_eq!(routed.0.jumps.len(), 1);
    routed.terminal(Size::checked(80, 24)?, 100)?;
    routed.disconnect();
    let mismatch = SshConnection::connect(jump_options("SHA256:invalid".into()));
    assert!(
        format!(
            "{:#}",
            mismatch
                .err()
                .context("Destination must verify independently of jump")?
        )
        .contains("fingerprint")
    );

    let interactive_options = || {
        let mut options = options(fingerprint.clone());
        options.host_key_sha256 = None;
        options.known_hosts = Some(known_hosts.clone());
        options.identity_file = None;
        options.keyboard_interactive = true;
        options.local_forwards.clear();
        options.remote_forwards.clear();
        options.socks_ports.clear();
        options
    };
    runtime()?.block_on(async {
        let (prompt, prompts) = async_channel::bounded(1);
        let login = SshConnection::connect_with_prompts(interactive_options(), Some(prompt));
        let answer = async {
            let challenge = timeout(DEADLINE, prompts.recv()).await??;
            assert!(!challenge.can_remember);
            assert!(challenge.prompts[0].echo);
            assert!(!challenge.prompts[1].echo);
            challenge.respond(vec!["label".into(), "123456".into()]);
            Ok::<_, anyhow::Error>(())
        };
        let (connection, _) = tokio::try_join!(login, answer)?;
        connection.disconnect();

        let (prompt, prompts) = async_channel::bounded(1);
        let login = SshConnection::connect_with_prompts(interactive_options(), Some(prompt));
        let cancel = async {
            drop(timeout(DEADLINE, prompts.recv()).await??);
            Ok::<_, anyhow::Error>(())
        };
        let (cancelled, cancellation) = tokio::join!(login, cancel);
        cancellation?;
        assert!(
            format!("{:#}", cancelled.err().context("Expected cancellation")?)
                .contains("cancelled")
        );
        Ok::<_, anyhow::Error>(())
    })?;

    let secrets = Arc::new(TestPasswords::default());
    let password_options = || {
        let mut options = interactive_options();
        options.keyboard_interactive = false;
        options.saved_password = Some(secrets.clone());
        options
    };
    runtime()?.block_on(async {
        for (value, remember, accepted) in [
            ("wrong", true, false),
            ("fixture-password", false, true),
            ("fixture-password", true, true),
        ] {
            let (send, prompts) = async_channel::bounded(1);
            let login = SshConnection::connect_with_prompts(password_options(), Some(send));
            let reply = async {
                let challenge = timeout(DEADLINE, prompts.recv()).await??;
                assert!(challenge.can_remember && !challenge.prompts[0].echo);
                challenge.respond_with_remember(vec![value.into()], remember);
                Ok::<_, anyhow::Error>(())
            };
            let (result, answered) = tokio::join!(login, reply);
            answered?;
            assert_eq!(result.is_ok(), accepted);
            assert_eq!(
                secrets.writes.load(std::sync::atomic::Ordering::Relaxed),
                usize::from(remember && accepted)
            );
        }
        // No GUI prompt channel is needed when the cached password is valid.
        SshConnection::connect_with_prompts(password_options(), None)
            .await?
            .disconnect();
        *secrets.value.lock().unwrap() = Some(zeroize::Zeroizing::new("old-password".into()));
        let (send, prompts) = async_channel::bounded(1);
        let login = SshConnection::connect_with_prompts(password_options(), Some(send));
        let reply = async {
            timeout(DEADLINE, prompts.recv())
                .await??
                .respond_with_remember(vec!["fixture-password".into()], true);
            Ok::<_, anyhow::Error>(())
        };
        let (connection, _) = tokio::try_join!(login, reply)?;
        connection.disconnect();
        assert_eq!(secrets.writes.load(std::sync::atomic::Ordering::Relaxed), 2);
        Ok::<_, anyhow::Error>(())
    })?;

    let encrypted_path = directory.path().join("encrypted-identity");
    std::fs::write(
        &encrypted_path,
        identity
            .encrypt(&mut rand::rng(), b"fixture-passphrase")?
            .to_openssh(Default::default())?
            .as_bytes(),
    )?;
    let key_secrets = Arc::new(TestPasswords::default());
    let encrypted_options = || {
        let mut options = interactive_options();
        options.keyboard_interactive = false;
        options.identity_file = Some(encrypted_path.clone());
        options.saved_key_passphrase = Some(key_secrets.clone());
        options
    };
    runtime()?.block_on(async {
        let (send, prompts) = async_channel::bounded::<AuthChallenge>(1);
        let prompt = async {
            let challenge = timeout(DEADLINE, prompts.recv()).await??;
            assert!(challenge.can_remember && !challenge.prompts[0].echo);
            challenge.respond_with_remember(vec!["fixture-passphrase".into()], true);
            Ok::<_, anyhow::Error>(())
        };
        let (connection, _) = tokio::try_join!(
            SshConnection::connect_with_prompts(encrypted_options(), Some(send)),
            prompt
        )?;
        connection.disconnect();
        assert_eq!(
            key_secrets
                .writes
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        SshConnection::connect_with_prompts(encrypted_options(), None)
            .await?
            .disconnect();
        Ok::<_, anyhow::Error>(())
    })?;

    std::fs::write(
        &known_hosts,
        format!("{trusted_entry}@revoked {trusted_entry}"),
    )?;
    let (send, prompts) = async_channel::bounded(1);
    let rejected = runtime()?.block_on(SshConnection::connect_with_prompts(
        interactive_options(),
        Some(send),
    ));
    assert!(
        format!(
            "{:#}",
            rejected.err().context("Expected revoked key rejection")?
        )
        .contains("revoked")
    );
    assert!(prompts.try_recv().is_err());

    runtime()?.block_on(async {
        use russh::keys::agent::{client::AgentClient, server::serve};
        #[cfg(windows)]
        let (mut agent_client, agent) = {
            use tokio::net::windows::named_pipe::ServerOptions;
            let path = format!(r"\\.\pipe\tabby-agent-test-{}", std::process::id());
            let pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&path)?;
            let client = AgentClient::connect_named_pipe(path).await?;
            pipe.connect().await?;
            (client, pipe)
        };
        #[cfg(not(windows))]
        let (mut agent_client, agent) = {
            let (client, agent) = tokio::io::duplex(8192);
            (AgentClient::connect(client), agent)
        };
        let agent_server = tokio::spawn(serve(futures_util::stream::iter([Ok(agent)]), ()));
        agent_client.add_identity(&identity, &[]).await?;
        let (_, cancellation) = watch::channel(false);
        let mut peer = client::connect(
            Arc::new(client::Config::default()),
            (Ipv4Addr::LOCALHOST, port),
            Handler {
                session_forwarding: SessionForwarding::new(&options(fingerprint.clone()))?,
                trust: HostTrust::Pin(fingerprint.clone()),
                remote: Arc::default(),
                cancellation,
                capacity: Arc::new(Semaphore::new(1)),
            },
        )
        .await?;
        assert!(
            authentication::authenticate_agent(&mut peer, "tabby-test", &mut agent_client).await?
        );
        peer.disconnect(Disconnect::ByApplication, "", "en").await?;
        agent_server.await??;
        Ok::<_, anyhow::Error>(())
    })?;

    let connection = SshConnection::connect(options(fingerprint))?;
    let terminal = connection.terminal(Size::checked(80, 24)?, 200)?;
    assert!(terminal.input("\x1b]7;file://fixture/files/with%20spaces\x07".into())?);
    let report_deadline = Instant::now() + Duration::from_secs(3);
    while terminal.try_shell_directory().as_deref() != Some("/files/with spaces") {
        ensure!(
            Instant::now() < report_deadline,
            "SSH shell directory did not reach the session"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(terminal.input("ssh echo".into())?);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cells = Vec::new();
    loop {
        if terminal.try_snapshot(None, &mut cells)?.is_some()
            && cells
                .iter()
                .take(8)
                .map(|cell| cell.character)
                .eq("ssh echo".chars())
        {
            break;
        }
        ensure!(Instant::now() < deadline, "No SSH terminal echo");
        thread::sleep(Duration::from_millis(5));
    }
    let mut stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, local))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"ping")?;
    let mut echo = [0; 4];
    stream.read_exact(&mut echo)?;
    assert_eq!(&echo, b"ping");

    let mut socks = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, socks_port))?;
    socks.set_read_timeout(Some(Duration::from_secs(3)))?;
    socks.write_all(&[5, 1, 0])?;
    let mut method = [0; 2];
    socks.read_exact(&mut method)?;
    assert_eq!(method, [5, 0]);
    let host = b"fixture.invalid";
    socks.write_all(&[5, 1, 0, 3, host.len() as u8])?;
    socks.write_all(host)?;
    socks.write_all(&1234_u16.to_be_bytes())?;
    let mut status = [0; 10];
    socks.read_exact(&mut status)?;
    assert_eq!(status, [5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    socks.write_all(b"SOCK")?;
    socks.read_exact(&mut echo)?;
    assert_eq!(&echo, b"SOCK");

    let reverse = reverse_rx.recv_timeout(Duration::from_secs(3))?;
    let reverse_task = runtime()?.spawn(async move {
        let channel = reverse
            .channel_open_forwarded_tcpip("127.0.0.1", 22223, "127.0.0.1", 9000)
            .await?;
        let mut stream = channel.into_stream();
        stream.write_all(b"back").await?;
        Ok::<_, anyhow::Error>(())
    });
    let mut socket = loop {
        match reverse_listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => return Err(error.into()),
        }
    };
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.read_exact(&mut echo)?;
    assert_eq!(&echo, b"back");
    runtime()?.block_on(reverse_task)??;

    let listing = connection
        .list_directory(".".into())
        .context("SFTP listing fixture")?;
    assert_eq!(listing.path, "/files");
    assert_eq!(listing.entries[0].name, "demo.txt");
    connection.create_directory("/files".into(), "new-folder".into())?;
    assert!(
        connection
            .create_directory("/files".into(), "../new-folder".into())
            .is_err()
    );
    assert!(
        connection
            .create_directory("/files".into(), "denied".into())
            .is_err()
    );
    let downloaded = directory.path().join("download.txt");
    assert_eq!(
        connection.download("/files/demo.txt".into(), downloaded.clone())?,
        7
    );
    assert_eq!(std::fs::read(&downloaded)?, b"fixture");
    assert!(
        connection
            .download("/files/demo.txt".into(), downloaded.clone())
            .is_err()
    );
    assert_eq!(connection.upload(downloaded.clone(), "/files".into())?, 7);
    assert!(connection.upload(downloaded, "/files".into()).is_err());
    assert_eq!(files.lock().unwrap()["/files/download.txt"], b"fixture");
    assert!(
        connection
            .rename_entry("/files".into(), "download.txt".into(), "demo.txt".into())
            .is_err()
    );
    assert!(
        connection
            .delete_entry("/files".into(), "..".into())
            .is_err()
    );
    connection.rename_entry("/files".into(), "download.txt".into(), "renamed.txt".into())?;
    assert_eq!(files.lock().unwrap()["/files/renamed.txt"], b"fixture");
    connection.delete_entry("/files".into(), "renamed.txt".into())?;
    assert!(!files.lock().unwrap().contains_key("/files/renamed.txt"));
    files.lock().unwrap().extend([
        ("/files/tree".into(), vec![]),
        ("/files/tree/nested".into(), vec![]),
        ("/files/tree/nested/child.txt".into(), b"child".to_vec()),
        ("/files/tree/shortcut".into(), vec![]),
        ("/files/outside".into(), vec![]),
        ("/files/outside/keep.txt".into(), b"keep".to_vec()),
    ]);
    let local_tree = tempfile::tempdir()?;
    assert_eq!(
        connection.download_directory("/files".into(), "tree".into(), local_tree.path().into())?,
        5
    );
    assert_eq!(
        std::fs::read(local_tree.path().join("tree/nested/child.txt"))?,
        b"child"
    );
    assert!(!local_tree.path().join("tree/shortcut").exists());
    assert!(
        connection
            .download_directory("/files".into(), "tree".into(), local_tree.path().into())
            .is_err()
    );
    let source = local_tree.path().join("upload-tree");
    std::fs::create_dir_all(source.join("nested"))?;
    std::fs::write(source.join("nested/child.txt"), b"upload")?;
    let progress = TransferProgress::default();
    assert_eq!(
        connection.upload_directory_with_progress(source, "/files".into(), &progress)?,
        6
    );
    let state = progress.snapshot();
    assert_eq!(
        (
            state.file_bytes,
            state.file_size,
            state.transferred,
            state.files_completed
        ),
        (6, Some(6), 6, 1)
    );
    assert_eq!(state.file, "/files/upload-tree/nested/child.txt");
    assert_eq!(
        files.lock().unwrap()["/files/upload-tree/nested/child.txt"],
        b"upload"
    );
    assert_eq!(
        connection.delete_directory_tree("/files".into(), "tree".into())?,
        4
    );
    assert!(
        files
            .lock()
            .unwrap()
            .keys()
            .all(|path| !path.starts_with("/files/tree"))
    );
    assert_eq!(files.lock().unwrap()["/files/outside/keep.txt"], b"keep");
    connection.disconnect();
    let deadline = Instant::now() + Duration::from_secs(3);
    while [local, socks_port]
        .iter()
        .any(|&port| std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok())
    {
        ensure!(
            Instant::now() < deadline,
            "SSH forward listener did not close"
        );
        thread::sleep(Duration::from_millis(5));
    }
    server.abort();
    Ok(())
}

#[cfg(windows)]
fn windows_forwarding_fixture(
    identity: &PrivateKey,
    agent_probe: Option<std::sync::mpsc::Sender<server::Handle>>,
    x11_probe: Option<std::sync::mpsc::Sender<(server::Handle, String)>>,
) -> Result<(
    SshOptions,
    tokio::task::JoinHandle<Result<()>>,
    tempfile::TempDir,
)> {
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("identity");
    std::fs::write(&path, identity.to_openssh(Default::default())?.as_bytes())?;
    let listener = runtime()?.block_on(async { TcpListener::bind(("127.0.0.1", 0)).await })?;
    let port = listener.local_addr()?.port();
    let options = SshOptions {
        tofu_directory: None,
        ec2_instance_connect: None,
        host: "127.0.0.1".into(),
        port,
        user: "tabby-test".into(),
        host_key_sha256: Some(
            host_key
                .public_key()
                .fingerprint(HashAlg::Sha256)
                .to_string(),
        ),
        identity_file: Some(path),
        known_hosts: None,
        jump_hosts: vec![],
        outbound_proxy: None,
        proxy_command: None,
        agent: false,
        pageant: false,
        agent_forward: false,
        x11: None,
        reuse_key: None,
        login_script: vec![],
        keyboard_interactive: false,
        socks_ports: vec![],
        passphrase_env: None,
        password_env: None,
        saved_password: None,
        saved_key_passphrase: None,
        local_forwards: vec![],
        remote_forwards: vec![],
    };
    let mut fixture = Fixture {
        agent_probe,
        x11_probe,
        jump_port: 0,
        identity: identity.public_key().clone(),
        channels: HashMap::new(),
        files: Arc::default(),
        reverse: std::sync::mpsc::channel().0,
    };
    let server = runtime()?.spawn(async move {
        fixture
            .run_on_socket(
                Arc::new(server::Config {
                    keys: vec![host_key],
                    auth_rejection_time: Duration::ZERO,
                    ..Default::default()
                }),
                &listener,
            )
            .await?;
        Ok(())
    });
    Ok((options, server, directory))
}

#[cfg(windows)]
#[test]
fn x11_forwarding_crosses_the_windows_ssh_channel() -> Result<()> {
    const FIXTURE_COOKIE_ENV: &str = "TABBY_TEST_X11_WINDOWS_FIXTURE_COOKIE";
    // SAFETY: Windows environment APIs are thread-safe. The name is private to this test.
    unsafe { std::env::set_var(FIXTURE_COOKIE_ENV, "08080808080808080808080808080808") };
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let (probe, received) = std::sync::mpsc::channel();
    let (mut options, server, _fixture) = windows_forwarding_fixture(&identity, None, Some(probe))?;
    let x = runtime()?.block_on(async { TcpListener::bind(("127.0.0.1", 0)).await })?;
    options.x11 = Some(X11Options {
        port: x.local_addr()?.port(),
        screen: 0,
        cookie_env: FIXTURE_COOKIE_ENV.into(),
    });
    let connected = SshConnection::connect(options)?;
    let terminal = connected.terminal(Size::checked(80, 24)?, 100)?;
    let (ssh_server, spoofed) = received.recv_timeout(Duration::from_secs(3))?;
    assert_ne!(spoofed, "08080808080808080808080808080808");
    runtime()?.block_on(async {
        timeout(DEADLINE, async {
            let mut channel = ssh_server
                .channel_open_x11("127.0.0.1", 1234)
                .await?
                .into_stream();
            let mut setup = vec![b'l', 0, 11, 0, 0, 0, 18, 0, 16, 0, 0, 0];
            setup.extend(b"MIT-MAGIC-COOKIE-1");
            setup.extend([0, 0]);
            for offset in (0..spoofed.len()).step_by(2) {
                setup.push(u8::from_str_radix(&spoofed[offset..offset + 2], 16)?);
            }
            channel.write_all(&setup).await?;
            let (mut local, _) = x.accept().await?;
            let mut wire = [0; 48];
            local.read_exact(&mut wire).await?;
            assert_eq!(&wire[..32], &setup[..32]);
            assert_eq!(&wire[32..], &[8; 16]);
            local.write_all(b"X").await?;
            assert_eq!(channel.read_u8().await?, b'X');
            Ok::<_, anyhow::Error>(())
        })
        .await
    })??;
    drop(terminal);
    connected.disconnect();
    server.abort();
    Ok(())
}

#[cfg(windows)]
#[test]
#[ignore = "requires verified standalone Pageant via TABBY_TEST_PAGEANT_PROGRAM"]
fn pageant_authentication_and_forwarding_on_windows() -> Result<()> {
    use russh::keys::agent::{AgentIdentity, client::AgentClient};
    let program = std::env::var_os("TABBY_TEST_PAGEANT_PROGRAM")
        .context("Set the standalone Pageant fixture path")?;
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let (probe, received) = std::sync::mpsc::channel();
    let (mut options, server, _fixture) = windows_forwarding_fixture(&identity, Some(probe), None)?;
    // Don't load the fixture key into an existing user agent.
    let mut pageant = runtime()?.block_on(async {
        if let Ok(mut existing) = AgentClient::connect_pageant().await
            && matches!(
                timeout(Duration::from_secs(1), existing.request_identities()).await,
                Ok(Ok(_))
            )
        {
            bail!("A Pageant-compatible agent is already running");
        }
        let child = tokio::process::Command::new(program)
            .creation_flags(0x08000000)
            .kill_on_drop(true)
            .spawn()
            .context("Starting standalone Pageant fixture")?;
        Ok::<_, anyhow::Error>(child)
    })?;
    runtime()?.block_on(async {
        let mut agent = timeout(Duration::from_secs(8), async {
            loop {
                if let Ok(mut candidate) = AgentClient::connect_pageant().await
                    && let Ok(Ok(keys)) =
                        timeout(Duration::from_millis(500), candidate.request_identities()).await
                {
                    ensure!(keys.is_empty(), "The Pageant fixture must start empty");
                    return Ok::<_, anyhow::Error>(candidate);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("Pageant fixture did not answer")??;
        agent.add_identity(&identity, &[]).await?;
        Ok::<_, anyhow::Error>(())
    })?;
    options.identity_file = None;
    options.agent = true;
    options.pageant = true;
    options.agent_forward = true;
    let connected = SshConnection::connect(options)?;
    let terminal = connected.terminal(Size::checked(80, 24)?, 100)?;
    let ssh_server = received.recv_timeout(Duration::from_secs(3))?;
    runtime()?.block_on(async { timeout(DEADLINE, async {
        let stream = ssh_server.channel_open_agent().await?.into_stream();
        let mut forwarded = AgentClient::connect(stream);
        let keys = forwarded.request_identities().await?;
        assert!(keys.iter().any(|key| matches!(key, AgentIdentity::PublicKey { key, .. } if key == identity.public_key())));
        assert!(forwarded.remove_identity(identity.public_key()).await.is_err());
        let mut local = AgentClient::connect_pageant().await?;
        assert_eq!(local.request_identities().await?.len(), 1);
        local.remove_identity(identity.public_key()).await?;
        Ok::<_, anyhow::Error>(())
    }).await })??;
    drop(terminal);
    connected.disconnect();
    server.abort();
    runtime()?.block_on(async { pageant.kill().await })?;
    Ok(())
}

#[cfg(windows)]
#[test]
#[ignore = "requires a standalone graphical VcXsrv executable in TABBY_TEST_VCXSRV_PROGRAM"]
fn x11_forwarding_maps_a_window_on_vcxsrv() -> Result<()> {
    const COOKIE_ENV: &str = "TABBY_TEST_REAL_X11_COOKIE";
    let program = PathBuf::from(
        std::env::var_os("TABBY_TEST_VCXSRV_PROGRAM").context("Set the VcXsrv executable path")?,
    );
    let app_dir = program
        .parent()
        .context("VcXsrv executable has no directory")?;
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let (probe, received) = std::sync::mpsc::channel();
    let (mut options, ssh_server, fixture) =
        windows_forwarding_fixture(&identity, None, Some(probe))?;
    let display = (100..130)
        .find(|display| BlockingListener::bind(("127.0.0.1", 6000 + *display)).is_ok())
        .context("No free temporary X11 display")?;
    let port = 6000 + display;
    let display_number = display.to_string();
    let cookie: [u8; 16] = rand::random();
    let cookie_hex = cookie
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // SAFETY: Windows environment APIs are thread-safe; this name is local to the test.
    unsafe { std::env::set_var(COOKIE_ENV, cookie_hex) };
    let mut auth = vec![0xff, 0xff, 0, 0]; // FamilyWild, empty address.
    for field in [display_number.as_bytes(), b"MIT-MAGIC-COOKIE-1", &cookie] {
        auth.extend_from_slice(&(field.len() as u16).to_be_bytes());
        auth.extend_from_slice(field);
    }
    let auth_path = fixture.path().join("xauthority");
    let log = fixture.path().join("vcxsrv.log");
    std::fs::write(&auth_path, auth)?;
    let mut xserver = runtime()?.block_on(async {
        tokio::process::Command::new(&program)
            .current_dir(app_dir)
            .arg(format!(":{display}"))
            .args(["-multiwindow", "-listen", "tcp", "-auth"])
            .arg(&auth_path)
            .arg("-logfile")
            .arg(&log)
            .kill_on_drop(true)
            .spawn()
    })?;
    let ready = runtime()?.block_on(async {
        timeout(Duration::from_secs(15), async {
            loop {
                if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                    return Ok::<_, anyhow::Error>(());
                }
                ensure!(xserver.try_wait()?.is_none(), "Graphical X server exited");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
    });
    if !matches!(ready, Ok(Ok(()))) {
        bail!(
            "VcXsrv did not listen on display :{display}: {ready:?}\n{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
    }

    options.x11 = Some(X11Options {
        port,
        screen: 0,
        cookie_env: COOKIE_ENV.into(),
    });
    let connected = SshConnection::connect(options)?;
    let terminal = connected.terminal(Size::checked(80, 24)?, 100)?;
    let (server_handle, spoofed) = received.recv_timeout(Duration::from_secs(3))?;
    runtime()?.block_on(async {
        timeout(DEADLINE, async {
            let mut x = server_handle
                .channel_open_x11("127.0.0.1", 1234)
                .await?
                .into_stream();
            let mut setup = vec![b'l', 0, 11, 0, 0, 0, 18, 0, 16, 0, 0, 0];
            setup.extend(b"MIT-MAGIC-COOKIE-1");
            setup.extend([0, 0]);
            for offset in (0..spoofed.len()).step_by(2) {
                setup.push(u8::from_str_radix(&spoofed[offset..offset + 2], 16)?);
            }
            x.write_all(&setup).await?;

            let mut header = [0u8; 8];
            x.read_exact(&mut header).await?;
            ensure!(header[0] == 1, "VcXsrv rejected the forwarded X11 setup");
            let mut body = vec![0; usize::from(u16::from_le_bytes([header[6], header[7]])) * 4];
            x.read_exact(&mut body).await?;
            ensure!(body.len() >= 32, "Short X11 setup");
            let u32_at = |offset: usize| -> Result<u32> {
                Ok(u32::from_le_bytes(
                    body.get(offset..offset + 4)
                        .context("Short X11 screen setup")?
                        .try_into()?,
                ))
            };
            let window = u32_at(4)? | 1;
            let vendor = usize::from(u16::from_le_bytes([body[16], body[17]]));
            let root = 32 + ((vendor + 3) & !3) + usize::from(body[21]) * 8;
            let root_id = u32_at(root)?;
            let white = u32_at(root + 8)?;
            let mut create = vec![1, 0, 10, 0]; // CreateWindow, inherit depth, ten words.
            for field in [
                window,
                root_id,
                0x0040_0040,
                0x0060_00a0,
                0x0001_0000,
                0,
                0x202,
                white,
                1,
            ] {
                create.extend(field.to_le_bytes());
            }
            x.write_all(&create).await?;
            x.write_all(&[&[8, 0, 2, 0][..], &window.to_le_bytes()].concat())
                .await?; // MapWindow.
            x.write_all(&[&[3, 0, 2, 0][..], &window.to_le_bytes()].concat())
                .await?; // GetWindowAttributes.
            let mapped = x11_reply(&mut x).await?;
            ensure!(mapped[26] == 2, "Forwarded window is not viewable");
            let mut get_image = vec![73, 2, 5, 0]; // GetImage, ZPixmap.
            for field in [window, 0, 0x0001_0001, u32::MAX] {
                get_image.extend(field.to_le_bytes());
            }
            x.write_all(&get_image).await?;
            let image = x11_reply(&mut x).await?;
            ensure!(
                image.len() > 32,
                "Graphical X server returned no window pixels"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
    })??;
    drop(terminal);
    connected.disconnect();
    ssh_server.abort();
    runtime()?.block_on(async { xserver.kill().await })?;
    Ok(())
}

#[cfg(windows)]
async fn x11_reply(stream: &mut (impl AsyncReadExt + Unpin)) -> Result<Vec<u8>> {
    loop {
        let mut packet = vec![0; 32];
        stream.read_exact(&mut packet).await?;
        ensure!(
            packet[0] != 0,
            "Graphical X server returned X11 error {} for request {}",
            packet[1],
            packet[10]
        );
        if packet[0] == 1 {
            let extra = u32::from_le_bytes(packet[4..8].try_into()?) as usize * 4;
            ensure!(extra <= 64 * 1024, "Unexpectedly large X11 probe reply");
            packet.resize(32 + extra, 0);
            stream.read_exact(&mut packet[32..]).await?;
            return Ok(packet);
        }
    }
}
