use std::{cell::Cell, ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::{App, ExternalPaths, FileDropEvent, PlatformInput, Window, point, px};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, POINTL, S_OK},
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::{CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
                IDropTarget_Impl, OleGetClipboard, RegisterDragDrop, ReleaseStgMedium,
                RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{
            DragQueryFileW, HDROP, IShellItemArray, SHCreateShellItemArrayFromDataObject,
            SIGDN_FILESYSPATH,
        },
    },
    core::{Ref, implement, w},
};

pub fn clipboard_paths() -> Vec<PathBuf> {
    unsafe { OleGetClipboard() }.map_or_else(|_| Vec::new(), |data| paths(&data))
}

fn format(format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn paths(data: &IDataObject) -> Vec<PathBuf> {
    let files = hdrop_paths(data);
    if !files.is_empty() {
        return files;
    }
    // Explorer can represent a selection as shell items. Only accept real filesystem paths.
    unsafe {
        let Ok(items) = SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(data) else {
            return Vec::new();
        };
        (0..items.GetCount().unwrap_or_default())
            .filter_map(|index| {
                let path = items
                    .GetItemAt(index)
                    .ok()?
                    .GetDisplayName(SIGDN_FILESYSPATH)
                    .ok()?;
                let name = PathBuf::from(OsString::from_wide(path.as_wide()));
                CoTaskMemFree(Some(path.0.cast()));
                Some(name)
            })
            .collect()
    }
}

fn hdrop_paths(data: &IDataObject) -> Vec<PathBuf> {
    unsafe {
        let Ok(mut storage) = data.GetData(&format(CF_HDROP.0)) else {
            return Vec::new();
        };
        let result = if storage.tymed == TYMED_HGLOBAL.0 as u32 && !storage.u.hGlobal.is_invalid() {
            let drop = HDROP(storage.u.hGlobal.0);
            (0..DragQueryFileW(drop, u32::MAX, None))
                .filter_map(|index| {
                    let length = DragQueryFileW(drop, index, None);
                    let mut buffer = vec![0; length as usize + 1];
                    let copied = DragQueryFileW(drop, index, Some(&mut buffer));
                    (copied > 0)
                        .then(|| PathBuf::from(OsString::from_wide(&buffer[..copied as usize])))
                })
                .collect()
        } else {
            Vec::new()
        };
        ReleaseStgMedium(&mut storage);
        result
    }
}

type DropPayload = (i32, i32, Vec<PathBuf>);

#[implement(IDropTarget)]
struct ExplorerDropTarget {
    window: HWND,
    shell_id_list: u16,
    copy_allowed: Cell<bool>,
    dropped: async_channel::Sender<DropPayload>,
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for ExplorerDropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let data = data.ok()?;
        let has_files = [CF_HDROP.0, self.shell_id_list]
            .into_iter()
            .any(|kind| kind != 0 && unsafe { data.QueryGetData(&format(kind)) == S_OK });
        let allow = has_files && unsafe { (*effect).0 & DROPEFFECT_COPY.0 != 0 };
        self.copy_allowed.set(allow);
        unsafe {
            *effect = if allow {
                DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            };
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            *effect = if self.copy_allowed.get() {
                DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.copy_allowed.set(false);
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            *effect = DROPEFFECT_NONE;
        }
        if !self.copy_allowed.replace(false) {
            return Ok(());
        }
        // Read the data object on Drop, when the source is ready to provide the final selection.
        let paths = paths(data.ok()?);
        let has_paths = !paths.is_empty();
        let mut client = POINT {
            x: point.x,
            y: point.y,
        };
        if unsafe { ScreenToClient(self.window, &mut client) }.as_bool()
            && self.dropped.try_send((client.x, client.y, paths)).is_ok()
            && has_paths
        {
            unsafe {
                *effect = DROPEFFECT_COPY;
            }
        }
        Ok(())
    }
}

pub fn install(window: &Window, cx: &App) -> Result<IDropTarget> {
    let handle = HasWindowHandle::window_handle(window)
        .ok()
        .context("Getting the Windows drop target handle")?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        anyhow::bail!("Expected a Win32 window");
    };
    let hwnd = HWND(handle.hwnd.get() as _);
    let (dropped, drops) = async_channel::bounded(8);
    let target: IDropTarget = ExplorerDropTarget {
        window: hwnd,
        shell_id_list: unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) } as u16,
        copy_allowed: Cell::new(false),
        dropped,
    }
    .into();
    // GPUI registers its own target during native window creation. Its window teardown revokes ours.
    unsafe {
        RevokeDragDrop(hwnd).context("Replacing the GPUI drop target")?;
        RegisterDragDrop(hwnd, &target).context("Registering the Explorer drop target")?;
    }
    window
        .spawn(cx, async move |cx| {
            while let Ok((x, y, paths)) = drops.recv().await {
                if cx
                    .update(|window, cx| {
                        let scale = window.scale_factor();
                        let position = point(px(x as f32 / scale), px(y as f32 / scale));
                        window.dispatch_event(
                            PlatformInput::FileDrop(FileDropEvent::Entered {
                                position,
                                paths: ExternalPaths(paths.into_iter().collect()),
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            PlatformInput::FileDrop(FileDropEvent::Submit { position }),
                            cx,
                        );
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    Ok(target)
}

fn shell_data(parent: &std::path::Path, files: &[&std::path::Path]) -> Result<IDataObject> {
    use windows::Win32::UI::Shell::{
        Common::ITEMIDLIST, ILFindLastID, SHCreateDataObject, SHParseDisplayName,
    };
    use windows::core::PCWSTR;

    struct Pidl(*mut ITEMIDLIST);
    impl Drop for Pidl {
        fn drop(&mut self) {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
    fn parse(path: &std::path::Path) -> Result<Pidl> {
        use std::os::windows::ffi::OsStrExt;
        let text: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut item = Pidl(std::ptr::null_mut());
        unsafe { SHParseDisplayName(PCWSTR(text.as_ptr()), None, &mut item.0, 0, None)? };
        Ok(item)
    }
    let parent = parse(parent)?;
    let absolute = files
        .iter()
        .map(|path| parse(path))
        .collect::<Result<Vec<_>>>()?;
    let children: Vec<_> = absolute
        .iter()
        .map(|pidl| unsafe { ILFindLastID(pidl.0).cast_const() })
        .collect();
    Ok(unsafe { SHCreateDataObject(Some(parent.0), Some(&children), None)? })
}

#[cfg(test)]
pub fn fixture_drag_paths(parent: &std::path::Path, files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    Ok(paths(&shell_data(parent, &files)?))
}

pub fn left_button_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    // The high bit is the current physical button state.
    (unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) }) < 0
}

pub fn drag_downloads(owner: isize, parent: &std::path::Path, files: &[PathBuf]) -> Result<bool> {
    use windows::Win32::UI::Shell::SHDoDragDrop;
    let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    let data = shell_data(parent, &files)?;
    // The Shell supplies the drag source and uses COPY even for same-volume destinations.
    let hwnd = HWND(owner as _);
    let effect = unsafe { SHDoDragDrop(Some(hwnd), &data, None, DROPEFFECT_COPY)? };
    Ok(effect == DROPEFFECT_COPY)
}

pub fn copy_downloads(parent: &std::path::Path, files: &[PathBuf]) -> Result<()> {
    use windows::Win32::System::Ole::{OleFlushClipboard, OleSetClipboard};
    let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    let data = shell_data(parent, &files)?;
    unsafe {
        OleSetClipboard(&data).context("Copying prepared downloads to the Windows clipboard")?;
        OleFlushClipboard().context("Publishing prepared downloads to Explorer")?;
    }
    Ok(())
}

#[cfg(test)]
pub fn dispatch_fixture_drop(
    target: &IDropTarget,
    window: &Window,
    parent: &std::path::Path,
    files: &[&std::path::Path],
) -> Result<()> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    let data = shell_data(parent, files)?;
    let handle = HasWindowHandle::window_handle(window)
        .ok()
        .context("Getting fixture window handle")?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        anyhow::bail!("Expected Win32 window");
    };
    let scale = window.scale_factor();
    let mut screen = POINT {
        x: (160. * scale) as i32,
        y: (410. * scale) as i32,
    };
    unsafe {
        anyhow::ensure!(ClientToScreen(HWND(handle.hwnd.get() as _), &mut screen).as_bool());
        let point = POINTL {
            x: screen.x,
            y: screen.y,
        };
        let mut effect = DROPEFFECT_COPY;
        target.DragEnter(&data, MODIFIERKEYS_FLAGS::default(), point, &mut effect)?;
        target.DragOver(MODIFIERKEYS_FLAGS::default(), point, &mut effect)?;
        target.Drop(&data, MODIFIERKEYS_FLAGS::default(), point, &mut effect)?;
        anyhow::ensure!(
            effect == DROPEFFECT_COPY,
            "Native drop rejected the Shell data object"
        );
    }
    Ok(())
}
