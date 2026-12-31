//! Whether anyone is at the Mac.
//!
//! A menu bar app runs all the time, including while nobody is there to see
//! it: the screen locked, the display asleep, the lid shut on a Mac that
//! stays awake on power. A reminder posted then lights up an empty lock
//! screen and is stale by the time anyone reads it. So the scheduler asks
//! this first, and saves what it has to say for when someone is back.
//!
//! Away is any of four things macOS reports, tracked separately because
//! they overlap and end in different orders: the Mac going to sleep, its
//! displays going to sleep, the screen locking, and another user taking
//! over the session. Someone is back only once every one of them has ended.
//! Real sleep also freezes the app outright, so the flag matters most for
//! the moment it thaws, before the screen has been unlocked.

use std::sync::atomic::{AtomicBool, Ordering};

static ASLEEP: AtomicBool = AtomicBool::new(false);
static SCREENS_ASLEEP: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(false);
static SWITCHED_OUT: AtomicBool = AtomicBool::new(false);

/// Whether nobody is at the Mac right now.
///
/// Starts out present: the app launches at login or by hand, and either way
/// someone is there.
pub fn is_away() -> bool {
    [&ASLEEP, &SCREENS_ASLEEP, &LOCKED, &SWITCHED_OUT]
        .into_iter()
        .any(|flag| flag.load(Ordering::Relaxed))
}

/// Starts listening, once, at startup. `on_change` runs whenever any of the
/// four changes, so the scheduler can act on a return straight away rather
/// than up to a tick later.
///
/// Must be called on the main thread: the notifications are delivered there.
#[cfg(target_os = "macos")]
pub fn install(on_change: impl Fn() + Send + Sync + 'static) {
    use std::ptr::NonNull;
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidSleepNotification,
        NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
        NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
    };
    use objc2_foundation::{
        NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSString,
    };

    let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(on_change);
    let observe = |center: &NSNotificationCenter,
                   name: &NSString,
                   flag: &'static AtomicBool,
                   away: bool| {
        let on_change = on_change.clone();
        let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
            flag.store(away, Ordering::Relaxed);
            on_change();
        });
        // Safety: no object filter, no queue (delivery on the posting
        // thread, which is the main one), and the block only touches an
        // atomic and a Send + Sync callback.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        // The centre keeps observing for as long as the token lives, and this
        // is meant to last as long as the app does.
        std::mem::forget(token);
    };

    let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
    // Safety: these are AppKit's own constants, valid for the process.
    unsafe {
        observe(&workspace, NSWorkspaceWillSleepNotification, &ASLEEP, true);
        observe(&workspace, NSWorkspaceDidWakeNotification, &ASLEEP, false);
        observe(&workspace, NSWorkspaceScreensDidSleepNotification, &SCREENS_ASLEEP, true);
        observe(&workspace, NSWorkspaceScreensDidWakeNotification, &SCREENS_ASLEEP, false);
        observe(&workspace, NSWorkspaceSessionDidResignActiveNotification, &SWITCHED_OUT, true);
        observe(&workspace, NSWorkspaceSessionDidBecomeActiveNotification, &SWITCHED_OUT, false);
    }

    // Locking has no AppKit notification of its own; these distributed ones
    // are what the system posts, and what every lock-aware app listens for.
    let distributed = NSDistributedNotificationCenter::defaultCenter();
    observe(&distributed, &NSString::from_str("com.apple.screenIsLocked"), &LOCKED, true);
    observe(&distributed, &NSString::from_str("com.apple.screenIsUnlocked"), &LOCKED, false);
}

/// The same four on Windows, which sends them as messages to a window. The
/// panel's own window belongs to Tauri, so this keeps an invisible one on a
/// thread of its own.
#[cfg(windows)]
pub fn install(on_change: impl Fn() + Send + Sync + 'static) {
    let _ = windows_messages::ON_CHANGE.set(Box::new(on_change));
    std::thread::spawn(|| {
        if let Err(error) = windows_messages::listen() {
            eprintln!("sakina: cannot tell when the PC is locked or asleep: {error}");
        }
    });
}

#[cfg(windows)]
mod windows_messages {
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;

    use windows::core::w;
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        RegisterPowerSettingNotification, RegisterSuspendResumeNotification,
        POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        DEVICE_NOTIFY_WINDOW_HANDLE, HWND_MESSAGE, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
        PBT_POWERSETTINGCHANGE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_POWERBROADCAST,
        WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT,
        WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };

    use super::{ASLEEP, LOCKED, SCREENS_ASLEEP, SWITCHED_OUT};

    pub static ON_CHANGE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    pub fn listen() -> windows::core::Result<()> {
        // Safety: the class name and procedure are static, and the window
        // lives as long as this thread, which never leaves the loop below.
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(receive),
                hInstance: instance,
                lpszClassName: w!("SakinaPresence"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )?;

            WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION)?;
            let recipient = HANDLE(window.0);
            RegisterSuspendResumeNotification(recipient, DEVICE_NOTIFY_WINDOW_HANDLE)?;
            RegisterPowerSettingNotification(
                recipient,
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )?;

            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }

    unsafe extern "system" fn receive(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let event = wparam.0 as u32;
        let change = match (message, event) {
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK) => Some((&LOCKED, true)),
            (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK) => Some((&LOCKED, false)),
            (WM_WTSSESSION_CHANGE, WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT) => {
                Some((&SWITCHED_OUT, true))
            }
            (WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT) => {
                Some((&SWITCHED_OUT, false))
            }
            (WM_POWERBROADCAST, PBT_APMSUSPEND) => Some((&ASLEEP, true)),
            (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC) => Some((&ASLEEP, false)),
            (WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE) => {
                // Safety: for this event Windows passes a pointer to the
                // setting. Only the display state was asked for, and its
                // first byte is 0 when the display is off.
                let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
                Some((&SCREENS_ASLEEP, setting.Data[0] == 0))
            }
            _ => None,
        };
        if let Some((flag, away)) = change {
            if flag.swap(away, Ordering::Relaxed) != away {
                if let Some(on_change) = ON_CHANGE.get() {
                    on_change();
                }
            }
        }
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn install(_on_change: impl Fn() + Send + Sync + 'static) {}
