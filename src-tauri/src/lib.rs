mod engine;
/// One implementation per system, with the same functions: Apple's
/// UserNotifications on macOS, toasts on Windows.
#[cfg(target_os = "macos")]
mod notifier;
#[cfg(windows)]
#[path = "notifier_windows.rs"]
mod notifier;
mod icon;
mod location;
mod presence;
mod scheduler;
mod settings;
mod stats;
mod store;
mod today;

use chrono::Utc;
use tauri::{
    image::Image,
    Emitter,
    tray::{MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, PhysicalPosition, WebviewWindow,
};

use engine::{window_for, LoggedStatus, Prayer};
use scheduler::Scheduler;
use settings::Settings;
use store::PrayerLog;
use today::TodayView;

const TRAY_ID: &str = "sakina";
const ICON_SIZE: u32 = 44;
/// The plan's scheduler cadence: a Rust loop, not a web view timer, so the
/// OS cannot quietly throttle it while the app is idle.
const TICK_SECONDS: u64 = 30;
/// Passed to the app when Windows starts it at login.
const AT_LOGIN: &str = "--at-login";

struct AppState {
    settings: std::sync::RwLock<Settings>,
    log: PrayerLog,
    scheduler: Scheduler,
    /// Where the user last left the panel. Empty until it is dragged, so the
    /// first open is centred.
    last_position: std::sync::Mutex<Option<PhysicalPosition<i32>>>,
    /// Set while a system dialog — the location permission prompt — is
    /// expected to take focus. Without it the panel treats that prompt as a
    /// click elsewhere and hides itself mid-request.
    hold_open: std::sync::atomic::AtomicBool,
    /// When an outside click last closed the panel.
    ///
    /// A click on the tray icon is *also* an outside click, so the monitor
    /// hides on mouse-down and the tray's own handler would reopen on
    /// mouse-up — the panel visibly flickering shut and straight back open.
    /// This is how the second half learns the first half already acted.
    dismissed_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// How long after a system dialog closes the panel still ignores clicks.
    ///
    /// The dialog's own click reaches our run loop *after* the blocking call
    /// that raised it has returned, so releasing the hold the instant the
    /// command finishes still lets that click through — and the panel shut
    /// the moment the user pressed Allow.
    grace_until: std::sync::Mutex<Option<std::time::Instant>>,
}

impl AppState {
    fn new(log: PrayerLog) -> Self {
        let settings = settings::load(&log);
        Self {
            settings: std::sync::RwLock::new(settings),
            log,
            scheduler: Scheduler::default(),
            last_position: std::sync::Mutex::new(None),
            hold_open: std::sync::atomic::AtomicBool::new(false),
            dismissed_at: std::sync::Mutex::new(None),
            grace_until: std::sync::Mutex::new(None),
        }
    }
}

#[tauri::command]
fn get_today(state: tauri::State<AppState>) -> Result<TodayView, String> {
    today::build_view(Utc::now(), &state.settings.read().unwrap(), &state.log).map_err(|error| error.message().to_string())
}

#[tauri::command]
fn log_prayer(
    prayer: Prayer,
    status: LoggedStatus,
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<TodayView, String> {
    let now = Utc::now();
    let date = today::display_date(now, &state.settings.read().unwrap())
        .map_err(|error| error.message().to_string())?;
    state.log.set(date, prayer, status, now);
    // A reminder waits on screen here until it is answered, and this was
    // the answer.
    #[cfg(windows)]
    notifier::withdraw_reminders(&[store::prayer_name(prayer)], false);

    refresh_tray_title(&app);
    today::build_view(now, &state.settings.read().unwrap(), &state.log).map_err(|error| error.message().to_string())
}

#[tauri::command]
fn get_review(state: tauri::State<AppState>) -> Result<Vec<today::ReviewItem>, String> {
    today::pending_review(Utc::now(), &state.settings.read().unwrap(), &state.log)
        .map_err(|error| error.message().to_string())
}

/// Logs a prayer from an earlier day, which is how the morning review and
/// the history screen correct the record.
#[tauri::command]
fn log_past(
    date: String,
    prayer: Prayer,
    status: LoggedStatus,
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<(), String> {
    let date: chrono::NaiveDate = date.parse().map_err(|_| "unreadable date".to_string())?;
    let settings = state.settings.read().unwrap();
    has_begun(Utc::now(), date, prayer, &settings)?;
    drop(settings);
    state.log.set(date, prayer, status, Utc::now());
    refresh_tray_title(&app);
    Ok(())
}

/// Refuses a prayer that has not started.
///
/// One rule covers a day in the future and today's later prayers alike,
/// because the window's start is ahead of now in both cases. The month
/// grid is for correcting the record, and there is nothing yet to correct
/// about a prayer whose time has not come.
fn has_begun(
    now: chrono::DateTime<Utc>,
    date: chrono::NaiveDate,
    prayer: Prayer,
    settings: &Settings,
) -> Result<(), String> {
    let day = today::day_times_for(date, settings).map_err(|error| error.message().to_string())?;
    if now < window_for(&day, prayer).start {
        return Err("That prayer has not come yet.".to_string());
    }
    Ok(())
}

/// A day that has not arrived in the user's own timezone, which is the only
/// calendar that matters to someone logging their own habit.
fn is_future_day(
    now: chrono::DateTime<Utc>,
    date: chrono::NaiveDate,
    settings: &Settings,
) -> bool {
    date > now.with_timezone(&settings.timezone()).date_naive()
}

#[tauri::command]
fn get_settings(state: tauri::State<AppState>) -> Settings {
    state.settings.read().unwrap().clone()
}

/// Saving settings can move every prayer time, so the tray title is
/// refreshed straight away rather than waiting up to 30s for the next tick.
#[tauri::command]
fn save_settings(
    settings: Settings,
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<Settings, String> {
    apply_autostart(&app, settings.launch_at_login);
    apply_appearance(&app, settings.theme);
    settings::save(&state.log, &settings);
    *state.settings.write().unwrap() = settings.clone();
    refresh_tray_title(&app);
    Ok(settings)
}

/// Posts a sample reminder, so the user can see what one looks like before
/// a prayer window ever opens.
///
/// Deliberately carries no button. A real reminder has a "Prayed" button
/// that writes to the log, and a reminder sent for a prayer that is not due
/// must never be able to record one.
///
/// Asynchronous on purpose. Every call into the notification centre waits on
/// a completion handler, and a handler cannot run while the thread it would
/// answer on is the one blocked waiting for it. As a synchronous command
/// this deadlocked for its full five-second timeout and then reported that
/// macOS had not decided — which looked exactly like a button that does
/// nothing.
#[tauri::command]
async fn send_test_reminder() -> Result<(), String> {
    #[cfg(any(target_os = "macos", windows))]
    {
        return tauri::async_runtime::spawn_blocking(|| {
        // Asking first, because a reminder cannot be shown before the user
        // has agreed to see any. This is the prompt on a fresh install, and
        // macOS answers it from its own records every time after.
            match notifier::request() {
                notifier::Permission::Granted => {}
                notifier::Permission::Denied => {
                    #[cfg(windows)]
                    return Err(
                        "Windows is blocking notifications for Sakina. Turn them back on in \
                         notification settings and try again."
                            .into(),
                    );
                    #[cfg(not(windows))]
                    return Err(
                        "macOS is blocking notifications for Sakina. Turn them back on in \
                         notification settings and try again."
                            .into(),
                    );
                }
                other => return Err(format!("Notifications are not available yet ({other:?}).")),
            }
            notifier::deliver(
                "Sakina · test reminder",
                "A real reminder looks like this, and repeats until you log the prayer.",
            )
        })
        .await
        .unwrap_or_else(|_| Err("The reminder could not be sent.".into()));
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    Err("Reminders are not built for this system yet.".into())
}

/// What macOS currently allows, so the UI can say something true rather
/// than guessing.
/// Raises the macOS permission dialog, where that is still possible.
///
/// Only while the status is undetermined — which happens when the first
/// request was dismissed rather than answered. Once macOS holds an answer,
/// allowed or refused, `requestAuthorization` returns it without asking
/// anyone, and System Settings is the only way to change it.
#[cfg(any(target_os = "macos", windows))]
#[tauri::command]
async fn ask_for_reminders() -> notifier::Presentation {
    tauri::async_runtime::spawn_blocking(|| {
        notifier::request();
        notifier::presentation()
    })
    .await
    .unwrap_or_default()
}

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
async fn ask_for_reminders() {}

#[cfg(any(target_os = "macos", windows))]
#[tauri::command]
async fn reminder_permission() -> notifier::Presentation {
    tauri::async_runtime::spawn_blocking(notifier::presentation)
        .await
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
async fn reminder_permission() -> () {}

/// Opens Sakina's own page in System Settings → Notifications.
///
/// Whether a notification persists is the user's setting, not the app's.
/// There is no API to choose it, and the Info.plist key that used to supply
/// a default is ignored on current macOS — so the honest move is to put the
/// switch one click away rather than pretend to flip it.
///
/// The `id` parameter is what lands on *this app's* page. Without it the
/// pane opens at the top of a long alphabetical list and the user has to go
/// hunting, which is most of the reason they would give up.
#[tauri::command]
fn open_notification_settings(app: AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(format!(
                "x-apple.systempreferences:com.apple.preference.notifications?id={}",
                app.config().identifier
            ))
            .spawn();
    }
    #[cfg(windows)]
    {
        use tauri_plugin_opener::OpenerExt;
        let _ = app.opener().open_url("ms-settings:notifications", None::<&str>);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = app;
}

/// Closes the panel from inside it, for the Escape key on Windows.
#[tauri::command]
fn hide_panel(app: AppHandle) {
    if let Some(window) = popover(&app) {
        remember_position(&app, &window);
        let _ = window.hide();
    }
}

#[cfg(windows)]
fn quit(app: &AppHandle) {
    notifier::withdraw_all();
    app.exit(0);
}

/// Fires a reminder on demand, so the notification path can be checked
/// without waiting for a prayer window. Debug builds only — it is a
/// developer's tool, not a feature.
#[tauri::command]
fn preview_reminder(app: AppHandle) {
    #[cfg(debug_assertions)]
    preview_nudge(&app);
    #[cfg(not(debug_assertions))]
    let _ = app;
}

/// Keeps the panel open across a system dialog.
///
/// The location permission prompt belongs to another process, so allowing
/// it is an outside click — and the outside-click monitor would close the
/// panel out from under the very action that raised the prompt, which looks
/// exactly like the app quitting.
fn hold_panel_open(state: &AppState) {
    state
        .hold_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Releases the hold, and then ignores clicks for a moment longer.
///
/// The dialog's own click reaches our run loop *after* the blocking call
/// that raised it has returned, so releasing the hold the instant the
/// command finishes still lets that click through.
fn release_panel(state: &AppState) {
    state
        .hold_open
        .store(false, std::sync::atomic::Ordering::Relaxed);
    *state.grace_until.lock().unwrap() =
        Some(std::time::Instant::now() + std::time::Duration::from_millis(600));
    // The dialog's own click must not count as a dismissal either.
    *state.dismissed_at.lock().unwrap() = None;
}


/// The vibrancy material is drawn by AppKit, not the web view, so forcing a
/// theme in CSS alone would leave a light panel sitting on a dark frosted
/// backing. Setting the window's appearance keeps the two in step.
#[cfg(target_os = "macos")]
fn apply_appearance(app: &AppHandle, theme: settings::Theme) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    };

    let Some(window) = popover(app) else {
        return;
    };
    let Some(ns_window) = as_ns_window(&window) else {
        return;
    };

    let name = match theme {
        settings::Theme::System => None,
        settings::Theme::Light => Some(unsafe { NSAppearanceNameAqua }),
        settings::Theme::Dark => Some(unsafe { NSAppearanceNameDarkAqua }),
    };
    let appearance = name.and_then(|name| NSAppearance::appearanceNamed(name));
    ns_window.setAppearance(appearance.as_deref());
}

/// Keeps the window frame, and the menus Windows draws, in the panel's theme.
#[cfg(windows)]
fn apply_appearance(app: &AppHandle, theme: settings::Theme) {
    if let Some(window) = popover(app) {
        let _ = window.set_theme(match theme {
            settings::Theme::System => None,
            settings::Theme::Light => Some(tauri::Theme::Light),
            settings::Theme::Dark => Some(tauri::Theme::Dark),
        });
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn apply_appearance(_app: &AppHandle, _theme: settings::Theme) {}

fn apply_autostart(app: &AppHandle, enabled: bool) {
    use tauri_plugin_autostart::ManagerExt;

    let manager = app.autolaunch();
    let _ = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
}

/// The pane holding the Location Services switch.
#[cfg(target_os = "macos")]
const LOCATION_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_LocationServices";

/// Opens the pane holding the Location Services switch.
///
/// Called by the app rather than offered to the user, because once
/// location has been refused `requestWhenInUseAuthorization` returns the
/// refusal without asking anyone: there is no dialog left to raise and
/// this is the only way back, so there is nothing to decide.
fn open_location_settings() {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            // Spelled on one line. Assembled with a continuation it collapsed
            // into literal spaces inside the string, and macOS answers a URL it
            // cannot parse by opening System Settings wherever it last was —
            // which looks exactly like the link pointing somewhere useless.
            .arg(LOCATION_SETTINGS_URL)
            .spawn();
    }
}

/// Reads the authorisation status where the manager actually lives.
fn main_thread_location_status(app: &AppHandle) -> String {
    let (sender, receiver) = std::sync::mpsc::channel();
    let _ = app.run_on_main_thread(move || {
        let _ = sender.send(location::status_name().to_string());
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Polls CoreLocation on the main thread until a fix arrives. The manager
/// needs a run loop, so the work has to hop back to the main thread each
/// time rather than blocking it for the whole wait.
#[tauri::command]
async fn detect_location(app: AppHandle) -> Result<location::DetectedLocation, String> {
    const ATTEMPTS: u32 = 20;
    const GAP: std::time::Duration = std::time::Duration::from_millis(500);

    // Asked before starting, not after failing. Where macOS already holds a
    // refusal, `requestWhenInUseAuthorization` returns it without asking
    // anyone and no fix will ever arrive — so polling for ten seconds and
    // then reporting a timeout spends the user's patience to tell them
    // something that was knowable immediately, and tells them the wrong
    // thing while it is at it.
    //
    // Where it has, the switch is opened here rather than offered as a
    // second button to press. One press of "use my location" should either
    // find a location or put the only remedy in front of the user; making
    // them click again to be taken somewhere they have no choice about is
    // a step that exists only because the app could not make up its mind.
    match location::status_for(main_thread_location_status(&app).as_str()) {
        location::Standing::Refused => {
            open_location_settings();
            return Err(location::LocationError::Denied.message().to_string());
        }
        location::Standing::Unavailable => {
            open_location_settings();
            return Err(location::LocationError::Unavailable.message().to_string());
        }
        location::Standing::Askable => {}
    }

    let timezone = location::timezone_now();
    hold_panel_open(&app.state::<AppState>());
    let starter = app.clone();
    let _ = starter.run_on_main_thread(location::start);

    let releaser = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        for _ in 0..ATTEMPTS {
            let (sender, receiver) = std::sync::mpsc::channel();
            let zone = timezone.clone();
            if app
                .run_on_main_thread(move || {
                    let _ = sender.send(location::poll(zone));
                })
                .is_err()
            {
                return Err(location::LocationError::Unavailable);
            }

            match receiver.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Ok(Some(mut found))) => {
                    let _ = app.run_on_main_thread(location::stop);
                    found.name = location::name_for(found.latitude, found.longitude);
                    return Ok(found);
                }
                Ok(Err(error)) => {
                    let _ = app.run_on_main_thread(location::stop);
                    return Err(error);
                }
                _ => std::thread::sleep(GAP),
            }
        }
        let _ = app.run_on_main_thread(location::stop);
        Err(location::LocationError::TimedOut)
    })
    .await;

    release_panel(&releaser.state::<AppState>());

    match result {
        Ok(Ok(found)) => Ok(found),
        // The bare message cannot tell "macOS never asked" apart from
        // "macOS refused", and those need different things from the user.
        //
        // Read on the main thread, because the manager is thread-local:
        // asking from here built a second manager and reported *its*
        // status, which is always "not answered yet" and told us nothing.
        Ok(Err(error)) => Err(format!(
            "{} (location access: {})",
            error.message(),
            main_thread_location_status(&releaser)
        )),
        Err(_) => Err(location::LocationError::Unavailable.message().to_string()),
    }
}

#[tauri::command]
fn get_stats(
    year: i32,
    month: u32,
    state: tauri::State<AppState>,
) -> Result<stats::StatsView, String> {
    stats::month_stats(Utc::now(), &state.settings.read().unwrap(), &state.log, year, month)
        .map_err(|error| error.message().to_string())
}

/// The version waiting on the releases page, if one is.
///
/// There is no in-app nagging: this answers a question the panel asks when
/// it opens, and the panel is what decides whether to mention it.
#[tauri::command]
async fn available_update(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app.updater().map_err(|error| error.to_string())?;
    // A check that could not be made is an error, not "nothing new": the panel
    // asks again on its next open, and says nothing about it on screen.
    let update = updater.check().await.map_err(|error| error.to_string())?;
    Ok(update.map(|update| update.version))
}

/// Downloads the waiting update, installs it, and restarts into it.
///
/// Only ever called from a button the user pressed. Nothing updates itself
/// behind their back, because a reminder app that disappears mid-afternoon
/// to reinstall itself is a reminder app that missed a prayer.
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;

    let builder = app.updater_builder();
    // On Windows the installer takes over and the app exits from inside the
    // call below, never reaching `quit`. Reminders still on screen have to go
    // first, or they stay there with buttons nobody hears. Setting this hook
    // replaces the plugin's own, so its cleanup is repeated here.
    #[cfg(windows)]
    let builder = {
        let leaving = app.clone();
        builder.on_before_exit(move || {
            notifier::withdraw_all();
            leaving.cleanup_before_exit();
        })
    };
    let updater = builder.build().map_err(|error| error.to_string())?;
    let Some(update) = updater.check().await.map_err(|error| error.to_string())? else {
        return Err("There is no update waiting.".to_string());
    };

    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|error| error.to_string())?;
    app.restart();
}

#[tauri::command]
fn get_qaza(state: tauri::State<AppState>) -> stats::QazaView {
    stats::qaza(&state.log)
}

#[tauri::command]
fn add_madeup(prayer: Prayer, state: tauri::State<AppState>) -> stats::QazaView {
    state.log.add_madeup(prayer, Utc::now());
    stats::qaza(&state.log)
}

#[tauri::command]
fn set_backlog(prayer: Prayer, count: i64, state: tauri::State<AppState>) -> stats::QazaView {
    state.log.set_backlog(prayer, count, Utc::now());
    stats::qaza(&state.log)
}

/// Surah Mulk is a daily habit rather than a prayer, so it gets its own
/// command instead of overloading `log_past` with a sixth pseudo-prayer.
#[tauri::command]
fn log_mulk(
    date: String,
    recited: bool,
    state: tauri::State<AppState>,
) -> Result<(), String> {
    let date: chrono::NaiveDate = date.parse().map_err(|_| "unreadable date".to_string())?;
    // Mulk has no window, so the only thing to rule out is a day that has
    // not arrived. Today stays open all day: it is a nightly habit, and
    // whether it is early or late is not the app's business.
    let future = {
        let settings = state.settings.read().unwrap();
        is_future_day(Utc::now(), date, &settings)
    };
    if future {
        return Err("That day has not come yet.".to_string());
    }
    state.log.set_mulk(date, recited, Utc::now());
    Ok(())
}

#[tauri::command]
fn finish_review(state: tauri::State<AppState>) -> Result<(), String> {
    let today = today::display_date(Utc::now(), &state.settings.read().unwrap())
        .map_err(|error| error.message().to_string())?;
    state.log.mark_reviewed(today);
    Ok(())
}

fn format_remaining(milliseconds: i64) -> String {
    let minutes = milliseconds / 60_000;
    if minutes >= 60 {
        let hours = minutes / 60;
        let rest = minutes % 60;
        if rest == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {rest}m")
        }
    } else if minutes >= 1 {
        format!("{minutes}m")
    } else {
        "<1m".to_string()
    }
}

/// Logging a prayer marks it but must not blank the countdown: how long is
/// left in the window is still worth knowing once you have prayed.
fn tray_title(view: &TodayView) -> String {
    let focus = &view.focus;
    let remaining = format_remaining(focus.remaining_ms);
    match (focus.active, focus.prayed_at.is_some()) {
        (true, true) => format!("{} · {} ✓", focus.label, remaining),
        (true, false) => format!("{} · {}", focus.label, remaining),
        (false, _) => format!("{} in {}", focus.label, remaining),
    }
}

fn refresh_tray_title(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let state = app.state::<AppState>();
    let title = match today::build_view(Utc::now(), &state.settings.read().unwrap(), &state.log) {
        Ok(view) => tray_title(&view),
        // A location the prayer time maths cannot resolve must not leave a
        // stale countdown sitting in the menu bar.
        Err(_) => "—".to_string(),
    };
    // Windows has no room for text beside a tray icon, only a tooltip.
    #[cfg(windows)]
    let _ = tray.set_tooltip(Some(format!("Sakina\n{title}")));
    #[cfg(not(windows))]
    let _ = tray.set_title(Some(title));
}

/// macOS ties a window to the Space it was created on, so a popover built on
/// desktop 1 does not appear while you are on another desktop. These flags
/// fix that case, and Tauri's own `set_visible_on_all_workspaces` sets only
/// the first of them.
///
/// KNOWN GAP: this is still not enough to draw over a *fullscreen* app, even
/// with `FullScreenAuxiliary` and a window level above the fullscreen window.
/// The likely reason is that a plain `NSWindow` owned by an Accessory app
/// cannot take key status over a fullscreen Space — the usual cure is to make
/// the popover an `NSPanel` with the non-activating style mask, which Tauri
/// does not create natively (the `tauri-nspanel` crate exists for exactly
/// this). Revisit before the beta.
#[cfg(target_os = "macos")]
fn float_over_every_space(window: &WebviewWindow) {
    use objc2_app_kit::{NSPopUpMenuWindowLevel, NSWindow, NSWindowCollectionBehavior};

    let Ok(pointer) = window.ns_window() else {
        return;
    };
    // Safety: `ns_window` hands back the NSWindow backing this window, which
    // outlives the borrow because the window owns it.
    let ns_window: &NSWindow = unsafe { &*(pointer as *const NSWindow) };
    ns_window.setCollectionBehavior(
        ns_window.collectionBehavior()
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    ns_window.setLevel(NSPopUpMenuWindowLevel);
}

/// Fires the system notification for a due nudge.
///
/// The delegate installed at startup is what makes this appear at all —
/// macOS will not present a notification while the app that sent it is
/// frontmost unless something says to, and it is what carries the button
/// press back here.
#[cfg(any(target_os = "macos", windows))]
fn notify(app: &AppHandle, due: &scheduler::DueNudge) {
    let title = format!("{} · {} left", due.label, format_remaining(due.remaining_ms));
    let body = if due.ending_soon {
        "Ending soon — have you prayed?"
    } else {
        "Have you prayed?"
    };
    if let Err(error) = notifier::deliver_reminder(store::prayer_name(due.prayer), &title, body) {
        // Nothing to show the user: there is no window open when a reminder
        // fires. Swallowing it is still wrong, so it goes to the log.
        eprintln!("sakina: a reminder could not be shown: {error}");
        let _ = app;
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn notify(_app: &AppHandle, _due: &scheduler::DueNudge) {}

/// What a start notice says under its title: a nudge to get ready, with the
/// Jumu'ah jamaat time when one is set. Anything else says nothing of a
/// jamaat, since most prayers are prayed at home or at work.
fn start_notice_body(jamaat: Option<chrono::NaiveTime>) -> String {
    match jamaat {
        Some(time) => format!("Jamaat at {}. Time to get ready.", time.format("%-I:%M %p")),
        None => "Time to get ready to pray.".to_string(),
    }
}

/// Says a prayer's time has begun. A heads-up rather than a question, so it
/// removes itself after a few seconds — see `notifier::announce`.
#[cfg(any(target_os = "macos", windows))]
fn announce_start(notice: &scheduler::StartNotice) {
    let title = format!("{} has started", notice.label);
    let body = start_notice_body(notice.jamaat);
    if let Err(error) = notifier::announce(store::prayer_name(notice.prayer), &title, &body) {
        eprintln!("sakina: a start notice could not be shown: {error}");
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn announce_start(_notice: &scheduler::StartNotice) {}

/// Someone is back at the Mac after being away since `since`.
///
/// Clears the questions left waiting about prayers whose time has since
/// ended, and says in one notification how many ended unlogged. The prayer
/// still open is left alone: its reminder still applies, and its nudges
/// carry on from here.
#[cfg(any(target_os = "macos", windows))]
fn welcome_back(app: &AppHandle, since: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) {
    let state = app.state::<AppState>();
    let settings = state.settings.read().unwrap();

    let open = today::display_date(now, &settings).ok().and_then(|date| {
        let day = today::day_times_for(date, &settings).ok()?;
        Prayer::ALL
            .into_iter()
            .find(|prayer| window_for(&day, *prayer).contains(now))
    });
    let stale: Vec<&str> = Prayer::ALL
        .into_iter()
        .filter(|prayer| Some(*prayer) != open)
        .map(store::prayer_name)
        .collect();
    // Surah Mulk is asked about only during Isha's night.
    notifier::withdraw_reminders(&stale, open != Some(Prayer::Isha));

    let Ok(ended) = scheduler::ended_while_away(since, now, &settings, &state.log) else {
        return;
    };
    if ended.is_empty() {
        return;
    }
    let labels: Vec<&str> = ended
        .iter()
        .map(|(date, prayer)| today::label_for(*prayer, *date))
        .collect();
    let (title, body) = scheduler::away_summary(&labels);
    if let Err(error) = notifier::deliver_away_summary(&title, &body) {
        eprintln!("sakina: the summary of prayers to log could not be shown: {error}");
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn welcome_back(_app: &AppHandle, _since: chrono::DateTime<Utc>, _now: chrono::DateTime<Utc>) {}

/// Asks whether Surah Mulk has been recited tonight.
#[cfg(any(target_os = "macos", windows))]
fn notify_mulk() {
    if let Err(error) = notifier::deliver_mulk_reminder("Surah Mulk", "Have you recited it tonight?") {
        eprintln!("sakina: a Surah Mulk reminder could not be shown: {error}");
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn notify_mulk() {}

/// Development-only: fires a reminder immediately, since a real one can be
/// most of an hour away.
#[cfg(debug_assertions)]
fn preview_nudge(app: &AppHandle) {
    let state = app.state::<AppState>();
    let Ok(view) = today::build_view(Utc::now(), &state.settings.read().unwrap(), &state.log) else {
        return;
    };
    let focus = view.focus;

    notify(
        app,
        &scheduler::DueNudge {
            prayer: focus.prayer,
            label: focus.label,
            arabic: focus.arabic,
            remaining_ms: focus.remaining_ms,
            window_fraction: focus.window_fraction,
            ending_soon: focus.remaining_ms < 20 * 60_000,
        },
    );
}

/// Runs the window from transparent to opaque through AppKit's own animator,
/// so the fade is driven by the compositor rather than by the web view.
#[cfg(target_os = "macos")]
fn as_ns_window(window: &WebviewWindow) -> Option<&objc2_app_kit::NSWindow> {
    let pointer = window.ns_window().ok()?;
    // Safety: the window owns the NSWindow this pointer refers to.
    Some(unsafe { &*(pointer as *const objc2_app_kit::NSWindow) })
}

#[cfg(target_os = "macos")]
fn hide_for_fade(window: &WebviewWindow) {
    if let Some(ns_window) = as_ns_window(window) {
        ns_window.setAlphaValue(0.0);
    }
}

#[cfg(target_os = "macos")]
fn fade_in(window: &WebviewWindow) {
    use objc2_app_kit::{NSAnimatablePropertyContainer, NSAnimationContext};

    let Some(ns_window) = as_ns_window(window) else {
        return;
    };
    NSAnimationContext::beginGrouping();
    NSAnimationContext::currentContext().setDuration(0.16);
    ns_window.animator().setAlphaValue(1.0);
    NSAnimationContext::endGrouping();
}

fn popover(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("main")
}

/// Centres the panel the first time, then reopens wherever the user last
/// dragged it to.
/// Closes the panel when the user clicks outside the app.
///
/// A global monitor sees only events that go to *other* applications, which
/// is exactly the definition wanted here: a click elsewhere dismisses the
/// panel, and nothing else does.
///
/// Focus was the wrong signal. An auto-hidden menu bar takes focus merely by
/// revealing itself as the pointer nears the top of the screen, so the panel
/// closed while the user was still reaching for the tray icon — and
/// suppressing that left it visible but unfocused, a state it could never
/// blur out of again. A click is the event the user actually performs.
#[cfg(target_os = "macos")]
fn dismiss_on_outside_click(app: AppHandle) {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask};

    let mask = NSEventMask::LeftMouseDown
        | NSEventMask::RightMouseDown
        | NSEventMask::OtherMouseDown;

    let handler = RcBlock::new(move |_event: std::ptr::NonNull<NSEvent>| {
        let state = app.state::<AppState>();
        if state
            .hold_open
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        if state
            .grace_until
            .lock()
            .unwrap()
            .is_some_and(|until| std::time::Instant::now() < until)
        {
            return;
        }
        if let Some(window) = popover(&app) {
            if window.is_visible().unwrap_or(false) {
                remember_position(&app, &window);
                let _ = window.hide();
                *state.dismissed_at.lock().unwrap() = Some(std::time::Instant::now());
            }
        }
    });

    // The returned token must outlive the monitor; letting it drop would
    // unregister it immediately and silently.
    let token = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &handler);
    std::mem::forget(token);
    std::mem::forget(handler);
}

/// Closes the panel when another window takes over.
///
/// On Windows focus is the right signal, unlike on macOS: the taskbar does
/// not reveal itself by taking it. It is checked a moment later rather than
/// on the event, because focus also passes between the window and the web
/// view inside it.
///
/// Not before setup is finished. That screen sends a notification and may
/// send the user to Settings, and closing behind either would lose their
/// place.
#[cfg(windows)]
fn dismiss_on_focus_loss(app: AppHandle, window: &WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    window.on_window_event(move |event| {
        if !matches!(event, tauri::WindowEvent::Focused(false)) {
            return;
        }
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let state = app.state::<AppState>();
            if !state.settings.read().unwrap().onboarded {
                return;
            }
            let Some(window) = popover(&app) else {
                return;
            };
            // Safety: takes nothing and returns a handle that is only
            // compared.
            let front = unsafe { GetForegroundWindow() };
            if window.hwnd().is_ok_and(|own| own.0 == front.0) || !window.is_visible().unwrap_or(false) {
                return;
            }
            remember_position(&app, &window);
            let _ = window.hide();
            *state.dismissed_at.lock().unwrap() = Some(std::time::Instant::now());
        });
    });
}

/// The tray's Quit menu, shown on a right click or a double click.
///
/// Built and popped here rather than handed to `NSStatusItem`, because a
/// menu attached to the status item is one AppKit will open by itself on a
/// single click — see the tray builder. The item's action is `terminate:`
/// with no target, so it travels the responder chain to NSApplication and
/// needs no class of our own.
///
/// Queued rather than shown at once. A tray click is handled inside Tauri's
/// event loop, which holds a lock until the handler returns, and quitting
/// takes that same lock. A menu opened from inside the handler therefore
/// freezes the app the moment Quit is chosen, with its icon still in the
/// menu bar. The main queue runs this once the handler is done.
#[cfg(target_os = "macos")]
fn show_quit_menu(icon: tauri::Rect) {
    use objc2_foundation::NSOperationQueue;

    let block = block2::RcBlock::new(move || pop_quit_menu(icon));
    // Safety: the main queue runs the block on the main thread, and all it
    // holds is a plain rectangle.
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

#[cfg(target_os = "macos")]
fn pop_quit_menu(icon: tauri::Rect) {
    use objc2::{sel, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSEvent, NSMenu, NSMenuItem, NSScreen};
    use objc2_foundation::{NSPoint, NSString};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    unsafe {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Sakina"));
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str("Quit Sakina"),
            Some(sel!(terminate:)),
            &NSString::from_str("q"),
        );
        menu.addItem(&item);

        let screens = NSScreen::screens(mtm);
        // The tray measures in the pixels of the display its icon is on,
        // which is the one the pointer has just clicked.
        let pointer = NSEvent::mouseLocation();
        let scale = screens
            .iter()
            .find(|screen| {
                let frame = screen.frame();
                (frame.origin.x..=frame.origin.x + frame.size.width).contains(&pointer.x)
                    && (frame.origin.y..=frame.origin.y + frame.size.height).contains(&pointer.y)
            })
            .map_or(1.0, |screen| screen.backingScaleFactor());
        // The *primary* screen's height, whichever display was clicked: the
        // origin of Cocoa's coordinates belongs to that one.
        let primary_height = screens
            .firstObject()
            .map_or(0.0, |screen| screen.frame().size.height);
        let (x, y) = below_icon(icon, scale, primary_height);

        menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(x, y), None);
    }
}

/// The bottom left corner of the tray icon, where a menu hangs from, in the
/// coordinates Cocoa places menus by.
///
/// The tray reports physical pixels from the top of the screen. Cocoa wants
/// points from the bottom, so on a Retina display skipping the scale puts the
/// menu twice as far across, against the right edge.
#[cfg(target_os = "macos")]
fn below_icon(icon: tauri::Rect, scale: f64, primary_height: f64) -> (f64, f64) {
    let corner = icon.position.to_logical::<f64>(scale);
    let size = icon.size.to_logical::<f64>(scale);
    (corner.x, primary_height - (corner.y + size.height))
}

/// Shortens the panel where the screen cannot hold all of it, such as a
/// small laptop with its display scaled up. The lists inside scroll.
#[cfg(windows)]
fn fit_to_screen(window: &WebviewWindow) {
    const WIDTH: f64 = 340.0;
    const HEIGHT: f64 = 588.0;
    const MARGIN: f64 = 16.0;

    if let Ok(Some(monitor)) = window.current_monitor() {
        let room = monitor.work_area().size.height as f64 / monitor.scale_factor() - MARGIN;
        let _ = window.set_size(tauri::LogicalSize::new(WIDTH, HEIGHT.min(room)));
    }
}

fn place_popover(app: &AppHandle, window: &WebviewWindow) {
    if let Some(previous) = *app.state::<AppState>().last_position.lock().unwrap() {
        let _ = window.set_position(previous);
        return;
    }

    let Some(monitor) = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten())
    else {
        return;
    };
    let Ok(size) = window.outer_size() else {
        return;
    };

    let screen = monitor.size();
    let origin = monitor.position();
    let _ = window.set_position(PhysicalPosition::new(
        origin.x + (screen.width as i32 - size.width as i32) / 2,
        origin.y + (screen.height as i32 - size.height as i32) / 2,
    ));
}

/// Remembers where the panel was before it closes, so it comes back to the
/// same spot rather than jumping to the middle again.
fn remember_position(app: &AppHandle, window: &WebviewWindow) {
    if let Ok(position) = window.outer_position() {
        app.state::<AppState>()
            .last_position
            .lock()
            .unwrap()
            .replace(position);
    }
}

fn show_popover(app: &AppHandle) {
    show_popover_on(app, None);
}

/// Opens the panel on a given tab rather than Today, for a notification
/// that is about something else.
fn show_popover_on(app: &AppHandle, tab: Option<&'static str>) {
    let Some(window) = popover(app) else {
        return;
    };

    // Placed while still transparent, so the move is never seen. Positioning
    // a hidden window does not reliably stick, hence show first.
    #[cfg(target_os = "macos")]
    hide_for_fade(&window);
    #[cfg(windows)]
    fit_to_screen(&window);
    let _ = window.show();
    place_popover(app, &window);
    #[cfg(target_os = "macos")]
    fade_in(&window);

    let _ = window.set_focus();
    // Lets the web view replay its entrance animation on every open, not
    // just the first time it is created.
    let _ = window.emit_to("main", "popover-shown", tab);
}

fn toggle_popover(app: &AppHandle) {
    let Some(window) = popover(app) else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        remember_position(app, &window);
        let _ = window.hide();
        return;
    }

    // The panel may have been open a moment ago and closed by this very
    // click: the outside-click monitor fires on mouse-down, this runs on
    // mouse-up. Reopening now would undo what the user just did, which they
    // would see as a flicker and an icon that refuses to close.
    //
    // A window is generous enough to cover a slow click and short enough
    // that a deliberate second click still reopens.
    let state = app.state::<AppState>();
    let just_dismissed = state
        .dismissed_at
        .lock()
        .unwrap()
        .take()
        .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(400));
    if just_dismissed {
        return;
    }

    show_popover(app);
}

/// The tray icon as Windows expects it: a click for the panel, a right click
/// for a menu with Quit in it.
///
/// It wears the app icon, not the bare star. That is drawn in black for
/// macOS to recolour, and Windows recolours nothing, so on a dark taskbar it
/// could not be seen.
#[cfg(windows)]
fn build_windows_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::MouseButton;

    let open = MenuItem::with_id(app, "open", "Open Sakina", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Sakina", true, None::<&str>)?;
    let icon = app
        .default_window_icon()
        .cloned()
        .unwrap_or_else(|| Image::new_owned(icon::star_rgba(ICON_SIZE), ICON_SIZE, ICON_SIZE));

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .menu(&Menu::with_items(app, &[&open, &quit_item])?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_popover(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => toggle_popover(tray.app_handle()),
            // The habit on Windows is to double click a tray icon to open
            // it. The first click already did; hiding it here means the
            // release that follows opens it again, not closes it.
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let app = tray.app_handle();
                if let Some(window) = popover(app) {
                    let _ = window.hide();
                }
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}

/// Windows shows a notification's icon from a file, so one is written out
/// next to the records.
#[cfg(windows)]
fn notification_icon(app: &AppHandle) -> Option<std::path::PathBuf> {
    let path = app.path().app_data_dir().ok()?.join("icon.png");
    std::fs::write(&path, include_bytes!("../icons/128x128.png")).ok()?;
    Some(path)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // Has to be the first plugin. Opening Sakina while it is running brings
    // up the panel already there, not a second app with a second tray icon.
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        show_popover(app);
    }));

    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // Tells a start at login, which should be quiet, from the user
            // opening the app, which should show them something.
            if cfg!(windows) { Some(vec![AT_LOGIN]) } else { None },
        ))
        .invoke_handler(tauri::generate_handler![
            available_update,
            install_update,
            get_today,
            log_prayer,
            get_review,
            log_past,
            finish_review,
            get_stats,
            get_qaza,
            add_madeup,
            set_backlog,
            get_settings,
            save_settings,
            preview_reminder,
            send_test_reminder,
            reminder_permission,
            ask_for_reminders,
            open_notification_settings,
            log_mulk,
            hide_panel,
            detect_location
        ])
        // Builder::setup replaces any previous hook rather than chaining, so
        // everything that runs at startup has to live in this one closure.
        .setup(|app| {
            let path = app
                .path()
                .app_data_dir()
                .map(|directory| directory.join("sakina.db"));

            // Losing the database must not cost the user the app: without it
            // logging still works for this session, it just is not kept.
            let log = path
                .ok()
                .and_then(|path| PrayerLog::open(&path).ok())
                .or_else(|| PrayerLog::in_memory().ok())
                .expect("an in-memory database is always available");

            app.manage(AppState::new(log));
            let state = app.state::<AppState>();
            let (startup_theme, onboarded, launch_at_login) = {
                let settings = state.settings.read().unwrap();
                (settings.theme, settings.onboarded, settings.launch_at_login)
            };

            // Applied on every launch, not only when the setting is changed.
            // It used to be applied only from `save_settings`, which meant a
            // fresh install showed the switch on and registered nothing —
            // the app would not actually start at login until the user
            // opened Settings and toggled it. Re-applying also repoints the
            // launch agent after the app is moved or reinstalled, since the
            // agent holds an absolute path.
            apply_autostart(&app.handle().clone(), launch_at_login);

            // A menu bar app, not a windowed one: no Dock icon, no app switcher.
            //
            // Info.plist says so too, with `LSUIElement`, and that is the part
            // that holds. This call alone changes only the running process:
            // macOS still read the bundle as an ordinary app, and clicking any
            // of our notifications brought it forward as one — Dock icon and
            // all, until it was quit. This stays for `tauri dev`, which runs
            // the binary without the bundle and so without its Info.plist.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            #[cfg(any(target_os = "macos", windows))]
            {
                // The delegate has to be in place before any notification
                // arrives, so it goes in at startup rather than on first
                // use. It is what presents a reminder while the panel is
                // open, and what carries the button press back.
                let acting = app.handle().clone();
                let on_act = move |act| {
                    let app = acting.clone();
                    match act {
                        notifier::Act::Prayed(prayer) => {
                            let Some(prayer) = store::prayer_from(&prayer) else {
                                return;
                            };
                            let now = Utc::now();
                            let state = app.state::<AppState>();
                            let date = today::display_date(
                                now,
                                &state.settings.read().unwrap(),
                            );
                            if let Ok(date) = date {
                                state.log.set(date, prayer, LoggedStatus::Prayed, now);
                            }
                            refresh_tray_title(&app);
                        }
                        notifier::Act::Recited => {
                            let now = Utc::now();
                            let state = app.state::<AppState>();
                            let date = today::display_date(
                                now,
                                &state.settings.read().unwrap(),
                            );
                            if let Ok(date) = date {
                                state.log.set_mulk(date, true, now);
                            }
                        }
                        notifier::Act::Opened => {
                            let opener = app.clone();
                            let _ = app
                                .run_on_main_thread(move || show_popover(&opener));
                        }
                        notifier::Act::OpenedLog => {
                            let opener = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                show_popover_on(&opener, Some("stats"))
                            });
                        }
                    }
                };
                #[cfg(target_os = "macos")]
                notifier::install(on_act);
                #[cfg(windows)]
                notifier::install(
                    &app.config().identifier,
                    notification_icon(app.handle()).as_deref(),
                    on_act,
                );
            }

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                float_over_every_space(&window);

                #[cfg(target_os = "macos")]
                let _ = window_vibrancy::apply_vibrancy(
                    &window,
                    window_vibrancy::NSVisualEffectMaterial::Popover,
                    None,
                    Some(14.0),
                );

                // Dismissal is driven by clicks, not focus — see
                // `dismiss_on_outside_click`.
                #[cfg(target_os = "macos")]
                dismiss_on_outside_click(app.handle().clone());
                #[cfg(windows)]
                dismiss_on_focus_loss(app.handle().clone(), &window);
            }

            // No menu is attached to the tray icon, deliberately.
            //
            // `tray-icon` 0.24 calls `NSStatusItem::setMenu` as soon as one
            // is given and only *later* decides whether to pop it, relying on
            // a custom view intercepting `mouseDown:` to stop AppKit showing
            // it first. macOS 27 no longer lets that view win, so every left
            // click opened the Quit menu instead of the panel.
            //
            // Upstream 0.25 fixes this by attaching the menu only for the
            // instant a click needs it, but stable Tauri pins ^0.24. Owning
            // no menu at all reaches the same place and cannot break again:
            // `show_quit_menu` builds one and pops it when it is asked for.
            #[cfg(not(windows))]
            TrayIconBuilder::with_id(TRAY_ID)
                .icon(Image::new_owned(
                    icon::star_rgba(ICON_SIZE),
                    ICON_SIZE,
                    ICON_SIZE,
                ))
                .icon_as_template(true)
                .on_tray_icon_event(|tray, event| match event {
                    // Where people look for Quit first. On release, like the
                    // left click, so the menu does not open under a button
                    // still held down and take its release as a choice.
                    #[cfg(target_os = "macos")]
                    TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Right,
                        button_state,
                        rect,
                        ..
                    } => {
                        if button_state == MouseButtonState::Up {
                            show_quit_menu(rect);
                        }
                    }
                    TrayIconEvent::Click {
                        button_state: MouseButtonState::Up,
                        ..
                    } => toggle_popover(tray.app_handle()),
                    // A double click arrives *after* two ordinary clicks, so
                    // the panel has already opened and closed by now. Hiding
                    // it again is harmless and covers the case where an odd
                    // number of clicks left it open.
                    TrayIconEvent::DoubleClick { rect, .. } => {
                        let app = tray.app_handle().clone();
                        let opener = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if let Some(window) = opener.get_webview_window("main") {
                                let _ = window.hide();
                            }
                            #[cfg(target_os = "macos")]
                            show_quit_menu(rect);
                        });
                    }
                    _ => {}
                })
                .build(app)?;
            #[cfg(windows)]
            build_windows_tray(app.handle())?;

            apply_appearance(&app.handle().clone(), startup_theme);

            // On a first run the tray star alone is too quiet an invitation,
            // so the panel opens itself once to introduce the app.
            //
            // On Windows it opens whenever the user is the one who started
            // it: a shortcut that appears to do nothing reads as broken.
            let opened_by_hand =
                cfg!(windows) && !std::env::args().any(|argument| argument == AT_LOGIN);
            if !onboarded || opened_by_hand {
                let handle = app.handle().clone();
                let opener = handle.clone();
                let _ = handle.run_on_main_thread(move || show_popover(&opener));
            }

            // A change in whether anyone is at the Mac wakes the loop early,
            // so a return is answered as the screen unlocks, not up to a
            // tick later.
            let (wake, woken) = std::sync::mpsc::channel::<()>();
            let waker = wake.clone();
            presence::install(move || {
                let _ = waker.send(());
            });

            let handle = app.handle().clone();
            std::thread::spawn(move || {
                // Held so the channel never reads as closed, which would
                // turn the wait below into a spin.
                let _wake = wake;
                let mut away_since = None;
                loop {
                    refresh_tray_title(&handle);

                    let state = handle.state::<AppState>();
                    let now = Utc::now();
                    let away = presence::is_away();
                    if away {
                        away_since.get_or_insert(now);
                    } else if let Some(since) = away_since.take() {
                        welcome_back(&handle, since, now);
                    }

                    // Polled while away too, and only the delivery skipped:
                    // polling records what fell due, so a return does not
                    // bring a backlog of reminders nobody was there for.
                    //
                    // The opening first: a nudge never fires at the very
                    // start of a window, since the first one waits for its
                    // offset.
                    if let Ok(Some(notice)) =
                        state
                            .scheduler
                            .poll_start(now, &state.settings.read().unwrap(), &state.log)
                    {
                        if !away {
                            announce_start(&notice);
                        }
                    }
                    if let Ok(Some(due)) =
                        state
                            .scheduler
                            .poll(now, &state.settings.read().unwrap(), &state.log)
                    {
                        if !away {
                            notify(&handle, &due);
                        }
                    }
                    if let Ok(true) =
                        state
                            .scheduler
                            .poll_mulk(now, &state.settings.read().unwrap(), &state.log)
                    {
                        if !away {
                            notify_mulk();
                        }
                    }

                    let _ = woken.recv_timeout(std::time::Duration::from_secs(TICK_SECONDS));
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-06-15 in Gujranwala: Fajr is well past by mid-afternoon and
    /// Isha has not arrived, so one fixed instant exercises both answers.
    fn mid_afternoon() -> chrono::DateTime<Utc> {
        "2026-06-15T11:00:00Z".parse().expect("a valid instant")
    }

    #[test]
    fn a_prayer_still_to_come_cannot_be_logged() {
        let settings = Settings::for_tests();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();

        // Isha is hours away, and the month grid is for correcting the
        // record rather than predicting it.
        assert!(has_begun(mid_afternoon(), date, Prayer::Isha, &settings).is_err());
    }

    #[test]
    fn the_start_notice_names_the_jamaat_time_when_there_is_one() {
        let jamaat = chrono::NaiveTime::from_hms_opt(16, 30, 0);
        assert_eq!(start_notice_body(jamaat), "Jamaat at 4:30 PM. Time to get ready.");
        assert_eq!(start_notice_body(None), "Time to get ready to pray.");
    }

    #[test]
    fn a_prayer_whose_time_has_passed_can_be_logged() {
        let settings = Settings::for_tests();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();

        assert!(has_begun(mid_afternoon(), date, Prayer::Fajr, &settings).is_ok());
    }

    #[test]
    fn a_day_that_has_not_arrived_cannot_be_logged() {
        let settings = Settings::for_tests();
        let now = mid_afternoon();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();

        assert!(!is_future_day(now, today, &settings), "today is loggable");
        assert!(
            !is_future_day(now, today - chrono::Duration::days(1), &settings),
            "and so is yesterday"
        );
        assert!(
            is_future_day(now, today + chrono::Duration::days(1), &settings),
            "tomorrow is not"
        );
    }

    #[test]
    fn a_logged_prayer_keeps_its_countdown_in_the_menu_bar() {
        use chrono::Utc;
        let settings = Settings::for_tests();
        let log = PrayerLog::in_memory().unwrap();
        let now = Utc::now();

        let before = today::build_view(now, &settings, &log).unwrap();
        let title_before = tray_title(&before);

        if before.focus.active {
            let date = today::display_date(now, &settings).unwrap();
            log.set(date, before.focus.prayer, LoggedStatus::Prayed, now);
            let after = today::build_view(now, &settings, &log).unwrap();
            let title_after = tray_title(&after);

            assert!(title_after.ends_with('✓'));
            // The countdown itself survives; only a tick is added.
            assert!(title_after.starts_with(title_before.as_str()));
        }
    }

    #[test]
    fn remaining_time_reads_the_way_the_menu_bar_needs_it() {
        assert_eq!(format_remaining(72 * 60_000), "1h 12m");
        assert_eq!(format_remaining(120 * 60_000), "2h");
        assert_eq!(format_remaining(42 * 60_000), "42m");
        assert_eq!(format_remaining(30_000), "<1m");
    }

    /// The same icon, 1200 points across in a menu bar 24 points tall, as
    /// an ordinary display and a Retina one would each report it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_quit_menu_hangs_from_the_icon_on_any_display() {
        let icon = |scale: f64| tauri::Rect {
            position: PhysicalPosition::new(1200.0 * scale, 0.0).into(),
            size: tauri::PhysicalSize::new(90.0 * scale, 24.0 * scale).into(),
        };
        assert_eq!(below_icon(icon(1.0), 1.0, 900.0), (1200.0, 876.0));
        assert_eq!(below_icon(icon(2.0), 2.0, 900.0), (1200.0, 876.0));
    }
}
