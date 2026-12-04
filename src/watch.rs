//! Vigilante de las carpetas de capturas y grabaciones: un hilo que duerme en el kernel y solo despierta
//! cuando algo cambia (otra app, el Explorador, la versión .NET). Avisa al núcleo para refrescar la biblioteca.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, Sleep, WaitForMultipleObjects, WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::win::wide_os;
use crate::store::{self, LibraryIndex};

pub const WM_LIBRARY_CHANGED: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 6;

static STOP: AtomicIsize = AtomicIsize::new(0);
static GEN: AtomicU64 = AtomicU64::new(0);
static WATCHING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static SCANNING: Cell<bool> = const { Cell::new(false) };
    static SCAN_AGAIN: Cell<bool> = const { Cell::new(false) };
    static CAPTURES_VERIFIED: Cell<bool> = const { Cell::new(false) };
}

fn index_path() -> PathBuf {
    store::data_dir().join("library-index-v1.json")
}

/// Empieza (o reinicia, tras cambiar de carpeta) la vigilancia.
pub fn restart() {
    let folders = store::with(|s| s.library_folders());
    let index = LibraryIndex::load(&index_path(), &folders);
    store::with(|s| s.start_index(index));
    CAPTURES_VERIFIED.with(|state| state.set(false));
    crate::gui::host::wake_all();
    let main = crate::app::main_hwnd() as isize;
    let generation = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    WATCHING.store(false, Ordering::SeqCst);
    let old = STOP.swap(0, Ordering::SeqCst);
    if old != 0 {
        unsafe { SetEvent(old as HANDLE) };
    }
    let stop = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if stop.is_null() {
        refresh();
        return;
    }
    STOP.store(stop as isize, Ordering::SeqCst);
    let stop = stop as isize;
    if std::thread::Builder::new().name("watch".into()).stack_size(64 * 1024)
        .spawn(move || run([folders.captures, folders.recordings], stop, main, generation)).is_err()
    {
        STOP.store(0, Ordering::SeqCst);
        unsafe { CloseHandle(stop as HANDLE) };
        refresh();
    }
}

/// En carpetas donde Windows no puede vigilar cambios, el foco permite reintentar en segundo plano.
pub fn refresh_if_unwatched() {
    if !WATCHING.load(Ordering::SeqCst) {
        refresh();
    }
}

/// Arranca un solo recorrido de disco. El índice visible se conserva mientras trabaja.
pub fn refresh() {
    if SCANNING.with(|state| state.replace(true)) {
        SCAN_AGAIN.with(|state| state.set(true));
        return;
    }
    let (folders, previous, revision) = store::with(|s| (s.library_folders(), s.library_index.clone(), s.revision));
    let path = index_path();
    if std::thread::Builder::new().name("library-index".into()).spawn(move || {
        let (index, captures_verified) = match LibraryIndex::scan(folders, previous.as_deref()) {
            Ok((index, verified)) => ((Some(&index) != previous.as_deref()).then_some(index), verified),
            Err(_) => (None, false),
        };
        let captures_changed = index.as_ref().is_some_and(|index| index.capture_files_changed(previous.as_deref()));
        let index_changed = index.is_some();
        if let Some(index) = &index {
            let _ = index.save(&path);
        }
        crate::app::post_from_thread(move || {
            let current = store::with(|s| {
                // Un guardado local o un cambio de carpeta posterior al inicio del recorrido tiene prioridad.
                if s.revision != revision {
                    return false;
                }
                if let Some(index) = index {
                    s.install_index(Arc::new(index));
                }
                true
            });
            if current && captures_verified {
                let first_verification = CAPTURES_VERIFIED.with(|state| !state.replace(true));
                if first_verification || captures_changed {
                    crate::ocr::refresh();
                }
            }
            if current && index_changed {
                crate::gui::host::wake_all();
            }
            SCANNING.with(|state| state.set(false));
            let again = SCAN_AGAIN.with(|state| state.replace(false));
            if again || !current {
                refresh();
            }
        });
    }).is_err() {
        SCANNING.with(|state| state.set(false));
    }
}

fn run(dirs: [PathBuf; 2], stop: isize, main: isize, generation: u64) {
    unsafe {
        let mut handles: Vec<HANDLE> = vec![stop as HANDLE];
        let count = if dirs[0] == dirs[1] { 1 } else { 2 };
        for d in &dirs[..count] {
            let h = FindFirstChangeNotificationW(wide_os(d.as_os_str()).as_ptr(), 1,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE);
            if h != INVALID_HANDLE_VALUE {
                handles.push(h);
            }
        }
        if GEN.load(Ordering::SeqCst) == generation {
            WATCHING.store(handles.len() == count + 1, Ordering::SeqCst);
            // La verificación inicial empieza después de suscribir los cambios de las carpetas.
            PostMessageW(main as _, WM_LIBRARY_CHANGED, 0, 0);
        }
        loop {
            let r = WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE);
            if r == WAIT_OBJECT_0 || r >= WAIT_OBJECT_0 + handles.len() as u32 || GEN.load(Ordering::SeqCst) != generation {
                break;
            }
            // Agrupar ráfagas (copiar muchas capturas): un solo aviso.
            Sleep(250);
            if GEN.load(Ordering::SeqCst) != generation {
                break;
            }
            handles.retain(|&handle| {
                if handle != stop as HANDLE && WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 && FindNextChangeNotification(handle) == 0 {
                    FindCloseChangeNotification(handle);
                    false
                } else {
                    true
                }
            });
            WATCHING.store(handles.len() == count + 1, Ordering::SeqCst);
            PostMessageW(main as _, WM_LIBRARY_CHANGED, 0, 0);
        }
        for h in &handles[1..] {
            FindCloseChangeNotification(*h);
        }
        if STOP.compare_exchange(stop, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            WATCHING.store(false, Ordering::SeqCst);
        }
        CloseHandle(stop as HANDLE);
    }
}
