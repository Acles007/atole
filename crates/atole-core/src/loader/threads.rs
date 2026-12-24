//! Thread notices for title images.
//!
//! The prepared copies have their TLS callback pointer cleared so the Windows
//! loader does not run title code while mapping them. Title TLS callbacks and
//! DLL `DllMain` must still hear every thread start/end, including the main
//! title thread. Ported from `refs/vodka` `crates/larp-loader/src/threads.rs`.

use std::ffi::c_void;
use std::sync::Mutex;

use super::windows::LoadedImage;

const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;

struct Mapped {
    image: LoadedImage,
    attached: bool,
    quiet: bool,
}

static IMAGES: Mutex<Vec<Mapped>> = Mutex::new(Vec::new());
static ATTACH_NOTIFICATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn attach_notifications() -> usize {
    ATTACH_NOTIFICATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

fn images() -> std::sync::MutexGuard<'static, Vec<Mapped>> {
    IMAGES.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn mapped(image: &LoadedImage) {
    let mut list = images();
    list.retain(|m| m.image.base() != image.base());
    list.push(Mapped {
        image: image.clone(),
        attached: false,
        quiet: false,
    });
}

pub(crate) fn attached(base: usize) {
    if let Some(m) = images().iter_mut().find(|m| m.image.base() == base) {
        m.attached = true;
    }
}

pub(crate) fn detached(base: usize) {
    if let Some(m) = images().iter_mut().find(|m| m.image.base() == base) {
        m.attached = false;
    }
}

#[allow(dead_code)]
pub(crate) fn unmapped(base: usize) {
    images().retain(|m| m.image.base() != base);
}

/// `DisableThreadLibraryCalls` for a title image; `None` if `base` is not one.
/// Fails, as on Windows, for an image with static TLS.
#[allow(dead_code)]
pub fn disable_thread_calls(base: usize) -> Option<bool> {
    let mut list = images();
    let m = list.iter_mut().find(|m| m.image.base() == base)?;
    if m.image.info().tls.is_some() {
        return Some(false);
    }
    m.quiet = true;
    Some(true)
}

/// Runs the thread-attach notices for the calling thread, after the images
/// have been attached. Used for the title main thread (the loader's own TLS
/// callback runs before the title image is attached).
pub(crate) fn notify_current_thread_attach() {
    let notify: Vec<(LoadedImage, bool)> = images()
        .iter()
        .filter(|m| m.attached)
        .map(|m| (m.image.clone(), !m.quiet))
        .collect();
    for (image, dll_main) in &notify {
        // SAFETY: attached images have imports bound; the shared library/CRT
        // start path calls this after attaching them.
        unsafe { image.notify(DLL_THREAD_ATTACH, *dll_main, std::ptr::null_mut()) };
    }
}

/// Windows calls every pointer between the CRT's markers `.CRT$XLA` and
/// `.CRT$XLZ` on each thread; `XLAV` sorts ahead of other callbacks.
#[used]
#[link_section = ".CRT$XLAV"]
static ON_THREAD: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) = on_thread;

unsafe extern "system" fn on_thread(_: *mut c_void, reason: u32, _: *mut c_void) {
    if reason != DLL_THREAD_ATTACH && reason != DLL_THREAD_DETACH {
        return;
    }
    let notify: Vec<(LoadedImage, bool)> = images()
        .iter()
        .filter(|m| m.attached)
        .map(|m| (m.image.clone(), !m.quiet))
        .collect();
    if notify.is_empty() {
        return;
    }
    if reason == DLL_THREAD_ATTACH {
        ATTACH_NOTIFICATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for (image, dll_main) in &notify {
            // SAFETY: attached images have imports bound; Windows calls this
            // callback on the new thread before title code runs.
            unsafe { image.notify(reason, *dll_main, std::ptr::null_mut()) };
        }
    } else {
        for (image, dll_main) in notify.iter().rev() {
            // SAFETY: same as above, reverse initialisation order.
            unsafe { image.notify(reason, *dll_main, std::ptr::null_mut()) };
        }
    }
}
