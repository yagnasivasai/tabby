use crate::profiles::Transport;
use gpui_kit::component::{Icon, Theme, ThemeMode, set_icon_resolver};
use gpui_kit::{App, AssetSource, Result, SharedString, px, rgb};
use std::borrow::Cow;
use tabby_terminal_core::Palette;

// Tabby Default, from tabby-terminal/src/colorSchemes.ts.
const BUNDLED_TERMINAL_FONT: &str = "SauceCodePro NF";

pub fn terminal_font(cx: &App) -> gpui_kit::Font {
    let face = gpui_kit::font(BUNDLED_TERMINAL_FONT);
    let text = cx.text_system();
    let id = text.resolve_font(&face);
    if text
        .get_font_for_id(id)
        .is_some_and(|resolved| resolved.family == face.family)
    {
        face
    } else {
        gpui_kit::font("Consolas")
    }
}
pub const TERMINAL_BACKGROUND: u32 = 0x171717;
const FOREGROUND: u32 = 0xcacaca;
const CURSOR: u32 = 0xbbbbbb;
const BAR: u32 = 0x0d0d0d;
const SURFACE: u32 = 0x1e1e1e;
const HOVER: u32 = 0x292929;
const BORDER: u32 = 0x323232;
const MUTED: u32 = 0xa4a4a4;
const BLUE: u32 = 0x5da9f6;

pub const LOGO: &str = "tabby/logo.png";
pub const NEW_TAB: &str = "tabby/plus.svg";
pub const PROFILES: &str = "tabby/profiles.svg";

const ASSETS: &[(&str, &[u8])] = &[
    (LOGO, include_bytes!("../../../build/icons/32x32.png")),
    ("tabby/git-bash.svg", include_bytes!("../../../tabby-electron/src/icons/git-bash.svg")),
    ("tabby/lock.svg", br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4m-4 4v2"/></svg>"#),
    (
        NEW_TAB,
        include_bytes!("../../../tabby-core/src/icons/plus.svg"),
    ),
    (
        PROFILES,
        include_bytes!("../../../tabby-core/src/icons/profiles.svg"),
    ),
    (
        "tabby/close.svg",
        include_bytes!("../../../tabby-core/src/icons/times.svg"),
    ),
    (
        "tabby/tab-options.svg",
        include_bytes!("../../../tabby-core/src/icons/tab-options.svg"),
    ),
    (
        "tabby/cmd.svg",
        include_bytes!("../../../tabby-electron/src/icons/cmd.svg"),
    ),
    (
        "tabby/powershell.svg",
        include_bytes!("../../../tabby-electron/src/icons/powershell.svg"),
    ),
    (
        "tabby/powershell-core.svg",
        include_bytes!("../../../tabby-electron/src/icons/powershell-core.svg"),
    ),
    (
        "tabby/serial.svg",
        include_bytes!("../../../tabby-serial/src/icons/serial.svg"),
    ),
];

gpui_kit::assets::icon_assets!(
    SftpIcons,
    [
        Clipboard, Download, FileUp, FolderPlus, FolderUp, Pencil, Trash,
    ]
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ASSETS.iter().find(|(name, _)| *name == path) {
            Some((_, bytes)) => Ok(Some(Cow::Borrowed(bytes))),
            None => Ok(gpui_kit::assets::Assets
                .load(path)?
                .or(SftpIcons.load(path)?)),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut assets = gpui_kit::assets::Assets.list(path)?;
        assets.extend(SftpIcons.list(path)?);
        assets.extend(
            ASSETS
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| (*name).into()),
        );
        Ok(assets)
    }
}

pub fn install(cx: &mut App) {
    if let Err(error) = cx
        .text_system()
        .add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../tabby-terminal/src/fonts/SourceCodePro.ttf"
        ))])
    {
        eprintln!("Could not load Tabby's terminal font: {error}");
    }
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        let colors = &mut theme.colors;
        colors.background = rgb(TERMINAL_BACKGROUND).into();
        colors.foreground = rgb(FOREGROUND).into();
        colors.title_bar = rgb(BAR).into();
        colors.title_bar_border = rgb(BORDER).into();
        colors.border = rgb(BORDER).into();
        colors.input = rgb(BORDER).into();
        colors.muted = rgb(SURFACE).into();
        colors.muted_foreground = rgb(MUTED).into();
        colors.accent = rgb(HOVER).into();
        colors.accent_foreground = rgb(FOREGROUND).into();
        colors.popover = rgb(SURFACE).into();
        colors.popover_foreground = rgb(FOREGROUND).into();
        colors.sidebar = rgb(SURFACE).into();
        colors.sidebar_border = rgb(BORDER).into();
        colors.sidebar_foreground = rgb(FOREGROUND).into();
        colors.secondary = rgb(SURFACE).into();
        colors.secondary_hover = rgb(HOVER).into();
        colors.secondary_active = rgb(BORDER).into();
        colors.secondary_foreground = rgb(FOREGROUND).into();
        colors.primary = rgb(BLUE).into();
        colors.primary_foreground = rgb(BAR).into();
        colors.ring = rgb(BLUE).into();
        colors.tab = rgb(BAR).into();
        colors.tab_bar = rgb(BAR).into();
        colors.tab_bar_segmented = rgb(BAR).into();
        colors.tab_active = rgb(TERMINAL_BACKGROUND).into();
        colors.tab_active_foreground = rgb(0xf1f1f1).into();
        colors.tab_foreground = rgb(MUTED).into();
        theme.radius = px(4.);
    });
    set_icon_resolver(cx, |path, _| match path {
        "icons/close.svg" | "icons/x.svg" => Some("tabby/close.svg".into()),
        "icons/ellipsis.svg" => Some("tabby/tab-options.svg".into()),
        _ => None,
    });
}

pub fn palette() -> Palette {
    Palette {
        foreground: Some(FOREGROUND),
        background: Some(TERMINAL_BACKGROUND),
        cursor: Some(CURSOR),
        ansi: [
            0x000000, 0xff615a, 0xb1e969, 0xebd99c, 0x5da9f6, 0xe86aff, 0x82fff7, 0xdedacf,
            0x313131, 0xf58c80, 0xddf88f, 0xeee5b2, 0xa5c7ff, 0xddaaff, 0xb7fff9, 0xffffff,
        ]
        .map(Some),
    }
}

pub fn profile_icon(transport: &Transport) -> Icon {
    match transport {
        Transport::Local { command, .. } => {
            let program = command
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(command)
                .to_ascii_lowercase();
            match program.trim_end_matches(".exe") {
                "cmd" => Icon::default().path("tabby/cmd.svg"),
                "powershell" => Icon::default().path("tabby/powershell.svg"),
                "pwsh" => Icon::default().path("tabby/powershell-core.svg"),
                "bash" => Icon::default().path("tabby/git-bash.svg"),
                _ => Icon::default().path("icons/terminal.svg"),
            }
        }
        Transport::Serial { .. } => Icon::default().path("tabby/serial.svg"),
        Transport::Ssh(_) => Icon::default().path("tabby/lock.svg"),
        Transport::Telnet { .. } => Icon::default().path("icons/network.svg"),
    }
}
