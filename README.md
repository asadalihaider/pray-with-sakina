# Sakina

**A Mac menu bar app that keeps asking until you've prayed.**

[![Latest release](https://img.shields.io/github/v/release/asadalihaider/pray-with-sakina)][latest]
![macOS 13+](https://img.shields.io/badge/macOS-13%2B-black)
[![MIT licence](https://img.shields.io/github/license/asadalihaider/pray-with-sakina)](LICENSE)

![Asr is running out while someone codes. Sakina asks if they have prayed, one click logs it, and the panel shows the day, the month and the qaza count.](docs/demo.gif)

<sub>The app's real interface, shown with made-up data on an illustrated desktop.</sub>

## Why

You heard the adhan. You meant to get up after this one fix. Then it was
Maghrib.

If you work at a laptop, you rarely *forget* a prayer. You lose it to the
screen. One notification at the start of Asr doesn't help with that, because
you swipe it away and carry on. Sakina asks again, more often as the time runs
out, and goes quiet the moment you say you've prayed.

## Install

Paste this into Terminal. It downloads the latest release into Applications
and opens it:

```bash
curl -L https://github.com/asadalihaider/pray-with-sakina/releases/latest/download/Sakina.zip \
  | tar -xf - -C /Applications && open /Applications/Sakina.app
```

Free, open source, no account. Needs macOS 13 or later, Apple silicon or Intel.

<details>
<summary><b>Homebrew, or a normal download</b></summary>

<br>

```bash
brew install --cask asadalihaider/sakina/sakina
```

Or download `Sakina.zip` from [the latest release][latest], unzip it, and drag
**Sakina.app** into Applications.

Either way, macOS will say on first launch that it *"could not verify Sakina is
free of malware"*. Sakina is signed but not notarised, because notarising means
paying Apple $99 a year and this is a weekend project. To open it:

1. Click **Done** on the warning
2. Open **System Settings → Privacy & Security**
3. Scroll to the bottom and click **Open Anyway**

You do this once. The Terminal command above avoids it because macOS only runs
this check on files marked as downloaded by a browser or Homebrew, and `curl`
does not add that mark. The code is all here if you would rather read it or
[build it yourself](CONTRIBUTING.md).

</details>

On first run Sakina asks for **notifications**, which are most of the app, and
offers to use your **location** to work out prayer times. You can search for
your city instead. It also starts at login, which you can turn off in Settings.

> [!TIP]
> Set Sakina's notification style to **Alerts** when onboarding offers it.
> Reminders then wait on screen instead of vanishing after a few seconds.

## What it does

- **Countdown in the menu bar.** The current prayer and the time left, like
  `Maghrib · 1h 7m`.
- **Reminders that speed up.** Every 30 minutes, then every 15 in the last
  hour, then every 5 in the last 20 minutes. Log the prayer from the
  notification and they stop.
- **A heads-up when each prayer starts**, with your Jumu'ah time on
  Fridays if you set one.
- **An honest record.** A prayer you never answered is *Unlogged*, not missed.
  Only you can mark one missed.
- **The month at a glance.** See which prayer you tend to lose, and fix gaps in
  a click.
- **Qaza counter.** Add your backlog and watch it shrink as you make prayers up.
  Each one settles your oldest missed day, which turns yellow in the month grid.
- **Surah Mulk.** An optional nightly habit with its own streak.
- **Your calculation.** Eleven methods, Hanafi or Shafi Asr, and per-prayer
  minute shifts to match your local timetable.

## Privacy

No account, no analytics. Your prayer records stay in a file on your Mac. There
are two ways to set your location:

- **Search a city** — the text you type goes to Open-Meteo's keyless geocoder,
  which returns coordinates and an IANA timezone. Your position does not.
- **Use my location** — CoreLocation resolves position from nearby Wi-Fi, since
  a Mac has no GPS. The timezone comes from the system clock, and the city name
  from Apple's own geocoder, which already holds the coordinates.

Everything is stored at
`~/Library/Application Support/dev.asadalihaider.sakina/sakina.db`, separate
from the app bundle — rebuilding or reinstalling will not touch your history.

## Updates

Sakina checks for a new version when it starts, and when you open the panel if
six hours have passed. Nothing installs until you press **Update and restart**,
and every update is checked against a signing key built into the app.

## Known limitations

These are real, and most of them are not fixable from inside an app.

| | |
|---|---|
| Reminders are suppressed during **Focus / Do Not Disturb** | macOS only allows an app past Focus with the Time Sensitive entitlement, which needs a paid developer account and the user opting in. Not something a setting can force. |
| Builds are **not notarised** | See [Install](#install). Signing is free and the app is signed; notarisation is the paid part. |
| Reminders only **wait on screen** if you pick **Alerts** | macOS defaults every app to *Banners*, which dismiss themselves after a few seconds. No API can change that default — the style belongs to you. Onboarding sends a test reminder and links straight to the setting. |
| The panel does not appear over a **fullscreen app** | Apple's own SwiftUI `MenuBarExtra` has the same problem, and the documented `presentationOptions` workaround is ignored. |
| An auto-hidden **menu bar** still hides behind the panel | macOS reveals it for the pointer or a real `NSMenu`, and a web view can be neither. |
| The tray icon has **no right-click menu**; Quit is on a **double click** | `tray-icon` 0.24 attaches a menu to the status item permanently, and macOS 27 pops it on left click, swallowing every attempt to open the panel. The menu is built and shown by hand instead. |

**macOS only.** The notification path is an empty stub on other platforms, so a
Windows or Linux build would run without the feature it exists for.

## Contributing

Built with Tauri 2, Rust, React and TypeScript.
[CONTRIBUTING.md](CONTRIBUTING.md) covers building it, signing, and how the
code is laid out. Found a bug, or a prayer time that looks wrong?
[Open an issue](https://github.com/asadalihaider/pray-with-sakina/issues).

If Sakina helps you catch a prayer you would have lost, a ⭐ helps other people
find it.

## Licence

MIT. See [LICENSE](LICENSE).

[latest]: https://github.com/asadalihaider/pray-with-sakina/releases/latest
