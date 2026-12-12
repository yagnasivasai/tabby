use super::SftpBrowser;
use gpui_kit::{AppContext, WindowOptions};
use russh::{
    Channel, ChannelId,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey},
    server::{self, Auth, VerifiedPublicKey},
};
use russh_sftp::{
    protocol::{
        Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
        StatusCode,
    },
    server::Handler,
};
use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tabby_terminal_core::ssh::SshConnection;
use tabby_terminal_core::ssh::SshOptions;

type Received = Arc<Mutex<HashMap<SftpHandle, Vec<u8>>>>;

const FILE: &str = "drop.txt";
const FOLDER: &str = "drop folder";
const NESTED_FILE: &str = "nested.txt";
const FILE_BYTES: &[u8] = b"Windows native GPUI SFTP drop";
const NESTED_BYTES: &[u8] = b"Nested file from Explorer";

struct Server {
    identity: PublicKey,
    channel: Option<Channel<server::Msg>>,
    received: Received,
    download: bool,
}

impl server::Handler for Server {
    type Error = anyhow::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> anyhow::Result<Auth> {
        Ok(if user == "fixture" && key.public_key == &self.identity {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> anyhow::Result<()> {
        self.channel = Some(channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(name == "sftp");
        session.channel_success(channel)?;
        let wire = self.channel.take().expect("session channel");
        russh_sftp::server::run(
            wire.into_stream(),
            Files(self.received.clone(), self.download, false),
        )
        .await;
        Ok(())
    }
}

struct Files(Received, bool, bool);

fn fixture_attrs(path: &[u8]) -> FileAttributes {
    let directory = path == b"/files/drop folder";
    FileAttributes {
        permissions: Some(if directory { 0o040755 } else { 0o100644 }),
        size: Some(match path {
            b"/files/drop.txt" => FILE_BYTES.len() as u64,
            b"/files/drop folder/nested.txt" => NESTED_BYTES.len() as u64,
            _ => 0,
        }),
        ..Default::default()
    }
}

impl Handler for Files {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, StatusCode> {
        let path = if path.as_bytes() == b"." {
            "/home/fixture".into()
        } else {
            path
        };
        Ok(Name {
            id,
            files: vec![File::dummy(path)],
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, StatusCode> {
        self.2 = false;
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, StatusCode> {
        if !self.1 || std::mem::replace(&mut self.2, true) {
            return Err(StatusCode::Eof);
        }
        let files = match handle.as_bytes() {
            b"/files" => vec![
                File::new("drop.txt", fixture_attrs(b"/files/drop.txt")),
                File::new("drop folder", fixture_attrs(b"/files/drop folder")),
            ],
            b"/files/drop folder" => vec![File::new(
                "nested.txt",
                fixture_attrs(b"/files/drop folder/nested.txt"),
            )],
            _ => return Err(StatusCode::Eof),
        };
        Ok(Name { id, files })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: fixture_attrs(path.as_bytes()),
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
        self.lstat(id, path).await
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        let bytes = match handle.as_bytes() {
            b"/files/drop.txt" => FILE_BYTES,
            b"/files/drop folder/nested.txt" => NESTED_BYTES,
            _ => return Err(StatusCode::NoSuchFile),
        };
        let start = offset as usize;
        if start >= bytes.len() {
            return Err(StatusCode::Eof);
        }
        Ok(Data {
            id,
            data: bytes[start..bytes.len().min(start + len as usize)].to_vec(),
        })
    }

    async fn open(
        &mut self,
        id: u32,
        path: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        if !matches!(
            path.as_bytes(),
            b"/files/drop.txt" | b"/files/drop folder/nested.txt"
        ) || !(flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE)
            || self.1 && flags.bits() == OpenFlags::READ.bits())
        {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _: FileAttributes,
    ) -> Result<Status, StatusCode> {
        if path.as_bytes() != b"/files/drop folder" {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(ok(id))
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        if std::env::var_os("TABBY_SFTP_EXPLORER_DROP").is_some() {
            println!(
                "SFTP WRITE {} at {offset}: {} bytes",
                String::from_utf8_lossy(handle.as_bytes()),
                bytes.len()
            );
        }
        let mut received = self.0.lock().unwrap();
        let contents = received.entry(handle).or_default();
        if offset != contents.len() as u64 {
            return Err(StatusCode::Failure);
        }
        contents.extend(bytes);
        Ok(ok(id))
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok(id))
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "".into(),
        language_tag: "".into(),
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn windows_sftp_drop_reaches_loopback_server() -> anyhow::Result<()> {
    run_fixture(false, false)
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn windows_sftp_drag_downloads() -> anyhow::Result<()> {
    run_fixture(true, false)
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn windows_sftp_opens_inside_terminal_view() -> anyhow::Result<()> {
    run_fixture(true, true)
}

struct FixtureView(gpui_kit::AnyView);

impl gpui_kit::Render for FixtureView {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        self.0.clone()
    }
}

fn run_fixture(download: bool, embedded: bool) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let listener =
        runtime.block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await })?;
    let port = listener.local_addr()?.port();
    let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let pin = host.public_key().fingerprint(HashAlg::Sha256).to_string();
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let explorer = if download {
        std::env::var_os("TABBY_SFTP_EXPLORER_DOWNLOAD").is_some()
    } else {
        std::env::var_os("TABBY_SFTP_EXPLORER_DROP").is_some()
    };
    let directory = if explorer {
        // Explorer runs outside the command sandbox and needs a visible source folder.
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target");
        std::fs::create_dir_all(&target)?;
        tempfile::Builder::new()
            .prefix("sftp-explorer-")
            .tempdir_in(target.canonicalize()?)?
    } else {
        tempfile::tempdir()?
    };
    let key = directory.path().join("key");
    std::fs::write(&key, identity.to_openssh(Default::default())?.as_bytes())?;
    let source = directory.path().join("Explorer drop fixture");
    let folder = source.join(FOLDER);
    std::fs::create_dir_all(&folder)?;
    let path = source.join(FILE);
    std::fs::write(&path, FILE_BYTES)?;
    std::fs::write(folder.join(NESTED_FILE), NESTED_BYTES)?;
    if explorer {
        println!(
            "Explorer source: {}",
            source.display().to_string().trim_start_matches(r"\\?\")
        );
    }
    let destination = directory.path().join("Explorer download destination");
    if explorer && download {
        std::fs::create_dir(&destination)?;
        println!(
            "Explorer destination: {}",
            destination
                .display()
                .to_string()
                .trim_start_matches(r"\\?\")
        );
    }
    let destination_check = destination.clone();
    let received = Received::default();
    let server_received = received.clone();
    runtime.spawn(async move {
        let config = Arc::new(server::Config {
            keys: vec![host],
            ..Default::default()
        });
        while let Ok((socket, _)) = listener.accept().await {
            let handler = Server {
                identity: identity.public_key().clone(),
                channel: None,
                received: server_received.clone(),
                download,
            };
            let _ = server::run_stream(config.clone(), socket, handler).await;
        }
    });
    let connection = SshConnection::connect(SshOptions {
        tofu_directory: None,
        ec2_instance_connect: None,
        host: "127.0.0.1".into(),
        port,
        user: "fixture".into(),
        host_key_sha256: Some(pin),
        identity_file: Some(key),
        jump_hosts: vec![],
        outbound_proxy: None,
        proxy_command: None,
        known_hosts: None,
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
    })?;
    let report = received.clone();
    let outcome = std::rc::Rc::new(std::cell::Cell::new(false));
    let outcome_in_app = outcome.clone();
    gpui_kit::application()
        .with_assets(crate::appearance::Assets)
        .run(move |cx| {
            gpui_kit::component::init(cx);
            crate::sftp_menu::init(cx);
            crate::sftp_menu::register_sftp_menu_hook(cx, |entry| {
                if !entry.is_directory {
                    vec![crate::sftp_menu::SftpMenuAction::new(
                        "Fixture file action",
                        |_, _, _| {},
                    )]
                } else {
                    vec![]
                }
            });
            let entry = crate::sftp_menu::SftpMenuContext {
                directory: "/files".into(),
                path: "/files/drop.txt".into(),
                name: "drop.txt".into(),
                is_directory: false,
                is_symlink: false,
            };
            let actions = crate::sftp_menu::actions(cx, &entry);
            assert!(
                actions
                    .iter()
                    .any(|action| action.label.as_ref() == "Fixture file action")
            );
            crate::appearance::install(cx);
            let target = std::rc::Rc::new(std::cell::OnceCell::new());
            let installed = target.clone();
            let embedded_browser = std::rc::Rc::new(std::cell::OnceCell::new());
            let installed_browser = embedded_browser.clone();
            let browser_window = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: (explorer && download).then(|| {
                        gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                            gpui_kit::point(gpui_kit::px(70.), gpui_kit::px(30.)),
                            gpui_kit::size(gpui_kit::px(850.), gpui_kit::px(420.)),
                        ))
                    }),
                    titlebar: Some(gpui_kit::TitlebarOptions {
                        title: Some(
                            if download {
                                "Tabby SFTP Explorer Download Test"
                            } else {
                                "Tabby SFTP Explorer Drop Test"
                            }
                            .into(),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let drop_target =
                        crate::explorer_drop::install(window, cx).expect("Windows drop target");
                    assert!(installed.set(drop_target).is_ok());
                    if embedded {
                        let view = cx.new(|cx| {
                            crate::TerminalView::new(
                                crate::Profiles::default().default_profile().clone(),
                                false,
                                window,
                                cx,
                            )
                        });
                        let browser = view.update(cx, |view, cx| {
                            view.open_fixture_sftp(connection, window, cx)
                        });
                        assert!(installed_browser.set(browser).is_ok());
                        cx.new(|_| FixtureView(view.into()))
                    } else {
                        let browser = cx.new(|cx| SftpBrowser::new(connection, None, window, cx));
                        assert!(installed_browser.set(browser.clone()).is_ok());
                        cx.new(|_| FixtureView(browser.into()))
                    }
                },
            );
            let executor = cx.background_executor().clone();
            cx.spawn(async move |cx| {
                let (browser_window, _) = browser_window.await.expect("native SFTP window");
                let browser = embedded_browser.get().expect("SFTP browser").clone();
                let mut dispatched = false;
                let mut reported_directory = false;
                let mut stage_index = 0;
                let mut ready_announced = false;
                let deadline = Instant::now() + Duration::from_secs(if explorer { 600 } else { 8 });
                while Instant::now() < deadline {
                    executor.timer(Duration::from_millis(50)).await;
                    let done = browser_window
                        .update(cx, |_, window, cx| {
                            let directory = browser
                                .read(cx)
                                .directory
                                .as_ref()
                                .map(|dir| dir.path.clone());
                            if !reported_directory && directory.as_deref() == Some("/home/fixture")
                            {
                                browser.update(cx, |browser, cx| {
                                    browser.shell_directory_changed("/files".into(), cx)
                                });
                                reported_directory = true;
                            }
                            if embedded {
                                return browser
                                    .read(cx)
                                    .directory
                                    .as_ref()
                                    .is_some_and(|dir| dir.entries.len() == 2);
                            }
                            if download {
                                let state = browser.read(cx);
                                if !state.busy
                                    && directory.as_deref() == Some("/files")
                                    && stage_index < 2
                                {
                                    let (name, is_directory) = if stage_index == 0 {
                                        (FILE, false)
                                    } else {
                                        (FOLDER, true)
                                    };
                                    let entry = crate::sftp_menu::SftpMenuContext {
                                        name: name.into(),
                                        path: format!("/files/{name}"),
                                        directory: "/files".into(),
                                        is_directory,
                                        is_symlink: false,
                                    };
                                    browser.update(cx, |browser, cx| {
                                        browser.prepare_download(entry, cx)
                                    });
                                    stage_index += 1;
                                }
                                let ready = browser
                                    .read(cx)
                                    .prepared_downloads
                                    .as_ref()
                                    .filter(|ready| ready.files.len() == 2);
                                if explorer && ready.is_some() && !ready_announced {
                                    println!(
                                        "Prepared both downloads. Drag the handle to Explorer now."
                                    );
                                    ready_announced = true;
                                }
                                return ready.is_some_and(|ready| {
                                    let root = if explorer {
                                        &destination_check
                                    } else {
                                        ready.directory.path()
                                    };
                                    let shell_paths = crate::explorer_drop::fixture_drag_paths(
                                        ready.directory.path(),
                                        &ready.files,
                                    );
                                    shell_paths.is_ok_and(|paths| {
                                        paths.len() == ready.files.len()
                                            && ready.files.iter().all(|expected| {
                                                let Ok(expected) = expected.canonicalize() else {
                                                    return false;
                                                };
                                                paths.iter().any(|path| {
                                                    path.canonicalize()
                                                        .is_ok_and(|path| path == expected)
                                                })
                                            })
                                    }) && std::fs::read(root.join(FILE))
                                        .is_ok_and(|bytes| bytes == FILE_BYTES)
                                        && std::fs::read(root.join(FOLDER).join(NESTED_FILE))
                                            .is_ok_and(|bytes| bytes == NESTED_BYTES)
                                        && (!explorer
                                            || browser
                                                .read(cx)
                                                .transfer_result
                                                .as_deref()
                                                .is_some_and(|status| {
                                                    matches!(
                                                        status,
                                                        "Copied prepared downloads to Explorer"
                                                            | "Ready to paste in Explorer"
                                                    )
                                                }))
                                });
                            }
                            if !explorer
                                && !dispatched
                                && directory.as_deref() == Some("/files")
                                && !browser.read(cx).busy
                            {
                                if let Err(error) = crate::explorer_drop::dispatch_fixture_drop(
                                    target.get().expect("Installed drop target"),
                                    window,
                                    &source,
                                    &[&path, &folder],
                                ) {
                                    eprintln!("Native fixture drag failed: {error:#}");
                                }
                                dispatched = true;
                            }
                            let files = received.lock().unwrap();
                            files
                                .get(&SftpHandle::from("/files/drop.txt"))
                                .is_some_and(|bytes| bytes == FILE_BYTES)
                                && files
                                    .get(&SftpHandle::from("/files/drop folder/nested.txt"))
                                    .is_some_and(|bytes| bytes == NESTED_BYTES)
                                && browser
                                    .read(cx)
                                    .transfer_result
                                    .as_deref()
                                    .is_some_and(|result| result.starts_with("Transferred"))
                        })
                        .unwrap_or(false);
                    if done {
                        outcome_in_app.set(true);
                        // Allow the completion frame and its accessibility notifications to settle.
                        executor.timer(Duration::from_millis(500)).await;
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    if embedded {
        anyhow::ensure!(outcome.get(), "Embedded SFTP did not load both entries");
        println!("Native terminal rendered its SFTP panel with both entries");
        return Ok(());
    }
    if download {
        if explorer && !outcome.get() {
            for path in [
                destination.join(FILE),
                destination.join(FOLDER).join(NESTED_FILE),
            ] {
                println!(
                    "{}: {:?}",
                    path.display(),
                    std::fs::metadata(&path).map(|attr| attr.len())
                );
            }
        }
        anyhow::ensure!(outcome.get(), "Did not verify both native SFTP downloads");
        println!(
            "Verified {FILE} ({} bytes) and {FOLDER}/{NESTED_FILE} ({} bytes)",
            FILE_BYTES.len(),
            NESTED_BYTES.len()
        );
        return Ok(());
    }
    let files = report.lock().unwrap();
    for (path, expected) in [
        ("/files/drop.txt", FILE_BYTES),
        ("/files/drop folder/nested.txt", NESTED_BYTES),
    ] {
        let received = files.get(&SftpHandle::from(path));
        println!(
            "{path}: {}",
            match received {
                Some(bytes) if bytes == expected => format!("verified {} bytes", bytes.len()),
                Some(bytes) => format!(
                    "received {} bytes, expected {} matching bytes",
                    bytes.len(),
                    expected.len()
                ),
                None => "no upload received".into(),
            }
        );
    }
    anyhow::ensure!(
        outcome.get(),
        "SFTP drop did not upload both fixture payloads"
    );
    Ok(())
}
