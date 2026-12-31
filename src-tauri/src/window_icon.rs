//! Tauri gives a window one picture for every size. The taskbar and the task
//! switcher look sharper with the drawing made for their own size.

use tauri::WebviewWindow;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED,
    SM_CXICON, SM_CXSMICON, WM_SETICON,
};

/// Where `tauri-build` puts the icon in the program (`IDI_APPLICATION`).
const RESOURCE: usize = 32512;

pub fn apply(window: &WebviewWindow) {
    let Ok(target) = window.hwnd() else { return };
    for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
        // SAFETY: the resource id stands in for a name, as Windows defines it.
        // A shared icon belongs to the program and is never freed by hand, and
        // the window is alive because Tauri just handed out its handle.
        unsafe {
            let size = GetSystemMetrics(metric);
            let icon = LoadImageW(
                GetModuleHandleW(std::ptr::null()),
                RESOURCE as *const u16,
                IMAGE_ICON,
                size,
                size,
                LR_SHARED,
            );
            if !icon.is_null() {
                SendMessageW(target.0, WM_SETICON, kind as usize, icon as isize);
            }
        }
    }
}
