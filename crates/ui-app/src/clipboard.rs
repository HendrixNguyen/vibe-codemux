//! Desktop clipboard and WebView selection access on the UI thread.

use std::{error::Error, fmt, future::Future, pin::Pin, rc::Rc};

#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardError {
    Unavailable(String),
    ReadFailed(String),
    WriteFailed(String),
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable(_) => "System clipboard unavailable.",
            Self::ReadFailed(_) => "Could not read clipboard text.",
            Self::WriteFailed(_) => "Could not write clipboard text.",
        })
    }
}

impl fmt::Debug for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Injected backends can supply untrusted diagnostic strings.
        fmt::Display::fmt(self, f)
    }
}

impl Error for ClipboardError {}

pub trait ClipboardAccess {
    fn read_text(&self) -> Result<Option<String>, ClipboardError>;
    fn write_text(&self, text: &str) -> Result<(), ClipboardError>;
}

#[derive(Clone)]
pub struct ClipboardService(pub Rc<dyn ClipboardAccess>);

impl ClipboardService {
    pub fn native() -> Self {
        Self::from_access(NativeClipboard)
    }

    pub fn from_access<C: ClipboardAccess + 'static>(access: C) -> Self {
        Self(Rc::new(access))
    }

    pub fn read_text(&self) -> Result<Option<String>, ClipboardError> {
        self.0.read_text()
    }

    pub fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        if text.contains('\0') {
            return Err(ClipboardError::WriteFailed("embedded NUL".into()));
        }
        self.0.write_text(text)
    }
}

pub type ReadSelectionFuture = Pin<Box<dyn Future<Output = Option<String>>>>;

#[derive(Clone)]
pub struct SelectionReader(pub Rc<dyn Fn() -> ReadSelectionFuture>);

impl SelectionReader {
    pub fn native() -> Self {
        Self::from_fn(read_native_selection)
    }

    pub fn from_fn<F, Fut>(read: F) -> Self
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = Option<String>> + 'static,
    {
        Self(Rc::new(move || Box::pin(read())))
    }

    pub fn read_selection(&self) -> ReadSelectionFuture {
        (self.0)()
    }
}

#[cfg(feature = "desktop")]
async fn read_native_selection() -> Option<String> {
    use dioxus::{desktop::DesktopContext, prelude::try_consume_context};

    let desktop = try_consume_context::<DesktopContext>()?;
    let result = evaluate_webview(&desktop, "window.getSelection()?.toString() ?? ''")?.await?;
    serde_json::from_str::<String>(&result)
        .ok()
        .filter(|text| !text.is_empty())
}

#[cfg(feature = "desktop")]
pub(crate) fn evaluate_webview(
    desktop: &dioxus::desktop::DesktopContext,
    script: &str,
) -> Option<impl Future<Output = Option<String>> + use<>> {
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    desktop
        .webview
        .evaluate_script_with_callback(script, move |result| {
            let _ = send.send(result);
        })
        .ok()?;
    Some(async move { receive.recv().await })
}

#[cfg(not(feature = "desktop"))]
async fn read_native_selection() -> Option<String> {
    None
}

struct NativeClipboard;

fn unavailable() -> ClipboardError {
    ClipboardError::Unavailable("system clipboard unavailable".into())
}

#[cfg(all(feature = "desktop", target_os = "linux"))]
impl NativeClipboard {
    fn gtk_clipboard() -> Result<gtk::Clipboard, ClipboardError> {
        if !gtk::is_initialized_main_thread() {
            return Err(unavailable());
        }
        Ok(gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD))
    }
}

#[cfg(all(feature = "desktop", target_os = "linux"))]
impl ClipboardAccess for NativeClipboard {
    fn read_text(&self) -> Result<Option<String>, ClipboardError> {
        Ok(Self::gtk_clipboard()?.wait_for_text().map(Into::into))
    }

    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        let clipboard = Self::gtk_clipboard()?;
        clipboard.set_text(text);
        clipboard.store();
        Ok(())
    }
}

