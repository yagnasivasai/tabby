use crate::sftp_menu::{self, SftpMenuContext};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
};
use gpui_kit::{prelude::*, *};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tabby_terminal_core::ssh::{SftpDirectory, SshConnection, TransferProgress};

fn icon_button(id: impl Into<ElementId>, asset: &'static str, label: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .flex_none()
        .icon(Icon::default().path(asset))
        .tooltip(label)
        .accessibility_label(label)
}

fn display_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1000. || unit == "TB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1000.;
    }
    unreachable!()
}

#[cfg(windows)]
#[derive(Clone)]
struct PreparedDownloads {
    directory: std::sync::Arc<tempfile::TempDir>,
    files: Vec<PathBuf>,
    sources: std::collections::HashMap<String, PathBuf>,
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct DragSource {
    window: AnyWindowHandle,
    hwnd: isize,
}

#[cfg(windows)]
struct PendingDownload {
    local: PathBuf,
    remote: String,
    drag: Option<DragSource>,
}

#[cfg(windows)]
struct DownloadDragPreview;

#[cfg(windows)]
impl Render for DownloadDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub struct SftpBrowser {
    connection: SshConnection,
    input: Entity<InputState>,
    filter: Entity<InputState>,
    edit_path: bool,
    _filter_events: Subscription,
    new_folder: Option<Entity<InputState>>,
    rename: Option<(String, Entity<InputState>)>,
    directory: Option<SftpDirectory>,
    scroll: UniformListScrollHandle,
    busy: bool,
    #[cfg(windows)]
    prepared_downloads: Option<PreparedDownloads>,
    #[cfg(windows)]
    pending_download: Option<PendingDownload>,
    #[cfg(windows)]
    dragging_downloads: bool,
    follow_shell: bool,
    shell_directory: Option<String>,
    pending_directory: Option<String>,
    status: Option<SharedString>,
    transfer_result: Option<SharedString>,
    task: Option<Task<()>>,
    _input_events: Subscription,
}

impl SftpBrowser {
    pub(crate) fn following_shell(&self) -> bool {
        self.follow_shell
    }

    pub fn new(
        connection: SshConnection,
        shell_directory: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        let events = cx.subscribe(&input, |browser: &mut Self, state, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                browser.edit_path = false;
                browser.load(state.read(cx).value().to_string(), cx);
            }
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files"));
        let filter_events = cx.subscribe(&filter, |browser: &mut Self, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                browser.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
        });
        let mut browser = Self {
            connection,
            input,
            filter,
            edit_path: false,
            _filter_events: filter_events,
            new_folder: None,
            rename: None,
            directory: None,
            scroll: UniformListScrollHandle::new(),
            busy: false,
            #[cfg(windows)]
            prepared_downloads: None,
            #[cfg(windows)]
            pending_download: None,
            #[cfg(windows)]
            dragging_downloads: false,
            follow_shell: true,
            shell_directory: shell_directory.clone(),
            pending_directory: None,
            status: None,
            transfer_result: None,
            task: None,
            _input_events: events,
        };
        browser.load(shell_directory.unwrap_or_else(|| ".".into()), cx);
        browser
    }

    pub fn shell_directory_changed(&mut self, path: String, cx: &mut Context<Self>) {
        if self.shell_directory.as_ref() == Some(&path) {
            return;
        }
        self.shell_directory = Some(path.clone());
        if self.follow_shell {
            self.pending_directory = Some(path);
            self.apply_pending_directory(cx);
        }
        cx.notify();
    }

    fn apply_pending_directory(&mut self, cx: &mut Context<Self>) -> bool {
        if self.busy {
            return false;
        }
        if let Some(path) = self.pending_directory.take()
            && self
                .directory
                .as_ref()
                .is_none_or(|directory| directory.path != path)
        {
            self.load(path, cx);
            return true;
        }
        false
    }

