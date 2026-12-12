use crate::profiles::{Profile, Transport};
use crate::sftp_browser::SftpBrowser;
use crate::terminal_element::{CELL_WIDTH, Frame, ROW_HEIGHT, TerminalElement, grid_size};
use crate::{ClosePane, CopySelection, DismissSearch, Find, Paste};
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    dock::{BasePanel, Panel, PanelEvent, PanelInfo, PanelState},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};
use tabby_terminal_core::ssh::{AuthChallenge, SshConnection};
use tabby_terminal_core::{CellFlags, Session, TermMode};

#[derive(Clone)]
struct SftpResize {
    width: Pixels,
    start_x: Pixels,
}

impl Render for SftpResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

struct SshPrompt {
    challenge: AuthChallenge,
    fields: Vec<Entity<InputState>>,
    remember: bool,
}

pub struct TerminalView {
    profile: Profile,
    smoke: bool,
    focus: FocusHandle,
    frame: Rc<RefCell<Frame>>,
    initial_size: async_channel::Sender<tabby_terminal_core::Size>,
    session: Option<Arc<Session>>,
    ssh: Option<SshConnection>,
    sftp: Option<Entity<SftpBrowser>>,
    sftp_visible: bool,
    sftp_width: Pixels,
    selection: Option<(usize, usize)>,
    selecting: bool,
    search: Entity<InputState>,
    search_open: bool,
    status: Option<SharedString>,
    disconnected: bool,
    ssh_prompt: Option<SshPrompt>,
    _session_task: Task<()>,
    _prompt_task: Task<()>,
    _search_subscription: Subscription,
    search_task: Option<Task<()>>,
    scrollbar_visible: bool,
    scrollbar_dragging: bool,
    scrollbar_timer: Option<Task<()>>,
}