#[cfg(not(all(feature = "desktop", any(target_os = "linux", target_os = "windows"))))]
impl ClipboardAccess for NativeClipboard {
    fn read_text(&self) -> Result<Option<String>, ClipboardError> {
        Err(unavailable())
    }

    fn write_text(&self, _: &str) -> Result<(), ClipboardError> {
        Err(unavailable())
    }
}

#[cfg(all(feature = "desktop", target_os = "windows"))]
mod win32 {
    use std::{ptr, slice, thread, time::Duration};

    use dioxus::{
        desktop::{DesktopContext, tao::platform::windows::WindowExtWindows},
        prelude::try_consume_context,
    };
    use windows_sys::Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
                OpenClipboard, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        },
    };

    use super::{ClipboardAccess, ClipboardError, NativeClipboard, unavailable};

    const CF_UNICODETEXT: u32 = 13;

    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open(owner: HWND) -> Result<Self, ClipboardError> {
            for attempt in 0..8 {
                // SAFETY: owner is null for reading or the live desktop window for writing.
                if unsafe { OpenClipboard(owner) } != 0 {
                    return Ok(Self);
                }
                if attempt < 7 {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Err(unavailable())
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: This thread successfully opened the clipboard.
            unsafe { CloseClipboard() };
        }
    }

    struct LockedText {
        handle: HGLOBAL,
        data: ptr::NonNull<u16>,
    }

    impl LockedText {
        /// The handle must be valid for the lifetime of the lock.
        unsafe fn new(handle: HGLOBAL) -> Option<Self> {
            // SAFETY: The caller keeps the allocation alive.
            let data = ptr::NonNull::new(unsafe { GlobalLock(handle) }.cast())?;
            Some(Self { handle, data })
        }
    }

    impl Drop for LockedText {
        fn drop(&mut self) {
            // SAFETY: Each successful lock has exactly one matching unlock.
            unsafe { GlobalUnlock(self.handle) };
        }
    }

    impl ClipboardAccess for NativeClipboard {
        fn read_text(&self) -> Result<Option<String>, ClipboardError> {
            let _clipboard = ClipboardGuard::open(ptr::null_mut())?;
            let failed = || ClipboardError::ReadFailed("invalid Unicode clipboard data".into());
            // SAFETY: The clipboard stays open while examining and locking its handle.
            unsafe {
                if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                    return Ok(None);
                }
                let handle = GetClipboardData(CF_UNICODETEXT);
                if handle.is_null() {
                    return Err(failed());
                }
                let len = GlobalSize(handle) / size_of::<u16>();
                if len > (isize::MAX as usize) / size_of::<u16>() {
                    return Err(failed());
                }
                let lock = LockedText::new(handle).ok_or_else(failed)?;
                let data = lock.data.as_ptr();
                // Limit the terminator search to the locked allocation.
                let end = (0..len)
                    .find(|&index| data.add(index).read() == 0)
                    .ok_or_else(failed)?;
                Ok(Some(String::from_utf16_lossy(slice::from_raw_parts(
                    data, end,
                ))))
            }
        }

        fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
            let desktop = try_consume_context::<DesktopContext>().ok_or_else(unavailable)?;
            // EmptyClipboard needs a real owner for SetClipboardData to succeed.
            let _clipboard = ClipboardGuard::open(desktop.window.hwnd() as HWND)?;
            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let failed =
                || ClipboardError::WriteFailed("could not publish Unicode clipboard data".into());
            // SAFETY: The allocation is initialized while locked. Until successful
            // SetClipboardData, this function owns and must free the handle.
            unsafe {
                let handle = GlobalAlloc(GMEM_MOVEABLE, size_of_val(wide.as_slice()));
                if handle.is_null() {
                    return Err(failed());
                }
                if let Some(lock) = LockedText::new(handle) {
                    ptr::copy_nonoverlapping(wide.as_ptr(), lock.data.as_ptr(), wide.len());
                    drop(lock);
                    if EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT, handle).is_null()
                    {
                        return Ok(());
                    }
                }
                GlobalFree(handle);
            }
            Err(failed())
        }
    }
}
