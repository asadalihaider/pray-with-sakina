//! Reminders through Windows toast notifications.
//!
//! The Windows half of `notifier`, with the same functions as the macOS one
//! so the rest of the app does not care which it is talking to.
//!
//! Two things are easier here than on macOS. There is no permission prompt:
//! an app may notify until the user turns it off. And whether a reminder
//! waits is ours to say, not a setting to be talked into — a toast with the
//! `reminder` scenario stays on screen until it is answered.
//!
//! One thing is harder. Windows only shows toasts from an app it can name,
//! and a plain executable has no name. `install` registers one.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::UI::Notifications::{
    NotificationSetting, ToastActivatedEventArgs, ToastNotification, ToastNotificationManager,
    ToastNotifier,
};

const GROUP: &str = "sakina";
const TEST_IDENTIFIER: &str = "test";
const MULK_IDENTIFIER: &str = "mulk";
const AWAY_IDENTIFIER: &str = "away";

const PRAYED_ACTION: &str = "prayed";
const RECITED_ACTION: &str = "recited";
const LOG_NOW_ACTION: &str = "log-now";

/// How long a start notice stays before Sakina takes it back.
const NOTICE_LIFETIME: Duration = Duration::from_secs(7);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Style {
    Off,
    Persistent,
    #[default]
    Unknown,
}

/// What Windows will do with a reminder, in the shape the UI shares with
/// macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Presentation {
    pub permission: Permission,
    pub style: Style,
    pub on_screen: bool,
    pub in_centre: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Permission {
    Granted,
    Denied,
    #[default]
    Unknown,
}

/// What the user did with a reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Prayed(String),
    Recited,
    Opened,
    OpenedLog,
}

type Handler = Box<dyn Fn(Act) + Send + Sync>;
static ON_ACT: OnceLock<Handler> = OnceLock::new();
static APP_ID: OnceLock<HSTRING> = OnceLock::new();
/// Toasts still waiting for an answer. A click is delivered to the object
/// that posted the toast, so dropping it would leave a button that does
/// nothing.
static WAITING: LazyLock<Mutex<HashMap<String, ToastNotification>>> =
    LazyLock::new(Mutex::default);

fn explain(error: windows::core::Error) -> String {
    error.message()
}

fn app_id() -> Result<&'static HSTRING, String> {
    APP_ID
        .get()
        .ok_or_else(|| "Notifications have not been set up yet.".to_string())
}

fn toaster() -> Result<ToastNotifier, String> {
    ToastNotificationManager::CreateToastNotifierWithId(app_id()?).map_err(explain)
}

/// Gives Windows a name and an icon to show on Sakina's notifications, and
/// remembers who to tell when one is answered.
pub fn install(app_id: &str, icon: Option<&Path>, on_act: impl Fn(Act) + Send + Sync + 'static) {
    let _ = ON_ACT.set(Box::new(on_act));

    let key = format!("Software\\Classes\\AppUserModelId\\{app_id}");
    register(&key, "DisplayName", "Sakina");
    if let Some(icon) = icon {
        register(&key, "IconUri", &icon.to_string_lossy());
    }

    let id = HSTRING::from(app_id);
    // Safety: a valid, null-terminated string that outlives the call.
    if let Err(error) = unsafe { SetCurrentProcessExplicitAppUserModelID(&id) } {
        eprintln!("sakina: could not name the app to Windows: {error}");
    }
    let _ = APP_ID.set(id);
}

fn register(key: &str, name: &str, value: &str) {
    let wide: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // Safety: the pointer and byte length describe `wide`, which outlives
    // the call.
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &key,
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            (wide.len() * 2) as u32,
        )
    };
    if result.is_err() {
        eprintln!("sakina: could not register {name} for notifications: {result:?}");
    }
}

/// Nothing to ask on Windows, so this only reads what is allowed.
pub fn request() -> Permission {
    presentation().permission
}