impl TerminalView {
    pub fn new(profile: Profile, smoke: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx));
        let subscription = cx.subscribe(&search, |view, input, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let query = input.read(cx).value().to_string();
                view.find(query, cx);
            }
        });
        let (initial_size, geometry) = async_channel::bounded(1);
        let (session_task, prompt_task) =
            Self::start_session(profile.clone(), smoke, geometry, window, cx);
        Self {
            profile,
            smoke,
            focus: cx.focus_handle(),
            frame: Rc::default(),
            initial_size,
            session: None,
            ssh: None,
            sftp: None,
            sftp_visible: false,
            sftp_width: px(350.),
            selection: None,
            selecting: false,
            search,
            search_open: false,
            status: None,
            disconnected: false,
            _session_task: session_task,
            _prompt_task: prompt_task,
            ssh_prompt: None,
            _search_subscription: subscription,
            search_task: None,
            scrollbar_visible: false,
            scrollbar_dragging: false,
            scrollbar_timer: None,
        }
    }

    fn start_session(
        profile: Profile,
        smoke: bool,
        geometry: async_channel::Receiver<tabby_terminal_core::Size>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (Task<()>, Task<()>) {
        let (send_prompt, prompts) = async_channel::bounded::<AuthChallenge>(1);
        let prompt_task = cx.spawn_in(window, async move |view, cx| {
            while let Ok(challenge) = prompts.recv().await {
                if !matches!(
                    cx.update(|window, cx| {
                        view.update(cx, |view, cx| {
                            let fields: Vec<_> = challenge
                                .prompts
                                .iter()
                                .map(|prompt| {
                                    cx.new(|cx| InputState::new(window, cx).masked(!prompt.echo))
                                })
                                .collect();
                            if let Some(first) = fields.first().cloned() {
                                window.on_next_frame(move |window, cx| {
                                    first.focus_handle(cx).focus(window, cx)
                                });
                            }
                            view.ssh_prompt = Some(SshPrompt {
                                challenge,
                                fields,
                                remember: false,
                            });
                            cx.notify();
                        })
                    }),
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        });
        let executor = cx.background_executor().clone();
        let initial_fallback =
            grid_size(Bounds::new(point(px(0.), px(0.)), window.viewport_size()));
        let sizing = executor.clone();
        let launch = executor.spawn(async move {
            let palette = profile.palette()?;
            let size = tabby_terminal_core::Size::checked(100, 32)?;
            if let Transport::Ssh(ssh) = &profile.transport {
                let connection = SshConnection::connect_with_prompts(
                    ssh.connection_options(&profile.id)?,
                    Some(send_prompt),
                )
                .await?;
                let size = if let Ok(size) = geometry.try_recv() {
                    size
                } else {
                    sizing.timer(Duration::from_millis(150)).await;
                    geometry.try_recv().unwrap_or(initial_fallback)
                };
                let session = connection.terminal(size, profile.scrollback)?;
                session.set_palette(palette);
                return gpui_kit::Result::<_>::Ok((Arc::new(session), Some(connection)));
            }
            if let Transport::Serial { port, baud_rate } = &profile.transport {
                let session = Session::open_serial(port, *baud_rate, size, profile.scrollback)?;
                session.set_palette(palette);
                return gpui_kit::Result::<_>::Ok((Arc::new(session), None));
            }
            if let Transport::Telnet { host, port } = &profile.transport {
                let session = Session::open_telnet(host, *port, size, profile.scrollback)?;
                session.set_palette(palette);
                return gpui_kit::Result::<_>::Ok((Arc::new(session), None));
            }
            let (shell, args) = profile.command()?;
            let cwd = profile
                .cwd
                .unwrap_or(std::env::current_dir()?)
                .to_string_lossy()
                .into_owned();
            let mut env: std::collections::HashMap<_, _> = std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect();
            env.extend([
                ("TERM".to_string(), "xterm-256color".to_string()),
                ("COLORTERM".to_string(), "truecolor".to_string()),
                ("TERM_PROGRAM".to_string(), "Tabby".to_string()),
            ]);
            for (key, value) in profile.env {
                if cfg!(windows) {
                    env.retain(|name, _| !name.eq_ignore_ascii_case(&key));
                }
                env.insert(key, value);
            }
            let session = Session::open(shell, args, cwd, size, profile.scrollback, Some(env))?;
            session.set_palette(palette);
            if smoke {
                session.input(format!("echo {}\r", crate::terminal_element::SMOKE_MARKER))?;
            }
            gpui_kit::Result::<_>::Ok((Arc::new(session), None))
        });
        let session_task = cx.spawn(async move |view, cx| {
            match launch.await {
                Ok((session, ssh)) => {
                    let updates = session.notifications();
                    if view
                        .update(cx, |view, cx| {
                            view.ssh_prompt = None;
                            view.session = Some(session);
                            view.status = ssh
                                .as_ref()
                                .and_then(SshConnection::authentication_notice)
                                .map(Into::into);
                            view.ssh = ssh;
                            cx.notify();
                        })
                        .is_err()
                    {
                        return;
                    }
                    while updates.recv().await.is_ok() {
                        if view
                            .update(cx, |view, cx| {
                                if let Some(browser) = &view.sftp
                                    && let Some(path) = view
                                        .session
                                        .as_ref()
                                        .and_then(|session| session.try_shell_directory())
                                {
                                    browser.update(cx, |browser, cx| {
                                        browser.shell_directory_changed(path, cx)
                                    });
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                        // A single pending notification covers any burst between frames.
                        executor.timer(Duration::from_micros(8333)).await;
                    }
                    let _ = view.update(cx, |view, cx| {
                        view.disconnected = true;
                        view.status = Some("Session ended".into());
                        cx.notify();
                    });
                }
                Err(error) => {
                    let _ = view.update(cx, |view, cx| {
                        view.disconnected = true;
                        view.ssh_prompt = None;
                        view.status = Some(format!("Could not open terminal: {error:#}").into());
                        cx.notify();
                    });
                }
            }
        });
        (session_task, prompt_task)
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_remote();
        self.sftp = None;
        self.sftp_visible = false;
        self.session = None;
        self.frame = Rc::default();
        self.selection = None;
        self.search_task = None;
        self.disconnected = false;
        self.status = Some("Connecting…".into());
        self.ssh_prompt = None;
        let (initial_size, geometry) = async_channel::bounded(1);
        self.initial_size = initial_size;
        (self._session_task, self._prompt_task) =
            Self::start_session(self.profile.clone(), false, geometry, window, cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn stop_remote(&mut self) {
        // The session and browser retain their own references until they close.
        // A pooled connection stays alive for other tabs.
        self.ssh = None;
    }

    fn mode(&self) -> TermMode {
        self.frame
            .borrow()
            .viewport
            .map_or(TermMode::empty(), |view| view.mode)
    }

    fn send(&mut self, text: String, cx: &mut Context<Self>) {
        if self.disconnected {
            return;
        }
        if let Some(session) = &self.session {
            self.status = match session.input(text) {
                Ok(true) => None,
                Ok(false) => Some("Terminal input queue is full".into()),
                Err(error) => Some(error.to_string().into()),
            };
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.platform
            || key.modifiers.alt
            || key.modifiers.control && key.modifiers.shift
        {
            return;
        }
        let text = if key.modifiers.control {
            let bytes = key.key.as_bytes();
            if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
                Some(char::from(bytes[0].to_ascii_uppercase() & 0x1f).to_string())
            } else {
                None
            }
        } else {
            let cursor_mode = self.mode().contains(TermMode::APP_CURSOR);
            let special = match key.key.as_str() {
                "enter" => "\r",
                "backspace" => "\x7f",
                "tab" if key.modifiers.shift => "\x1b[Z",
                "tab" => "\t",
                "escape" => "\x1b",
                "up" if cursor_mode => "\x1bOA",
                "down" if cursor_mode => "\x1bOB",
                "right" if cursor_mode => "\x1bOC",
                "left" if cursor_mode => "\x1bOD",
                "up" => "\x1b[A",
                "down" => "\x1b[B",
                "right" => "\x1b[C",
                "left" => "\x1b[D",
                "home" => "\x1b[H",
                "end" => "\x1b[F",
                "delete" => "\x1b[3~",
                "pageup" => "\x1b[5~",
                "pagedown" => "\x1b[6~",
                _ => "",
            };
            if special.is_empty() {
                key.key_char.clone()
            } else {
                Some(special.to_owned())
            }
        };
        if let Some(text) = text {
            self.send(text, cx);
            cx.stop_propagation();
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> Option<usize> {
        let frame = self.frame.borrow();
        let viewport = frame.viewport?;
        let origin = frame.bounds?.origin;
        let column = ((position.x - origin.x) / CELL_WIDTH) as usize;
        let row = ((position.y - origin.y) / ROW_HEIGHT) as usize;
        Some(row.min(viewport.rows - 1) * viewport.columns + column.min(viewport.columns - 1))
    }

    fn selected_range(&self) -> Option<(usize, usize)> {
        self.selection
            .map(|(start, end)| (start.min(end), start.max(end)))
    }

    fn copy(&mut self, _: &CopySelection, _: &mut Window, cx: &mut Context<Self>) {
        let Some((start, end)) = self.selected_range() else {
            return;
        };
        let frame = self.frame.borrow();
        let Some(view) = frame.viewport else { return };
        let Some(cells) = frame.cells.get(start..=end) else {
            return;
        };
        let mut text = String::new();
        for (offset, cell) in cells.iter().enumerate() {
            if offset > 0
                && (start + offset) % view.columns == 0
                && !frame.cells[start + offset - 1]
                    .flags
                    .contains(CellFlags::WRAPLINE)
            {
                text.truncate(text.trim_end_matches(' ').len());
                text.push('\n');
            }
            cell.append_text(&mut text);
        }
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
            if self.mode().contains(TermMode::BRACKETED_PASTE) {
                self.send(
                    format!("\x1b[200~{}\x1b[201~", normalized.replace('\x1b', "")),
                    cx,
                );
            } else {
                self.send(normalized, cx);
            }
        }
    }

    fn find(&mut self, query: String, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if query.is_empty() {
            return;
        }
        let search = cx
            .background_executor()
            .spawn(async move { session.find_latest(&query) });
        self.search_task = Some(cx.spawn(async move |view, cx| {
            let result = search.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(offset) = result {
                    view.scroll(Some(offset), 0, cx);
                    view.status = None;
                } else {
                    view.status = Some("No match in scrollback".into());
                }
                cx.notify();
            });
        }));
    }

    fn scroll(&mut self, offset: Option<u32>, delta: i32, cx: &mut Context<Self>) {
        self.selection = None;
        self.scrollbar_visible = true;
        let hide = cx.background_executor().timer(Duration::from_millis(1000));
        self.scrollbar_timer = Some(cx.spawn(async move |view, cx| {
            hide.await;
            let _ = view.update(cx, |view, cx| {
                view.scrollbar_visible = false;
                cx.notify();
            });
        }));
        if let Some(session) = self.session.clone() {
            cx.background_executor()
                .spawn(async move {
                    if let Some(offset) = offset {
                        session.scroll_to(offset);
                    } else {
                        session.scroll(delta);
                    }
                })
                .detach();
        }
        cx.notify();
    }
}

impl TerminalView {
    fn toggle_sftp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ssh.is_none() {
            return;
        }
        self.sftp_visible = !self.sftp_visible;
        if self.sftp_visible
            && self.sftp.is_none()
            && let Some(connection) = self.ssh.clone()
        {
            let directory = self
                .session
                .as_ref()
                .and_then(|session| session.try_shell_directory());
            self.sftp = Some(cx.new(|cx| SftpBrowser::new(connection, directory, window, cx)));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn open_fixture_sftp(
        &mut self,
        connection: SshConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SftpBrowser> {
        self.ssh = Some(connection);
        self.toggle_sftp(window, cx);
        self.sftp.clone().expect("SFTP browser")
    }

    fn scroll_to_pointer(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let offset = {
            let frame = self.frame.borrow();
            let (Some(viewport), Some(bounds)) = (frame.viewport, frame.bounds) else {
                return;
            };
            let progress = ((pointer.y - bounds.origin.y) / bounds.size.height).clamp(0., 1.);
            ((1. - progress) * viewport.history_size as f32).round() as u32
        };
        self.scroll(Some(offset), 0, cx);
    }

    fn scrollbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = self.frame.borrow().viewport?;
        if view.history_size == 0 {
            return None;
        }
        let thumb = (view.rows as f32 / (view.rows + view.history_size) as f32).clamp(0.045, 1.);
        let top = (1.
            - view.display_offset.min(view.history_size) as f32 / view.history_size as f32)
            * (1. - thumb);
        Some(
            div()
                .id("terminal-scrollbar")
                .absolute()
                .top_1()
                .bottom_1()
                .right(px(2.))
                .w(px(8.))
                .occlude()
                .opacity(if self.scrollbar_visible || self.scrollbar_dragging {
                    1.
                } else {
                    0.
                })
                .hover(|style| style.opacity(1.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|view, event: &MouseDownEvent, _, cx| {
                        view.scrollbar_dragging = true;
                        view.scroll_to_pointer(event.position, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
                    if view.scrollbar_dragging && event.pressed_button == Some(MouseButton::Left) {
                        view.scroll_to_pointer(event.position, cx);
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|view, _, _, cx| {
                        view.scrollbar_dragging = false;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .right_0()
                        .w(px(5.))
                        .top(relative(top))
                        .h(relative(thumb))
                        .rounded_full()
                        .bg(cx.theme().muted_foreground.opacity(0.48)),
                )
                .into_any_element(),
        )
    }

    fn status_bar(&self, cx: &App) -> impl IntoElement {
        let connection = match &self.profile.transport {
            Transport::Ssh(ssh) => format!("SSH • {}@{}", ssh.user, ssh.host),
            Transport::Telnet { host, port } => format!("{host}:{port}"),
            _ => self.profile.name.clone(),
        };
        let size = self
            .frame
            .borrow()
            .viewport
            .map(|view| format!("{} × {}", view.columns, view.rows));
        let focus = self.focus.clone();
        div()
            .id("terminal-statusbar")
            .flex()
            .items_center()
            .gap_2()
            .flex_none()
            .h(px(24.))
            .px_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(crate::appearance::profile_icon(&self.profile.transport).size(px(12.)))
            .child(div().flex_1().min_w_0().truncate().child(connection))
            .when(self.sftp_visible, |bar| {
                let sync = self
                    .sftp
                    .as_ref()
                    .is_some_and(|browser| browser.read(cx).following_shell());
                bar.child(
                    div()
                        .flex_none()
                        .child(if sync { "SFTP / Follow CWD" } else { "SFTP" }),
                )
            })
            .children(size)
            .child(div().flex_none().child("UTF-8"))
            .child(
                Button::new("close-pane")
                    .ghost()
                    .xsmall()
                    .flex_none()
                    .icon(Icon::default().path("tabby/close.svg"))
                    .tooltip("Close pane")
                    .accessibility_label("Close pane")
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        focus.focus(window, cx);
                        window.dispatch_action(Box::new(ClosePane), cx);
                    }),
            )
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.stop_remote();
    }
}

impl EventEmitter<PanelEvent> for TerminalView {}

impl BasePanel for TerminalView {
    fn panel_name(&self) -> &'static str {
        "TabbyTerminal"
    }

    fn dump(&self, _: &App) -> PanelState {
        let mut state = PanelState::new("TabbyTerminal");
        state.info = PanelInfo::panel(serde_json::Value::String(self.profile.id.clone()));
        state
    }
}

impl Panel for TerminalView {
    fn title_bar(&self, _: &App) -> bool {
        false
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut terminal = div()
            .id("terminal-canvas")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .focus(|style| style.border_1().border_color(rgb(0x48546b)))
            .border_1()
            .border_color(rgb(crate::appearance::TERMINAL_BACKGROUND))
            .size_full()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(|view, _: &Find, window, cx| {
                view.search_open = true;
                cx.notify();
                let search = view.search.clone();
                window.on_next_frame(move |window, cx| search.focus_handle(cx).focus(window, cx));
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    view.focus.focus(window, cx);
                    view.selection = view.cell_at(event.position).map(|cell| (cell, cell));
                    view.selecting = view.selection.is_some();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
                if view.selecting
                    && event.pressed_button == Some(MouseButton::Left)
                    && let Some((start, _)) = view.selection
                    && let Some(end) = view.cell_at(event.position)
                {
                    view.selection = Some((start, end));
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| {
                    view.selecting = false;
                    view.scrollbar_dragging = false;
                }),
            )
            .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
                let lines = (event.delta.pixel_delta(ROW_HEIGHT).y / ROW_HEIGHT).round() as i32;
                if lines != 0 {
                    view.scroll(None, lines, cx);
                }
            }));
        if let Some(session) = self.session.clone() {
            terminal = terminal.child(TerminalElement {
                session,
                frame: self.frame.clone(),
                selection: self.selected_range(),
                smoke: self.smoke,
            });
        } else if matches!(self.profile.transport, Transport::Ssh(_)) {
            let initial_size = self.initial_size.clone();
            terminal = terminal.child(
                canvas(
                    move |bounds, _, _| {
                        if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
                            let _ = initial_size.force_send(grid_size(bounds));
                        }
                    },
                    |_, (), _, _| {},
                )
                .size_full(),
            );
        }
        let mut pane = div()
            .relative()
            .size_full()
            .bg(rgb(crate::appearance::TERMINAL_BACKGROUND))
            .child(terminal)
            .children(self.scrollbar(cx));
        if self.ssh.is_some() {
            let label = if self.sftp_visible {
                "Hide SFTP files"
            } else {
                "Show SFTP files"
            };
            let icon = if self.sftp_visible {
                "icons/folder-open.svg"
            } else {
                "icons/folder.svg"
            };
            pane = pane.child(
                div()
                    .id("floating-sftp")
                    .absolute()
                    .top(px(8.))
                    .right(px(12.))
                    .occlude()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x363d4c))
                    .bg(rgb(0x222733))
                    .shadow_sm()
                    .child(
                        Button::new("floating-sftp-toggle")
                            .ghost()
                            .small()
                            .icon(Icon::default().path(icon))
                            .tooltip(label)
                            .accessibility_label(label)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.toggle_sftp(window, cx)),
                            ),
                    ),
            );
        }
        if self.search_open {
            pane = pane.child(
                div()
                    .id("scrollback-search")
                    .key_context("TerminalSearch")
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .right(if self.ssh.is_some() { px(50.) } else { px(12.) })
                    .flex()
                    .justify_end()
                    .on_action(cx.listener(|view, _: &DismissSearch, window, cx| {
                        view.search_open = false;
                        view.focus.focus(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(300.))
                            .max_w_full()
                            .min_w_0()
                            .occlude()
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(0x2a2d37))
                            .bg(rgb(0x181a1f))
                            .p_1()
                            .shadow_lg()
                            .child(Input::new(&self.search)),
                    ),
            );
        }
        if let Some(status) = &self.status {
            pane = pane.child(
                div()
                    .absolute()
                    .bottom(px(6.))
                    .left(px(6.))
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().popover_foreground)
                    .child(status.clone()),
            );
        }
        let mut root = div().size_full().flex().flex_col();
        if let Some(prompt) = &self.ssh_prompt {
            let mut form = div()
                .id("ssh-auth-prompt")
                .max_h(relative(1.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .w_full()
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .child("SSH authentication");
            if !prompt.challenge.title.is_empty() {
                form = form.child(prompt.challenge.title.clone());
            }
            if !prompt.challenge.instructions.is_empty() {
                form = form.child(prompt.challenge.instructions.clone());
            }
            for (label, field) in prompt.challenge.prompts.iter().zip(&prompt.fields) {
                form = form.child(label.prompt.clone()).child(Input::new(field));
            }
            if prompt.challenge.can_remember {
                form = form.child(
                    Checkbox::new("remember-ssh-password")
                        .label("Save in Windows Credential Manager")
                        .checked(prompt.remember)
                        .on_click(cx.listener(|view, checked, _, cx| {
                            if let Some(prompt) = &mut view.ssh_prompt {
                                prompt.remember = *checked;
                                cx.notify();
                            }
                        })),
                );
            }
            root = root.child(
                form.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(Button::new("submit-ssh-auth").label("Continue").on_click(
                            cx.listener(|view, _, window, cx| {
                                if let Some(prompt) = view.ssh_prompt.take() {
                                    let answers = prompt
                                        .fields
                                        .iter()
                                        .map(|field| field.read(cx).value().to_string())
                                        .collect();
                                    prompt
                                        .challenge
                                        .respond_with_remember(answers, prompt.remember);
                                }
                                view.focus.focus(window, cx);
                                cx.notify();
                            }),
                        ))
                        .child(Button::new("cancel-ssh-auth").label("Cancel").on_click(
                            cx.listener(|view, _, window, cx| {
                                view.ssh_prompt = None;
                                view.focus.focus(window, cx);
                                cx.notify();
                            }),
                        )),
                ),
            );
        }
        if self.disconnected {
            root = root.child(
                div().p_1().child(
                    Button::new("reconnect-session")
                        .label("Reconnect")
                        .on_click(cx.listener(|view, _, window, cx| view.reconnect(window, cx))),
                ),
            );
        }
        let mut row = div()
            .id("terminal-pane-body")
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(div().flex_1().min_w_0().h_full().child(pane));
        if self.sftp_visible
            && let Some(browser) = &self.sftp
        {
            let max_width = window.viewport_size().width * 0.55;
            let width = self.sftp_width.min(max_width);
            row = row
                .on_drag_move(
                    cx.listener(move |view, event: &DragMoveEvent<SftpResize>, _, cx| {
                        let drag = event.drag(cx);
                        view.sftp_width = (drag.width + drag.start_x - event.event.position.x)
                            .clamp(px(245.).min(max_width), px(640.).min(max_width));
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("sftp-drawer")
                        .relative()
                        .w(width)
                        .flex_none()
                        .max_w(relative(0.55))
                        .h_full()
                        .border_l_1()
                        .border_color(rgb(0x2a2d37))
                        .bg(rgb(0x181a1f))
                        .child(browser.clone())
                        .child(
                            div()
                                .id("sftp-resize")
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(4.))
                                .occlude()
                                .cursor_col_resize()
                                .hover(|style| style.bg(rgb(0x48546b)))
                                .on_drag(width, move |width, _, window, cx| {
                                    cx.new(|_| SftpResize {
                                        width: *width,
                                        start_x: window.mouse_position().x,
                                    })
                                }),
                        ),
                );
        }
        root.child(row).child(self.status_bar(cx))
    }
}
