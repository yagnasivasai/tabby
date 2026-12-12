mod appearance;
mod credentials;
#[cfg(windows)]
mod ec2_key_picker;
#[cfg(windows)]
mod explorer_drop;
mod legacy_ssh;
mod openssh_import;
mod profiles;
mod saved_logins;
mod sftp_browser;
pub mod sftp_menu;
mod terminal_element;
mod terminal_view;

use gpui_kit::base::Placement;
use gpui_kit::component::{
    self as gpui_component, ActiveTheme, Disableable, Icon, IconName, Sizable, TitleBar,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    dock::{
        DockArea, DockAreaState, DockLayout, DockPlacement, DockSkin, InsertTarget, PaneRef,
        PanelId, PanelInfo, PanelState, panel_handle, register_panel,
    },
    input::Input,
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
};
use gpui_kit::{actions, prelude::*, *};
use profiles::{Profile, Profiles, Transport};
use saved_logins::{LOGIN_FIELDS, LoginEditor, SavedLogins};
use std::{path::PathBuf, time::Duration};
use terminal_view::TerminalView;

actions!(
    relay,
    [
        CopySelection,
        Paste,
        Find,
        DismissSearch,
        Quit,
        NewTab,
        SplitRight,
        SplitDown,
        ToggleProfiles,
        DismissProfiles,
        SaveWorkspace,
        CloseTab,
        ClosePane
    ]
);

struct Workspace {
    tabs: Vec<WorkspaceTab>,
    active: usize,
    tab_scroll: ScrollHandle,
    tab_viewport_width: Option<Pixels>,
    profiles: Profiles,
    saved_logins: SavedLogins,
    login_editor: Option<LoginEditor>,
    login_status: Option<SharedString>,
    import_notice: Option<SharedString>,
    import_generation: u64,
    _import_notice_timer: Option<Task<()>>,
    logins_writable: bool,
    profiles_open: bool,
    profiles_focus: FocusHandle,
    _profiles_keys: Option<Subscription>,
    profiles_advanced_focus: FocusHandle,
    profiles_save_focus: FocusHandle,
    profiles_cancel_focus: FocusHandle,
    config_status: Option<SharedString>,
    layout_path: Option<PathBuf>,
    layout_status: Option<SharedString>,
    saving: bool,
    _watch: Option<Task<()>>,
}

fn quick_shells() -> &'static [Profile] {
    static SHELLS: std::sync::OnceLock<Vec<Profile>> = std::sync::OnceLock::new();
    SHELLS.get_or_init(|| {
        if !cfg!(windows) {
            return Vec::new();
        }
        let local = |id: &str, name: &str, command: String, args: Vec<String>| Profile {
            id: format!("builtin-{id}"),
            name: name.into(),
            cwd: None,
            env: Default::default(),
            color_scheme: None,
            scrollback: 25_000,
            transport: Transport::Local { command, args },
        };
        let mut shells = vec![
            local("cmd", "Command Prompt", "cmd.exe".into(), vec![]),
            local("powershell", "PowerShell", "powershell.exe".into(), vec![]),
        ];
        let paths = std::env::var_os("PATH").unwrap_or_default();
        if let Some(pwsh) = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .map(|root| root.join("PowerShell/7/pwsh.exe"))
            .into_iter()
            .chain(std::env::split_paths(&paths).map(|entry| entry.join("pwsh.exe")))
            .find(|path| path.is_file())
        {
            shells.push(local(
                "pwsh",
                "PowerShell 7",
                pwsh.to_string_lossy().into_owned(),
                vec![],
            ));
        }
        let git = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .flat_map(|root| {
                [
                    root.join("Git/bin/bash.exe"),
                    root.join("Programs/Git/bin/bash.exe"),
                ]
            })
            .chain(
                std::env::split_paths(&paths)
                    .filter(|entry| entry.join("git.exe").is_file())
                    .filter_map(|entry| entry.parent().map(|root| root.join("bin/bash.exe"))),
            )
            .find(|path| path.is_file());
        if let Some(git) = git {
            shells.push(local(
                "git-bash",
                "Git Bash",
                git.to_string_lossy().into_owned(),
                vec!["--login".into(), "-i".into()],
            ));
        }
        shells
    })
}

#[derive(Clone)]
struct DraggedTab(EntityId, String);

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .bg(cx.theme().tab_active)
            .text_color(cx.theme().tab_active_foreground)
            .border_1()
            .border_color(cx.theme().border)
            .child(self.1.clone())
    }
}