pub fn presentation() -> Presentation {
    let permission = match toaster().map(|toaster| toaster.Setting()) {
        Ok(Ok(NotificationSetting::Enabled)) => Permission::Granted,
        Ok(Ok(_)) => Permission::Denied,
        // Windows keeps no settings for an app until its first notification.
        // No record means nobody has refused, and waiting for one would mean
        // never sending the notification that creates it.
        Ok(Err(error)) if error.code() == ERROR_NOT_FOUND.to_hresult() => Permission::Granted,
        _ => Permission::Unknown,
    };
    let allowed = permission == Permission::Granted;
    Presentation {
        permission,
        style: match permission {
            Permission::Granted => Style::Persistent,
            Permission::Denied => Style::Off,
            Permission::Unknown => Style::Unknown,
        },
        on_screen: allowed,
        in_centre: allowed,
    }
}

/// Markup characters in a label would otherwise make the whole toast
/// unreadable to Windows, and an unreadable toast is never shown.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `buttons` are (action, label). Any button makes the toast wait on screen,
/// since a question that leaves by itself is the thing this app exists to
/// prevent.
fn markup(title: &str, body: &str, buttons: &[(&str, &str)]) -> String {
    let scenario = if buttons.is_empty() {
        ""
    } else {
        " scenario=\"reminder\""
    };
    let actions: String = buttons
        .iter()
        .map(|(action, label)| {
            format!(
                "<action activationType=\"background\" arguments=\"{}\" content=\"{}\"/>",
                escape(action),
                escape(label)
            )
        })
        .collect();
    format!(
        "<toast{scenario}><visual><binding template=\"ToastGeneric\"><text>{}</text>\
         <text>{}</text></binding></visual><actions>{actions}</actions></toast>",
        escape(title),
        escape(body)
    )
}

/// What an answer means, given which toast it came from. An empty action is
/// a click on the toast itself.
fn act_for(identifier: &str, action: &str) -> Option<Act> {
    match action {
        PRAYED_ACTION => prayer_from(identifier).map(Act::Prayed),
        RECITED_ACTION => Some(Act::Recited),
        LOG_NOW_ACTION => Some(Act::OpenedLog),
        "" if identifier == AWAY_IDENTIFIER => Some(Act::OpenedLog),
        "" => Some(Act::Opened),
        // "Got it" and "Later": closing the toast was the whole request.
        _ => None,
    }
}

fn post(
    identifier: &str,
    title: &str,
    body: &str,
    buttons: &[(&str, &str)],
) -> Result<(), String> {
    let document = XmlDocument::new().map_err(explain)?;
    document
        .LoadXml(&HSTRING::from(markup(title, body, buttons)))
        .map_err(explain)?;
    let toast = ToastNotification::CreateToastNotification(&document).map_err(explain)?;
    // A toast with the same tag replaces the one already waiting, so an
    // afternoon away leaves one question about Zuhr and not ten.
    toast.SetTag(&HSTRING::from(identifier)).map_err(explain)?;
    toast.SetGroup(&HSTRING::from(GROUP)).map_err(explain)?;

    let origin = identifier.to_string();
    toast
        .Activated(&TypedEventHandler::new(
            move |_, arguments: windows::core::Ref<'_, windows::core::IInspectable>| {
                let action = arguments
                    .as_ref()
                    .and_then(|arguments| arguments.cast::<ToastActivatedEventArgs>().ok())
                    .and_then(|arguments| arguments.Arguments().ok())
                    .map(|arguments| arguments.to_string())
                    .unwrap_or_default();
                if let (Some(handler), Some(act)) = (ON_ACT.get(), act_for(&origin, &action)) {
                    handler(act);
                }
                Ok(())
            },
        ))
        .map_err(explain)?;

    toaster()?.Show(&toast).map_err(explain)?;
    WAITING
        .lock()
        .unwrap()
        .insert(identifier.to_string(), toast);
    Ok(())
}

/// Posts a test reminder. Its button only closes it: a sample must never be
/// able to record a prayer.
pub fn deliver(title: &str, body: &str) -> Result<(), String> {
    post(TEST_IDENTIFIER, title, body, &[("dismiss", "Got it")])
}

