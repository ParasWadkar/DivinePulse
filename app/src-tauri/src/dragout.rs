//! Dragging a finished file out of the window, into a folder or a chat.
//!
//! The page cannot do this itself. What a page can drag is words and pictures;
//! a file has to be offered to the rest of Windows by the program, in the way
//! Explorer offers one. So the page says a drag has begun and of what, and
//! Windows takes it from there until the button is let go.

use std::path::Path;

use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE, IDropSource};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::{
    BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
use windows::core::HSTRING;

/// Whether the button a drag is made with is down at this moment.
fn button_is_down() -> bool {
    // SAFETY: neither has a precondition. The state is asked of the button
    // itself, so which of the two is which has to be asked as well.
    unsafe {
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(i32::from(button.0)) < 0
    }
}

/// What is offered to whatever the file is dropped on.
fn offer(path: &Path) -> windows::core::Result<IDataObject> {
    // SAFETY: a NUL-terminated string that outlives the call, and no bind
    // context, which both calls allow.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        item.BindToHandler(None, &BHID_DataObject)
    }
}

/// Carries a file until the button is let go, and says whether it was dropped
/// on anything that took it.
///
/// On the window's own thread, the only one Windows will do this from. A copy
/// or a shortcut and never a move: the list and History both go on pointing at
/// where the file was downloaded to.
pub fn carry(path: &Path) -> Result<bool, String> {
    // Let go of in the moment it took to get here. Begun anyway, the drag
    // would end at once, on whatever happened to be under the mouse.
    if !button_is_down() {
        return Ok(false);
    }
    let said = |error: windows::core::Error| error.message();
    let file = offer(path).map_err(said)?;
    // SAFETY: `file` is live throughout. Without a window there is nothing to
    // give a picture of its own, and without a source Windows supplies the
    // ordinary one, which carries the file's icon.
    let dropped = unsafe {
        SHDoDragDrop(None, &file, None::<&IDropSource>, DROPEFFECT_COPY | DROPEFFECT_LINK)
    }
    .map_err(said)?;
    Ok(dropped != DROPEFFECT_NONE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{CF_HDROP, OleInitialize};

    #[test]
    fn a_file_is_offered_the_way_explorer_offers_one() {
        let dir = tempfile::tempdir().unwrap();
        // The sort of name a server comes up with.
        let path = dir.path().join("Récord 100% [final] & #2.zip");
        std::fs::write(&path, b"x").unwrap();
        // SAFETY: this thread is the test's own.
        unsafe { OleInitialize(None) }.unwrap();
        let file = offer(&path).unwrap();
        let wanted = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: `wanted` outlives the call.
        assert!(unsafe { file.QueryGetData(&raw const wanted) }.is_ok());
        assert!(offer(&dir.path().join("gone.zip")).is_err());
    }

    /// Let go over a folder, as far as the folder can tell.
    ///
    /// The folder is the one Explorer shows: what takes the file is the same
    /// drop target, asked the same three things in the same order.
    #[test]
    fn a_folder_it_is_dropped_on_gets_a_copy() {
        use windows::Win32::Foundation::{HWND, POINTL};
        use windows::Win32::System::Ole::{DROPEFFECT, IDropTarget};
        use windows::Win32::System::SystemServices::MK_LBUTTON;
        use windows::Win32::UI::Shell::{BHID_SFObject, IShellFolder};

        let dir = tempfile::tempdir().unwrap();
        let (downloads, folder) = (dir.path().join("downloads"), dir.path().join("a folder"));
        std::fs::create_dir(&downloads).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let path = downloads.join("Récord 100% [final] & #2.zip");
        std::fs::write(&path, b"all of it").unwrap();

        // SAFETY: this thread is the test's own, and every pointer is to
        // something that outlives the call it is given to.
        let took = unsafe {
            OleInitialize(None).unwrap();
            let file = offer(&path).unwrap();
            let item: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(folder.as_os_str()), None).unwrap();
            let shown: IShellFolder = item.BindToHandler(None, &BHID_SFObject).unwrap();
            let target: IDropTarget = shown.CreateViewObject(HWND::default()).unwrap();
            let allowed = DROPEFFECT_COPY | DROPEFFECT_LINK;
            let at = POINTL::default();
            let mut effect: DROPEFFECT = allowed;
            target.DragEnter(&file, MK_LBUTTON, at, &raw mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_COPY, "with no key held it is a copy");
            effect = allowed;
            target.DragOver(MK_LBUTTON, at, &raw mut effect).unwrap();
            effect = allowed;
            target.Drop(&file, MK_LBUTTON, at, &raw mut effect).unwrap();
            effect
        };

        assert_ne!(took, DROPEFFECT_NONE);
        // The shell may do the copying after it has answered.
        let copy = folder.join(path.file_name().unwrap());
        for _ in 0..50 {
            if std::fs::read(&copy).is_ok_and(|bytes| bytes == b"all of it") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(std::fs::read(&copy).unwrap(), b"all of it");
        assert_eq!(std::fs::read(&path).unwrap(), b"all of it", "and the original is still there");
    }
}