struct WorkspaceTab {
    dock: Entity<DockArea>,
    profile: Profile,
    last_focus: Option<FocusHandle>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWorkspace {
    active: usize,
    tabs: Vec<SavedTab>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedTab {
    profile: String,
    dock: DockAreaState,
}

fn new_dock(window: &mut Window, cx: &mut App) -> Entity<DockArea> {
    let (dock, skin) = DockSkin::dock_area("relay-splits", Some(1), window, cx);
    skin.set_split_divider_line_visible(true, cx);
    dock.update(cx, |dock, cx| dock.set_locked(true, window, cx));
    dock
}

fn terminal_target(
    dock: &DockArea,
    window: &Window,
    cx: &App,
) -> Option<(gpui_kit::component::dock::NodeId, PanelId, FocusHandle)> {
    let mut first = None;
    let mut focused = None;
    dock.layout(DockPlacement::Center)?
        .root()
        .walk(&mut |node| {
            if let PaneRef::Tabs { panels, active_ix } = node.kind()
                && let Some(&id) = panels.get(active_ix)
                && let Some(panel) = dock.panel(id)
            {
                let handle = panel.focus_handle(cx);
                if handle.contains_focused(window, cx) {
                    focused = Some((node.id(), id, handle.clone()));
                }
                first.get_or_insert((node.id(), id, handle));
            }
        });
    focused.or(first)
}

fn legacy_workspace(dock: DockAreaState, default: &str) -> SavedWorkspace {
    fn profile(state: &PanelState) -> Option<&str> {
        match &state.info {
            PanelInfo::Panel(value) => value.as_str(),
            _ => state.children.iter().find_map(profile),
        }
    }

    fn split_legacy_groups(state: &mut PanelState) {
        for child in &mut state.children {
            split_legacy_groups(child);
        }
        if matches!(state.info, PanelInfo::Tabs { .. }) && state.children.len() > 1 {
            state.info = PanelInfo::stack(Vec::new(), Axis::Horizontal);
            state.panel_name = "StackPanel".into();
        }
    }

    if let PanelInfo::Tabs { active_index } = dock.center.info {
        let tabs = dock
            .center
            .children
            .iter()
            .map(|panel| {
                let mut center = dock.center.clone();
                center.children = vec![panel.clone()];
                center.info = PanelInfo::tabs(0);
                SavedTab {
                    profile: profile(panel).unwrap_or(default).into(),
                    dock: DockAreaState {
                        center,
                        ..dock.clone()
                    },
                }
            })
            .collect();
        SavedWorkspace {
            active: active_index,
            tabs,
        }
    } else {
        let key = profile(&dock.center).unwrap_or(default).to_owned();
        let mut dock = dock;
        split_legacy_groups(&mut dock.center);
        SavedWorkspace {
            active: 0,
            tabs: vec![SavedTab { profile: key, dock }],
        }
    }
}

fn write_layout(path: &std::path::Path, state: &SavedWorkspace) -> gpui_kit::Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(file.as_file_mut(), state)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

impl Workspace {
    fn ec2_key_form(&self, editor: &LoginEditor, cx: &mut Context<Self>) -> impl IntoElement {
        let field = |label: &'static str,
                     input: &Entity<gpui_kit::component::input::InputState>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().child(label))
                .child(Input::new(input))
        };
        let username = editor.fields[2].clone();
        let selected = username.read(cx).value().to_string();
        let mut form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field("Profile Name", &editor.fields[0]))
            .child(
                div().flex().gap_1().children(
                    [
                        ("Ubuntu", "ubuntu"),
                        ("Amazon Linux", "ec2-user"),
                        ("Debian", "admin"),
                    ]
                    .into_iter()
                    .map(|(label, user)| {
                        let username = username.clone();
                        Button::new(format!("ec2-os-{user}"))
                            .small()
                            .rounded(px(999.))
                            .label(label)
                            .when(selected == user, |button| button.primary())
                            .on_click(move |_, window, cx| {
                                username.update(cx, |input, cx| input.set_value(user, window, cx));
                            })
                    }),
                ),
            )
            .child(field("Host (Public IP or DNS)", &editor.fields[1]))
            .child(field("Username", &editor.fields[2]))
            .child(field("Port", &editor.fields[3]))
            .child(field("Private Key (.pem)", &editor.fields[5]));
        #[cfg(windows)]
        {
            let input = editor.fields[5].clone();
            form = form.child(
                Button::new("ec2-key-picker")
                    .label("Choose key file…")
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let owner = ec2_key_picker::owner(window);
                        let input = input.clone();
                        cx.spawn_in(window, async move |workspace, cx| {
                            let picked = ec2_key_picker::pick_private_key(owner);
                            let _ = cx.update(|window, cx| {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    if !workspace
                                        .login_editor
                                        .as_ref()
                                        .is_some_and(|editor| editor.fields[5] == input)
                                    {
                                        return;
                                    }
                                    match picked {
                                        Ok(Some(path)) => input.update(cx, |input, cx| {
                                            input.set_value(path.display().to_string(), window, cx);
                                        }),
                                        Ok(None) => {}
                                        Err(error) => {
                                            workspace.login_status =
                                                Some(format!("{error:#}").into())
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                        })
                        .detach();
                    })),
            );
        }
        form = form
            .child(field("Passphrase (optional)", &editor.passphrase))
            .child(
                Button::new("ec2-advanced")
                    .track_focus(&self.profiles_advanced_focus)
                    .ghost()
                    .label(if editor.advanced {
                        "▾ Advanced"
                    } else {
                        "▸ Advanced"
                    })
                    .on_click(cx.listener(|view, _, _, cx| {
                        if let Some(editor) = &mut view.login_editor {
                            editor.advanced = !editor.advanced;
                            cx.notify();
                        }
                    })),
            );
        if editor.advanced {
            form = form
                .child(div().text_xs().child("Host verification"))
                .child(
                    div().flex().gap_1().children(
                        [("Trust on First Use", false), ("Known hosts", true)]
                            .into_iter()
                            .map(|(label, strict)| {
                                Button::new(("ec2-trust", usize::from(strict)))
                                    .small()
                                    .label(label)
                                    .when(editor.require_known_hosts == strict, |button| {
                                        button.primary()
                                    })
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        if let Some(editor) = &mut view.login_editor {
                                            editor.require_known_hosts = strict;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                );
            if editor.require_known_hosts {
                form = form.child(field("OpenSSH known_hosts path", &editor.fields[4]));
            }
            let jump = editor.fields[6].clone();
            let selected = jump.read(cx).value().to_string();
            let mut hosts = vec![(String::new(), String::from("None"))];
            for profile in self
                .saved_logins
                .profiles
                .iter()
                .chain(&self.profiles.profiles)
            {
                if matches!(profile.transport, Transport::Ssh(_))
                    && editor.original_id() != Some(profile.id.as_str())
                    && !hosts.iter().any(|(id, _)| id == &profile.id)
                {
                    hosts.push((profile.id.clone(), profile.name.clone()));
                }
            }
            let label = hosts
                .iter()
                .find(|(id, _)| id == &selected)
                .map(|(_, name)| name.clone())
                .unwrap_or(selected);
            form = form
                .child(div().text_xs().child("Jump Host (optional)"))
                .child(Button::new("ec2-jump-host").label(label).dropdown_menu(
                    move |mut menu, _, _| {
                        for (id, name) in &hosts {
                            let id = id.clone();
                            let jump = jump.clone();
                            menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                                move |_, window, cx| {
                                    jump.update(cx, |field, cx| {
                                        field.set_value(id.clone(), window, cx)
                                    });
                                },
                            ));
                        }
                        menu
                    },
                ));
        }
        form
    }
}

impl Workspace {
    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        if self.saving {
            return;
        }
        let state = self.snapshot(cx);
        self.saving = true;
        cx.notify();
        let job = cx
            .background_executor()
            .spawn(async move { write_layout(&path, &state) });
        cx.spawn(async move |workspace, cx| {
            let result = job.await;
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.saving = false;
                workspace.layout_status = Some(match result {
                    Ok(()) => "Workspace saved".into(),
                    Err(error) => format!("Workspace: {error}").into(),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn snapshot(&self, cx: &App) -> SavedWorkspace {
        SavedWorkspace {
            active: self.active,
            tabs: self
                .tabs
                .iter()
                .map(|tab| SavedTab {
                    profile: tab.profile.id.clone(),
                    dock: tab.dock.read(cx).dump(cx),
                })
                .collect(),
        }
    }

    fn restore(
        &mut self,
        saved: SavedWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Result<()> {
        let mut tabs = Vec::with_capacity(saved.tabs.len());
        for tab in saved.tabs {
            let dock = new_dock(window, cx);
            dock.update(cx, |dock, cx| dock.load(tab.dock, window, cx))?;
            let profile = self
                .profiles
                .profiles
                .iter()
                .chain(&self.saved_logins.profiles)
                .chain(quick_shells())
                .find(|p| p.id == tab.profile)
                .unwrap_or_else(|| self.profiles.default_profile())
                .clone();
            tabs.push(WorkspaceTab {
                dock,
                profile,
                last_focus: None,
            });
        }
        self.tabs = tabs;
        self.active = saved.active.min(self.tabs.len().saturating_sub(1));
        self.reveal_active_tab();
        self.focus_active(window, cx);
        cx.notify();
        Ok(())
    }

    fn remember_focus(&mut self, window: &Window, cx: &App) {
        if let Some(tab) = self.tabs.get_mut(self.active)
            && let Some((_, _, focus)) = terminal_target(tab.dock.read(cx), window, cx)
        {
            tab.last_focus = Some(focus);
        }
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        if let Some(tab) = self.tabs.get(self.active)
            && let Some(focus) = tab.last_focus.clone().or_else(|| {
                terminal_target(tab.dock.read(cx), window, cx).map(|(_, _, focus)| focus)
            })
        {
            focus.focus(window, cx);
        }
    }

    fn reveal_active_tab(&self) {
        if self.tabs.get(self.active).is_some() {
            self.tab_scroll.scroll_to_item(self.active);
        } else {
            self.tab_scroll.set_offset(point(px(0.), px(0.)));
        }
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.remember_focus(window, cx);
        self.active = index;
        self.reveal_active_tab();
        self.focus_active(window, cx);
        cx.notify();
    }

    fn move_tab(&mut self, source: EntityId, destination: usize, cx: &mut Context<Self>) {
        let Some(source) = self
            .tabs
            .iter()
            .position(|tab| tab.dock.entity_id() == source)
        else {
            return;
        };
        if source == destination || destination >= self.tabs.len() {
            return;
        }
        let active = self.tabs[self.active].dock.entity_id();
        let tab = self.tabs.remove(source);
        self.tabs.insert(destination, tab);
        self.active = self
            .tabs
            .iter()
            .position(|tab| tab.dock.entity_id() == active)
            .unwrap_or(0);
        self.reveal_active_tab();
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        if self.active > index {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        self.reveal_active_tab();
        self.focus_active(window, cx);
        cx.notify();
    }

    fn close_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let dock = tab.dock.read(cx);
        let Some((_, id, _)) = terminal_target(dock, window, cx) else {
            return;
        };
        if dock
            .layout(DockPlacement::Center)
            .is_some_and(|tree| tree.panels().count() == 1)
        {
            self.close_tab(self.active, window, cx);
            return;
        }
        let Some(terminal) = dock
            .panel(id)
            .and_then(|panel| panel.view().downcast::<TerminalView>().ok())
        else {
            return;
        };
        tab.dock
            .update(cx, |dock, cx| dock.remove_panel(terminal, window, cx));
        tab.last_focus = terminal_target(tab.dock.read(cx), window, cx).map(|(_, _, focus)| focus);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn open(
        &mut self,
        profile: Profile,
        placement: Option<Placement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(placement) = placement
            && let Some(tab) = self.tabs.get_mut(self.active)
            && let Some((target, _, _)) = terminal_target(tab.dock.read(cx), window, cx)
        {
            let mut profile = profile;
            profile.resolve_route(
                self.profiles
                    .profiles
                    .iter()
                    .chain(&self.saved_logins.profiles),
            );
            let terminal = cx.new(|cx| TerminalView::new(profile, false, window, cx));
            let focus = terminal.focus_handle(cx);
            let panel = PanelId::from(terminal.entity_id());
            tab.dock.update(cx, |dock, cx| {
                dock.add_panel_view(
                    panel_handle(terminal),
                    DockPlacement::Center,
                    None,
                    window,
                    cx,
                );
                dock.move_panel(
                    panel,
                    InsertTarget::Split {
                        node: target,
                        placement,
                        size: None,
                    },
                    window,
                    cx,
                );
                dock.select_panel(panel, window, cx);
            });
            tab.last_focus = Some(focus.clone());
            focus.focus(window, cx);
            return;
        }
        self.new_tab(profile, false, window, cx);
    }

    fn new_tab(
        &mut self,
        profile: Profile,
        smoke: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remember_focus(window, cx);
        let dock = new_dock(window, cx);
        let mut profile = profile;
        profile.resolve_route(
            self.profiles
                .profiles
                .iter()
                .chain(&self.saved_logins.profiles),
        );
        let terminal = cx.new(|cx| TerminalView::new(profile.clone(), smoke, window, cx));
        let focus = terminal.focus_handle(cx);
        let layout = DockLayout::tabs().panel_view(panel_handle(terminal), cx);
        dock.update(cx, |dock, cx| dock.set_center(layout, window, cx));
        self.active = self.tabs.len();
        self.tabs.push(WorkspaceTab {
            dock,
            profile,
            last_focus: Some(focus.clone()),
        });
        self.reveal_active_tab();
        focus.focus(window, cx);
        cx.notify();
    }

    fn remove_ssh_login(&mut self, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        let choice = window.prompt(
            PromptLevel::Warning,
            &format!("Remove SSH login {}?", profile.name),
            Some(
                "This removes the profile and its saved credential. Open sessions stay connected.",
            ),
            &["Cancel", "Remove"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if !matches!(choice.await, Ok(1)) {
                return;
            }
            let _ = view.update(cx, |workspace, cx| {
                workspace.login_status = Some(match workspace.saved_logins.remove(&profile.id) {
                    Ok(()) => {
                        workspace.login_editor = None;
                        "SSH login removed".into()
                    }
                    Err(error) => format!("Could not remove SSH login: {error:#}").into(),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_import_notice(&mut self) {
        self.import_generation = self.import_generation.wrapping_add(1);
        self.import_notice = None;
        self._import_notice_timer = None;
    }

    fn toggle_profiles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles_open {
            self.remember_focus(window, cx);
        }
        self.profiles_open = !self.profiles_open;
        self.clear_import_notice();
        if self.profiles_open {
            self.profiles_focus.focus(window, cx);
            let workspace = cx.entity().downgrade();
            let target = window.window_handle();
            self._profiles_keys = Some(cx.intercept_keystrokes(move |event, window, cx| {
                let mods = event.keystroke.modifiers;
                if window.window_handle() == target
                    && event.keystroke.key == "tab"
                    && !mods.control
                    && !mods.alt
                    && !mods.platform
                {
                    let _ = workspace.update(cx, |workspace, cx| {
                        if workspace.profiles_open {
                            workspace.step_profile_focus(mods.shift, window, cx);
                            cx.stop_propagation();
                        }
                    });
                }
            }));
        } else {
            self._profiles_keys = None;
            self.login_editor = None;
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn import_ssh_logins(&mut self, openssh: bool, window: &Window, cx: &mut Context<Self>) {
        self.clear_import_notice();
        let generation = self.import_generation;
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(
                if openssh {
                    "Choose a trusted OpenSSH config file"
                } else {
                    "Choose original Tabby config.yaml"
                }
                .into(),
            ),
        });
        let executor = cx.background_executor().clone();
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = async {
                let Some(path) = selection.await??.and_then(|paths| paths.into_iter().next()) else { return Ok(None) };
                let import = executor.spawn(async move {
                    if openssh { openssh_import::read(&path) } else { legacy_ssh::read(&path) }
                }).await?;
                let shells = import.logins.iter().filter(|profile| matches!(&profile.transport,
                    Transport::Ssh(ssh) if ssh.proxy_command.as_ref().is_some_and(|command| command.shell.is_some())
                )).count();
                if shells > 0 {
                    let prompt = cx.update(|window, cx| window.prompt(
                        PromptLevel::Warning,
                        &format!("Import {shells} SSH profiles that run shell commands?"),
                        Some("Relay will run those ProxyCommands when you connect. Import them only from a config you trust."),
                        &["Cancel", "Import"],
                        cx,
                    ))?;
                    if !matches!(prompt.await, Ok(1)) { return Ok(None); }
                }
                Ok::<_, anyhow::Error>(Some(import))
            }.await;
            let _ = cx.update(|_, cx| view.update(cx, |workspace, cx| {
                let message = match result {
                    Ok(Some(import)) => match import.save(&mut workspace.saved_logins) {
                        Ok(summary) => summary,
                        Err(error) => format!("Could not save imported logins: {error:#}"),
                    },
                    Ok(None) => return,
                    Err(error) => format!("Could not import SSH logins: {error:#}"),
                };
                if workspace.profiles_open && workspace.import_generation == generation {
                    workspace.import_notice = Some(message.into());
                    let delay = cx.background_executor().timer(Duration::from_secs(8));
                    workspace._import_notice_timer = Some(cx.spawn(async move |view, cx| {
                        delay.await;
                        let _ = view.update(cx, |workspace, cx| {
                            if workspace.import_generation == generation {
                                workspace.import_notice = None;
                                cx.notify();
                            }
                        });
                    }));
                }
                cx.notify();
            }));
        }).detach();
    }

    fn watch(path: PathBuf, cx: &mut Context<Self>) -> Task<()> {
        let executor = cx.background_executor().clone();
        cx.spawn(async move |workspace, cx| {
            let mut stamp = None;
            loop {
                executor.timer(Duration::from_secs(1)).await;
                let path = path.clone();
                let current = executor
                    .spawn(async move {
                        let metadata = std::fs::metadata(&path).ok();
                        let current = metadata
                            .and_then(|metadata| Some((metadata.modified().ok()?, metadata.len())));
                        if current == stamp {
                            return None;
                        }
                        Some((current, Profiles::load(&path)))
                    })
                    .await;
                let Some((current, result)) = current else {
                    continue;
                };
                stamp = current;
                if workspace
                    .update(cx, |workspace, cx| {
                        match result {
                            Ok(profiles) => {
                                workspace.profiles = profiles;
                                workspace.config_status = None;
                            }
                            Err(error) => {
                                workspace.config_status = Some(format!("Profiles: {error}").into())
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }
}

impl Workspace {
    fn quick_launch_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let workspace = cx.entity().downgrade();
        let mut profiles: Vec<_> = self
            .profiles
            .profiles
            .iter()
            .chain(&self.saved_logins.profiles)
            .cloned()
            .collect();
        for shell in quick_shells() {
            if !profiles.iter().any(|profile| profile.name == shell.name) {
                profiles.push(shell.clone());
            }
        }
        Button::new("quick-launch")
            .ghost()
            .small()
            .icon(Icon::default().path("icons/square-terminal.svg"))
            .tooltip("Open a shell or SSH profile")
            .accessibility_label("Quick launch profiles")
            .dropdown_menu(move |menu, window, cx| {
                let menu = Self::shell_menu_items(menu, &profiles, &workspace, None);
                let terminal_focus = window.focused(cx);
                let right_focus = terminal_focus.clone();
                let right_profiles = profiles.clone();
                let right_workspace = workspace.clone();
                let down_profiles = profiles.clone();
                let down_workspace = workspace.clone();
                menu.submenu("Split right", window, cx, move |menu, _, _| {
                    Self::shell_menu_items(
                        menu,
                        &right_profiles,
                        &right_workspace,
                        Some((Placement::Right, right_focus.clone())),
                    )
                })
                .submenu("Split down", window, cx, move |menu, _, _| {
                    Self::shell_menu_items(
                        menu,
                        &down_profiles,
                        &down_workspace,
                        Some((Placement::Bottom, terminal_focus.clone())),
                    )
                })
            })
    }

    fn shell_menu_items(
        mut menu: PopupMenu,
        profiles: &[Profile],
        workspace: &WeakEntity<Self>,
        split: Option<(Placement, Option<FocusHandle>)>,
    ) -> PopupMenu {
        for profile in profiles {
            let profile = profile.clone();
            let workspace = workspace.clone();
            let split = split.clone();
            menu = menu.item(
                PopupMenuItem::new(profile.name.clone())
                    .icon(appearance::profile_icon(&profile.transport))
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |workspace, cx| {
                            if let Some((_, Some(focus))) = &split {
                                focus.focus(window, cx);
                            }
                            workspace.open(
                                profile.clone(),
                                split.as_ref().map(|(placement, _)| *placement),
                                window,
                                cx,
                            );
                        });
                    }),
            );
        }
        menu
    }

    fn tab_switcher(&self, button: Button, cx: &Context<Self>) -> impl IntoElement {
        let workspace = cx.entity().downgrade();
        let active = self.active;
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| (tab.dock.entity_id(), tab.profile.name.clone()))
            .collect();
        button
            .disabled(tabs.is_empty())
            .dropdown_menu(move |mut menu, _, _| {
                for (index, (id, title)) in tabs.iter().enumerate() {
                    let id = *id;
                    let workspace = workspace.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{}  {}", index + 1, title))
                            .checked(index == active)
                            .on_click(move |_, window, cx| {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    if let Some(index) = workspace
                                        .tabs
                                        .iter()
                                        .position(|tab| tab.dock.entity_id() == id)
                                    {
                                        if workspace.profiles_open {
                                            workspace.toggle_profiles(window, cx);
                                        }
                                        workspace.select_tab(index, window, cx);
                                    }
                                });
                            }),
                    );
                }
                menu.scrollable(true)
            })
    }

    fn title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tabs = div()
            .id("shared-tabs")
            .flex()
            .h_full()
            .min_w_0()
            .flex_shrink(1.)
            .max_w((window.viewport_size().width - px(330.)).max(px(0.)))
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll);
        for (index, tab) in self.tabs.iter().enumerate() {
            let id = tab.dock.entity_id();
            let active = index == self.active;
            tabs = tabs.child(
                div()
                    .id(("workspace-tab", id))
                    .group("workspace-tab")
                    .relative()
                    .flex()
                    .items_center()
                    .occlude()
                    .h_full()
                    .flex_none()
                    .max_w(px(180.))
                    .px_2()
                    .gap_1()
                    .border_r_1()
                    .border_color(rgb(0x2a2d37))
                    .text_sm()
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(|style| style.bg(cx.theme().secondary_hover))
                    .focus_visible(|style| style.border_b_2().border_color(cx.theme().ring))
                    .text_color(if active {
                        cx.theme().tab_active_foreground
                    } else {
                        cx.theme().tab_foreground
                    })
                    .when(active, |tab| {
                        tab.bg(rgb(0x151922)).child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .h(px(2.))
                                .bg(cx.theme().ring),
                        )
                    })
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_drag(
                        DraggedTab(id, tab.profile.name.clone()),
                        |drag, _, _, cx| cx.new(|_| drag.clone()),
                    )
                    .drag_over::<DraggedTab>(|style, _, _, cx| style.bg(cx.theme().secondary_hover))
                    .on_drop(cx.listener(move |workspace, drag: &DraggedTab, _, cx| {
                        workspace.move_tab(drag.0, index, cx);
                    }))
                    .on_click(cx.listener(move |workspace, _, window, cx| {
                        workspace.select_tab(index, window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |workspace, _, window, cx| {
                            workspace.close_tab(index, window, cx)
                        }),
                    )
                    .child(div().size(px(5.)).flex_none().rounded_full().bg(
                        match tab.profile.transport {
                            Transport::Ssh(_) => rgb(0x7dd3b0),
                            _ => rgb(0x858fa5),
                        },
                    ))
                    .child(
                        appearance::profile_icon(&tab.profile.transport)
                            .size(px(13.))
                            .flex_none(),
                    )
                    .child(div().min_w_0().truncate().child(tab.profile.name.clone()))
                    .child(
                        div()
                            .flex_none()
                            .opacity(if active { 1. } else { 0. })
                            .group_hover("workspace-tab", |style| style.opacity(1.))
                            .child(
                                Button::new(("close-workspace-tab", index))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::default().path("relay/close.svg"))
                                    .tab_stop(active)
                                    .tooltip("Close tab")
                                    .accessibility_label("Close tab")
                                    .on_click(cx.listener(move |workspace, _, window, cx| {
                                        cx.stop_propagation();
                                        workspace.close_tab(index, window, cx);
                                    })),
                            ),
                    ),
            );
        }
        let button = |id, label: &'static str, icon: Icon| {
            Button::new(id)
                .ghost()
                .small()
                .icon(icon)
                .tooltip(label)
                .accessibility_label(label)
        };
        TitleBar::new().h(px(34.)).pl_0().bg(rgb(0x20232b)).child(
            div()
                .flex()
                .items_center()
                .size_full()
                .min_w_0()
                .child(tabs)
                .child(
                    div()
                        .id("workspace-controls")
                        .occlude()
                        .h_full()
                        .flex()
                        .items_center()
                        .flex_none()
                        .gap_1()
                        .px_2()
                        .child(
                            button(
                                "new-tab",
                                "New tab",
                                Icon::default().path(appearance::NEW_TAB),
                            )
                            .on_click(cx.listener(
                                |workspace, _, window, cx| {
                                    workspace.open(
                                        workspace.profiles.default_profile().clone(),
                                        None,
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        )
                        .child(self.quick_launch_menu(cx))
                        .child(self.tab_switcher(
                            button(
                                "all-tabs",
                                "Show all tabs",
                                Icon::new(IconName::ChevronDown),
                            ),
                            cx,
                        )),
                )
                .child(
                    div()
                        .id("titlebar-drag-region")
                        .flex_1()
                        .min_w(px(12.))
                        .h_full()
                        .window_control_area(WindowControlArea::Drag),
                )
                .child(
                    div()
                        .id("split-controls")
                        .occlude()
                        .h_full()
                        .flex()
                        .items_center()
                        .flex_none()
                        .gap_1()
                        .px_2()
                        .child(
                            button(
                                "profiles",
                                "Profiles & settings",
                                Icon::new(IconName::Settings),
                            )
                            .on_click(cx.listener(
                                |workspace, _, window, cx| {
                                    workspace.toggle_profiles(window, cx);
                                },
                            )),
                        )
                        .child(
                            button(
                                "split-right",
                                "Split right",
                                Icon::new(IconName::PanelRight),
                            )
                            .on_click(cx.listener(
                                |workspace, _, window, cx| {
                                    workspace.open(
                                        workspace.profiles.default_profile().clone(),
                                        Some(Placement::Right),
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        )
                        .child(
                            button("split-down", "Split down", Icon::new(IconName::PanelBottom))
                                .on_click(cx.listener(|workspace, _, window, cx| {
                                    workspace.open(
                                        workspace.profiles.default_profile().clone(),
                                        Some(Placement::Bottom),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
    }
}

impl Workspace {
    fn step_profile_focus(&self, backward: bool, window: &mut Window, cx: &mut App) {
        if let Some(editor) = self.login_editor.as_ref().filter(|editor| editor.ec2) {
            let mut fields: Vec<_> = [0, 1, 2, 3, 5]
                .into_iter()
                .map(|index| editor.fields[index].focus_handle(cx))
                .collect();
            fields.push(editor.passphrase.focus_handle(cx));
            fields.push(self.profiles_advanced_focus.clone());
            if editor.advanced && editor.require_known_hosts {
                fields.push(editor.fields[4].focus_handle(cx));
            }
            fields.push(self.profiles_save_focus.clone());
            fields.push(self.profiles_cancel_focus.clone());
            let current = window
                .focused(cx)
                .and_then(|current| fields.iter().position(|field| field == &current));
            let index = match (current, backward) {
                (Some(index), false) => (index + 1) % fields.len(),
                (Some(index), true) => (index + fields.len() - 1) % fields.len(),
                (None, false) => 0,
                (None, true) => fields.len() - 1,
            };
            fields[index].focus(window, cx);
        } else {
            if backward {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            if !self.profiles_focus.contains_focused(window, cx) {
                self.profiles_focus.focus(window, cx);
                if !backward {
                    window.focus_next(cx);
                }
            }
        }
    }

    fn edit_login(&mut self, editor: LoginEditor, window: &mut Window, cx: &mut Context<Self>) {
        let focus = editor.fields[0].focus_handle(cx);
        self.login_editor = Some(editor);
        self.login_status = None;
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn connection_row(
        &self,
        profile: &Profile,
        managed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let profile = profile.clone();
        let open = profile.clone();
        let mut row = div()
            .flex()
            .items_center()
            .gap_1()
            .rounded_md()
            .bg(rgb(0x252830))
            .child(
                Button::new(SharedString::from(format!("connect-{}", profile.id)))
                    .ghost()
                    .small()
                    .flex_1()
                    .min_w_0()
                    .justify_start()
                    .icon(appearance::profile_icon(&profile.transport))
                    .label(profile.name.clone())
                    .tooltip("Open in a new tab")
                    .on_click(cx.listener(move |workspace, _, window, cx| {
                        workspace.toggle_profiles(window, cx);
                        workspace.open(open.clone(), None, window, cx);
                    })),
            );

        if let Transport::Ssh(ssh) = &profile.transport {
            let password = ssh.password_prompt;
            let passphrase = ssh.key_passphrase_store(&profile.id).is_some();
            if managed || password || passphrase {
                let workspace = cx.entity().downgrade();
                row = row.child(
                    Button::new(SharedString::from(format!(
                        "connection-options-{}",
                        profile.id
                    )))
                    .ghost()
                    .small()
                    .flex_none()
                    .icon(Icon::default().path("relay/tab-options.svg"))
                    .tooltip("Connection actions")
                    .accessibility_label(format!("Actions for {}", profile.name))
                    .dropdown_menu(move |mut menu, _, _| {
                        if managed {
                            let edit = profile.clone();
                            let target = workspace.clone();
                            menu = menu.item(PopupMenuItem::new("Edit login").on_click(
                                move |_, window, cx| {
                                    let _ = target.update(cx, |workspace, cx| {
                                        let editor =
                                            LoginEditor::new(Some(edit.clone()), window, cx);
                                        workspace.edit_login(editor, window, cx);
                                    });
                                },
                            ));
                        }
                        for (enabled, is_password, label, cleared) in [
                            (
                                password,
                                true,
                                "Forget saved password",
                                "Saved SSH password cleared",
                            ),
                            (
                                passphrase,
                                false,
                                "Forget key passphrase",
                                "Saved key passphrase cleared",
                            ),
                        ] {
                            if !enabled {
                                continue;
                            }
                            let target = workspace.clone();
                            let profile = profile.clone();
                            menu =
                                menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                    let _ = target.update(cx, |workspace, cx| {
                                    let Transport::Ssh(ssh) = &profile.transport else {
                                        return;
                                    };
                                    let credential = if is_password {
                                        Some(ssh.password_store(&profile.id))
                                    } else {
                                        ssh.key_passphrase_store(&profile.id)
                                    };
                                    if let Some(credential) = credential {
                                        workspace.login_status = Some(match credential.forget() {
                                            Ok(()) => cleared.into(),
                                            Err(error) => format!(
                                                "Could not clear saved credential: {error:#}"
                                            )
                                            .into(),
                                        });
                                        cx.notify();
                                    }
                                });
                                }));
                        }
                        if managed {
                            let remove = profile.clone();
                            let target = workspace.clone();
                            menu =
                                menu.separator()
                                    .item(PopupMenuItem::new("Remove login").on_click(
                                        move |_, window, cx| {
                                            let _ = target.update(cx, |workspace, cx| {
                                                workspace.remove_ssh_login(
                                                    remove.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ));
                        }
                        menu
                    }),
                );
            }
        }
        row.into_any_element()
    }

    #[inline(never)]
    fn profile_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut drawer = div()
            .id("profile-dialog-content")
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .gap_2()
            .p_4();
        if self.login_editor.is_none() {
            let workspace = cx.entity().downgrade();
            drawer = drawer.child(
                div().flex().justify_end().child(
                    Button::new("add-connection")
                        .small()
                        .icon(Icon::default().path(appearance::NEW_TAB))
                        .label("Add connection")
                        .disabled(!self.logins_writable)
                        .dropdown_menu(move |mut menu, _, _| {
                            for (label, ec2) in [("SSH login", false), ("EC2 SSH login", true)] {
                                let target = workspace.clone();
                                menu = menu.item(PopupMenuItem::new(label).on_click(
                                    move |_, window, cx| {
                                        let _ = target.update(cx, |workspace, cx| {
                                            let editor = if ec2 {
                                                LoginEditor::new_ec2(window, cx)
                                            } else {
                                                LoginEditor::new(None, window, cx)
                                            };
                                            workspace.edit_login(editor, window, cx);
                                        });
                                    },
                                ));
                            }
                            menu = menu.separator();
                            for (label, openssh) in [
                                ("Import from Tabby", false),
                                ("Import OpenSSH config", true),
                            ] {
                                let target = workspace.clone();
                                menu = menu.item(PopupMenuItem::new(label).on_click(
                                    move |_, window, cx| {
                                        let _ = target.update(cx, |workspace, cx| {
                                            workspace.import_ssh_logins(openssh, window, cx)
                                        });
                                    },
                                ));
                            }
                            menu
                        }),
                ),
            );
        }
        if let Some(notice) = &self.import_notice {
            drawer = drawer.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().text_sm().child(notice.clone()))
                    .child(
                        Button::new("dismiss-import-notice")
                            .ghost()
                            .icon(Icon::default().path("relay/close.svg"))
                            .tooltip("Dismiss import message")
                            .accessibility_label("Dismiss import message")
                            .on_click(cx.listener(|workspace, _, _, cx| {
                                workspace.clear_import_notice();
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(status) = &self.login_status {
            drawer = drawer.child(div().text_sm().child(status.clone()));
        }
        if let Some(editor) = &self.login_editor {
            if editor.ec2 {
                drawer = drawer.child(self.ec2_key_form(editor, cx));
            } else {
                for (label, input) in LOGIN_FIELDS.iter().zip(&editor.fields) {
                    drawer = drawer
                        .child(div().text_xs().child(*label))
                        .child(Input::new(input));
                }
                drawer = drawer
                    .child(
                        Checkbox::new("ssh-login-agent")
                            .disabled(editor.iam)
                            .label("Use SSH agent")
                            .checked(editor.agent)
                            .on_click(cx.listener(|view, checked, _, cx| {
                                if let Some(editor) = &mut view.login_editor {
                                    editor.agent = *checked;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("ssh-login-interactive")
                            .disabled(editor.iam)
                            .label("Keyboard-interactive")
                            .checked(editor.interactive)
                            .on_click(cx.listener(|view, checked, _, cx| {
                                if let Some(editor) = &mut view.login_editor {
                                    editor.interactive = *checked;
                                }
                                cx.notify();
                            })),
                    )
                    .when(editor.agent, |drawer| {
                        drawer.child(
                            Checkbox::new("ssh-login-pageant")
                                .disabled(editor.iam)
                                .label("Use Pageant")
                                .checked(editor.pageant)
                                .on_click(cx.listener(|view, checked, _, cx| {
                                    if let Some(editor) = &mut view.login_editor {
                                        editor.pageant = *checked;
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .when(editor.interactive, |drawer| {
                        drawer.child(
                            Checkbox::new("ssh-login-password-first")
                                .disabled(editor.iam)
                                .label("Send a password first")
                                .checked(editor.password_first)
                                .on_click(cx.listener(|view, checked, _, cx| {
                                    if let Some(editor) = &mut view.login_editor {
                                        editor.password_first = *checked;
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Checkbox::new("ssh-login-agent-forward")
                            .label("Forward local agent")
                            .checked(editor.agent_forward)
                            .on_click(cx.listener(|view, checked, _, cx| {
                                if let Some(editor) = &mut view.login_editor {
                                    editor.agent_forward = *checked;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("ssh-login-share")
                            .label("Reuse SSH connection")
                            .checked(editor.reuse_session)
                            .on_click(cx.listener(|view, checked, _, cx| {
                                if let Some(editor) = &mut view.login_editor {
                                    editor.reuse_session = *checked;
                                }
                                cx.notify();
                            })),
                    );
            }
            drawer = drawer
                .child(
                    Button::new("save-ssh-login")
                        .track_focus(&self.profiles_save_focus)
                        .label("Save login")
                        .on_click(cx.listener(|view, _, window, cx| {
                            let Some(editor) = &view.login_editor else {
                                return;
                            };
                            match editor.save(&mut view.saved_logins, cx) {
                                Ok(()) => {
                                    view.login_editor = None;
                                    view.profiles_focus.focus(window, cx);
                                    view.login_status = Some("SSH login saved".into());
                                }
                                Err(error) => view.login_status = Some(format!("{error:#}").into()),
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("cancel-ssh-login")
                        .track_focus(&self.profiles_cancel_focus)
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.login_editor = None;
                            view.profiles_focus.focus(window, cx);
                            view.login_status = None;
                            cx.notify();
                        })),
                );
        }
        if self.login_editor.is_none() {
            let mut connections = self
                .profiles
                .profiles
                .iter()
                .filter(|profile| !matches!(profile.transport, Transport::Local { .. }))
                .map(|profile| (false, profile))
                .chain(
                    self.saved_logins
                        .profiles
                        .iter()
                        .map(|profile| (true, profile)),
                )
                .peekable();
            if connections.peek().is_none() {
                drawer = drawer.child(
                    div()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("No saved connections"),
                );
            }
            for (managed, profile) in connections {
                drawer = drawer.child(self.connection_row(profile, managed, cx));
            }
            if self.layout_path.is_some() {
                drawer = drawer.child(
                    Button::new("profile-save-workspace")
                        .small()
                        .ghost()
                        .label("Save workspace layout")
                        .disabled(self.saving)
                        .on_click(cx.listener(|workspace, _, _, cx| workspace.save(cx))),
                );
            }
        }
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .flex_none()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(
                if self.login_editor.is_some() {
                    "SSH connection"
                } else {
                    "Connections"
                },
            ))
            .child(
                Button::new("close-profile-dialog")
                    .ghost()
                    .small()
                    .icon(Icon::default().path("relay/close.svg"))
                    .tooltip_with_action(
                        "Close connections",
                        &DismissProfiles,
                        Some("ProfilesDialog"),
                    )
                    .accessibility_label("Close connections")
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.toggle_profiles(window, cx)
                    })),
            );
        div()
            .id("profile-modal-layer")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("profile-modal-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(black().opacity(0.55))
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.toggle_profiles(window, cx)
                    })),
            )
            .child(
                div()
                    .id("profile-modal")
                    .key_context("ProfilesDialog")
                    .track_focus(&self.profiles_focus)
                    .tab_group()
                    .occlude()
                    .on_action(cx.listener(|workspace, _: &DismissProfiles, window, cx| {
                        workspace.toggle_profiles(window, cx)
                    }))
                    .w(px(if self.login_editor.is_some() {
                        510.
                    } else {
                        420.
                    }))
                    .max_w(relative(0.92))
                    .max_h(relative(0.85))
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .rounded_xl()
                    .shadow_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .child(header)
                    .child(drawer),
            )
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        if self.tab_viewport_width.replace(width) != Some(width) {
            self.reveal_active_tab();
        }
        let mut root =
            div()
                .id("workspace")
                .key_context("Workspace")
                .flex()
                .flex_col()
                .size_full()
                .bg(cx.theme().background)
                .text_color(cx.theme().foreground)
                .on_action(cx.listener(|this, _: &NewTab, window, cx| {
                    this.open(this.profiles.default_profile().clone(), None, window, cx);
                }))
                .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                    this.open(
                        this.profiles.default_profile().clone(),
                        Some(Placement::Right),
                        window,
                        cx,
                    );
                }))
                .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                    this.open(
                        this.profiles.default_profile().clone(),
                        Some(Placement::Bottom),
                        window,
                        cx,
                    );
                }))
                .on_action(cx.listener(|this, _: &ToggleProfiles, window, cx| {
                    this.toggle_profiles(window, cx);
                }))
                .on_action(cx.listener(|this, _: &SaveWorkspace, _, cx| this.save(cx)))
                .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                    this.close_tab(this.active, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ClosePane, window, cx| {
                    this.close_pane(window, cx);
                }))
                .child(self.title_bar(window, cx));
        if let Some(status) = &self.config_status {
            root = root.child(div().px_2().child(status.clone()));
        }
        if let Some(status) = &self.layout_status {
            root = root.child(div().px_2().child(status.clone()));
        }
        let mut body = div()
            .flex()
            .size_full()
            .flex_1()
            .min_h_0()
            .overflow_hidden();
        body = body.child(
            div()
                .flex_1()
                .min_w_0()
                .size_full()
                .children(self.tabs.get(self.active).map(|tab| tab.dock.clone())),
        );
        root = root.relative().child(body);
        if self.profiles_open {
            root = root.child(self.profile_modal(cx));
        }
        root
    }
}

fn workspace_smoke_test(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> gpui_kit::Result<()> {
    let profile = workspace.profiles.default_profile().clone();
    workspace.open(profile.clone(), None, window, cx);
    let second_shell = quick_shells()
        .iter()
        .find(|profile| profile.id == "builtin-powershell")
        .unwrap_or(&profile);
    workspace.open(second_shell.clone(), Some(Placement::Right), window, cx);
    workspace.open(profile.clone(), Some(Placement::Bottom), window, cx);
    let shape = |workspace: &Workspace, cx: &App| {
        workspace
            .tabs
            .iter()
            .map(|tab| {
                let mut shape = (0, false, false);
                if let Some(tree) = tab.dock.read(cx).layout(DockPlacement::Center) {
                    tree.root().walk(&mut |node| match node.kind() {
                        PaneRef::Tabs { panels, .. } => shape.0 += panels.len(),
                        PaneRef::Split { axis, children, .. } if children.len() > 1 => {
                            shape.1 |= axis == Axis::Horizontal;
                            shape.2 |= axis == Axis::Vertical;
                        }
                        PaneRef::Split { .. } => {}
                    });
                }
                shape
            })
            .collect::<Vec<_>>()
    };
    let expected = [(1, false, false), (3, true, true)];
    if shape(workspace, cx) != expected {
        return Err(std::io::Error::other(format!(
            "Unexpected tab/pane shape: {:?}",
            shape(workspace, cx)
        ))
        .into());
    }
    workspace.select_tab(0, window, cx);
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("layout.json");
    write_layout(&path, &workspace.snapshot(cx))?;
    workspace.restore(serde_json::from_slice(&std::fs::read(&path)?)?, window, cx)?;
    if workspace.active != 0 || shape(workspace, cx) != expected {
        return Err(
            std::io::Error::other("Tab selection or split geometry failed to restore").into(),
        );
    }
    workspace.select_tab(1, window, cx);
    for remaining in [2, 1] {
        workspace.close_pane(window, cx);
        let current = shape(workspace, cx);
        anyhow::ensure!(
            current.len() == 2 && current[0] == expected[0] && current[1].0 == remaining,
            "Closing a pane changed another tab or left the wrong number of panes: {current:?}"
        );
        let tab = &workspace.tabs[1];
        anyhow::ensure!(
            tab.last_focus
                .as_ref()
                .is_some_and(|focus| focus.is_focused(window)),
            "Focus did not move to a surviving pane"
        );
    }
    workspace.close_pane(window, cx);
    anyhow::ensure!(
        shape(workspace, cx) == expected[..1],
        "Closing the last pane did not remove its tab"
    );
    println!("GPUI pane closure, split collapse, and focus passed");
    workspace.toggle_profiles(window, cx);
    workspace.import_notice = Some("Prior import result".into());
    let previous_generation = workspace.import_generation;
    workspace.toggle_profiles(window, cx);
    workspace.toggle_profiles(window, cx);
    anyhow::ensure!(
        workspace.import_notice.is_none() && workspace.import_generation != previous_generation,
        "Reopening Profiles retained a stale import result"
    );
    let editor = LoginEditor::new_ec2(window, cx);
    anyhow::ensure!(editor.fields[2].read(cx).value() == "ubuntu");
    let key = directory.path().join("ec2-fixture.pem");
    for (index, value) in [
        (0, "EC2 fixture".to_string()),
        (1, "ec2.fixture.invalid".to_string()),
        (5, key.display().to_string()),
    ] {
        editor.fields[index].update(cx, |field, cx| field.set_value(value, window, cx));
    }
    let profile = editor.profile(cx)?;
    let Transport::Ssh(ssh) = profile.transport else {
        anyhow::bail!("EC2 setup must use native SSH");
    };
    let ssh = ssh.connection_options(&profile.id)?;
    anyhow::ensure!(
        ssh.user == "ubuntu"
            && ssh.port == 22
            && ssh.identity_file.as_ref() == Some(&key)
            && ssh.tofu_directory.is_some()
    );
    let mut editor = editor;
    editor.require_known_hosts = true;
    anyhow::ensure!(editor.profile(cx).is_err());
    let known_hosts = directory.path().join("known_hosts");
    editor.fields[4].update(cx, |field, cx| {
        field.set_value(known_hosts.display().to_string(), window, cx)
    });
    let profile = editor.profile(cx)?;
    let reopened = LoginEditor::new(Some(profile.clone()), window, cx);
    anyhow::ensure!(reopened.ec2 && reopened.require_known_hosts);
    let Transport::Ssh(ssh) = profile.transport else {
        anyhow::bail!("Expected SSH profile");
    };
    let options = ssh.connection_options(&profile.id)?;
    anyhow::ensure!(
        options.known_hosts.as_ref() == Some(&known_hosts) && options.tofu_directory.is_none()
    );
    Ok(())
}

fn check_visible_active_tab(
    workspace: &Workspace,
    window: &Window,
    expected_width: Pixels,
) -> bool {
    let scroll = &workspace.tab_scroll;
    let viewport = scroll.bounds();
    let offset = scroll.offset().x;
    let width = window.viewport_size().width;
    let visible = scroll.bounds_for_item(workspace.active).is_some_and(|tab| {
        tab.left() + offset >= viewport.left() - px(1.)
            && tab.right() + offset <= viewport.right() + px(1.)
    });
    let resized = (width - expected_width).abs() <= px(2.);
    println!(
        "GPUI tab layout at {:?}, {:.0}% scaling: active tab visible = {visible}, expected width = {resized}",
        width,
        window.scale_factor() * 100.
    );
    visible && resized
}

fn main() {
    if std::env::args_os().any(|arg| arg == "--check-saved-logins") {
        match SavedLogins::load() {
            Ok(logins) => println!("Loaded {} saved SSH profiles", logins.profiles.len()),
            Err(error) => {
                eprintln!("Saved SSH logins: {error:#}");
                std::process::exit(1);
            }
        }
        return;
    }
    let split = std::env::args().any(|arg| arg == "--split");
    let smoke = std::env::args().any(|arg| arg == "--smoke");
    let workspace_smoke = std::env::args().any(|arg| arg == "--workspace-smoke");
    let config_path = (!smoke && !workspace_smoke)
        .then(|| {
            std::env::args_os()
                .skip_while(|arg| arg != "--profiles")
                .nth(1)
                .map(PathBuf::from)
        })
        .flatten();
    let layout_path = (!smoke && !workspace_smoke)
        .then(|| {
            std::env::args_os()
                .skip_while(|arg| arg != "--workspace")
                .nth(1)
                .map(PathBuf::from)
        })
        .flatten();
    let (profiles, config_status) = match config_path.as_ref().map(|path| Profiles::load(path)) {
        Some(Ok(profiles)) => (profiles, None),
        Some(Err(error)) => (
            Profiles::default(),
            Some(format!("Profiles: {error}").into()),
        ),
        None => (Profiles::default(), None),
    };
    let (saved_logins, login_status, logins_writable) = if smoke || workspace_smoke {
        (SavedLogins::default(), None, false)
    } else {
        match SavedLogins::load() {
            Ok(logins) => (logins, None, true),
            Err(error) => (
                SavedLogins::default(),
                Some(format!("Saved SSH logins: {error:#}").into()),
                false,
            ),
        }
    };
    gpui_kit::application()
        .with_assets(appearance::Assets)
        .run(move |cx| {
            gpui_component::init(cx);
            sftp_menu::init(cx);
            appearance::install(cx);
            cx.bind_keys([
                KeyBinding::new("ctrl-shift-c", CopySelection, Some("Terminal")),
                KeyBinding::new("ctrl-shift-v", Paste, Some("Terminal")),
                KeyBinding::new("ctrl-f", Find, Some("Terminal")),
                KeyBinding::new("ctrl-shift-f", Find, Some("Terminal")),
                KeyBinding::new("escape", DismissSearch, Some("TerminalSearch")),
                KeyBinding::new("escape", DismissProfiles, Some("ProfilesDialog")),
                KeyBinding::new("ctrl-shift-q", Quit, None),
                KeyBinding::new("ctrl-shift-t", NewTab, Some("Workspace")),
                KeyBinding::new("ctrl-shift-d", SplitRight, Some("Workspace")),
                KeyBinding::new("ctrl-alt-shift-d", SplitDown, Some("Workspace")),
                KeyBinding::new("ctrl-shift-p", ToggleProfiles, Some("Workspace")),
                KeyBinding::new("ctrl-shift-s", SaveWorkspace, Some("Workspace")),
                KeyBinding::new("ctrl-shift-w", CloseTab, Some("Workspace")),
                KeyBinding::new("ctrl-alt-shift-w", ClosePane, Some("Workspace")),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            if smoke || workspace_smoke {
                let timeout = cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(12));
                cx.spawn(async move |cx| {
                    timeout.await;
                    eprintln!("GPUI smoke check timed out");
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Relay".into()),
                    ..TitleBar::title_bar_options()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1070.), px(700.)),
                    cx,
                ))),
                window_min_size: Some(size(px(490.), px(300.))),
                ..TitleBar::window_options()
            };
            // Kit wraps the workspace in gpui-base's Root, shared by the components.
            gpui_kit::open_window(options, cx, move |window, cx| {
                #[cfg(windows)]
                if let Err(error) = explorer_drop::install(window, cx) {
                    eprintln!("Could not register native Explorer drops: {error:#}");
                }
                let mut startup_profiles = profiles.clone();
                startup_profiles
                    .profiles
                    .extend(saved_logins.profiles.iter().cloned());
                startup_profiles
                    .profiles
                    .extend(quick_shells().iter().cloned());
                register_panel(cx, "TabbyTerminal", move |context, window, cx| {
                    let mut profile = match context.info() {
                        PanelInfo::Panel(value) => value
                            .as_str()
                            .and_then(|id| startup_profiles.profiles.iter().find(|p| p.id == id)),
                        _ => None,
                    }
                    .cloned()
                    .unwrap_or_else(|| Profiles::default().default_profile().clone());
                    profile.resolve_route(startup_profiles.profiles.iter());
                    panel_handle(cx.new(|cx| TerminalView::new(profile, false, window, cx)))
                });
                let workspace = cx.new(|cx| Workspace {
                    tabs: Vec::new(),
                    active: 0,
                    tab_scroll: ScrollHandle::new(),
                    tab_viewport_width: None,
                    profiles,
                    config_status,
                    profiles_open: false,
                    profiles_focus: cx.focus_handle(),
                    _profiles_keys: None,
                    profiles_advanced_focus: cx.focus_handle().tab_stop(true),
                    profiles_save_focus: cx.focus_handle().tab_stop(true),
                    profiles_cancel_focus: cx.focus_handle().tab_stop(true),
                    saved_logins,
                    login_editor: None,
                    login_status,
                    import_notice: None,
                    import_generation: 0,
                    _import_notice_timer: None,
                    logins_writable,
                    layout_path: layout_path.clone(),
                    layout_status: None,
                    saving: false,
                    _watch: config_path.map(|path| Workspace::watch(path, cx)),
                });
                workspace.update(cx, |workspace, cx| {
                    let restored = layout_path.as_ref().filter(|_| !split).is_some_and(|path| {
                        let result = std::fs::read(path).map_err(Into::into).and_then(|bytes| {
                            let saved =
                                serde_json::from_slice::<SavedWorkspace>(&bytes).or_else(|_| {
                                    serde_json::from_slice::<DockAreaState>(&bytes).map(|legacy| {
                                        legacy_workspace(
                                            legacy,
                                            &workspace.profiles.default_profile().id,
                                        )
                                    })
                                })?;
                            workspace.restore(saved, window, cx)
                        });
                        match result {
                            Ok(()) => true,
                            Err(error) => {
                                if !error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                                    error.kind() == std::io::ErrorKind::NotFound
                                }) {
                                    workspace.layout_status =
                                        Some(format!("Workspace: {error:#}").into());
                                }
                                false
                            }
                        }
                    });
                    if !restored {
                        let profile = workspace.profiles.default_profile().clone();
                        workspace.new_tab(profile.clone(), smoke, window, cx);
                        if split && !smoke && !workspace_smoke {
                            workspace.open(profile, Some(Placement::Right), window, cx);
                        }
                    }
                });
                if workspace_smoke {
                    let test_workspace = workspace.clone();
                    window.on_next_frame(move |window, cx| {
                        let outcome = test_workspace.update(cx, |workspace, cx| {
                            workspace_smoke_test(workspace, window, cx)
                        });
                        if let Err(error) = outcome {
                            eprintln!("GPUI workspace smoke test: {error}");
                            cx.quit();
                            return;
                        }
                        let (first, second) = test_workspace.update(cx, |workspace, cx| {
                            let profile = workspace.profiles.default_profile().clone();
                            for _ in 0..10 {
                                workspace.open(profile.clone(), None, window, cx);
                            }
                            if !workspace.profiles_open {
                                workspace.toggle_profiles(window, cx);
                            }
                            let editor = LoginEditor::new_ec2(window, cx);
                            let first = editor.fields[0].focus_handle(cx);
                            let second = editor.fields[1].focus_handle(cx);
                            workspace.login_editor = Some(editor);
                            (first, second)
                        });
                        window.on_next_frame(move |window, cx| {
                            let workspace = test_workspace.read(cx);
                            let scroll = &workspace.tab_scroll;
                            let visible = scroll.bounds_for_item(workspace.active).is_some_and(|tab| {
                                let viewport = scroll.bounds();
                                let offset = scroll.offset().x;
                                tab.left() + offset >= viewport.left() - px(1.)
                                    && tab.right() + offset <= viewport.right() + px(1.)
                                    && offset < px(0.)
                            });
                            if !visible {
                                eprintln!("GPUI tab overflow smoke failed: the active tab was clipped");
                                cx.quit();
                                return;
                            }
                            println!("GPUI tab overflow smoke passed: active tab fully visible");
                            first.focus(window, cx);
                            let key = |key| PlatformInput::KeyDown(KeyDownEvent {
                                keystroke: Keystroke::parse(key).expect("smoke keystroke"),
                                is_held: false,
                                prefer_character_input: false,
                            });
                            window.dispatch_event(key("tab"), cx);
                            let tab_moved = second.is_focused(window);
                            window.dispatch_event(key("shift-tab"), cx);
                            let returned = first.is_focused(window);
                            window.dispatch_event(key("escape"), cx);
                            if tab_moved && returned && !test_workspace.read(cx).profiles_open {
                                println!("GPUI workspace tabs, splits, and layout round-trip passed");
                                println!("GPUI profile modal Tab, Shift+Tab, and Esc passed");
                            } else {
                                eprintln!("GPUI profile modal focus smoke failed (Tab moved: {tab_moved}, Shift+Tab returned: {returned}, Esc closed: {})", !test_workspace.read(cx).profiles_open);
                                cx.quit();
                                return;
                            }
                            let narrow = px(620.);
                            window.resize(size(narrow, px(440.)));
                            window.on_next_frame(move |window, cx| {
                                if !check_visible_active_tab(test_workspace.read(cx), window, narrow) {
                                    eprintln!("GPUI narrow workspace smoke failed");
                                    cx.quit();
                                    return;
                                }
                                let wide = px(1190.);
                                test_workspace.update(cx, |workspace, cx| workspace.select_tab(0, window, cx));
                                window.resize(size(wide, px(650.)));
                                window.on_next_frame(move |window, cx| {
                                    if !check_visible_active_tab(test_workspace.read(cx), window, wide) {
                                        eprintln!("GPUI wide workspace smoke failed");
                                    }
                                    cx.quit();
                                });
                            });
                        });
                    });
                }
                workspace
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