pub fn deliver_reminder(prayer: &str, title: &str, body: &str) -> Result<(), String> {
    post(
        &reminder_identifier(prayer),
        title,
        body,
        &[(PRAYED_ACTION, "Prayed"), ("dismiss", "Later")],
    )
}

pub fn deliver_mulk_reminder(title: &str, body: &str) -> Result<(), String> {
    post(
        MULK_IDENTIFIER,
        title,
        body,
        &[(RECITED_ACTION, "Recited"), ("dismiss", "Later")],
    )
}

pub fn deliver_away_summary(title: &str, body: &str) -> Result<(), String> {
    post(
        AWAY_IDENTIFIER,
        title,
        body,
        &[(LOG_NOW_ACTION, "Log now"), ("dismiss", "Not now")],
    )
}

/// Says a prayer's time has begun, then takes it back. A heads-up rather
/// than a question, so it has no button and does not wait.
pub fn announce(prayer: &str, title: &str, body: &str) -> Result<(), String> {
    let identifier = start_identifier(prayer);
    post(&identifier, title, body, &[])?;
    std::thread::spawn(move || {
        std::thread::sleep(NOTICE_LIFETIME);
        withdraw(&identifier);
    });
    Ok(())
}

/// Takes back the reminders for these prayers, and the Surah Mulk one when
/// asked.
pub fn withdraw_reminders(prayers: &[&str], mulk: bool) {
    for prayer in prayers {
        withdraw(&reminder_identifier(prayer));
    }
    if mulk {
        withdraw(MULK_IDENTIFIER);
    }
}

/// Takes everything back. Once Sakina has quit there is nobody left to hear
/// a button, so none may be left on screen.
pub fn withdraw_all() {
    let waiting: Vec<String> = WAITING.lock().unwrap().keys().cloned().collect();
    for identifier in waiting {
        withdraw(&identifier);
    }
}

fn withdraw(identifier: &str) {
    let toast = WAITING.lock().unwrap().remove(identifier);
    // Only what this run posted, and an error means it is already gone.
    if let (Some(toast), Ok(toaster)) = (toast, toaster()) {
        let _ = toaster.Hide(&toast);
    }
    if let (Ok(id), Ok(history)) = (app_id(), ToastNotificationManager::History()) {
        let _ = history.RemoveGroupedTagWithId(
            &HSTRING::from(identifier),
            &HSTRING::from(GROUP),
            id,
        );
    }
}

fn reminder_identifier(prayer: &str) -> String {
    format!("prayer:{prayer}")
}

fn start_identifier(prayer: &str) -> String {
    format!("start:{prayer}")
}

fn prayer_from(identifier: &str) -> Option<String> {
    identifier.strip_prefix("prayer:").map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prayed_button_names_its_prayer() {
        assert_eq!(
            act_for(&reminder_identifier("asr"), PRAYED_ACTION),
            Some(Act::Prayed("asr".into()))
        );
    }

    #[test]
    fn nothing_but_a_reminder_can_log_a_prayer() {
        assert_eq!(act_for(TEST_IDENTIFIER, PRAYED_ACTION), None);
        assert_eq!(act_for(&start_identifier("zuhr"), PRAYED_ACTION), None);
    }

    #[test]
    fn closing_a_reminder_does_nothing_and_clicking_it_opens_the_panel() {
        assert_eq!(act_for(&reminder_identifier("asr"), "dismiss"), None);
        assert_eq!(act_for(&reminder_identifier("asr"), ""), Some(Act::Opened));
        assert_eq!(act_for(AWAY_IDENTIFIER, ""), Some(Act::OpenedLog));
    }

    #[test]
    fn only_a_question_waits_on_screen() {
        assert!(markup("t", "b", &[(PRAYED_ACTION, "Prayed")]).contains("scenario=\"reminder\""));
        assert!(!markup("t", "b", &[]).contains("scenario"));
    }

    #[test]
    fn every_toast_is_markup_windows_can_read() {
        let document = XmlDocument::new().unwrap();
        let text = markup("Jumu'ah <1m & \"left\"", "b", &[(PRAYED_ACTION, "Prayed")]);
        document.LoadXml(&HSTRING::from(text)).unwrap();
    }
}
