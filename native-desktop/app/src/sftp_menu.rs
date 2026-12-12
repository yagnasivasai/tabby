use gpui_kit::{App, Global, SharedString, Window};
use std::rc::Rc;

#[derive(Clone)]
pub struct SftpMenuContext {
    pub directory: String,
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    pub is_symlink: bool,
}

pub struct SftpMenuAction {
    pub label: SharedString,
    run: Rc<dyn Fn(&SftpMenuContext, &mut Window, &mut App)>,
}

impl SftpMenuAction {
    pub fn new(
        label: impl Into<SharedString>,
        run: impl Fn(&SftpMenuContext, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            run: Rc::new(run),
        }
    }

    pub fn run(&self, entry: &SftpMenuContext, window: &mut Window, cx: &mut App) {
        (self.run)(entry, window, cx);
    }
}

type Hook = Rc<dyn Fn(&SftpMenuContext) -> Vec<SftpMenuAction>>;

#[derive(Default)]
struct SftpMenuHooks(Vec<Hook>);

impl Global for SftpMenuHooks {}

/// Register a trusted Rust extension during app initialization.
pub fn register_sftp_menu_hook(
    cx: &mut App,
    hook: impl Fn(&SftpMenuContext) -> Vec<SftpMenuAction> + 'static,
) {
    cx.default_global::<SftpMenuHooks>().0.push(Rc::new(hook));
}

pub(crate) fn actions(cx: &App, entry: &SftpMenuContext) -> Vec<SftpMenuAction> {
    cx.try_global::<SftpMenuHooks>()
        .into_iter()
        .flat_map(|hooks| hooks.0.iter())
        .flat_map(|hook| hook(entry))
        .collect()
}

pub(crate) fn init(cx: &mut App) {
    register_sftp_menu_hook(cx, |_| {
        vec![SftpMenuAction::new("Copy remote path", |entry, _, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(entry.path.clone()));
        })]
    });
}