    fn load(&mut self, path: String, cx: &mut Context<Self>) {
        if self.busy || path.is_empty() {
            return;
        }
        self.new_folder = None;
        self.rename = None;
        self.busy = true;
        self.status = Some("Loading directoryâ€¦".into());
        cx.notify();
        let connection = self.connection.clone();
        let job = cx
            .background_executor()
            .spawn(async move { connection.list_directory(path) });
        self.task = Some(cx.spawn(async move |browser, cx| {
            let result = job.await;
            let _ = browser.update(cx, |browser, cx| {
                browser.busy = false;
                match result {
                    Ok(directory) => {
                        browser.directory = Some(directory);
                        browser.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        browser.status = None;
                    }
                    Err(error) => browser.status = Some(format!("{error:#}").into()),
                }
                browser.apply_pending_directory(cx);
                cx.notify();
            });
        }));
    }

    fn transfer<T: Send + 'static>(
        &mut self,
        choice: impl Future<Output = gpui_kit::Result<Option<T>>> + 'static,
        operation: impl FnOnce(SshConnection, T, &TransferProgress) -> gpui_kit::Result<u64>
        + Send
        + 'static,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = None;
        self.transfer_result = None;
        cx.notify();
        let connection = self.connection.clone();
        let executor = cx.background_executor().clone();
        self.task = Some(cx.spawn(async move |browser, cx| {
            let result = match choice.await {
                Ok(Some(path)) => {
                    let progress = TransferProgress::default();
                    let updates = progress.clone();
                    let started = Instant::now();
                    let timer = executor.clone();
                    let refresh_view = browser.update(cx, |_, cx| cx.spawn(async move |view, cx| {
                        loop {
                            let state = updates.snapshot();
                            let speed = (state.transferred as f64 / started.elapsed().as_secs_f64().max(0.001)) as u64;
                            let message = if state.file.is_empty() {
                                "Preparing transfer…".into()
                            } else {
                                let progress = match state.file_size {
                                    Some(size) => format!("{} / {size} bytes", state.file_bytes),
                                    None => format!("{} bytes", state.file_bytes),
                                };
                                format!("{}\n{progress} · {speed} B/s · {} files completed · {} bytes total",
                                    state.file, state.files_completed, state.transferred)
                            };
                            if view.update(cx, |browser, cx| {
                                browser.transfer_result = Some(message.into());
                                cx.notify();
                            }).is_err() { break; }
                            timer.timer(Duration::from_millis(100)).await;
                        }
                    }));
                    let Ok(refresh_view) = refresh_view else { return };
                    let result = executor
                        .spawn(async move { operation(connection, path, &progress)
                            .map(|bytes| (bytes, progress.snapshot().files_completed)) })
                        .await
                        .map(Some);
                    drop(refresh_view);
                    result
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            let _ = browser.update(cx, |browser, cx| {
                browser.busy = false;
                let transferred = matches!(result, Ok(Some(_)));
                browser.transfer_result = match result {
                    Ok(Some((bytes, files))) => Some(format!("Transferred {files} files ({bytes} bytes)").into()),
                    Ok(None) => None,
                    Err(error) => Some(format!("{error:#}").into()),
                };
                #[cfg(windows)]
                if let Some(pending) = browser.pending_download.take()
                    && transferred
                    && let Some(prepared) = &mut browser.prepared_downloads
                {
                    prepared.files.push(pending.local.clone());
                    prepared.sources.insert(pending.remote, pending.local.clone());
                    if let Some(drag) = pending.drag {
                        let directory = prepared.directory.clone();
                        browser.begin_native_drag(drag, directory, vec![pending.local], cx);
                    }
                }
                if !browser.apply_pending_directory(cx)
                    && refresh
                    && transferred
                    && let Some(directory) = &browser.directory
                {
                    browser.load(directory.path.clone(), cx);
                }
                cx.notify();
            });
        }));
    }

    #[cfg(windows)]
    fn prepare_download(&mut self, entry: SftpMenuContext, cx: &mut Context<Self>) {
        self.prepare_download_for(entry, None, cx);
    }

    #[cfg(windows)]
    fn prepare_download_for(
        &mut self,
        entry: SftpMenuContext,
        drag: Option<DragSource>,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.dragging_downloads {
            return;
        }
        let preparation = (|| -> gpui_kit::Result<_> {
            let name = tabby_terminal_core::ssh::sftp_local_name(&entry.name)?;
            if self.prepared_downloads.is_none() {
                self.prepared_downloads = Some(PreparedDownloads {
                    directory: std::sync::Arc::new(tempfile::tempdir()?),
                    files: Vec::new(),
                    sources: Default::default(),
                });
            }
            let prepared = self
                .prepared_downloads
                .as_ref()
                .expect("prepared directory");
            let destination = prepared.directory.path().join(name);
            anyhow::ensure!(
                !destination.exists(),
                "An item named {name} is already prepared"
            );
            Ok((prepared.directory.clone(), destination))
        })();
        let (directory, destination) = match preparation {
            Ok(value) => value,
            Err(error) => {
                self.transfer_result = Some(format!("{error:#}").into());
                cx.notify();
                return;
            }
        };
        self.pending_download = Some(PendingDownload {
            local: destination.clone(),
            remote: entry.path.clone(),
            drag,
        });
        self.transfer(
            async { Ok(Some(())) },
            move |connection, (), progress| {
                let work = tempfile::tempdir_in(directory.path())?;
                let local = work.path().join(&entry.name);
                let bytes = if entry.is_directory {
                    connection.download_directory_with_progress(
                        entry.directory,
                        entry.name,
                        work.path().into(),
                        progress,
                    )?
                } else {
                    connection.download_with_progress(entry.path, local.clone(), progress)?
                };
                std::fs::rename(local, destination)?;
                Ok(bytes)
            },
            false,
            cx,
        );
    }

    #[cfg(windows)]
    fn drag_source(window: &Window) -> Option<DragSource> {
        Some(DragSource {
            window: window.window_handle(),
            hwnd: crate::ec2_key_picker::owner(window)?,
        })
    }

    #[cfg(windows)]
    fn begin_native_drag(
        &mut self,
        source: DragSource,
        directory: std::sync::Arc<tempfile::TempDir>,
        files: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.dragging_downloads = true;
        cx.notify();
        cx.spawn(async move |browser, cx| {
            let held =
                cx.update(|cx| cx.has_active_drag()) && crate::explorer_drop::left_button_held();
            #[cfg(test)]
            if std::env::var_os("TABBY_SFTP_EXPLORER_DOWNLOAD").is_some() {
                println!(
                    "Windows Shell drag: {} staged items, button held: {held}",
                    files.len()
                );
            }
            let result = held.then(|| {
                crate::explorer_drop::drag_downloads(source.hwnd, directory.path(), &files)
            });
            let _ = source.window.update(cx, |_, window, cx| {
                // The native modal loop consumes the release and GPUI never sees it.
                if held {
                    window.dispatch_event(
                        PlatformInput::MouseUp(MouseUpEvent {
                            button: MouseButton::Left,
                            position: point(px(-1.), px(-1.)),
                            modifiers: Modifiers::default(),
                            click_count: 1,
                        }),
                        cx,
                    );
                }
                let _ = browser.update(cx, |browser, cx| {
                    browser.dragging_downloads = false;
                    browser.transfer_result = Some(match result {
                        Some(Ok(true)) => "Copied prepared downloads to Explorer".into(),
                        None | Some(Ok(false)) => "Download ready. Drag it into Explorer.".into(),
                        Some(Err(error)) => format!("Could not drag downloads: {error:#}").into(),
                    });
                    cx.notify();
                });
            });
        })
        .detach();
    }

    #[cfg(windows)]
    fn drag_entry(&mut self, entry: SftpMenuContext, window: &Window, cx: &mut Context<Self>) {
        if self.busy || self.dragging_downloads {
            return;
        }
        let Some(drag) = Self::drag_source(window) else {
            return;
        };
        if let Some(prepared) = &self.prepared_downloads
            && let Some(path) = prepared.sources.get(&entry.path)
        {
            self.begin_native_drag(drag, prepared.directory.clone(), vec![path.clone()], cx);
        } else {
            self.prepare_download_for(entry, Some(drag), cx);
        }
    }

    fn download(&mut self, remote: String, name: &str, cx: &mut Context<Self>) {
        let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let safe_name = (!name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains(['/', '\\', ':'])
            && !name.chars().any(char::is_control))
        .then_some(name);
        let choice = cx.prompt_for_new_path(&directory, safe_name);
        self.transfer(
            async move { choice.await? },
            move |connection, path, progress| {
                connection.download_with_progress(remote, path, progress)
            },
            false,
            cx,
        );
    }

    fn begin_rename(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.new_folder = None;
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name.clone()));
        let focus = input.focus_handle(cx);
        self.rename = Some((name, input));
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn download_folder(&mut self, parent: String, name: String, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose where to save the folder".into()),
        });
        self.transfer(
            async move { Ok(choice.await??.and_then(|paths| paths.into_iter().next())) },
            move |connection, path, progress| {
                connection.download_directory_with_progress(parent, name, path, progress)
            },
            false,
            cx,
        );
    }

    fn update_directory(
        &mut self,
        status: &'static str,
        operation: impl FnOnce(SshConnection, String) -> gpui_kit::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = &self.directory else {
            return;
        };
        if self.busy {
            return;
        }
        let parent = directory.path.clone();
        let target = parent.clone();
        self.busy = true;
        self.status = Some(status.into());
        cx.notify();
        let connection = self.connection.clone();
        let job = cx
            .background_executor()
            .spawn(async move { operation(connection, target) });
        self.task = Some(cx.spawn(async move |browser, cx| {
            let result = job.await;
            let _ = browser.update(cx, |browser, cx| {
                browser.busy = false;
                match result {
                    Ok(()) if browser.apply_pending_directory(cx) => {}
                    Ok(()) => browser.load(parent, cx),
                    Err(error) => {
                        browser.status = Some(format!("{error:#}").into());
                        browser.apply_pending_directory(cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn delete(
        &mut self,
        name: String,
        recursive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let Some(directory) = &self.directory else {
            return;
        };
        let expected_parent = directory.path.clone();
        let message = if recursive {
            format!("Delete '{name}' and all its contents from the SSH server?")
        } else {
            format!("Delete '{name}' from the SSH server?")
        };
        let detail = if recursive {
            "This permanently deletes all files and subfolders. Symbolic links are removed without following their targets."
        } else {
            "This permanently deletes the selected entry."
        };
        let action = if recursive {
            "Delete folder and contents"
        } else {
            "Delete"
        };
        let choice = window.prompt(
            PromptLevel::Warning,
            &message,
            Some(detail),
            &["Cancel", action],
            cx,
        );
        cx.spawn(async move |browser, cx| {
            if matches!(choice.await, Ok(1)) {
                let _ = browser.update(cx, |browser, cx| {
                    if browser
                        .directory
                        .as_ref()
                        .is_some_and(|directory| directory.path == expected_parent)
                    {
                        browser.update_directory(
                            "Deleting remote entry…",
                            move |connection, parent| {
                                if recursive {
                                    connection.delete_directory_tree(parent, name).map(|_| ())
                                } else {
                                    connection.delete_entry(parent, name)
                                }
                            },
                            cx,
                        );
                    }
                });
            }
        })
        .detach();
    }

    fn create_folder(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.new_folder else {
            return;
        };
        let name = input.read(cx).value().to_string();
        self.update_directory(
            "Creating folder…",
            move |connection, parent| connection.create_directory(parent, name),
            cx,
        );
    }

    fn upload_selection(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        #[cfg(test)]
        if std::env::var_os("TABBY_SFTP_EXPLORER_DROP").is_some() {
            println!(
                "SFTP panel received {} local items (busy: {})",
                paths.len(),
                self.busy
            );
        }
        let Some(remote) = self
            .directory
            .as_ref()
            .filter(|_| !self.busy)
            .map(|directory| directory.path.clone())
        else {
            self.transfer_result = Some(
                "Wait for the remote folder or current operation to finish, then try again.".into(),
            );
            cx.notify();
            return;
        };
        if paths.is_empty() {
            self.transfer_result = Some("No local files or folders were supplied.".into());
            cx.notify();
            return;
        }
        self.transfer(
            async move { Ok(Some(paths)) },
            move |connection, paths, progress| upload_paths(connection, paths, remote, progress),
            true,
            cx,
        );
    }

    fn upload(&mut self, remote: String, folders: bool, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some(
                if folders {
                    "Choose folders to upload"
                } else {
                    "Choose files to upload"
                }
                .into(),
            ),
        });
        self.transfer(
            async move { Ok(choice.await??.filter(|paths| !paths.is_empty())) },
            move |connection, sources, progress| {
                upload_paths(connection, sources, remote, progress)
            },
            true,
            cx,
        );
    }
}

fn upload_paths(
    connection: SshConnection,
    paths: Vec<PathBuf>,
    remote: String,
    progress: &TransferProgress,
) -> gpui_kit::Result<u64> {
    paths.into_iter().try_fold(0, |bytes, source| {
        let metadata = std::fs::symlink_metadata(&source)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            anyhow::ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "Cannot upload a Windows reparse point"
            );
        }
        let copied = if metadata.is_dir() {
            connection.upload_directory_with_progress(source, remote.clone(), progress)
        } else {
            anyhow::ensure!(
                metadata.is_file(),
                "Select a regular file or folder to upload"
            );
            connection.upload_with_progress(source, remote.clone(), progress)
        }?;
        Ok(bytes + copied)
    })
}

impl SftpBrowser {
    #[inline(never)]
    fn entry_row(
        &self,
        index: usize,
        entry: &tabby_terminal_core::ssh::SftpEntry,
        directory: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = entry.path.clone();
        let name = entry.name.clone();
        let is_directory = entry.directory;
        let recursive = is_directory && !entry.symlink;
        let size = (entry.file && !entry.symlink).then(|| display_size(entry.bytes));
        let mut details = name.clone();
        if entry.symlink {
            details.push_str(" (symbolic link)");
        }
        if let Some(mode) = entry.permissions {
            details.push_str(&format!(" · {:04o}", mode & 0o7777));
        }
        if let Some(time) = entry
            .modified
            .and_then(|stamp| time::OffsetDateTime::from_unix_timestamp(stamp.into()).ok())
        {
            details.push_str(&format!(" · {}", time.date()));
        }
        let available = path.is_some() && !self.busy;
        let open_name = name.clone();
        let rename_name = name.clone();
        let folder_name = name.clone();
        let parent = directory.to_owned();
        let menu_context = path.as_ref().map(|path| SftpMenuContext {
            directory: parent.clone(),
            path: path.clone(),
            name: name.clone(),
            is_directory,
            is_symlink: entry.symlink,
        });
        let browser = cx.entity().downgrade();
        let regular = entry.file && !entry.symlink;
        let mut entry_name = Button::new(("sftp-entry", index))
            .ghost()
            .xsmall()
            .w_full()
            .min_w_0()
            .justify_start()
            .icon(Icon::default().path(if is_directory {
                "icons/folder.svg"
            } else {
                "icons/file.svg"
            }))
            .label(name.clone())
            .tooltip(details)
            .disabled(!available || !(entry.directory || entry.file))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(path) = path.clone() {
                    if is_directory {
                        this.load(path, cx);
                    } else {
                        this.download(path, &open_name, cx);
                    }
                }
            }));
        #[cfg(windows)]
        if available
            && (regular || recursive)
            && !self.dragging_downloads
            && let Some(entry) = menu_context.as_ref()
        {
            let browser = browser.clone();
            entry_name = entry_name.cursor_grab();
            entry_name
                .interactivity()
                .on_drag(entry.clone(), move |entry, _, window, cx| {
                    let _ = browser.update(cx, |browser, cx| {
                        browser.drag_entry(entry.clone(), window, cx)
                    });
                    cx.new(|_| DownloadDragPreview)
                });
        }
        div()
            .id(("sftp-row", index))
            .group("sftp-entry")
            .relative()
            .h(px(30.))
            .px_1()
            .rounded_sm()
            .flex()
            .items_center()
            .gap_1()
            .hover(|style| style.bg(rgb(0x242730)))
            .child(div().min_w_0().flex_1().child(entry_name))
            .children(size.map(|size| {
                div()
                    .flex_none()
                    .pr_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(size)
            }))
            .child(
                div()
                    .absolute()
                    .right_1()
                    .top_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .bg(rgb(0x242730))
                    .opacity(0.)
                    .group_hover("sftp-entry", |style| style.opacity(1.))
                    .when(regular || recursive, |row| {
                        let remote = menu_context.as_ref().map(|entry| entry.path.clone());
                        row.child(
                            icon_button(("sftp-download", index), "icons/download.svg", "Download")
                                .disabled(!available)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if recursive {
                                        this.download_folder(
                                            parent.clone(),
                                            folder_name.clone(),
                                            cx,
                                        );
                                    } else if let Some(path) = &remote {
                                        this.download(path.clone(), &folder_name, cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        icon_button(("sftp-rename", index), "icons/pencil.svg", "Rename")
                            .disabled(!available)
                            .on_click(cx.listener(move |browser, _, window, cx| {
                                browser.begin_rename(rename_name.clone(), window, cx);
                            })),
                    )
                    .child(
                        icon_button(("sftp-delete", index), "icons/trash.svg", "Delete")
                            .disabled(!available)
                            .on_click(cx.listener(move |browser, _, window, cx| {
                                browser.delete(name.clone(), recursive, window, cx)
                            })),
                    ),
            )
            .context_menu(move |mut menu, _, cx| {
                let Some(entry) = &menu_context else {
                    return menu;
                };
                for (label, enabled) in [
                    ("Download", regular || recursive),
                    ("Rename", true),
                    ("Delete", true),
                ] {
                    let browser = browser.clone();
                    let entry = entry.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .disabled(!available || !enabled)
                            .on_click(move |_, window, cx| {
                                let _ = browser.update(cx, |browser, cx| {
                                    if browser.busy
                                        || browser
                                            .directory
                                            .as_ref()
                                            .is_none_or(|dir| dir.path != entry.directory)
                                    {
                                        return;
                                    }
                                    match label {
                                        "Download" if recursive => browser.download_folder(
                                            entry.directory.clone(),
                                            entry.name.clone(),
                                            cx,
                                        ),
                                        "Download" => {
                                            browser.download(entry.path.clone(), &entry.name, cx)
                                        }
                                        "Rename" => {
                                            browser.begin_rename(entry.name.clone(), window, cx)
                                        }
                                        _ => browser.delete(
                                            entry.name.clone(),
                                            recursive,
                                            window,
                                            cx,
                                        ),
                                    }
                                });
                            }),
                    );
                }
                #[cfg(windows)]
                if regular || recursive {
                    let browser = browser.clone();
                    let entry = entry.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Prepare for Explorer drag")
                            .disabled(!available)
                            .on_click(move |_, _, cx| {
                                let _ = browser.update(cx, |browser, cx| {
                                    browser.prepare_download(entry.clone(), cx)
                                });
                            }),
                    );
                }
                let actions = sftp_menu::actions(cx, entry);
                if !actions.is_empty() {
                    menu = menu.separator();
                }
                for action in actions {
                    let entry = entry.clone();
                    menu = menu.item(
                        PopupMenuItem::new(action.label.clone())
                            .on_click(move |_, window, cx| action.run(&entry, window, cx)),
                    );
                }
                menu
            })
            .into_any_element()
    }
}

impl Render for SftpBrowser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let accepting_uploads = !self.busy && self.directory.is_some();
        let mut panel = div()
            .id("sftp-browser")
            .flex()
            .flex_col()
            .size_full()
            .gap_1()
            .p_2()
            .bg(rgb(0x181a1f))
            .drag_over::<ExternalPaths>(move |style, _, _, cx| {
                if accepting_uploads {
                    style.bg(cx.theme().muted)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.upload_selection(paths.paths().to_vec(), cx);
            }));
        #[cfg(windows)]
        if let Some(prepared) = &self.prepared_downloads
            && !prepared.files.is_empty()
        {
            let browser = cx.entity().downgrade();
            let drag = div()
                .id("sftp-drag-downloads")
                .p_2()
                .rounded_md()
                .bg(cx.theme().muted)
                .cursor_grab()
                .child(format!(
                    "Drag {} prepared items to Explorer",
                    prepared.files.len()
                ));
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(if self.busy || self.dragging_downloads {
                        drag
                    } else {
                        drag.on_drag(prepared.clone(), move |prepared, _, window, cx| {
                            if let Some(source) = Self::drag_source(window) {
                                let _ = browser.update(cx, |browser, cx| {
                                    browser.begin_native_drag(
                                        source,
                                        prepared.directory.clone(),
                                        prepared.files.clone(),
                                        cx,
                                    );
                                });
                            }
                            cx.new(|_| DownloadDragPreview)
                        })
                    })
                    .child(
                        Button::new("sftp-copy-prepared-downloads")
                            .label("Copy")
                            .disabled(self.busy || self.dragging_downloads)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(prepared) = &this.prepared_downloads else {
                                    return;
                                };
                                this.transfer_result = Some(
                                    match crate::explorer_drop::copy_downloads(
                                        prepared.directory.path(),
                                        &prepared.files,
                                    ) {
                                        Ok(()) => "Ready to paste in Explorer".into(),
                                        Err(error) => format!("{error:#}").into(),
                                    },
                                );
                                #[cfg(test)]
                                if std::env::var_os("TABBY_SFTP_EXPLORER_DOWNLOAD").is_some() {
                                    println!("Clipboard handoff: {:?}", this.transfer_result);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sftp-clear-prepared-downloads")
                            .label("Clear")
                            .disabled(self.busy || self.dragging_downloads)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.prepared_downloads = None;
                                this.transfer_result = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        let directory = self.directory.as_ref();
        let can_go_up = directory.is_some_and(|directory| directory.path != "/");
        panel = panel.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    icon_button("sftp-up", "icons/arrow-up.svg", "Up")
                        .disabled(self.busy || !can_go_up)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(directory) = &this.directory {
                                this.load(
                                    format!("{}/..", directory.path.trim_end_matches('/')),
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    icon_button("sftp-refresh", "icons/refresh-cw.svg", "Refresh")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let path = this
                                .directory
                                .as_ref()
                                .map_or_else(|| ".".into(), |directory| directory.path.clone());
                            this.load(path, cx);
                        })),
                )
                .child(
                    icon_button("sftp-upload", "icons/file-up.svg", "Upload files")
                        .disabled(self.busy || directory.is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(directory) = &this.directory {
                                this.upload(directory.path.clone(), false, cx);
                            }
                        })),
                )
                .child(
                    icon_button(
                        "sftp-upload-folders",
                        "icons/folder-up.svg",
                        "Upload folders",
                    )
                    .disabled(self.busy || directory.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(directory) = &this.directory {
                            this.upload(directory.path.clone(), true, cx);
                        }
                    })),
                )
                .child(
                    icon_button("sftp-new-folder", "icons/folder-plus.svg", "New folder")
                        .disabled(self.busy || directory.is_none() || self.new_folder.is_some())
                        .on_click(cx.listener(|browser, _, window, cx| {
                            let input =
                                cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
                            let focus = input.focus_handle(cx);
                            browser.new_folder = Some(input);
                            window.on_next_frame(move |window, cx| focus.focus(window, cx));
                            cx.notify();
                        })),
                )
                .when(cfg!(windows), |toolbar| {
                    #[cfg(windows)]
                    let toolbar = toolbar.child(
                        icon_button(
                            "sftp-paste-files",
                            "icons/clipboard.svg",
                            "Upload copied files",
                        )
                        .disabled(!accepting_uploads)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.upload_selection(crate::explorer_drop::clipboard_paths(), cx);
                        })),
                    );
                    toolbar
                })
                .child(
                    div()
                        .min_w(px(92.))
                        .flex_1()
                        .child(Input::new(&self.filter).small()),
                ),
        );
        let follow = Button::new("sftp-follow-shell")
            .ghost()
            .xsmall()
            .rounded(px(99.))
            .flex_none()
            .selected(self.follow_shell)
            .label("Follow CWD")
            .tooltip("Follow shell working directory")
            .on_click(cx.listener(|this, _, _, cx| {
                this.follow_shell = !this.follow_shell;
                this.pending_directory = if this.follow_shell {
                    this.shell_directory.clone()
                } else {
                    None
                };
                this.apply_pending_directory(cx);
                cx.notify();
            }));
        if let Some(input) = &self.new_folder {
            panel = panel.child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(input)))
                    .child(
                        Button::new("sftp-create-folder")
                            .label("Create")
                            .disabled(self.busy)
                            .on_click(cx.listener(|browser, _, _, cx| browser.create_folder(cx))),
                    )
                    .child(
                        Button::new("sftp-cancel-folder")
                            .label("Cancel")
                            .disabled(self.busy)
                            .on_click(cx.listener(|browser, _, _, cx| {
                                browser.new_folder = None;
                                browser.status = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some((_, input)) = &self.rename {
            panel = panel.child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(input)))
                    .child(
                        Button::new("sftp-rename-apply")
                            .label("Rename")
                            .disabled(self.busy)
                            .on_click(cx.listener(|browser, _, _, cx| {
                                if let Some((old, input)) = &browser.rename {
                                    let old = old.clone();
                                    let new = input.read(cx).value().to_string();
                                    browser.update_directory(
                                        "Renaming remote entry…",
                                        move |connection, parent| {
                                            connection.rename_entry(parent, old, new)
                                        },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("sftp-rename-cancel")
                            .label("Cancel")
                            .disabled(self.busy)
                            .on_click(cx.listener(|browser, _, _, cx| {
                                browser.rename = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(transfer) = &self.transfer_result {
            panel = panel.child(div().text_sm().child(transfer.clone()));
        }
        if let Some(status) = &self.status {
            panel = panel.child(div().child(status.clone()));
        }
        if let Some(directory) = directory {
            let mut breadcrumbs = div()
                .id("sftp-breadcrumbs")
                .flex()
                .overflow_x_scroll()
                .gap_1()
                .child(
                    Button::new("sftp-root")
                        .ghost()
                        .xsmall()
                        .label("/")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.load("/".into(), cx))),
                );
            let mut path = String::new();
            for (index, part) in directory
                .path
                .split('/')
                .filter(|part| !part.is_empty())
                .enumerate()
            {
                path.push('/');
                path.push_str(part);
                let target = path.clone();
                breadcrumbs = breadcrumbs.child(
                    Button::new(("sftp-ancestor", index))
                        .ghost()
                        .xsmall()
                        .label(part.to_owned())
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.load(target.clone(), cx))),
                );
            }
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().min_w_0().flex_1().child(breadcrumbs))
                    .child(
                        icon_button("sftp-edit-path", "icons/pencil.svg", "Edit path").on_click(
                            cx.listener(|browser, _, window, cx| {
                                browser.edit_path = !browser.edit_path;
                                if browser.edit_path {
                                    let focus = browser.input.focus_handle(cx);
                                    window.on_next_frame(move |window, cx| focus.focus(window, cx));
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .child(follow),
            );
            if self.edit_path {
                panel = panel.child(Input::new(&self.input).small());
            }
            let query = self.filter.read(cx).value().trim().to_lowercase();
            let matching: Vec<_> = directory
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    (query.is_empty() || entry.name.to_lowercase().contains(&query))
                        .then_some(index)
                })
                .collect();
            if matching.is_empty() {
                panel = panel.child(
                    div()
                        .px_2()
                        .py_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if query.is_empty() {
                            "Folder is empty"
                        } else {
                            "No matching files"
                        }),
                );
            } else {
                let browser = cx.entity();
                let list = uniform_list("sftp-list", matching.len(), move |range, _, cx| {
                    browser.update(cx, |browser, cx| {
                        let Some(directory) = browser.directory.as_ref() else {
                            return Vec::new();
                        };
                        matching[range]
                            .iter()
                            .filter_map(|&index| {
                                let entry = directory.entries.get(index)?;
                                Some(browser.entry_row(index, entry, &directory.path, cx))
                            })
                            .collect()
                    })
                })
                .track_scroll(&self.scroll)
                .size_full();
                panel = panel.child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(list)
                        .child(gpui_kit::base::Scrollbar::vertical(&self.scroll)),
                );
            }
        }
        panel
    }
}

#[cfg(all(test, windows))]
#[path = "sftp_gui_test.rs"]
mod gui_test;
