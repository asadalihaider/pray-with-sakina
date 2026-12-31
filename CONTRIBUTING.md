# Working on Sakina

Bug reports and pull requests are both welcome. For anything large, open an
issue first so we can agree on the shape of it.

## Building it

Needs [Rust](https://www.rust-lang.org/tools/install) and Node 20+.

```bash
npm install
npm run tauri dev
```

Reminders will not behave under `tauri dev`: an unbundled binary is not
registered with Launch Services, so macOS misattributes the notification and a
click cannot route back to the app. Test them against a real bundle instead —
`./reinstall.sh` quits, builds, replaces the installed copy and relaunches, and
`./reinstall.sh --fresh` also wipes your records so onboarding runs from the top.

Tests — 116 of them, covering the prayer time maths, window rules, the nudge
schedule, the storage layer, the review floor, and the settings migrations:

```bash
cd src-tauri && cargo test
```

### On Windows

Also needs the Microsoft C++ Build Tools, with the "Desktop development with
C++" workload.

```powershell
npm install
npm run tauri build
```

The installer lands in `src-tauri/target/release/bundle/nsis`. What differs from
the Mac build is in `tauri.windows.conf.json`, which Tauri merges over
`tauri.conf.json`. Setting an array there replaces the whole array, so the
window is described in full in both.

It also turns update signing off, so building needs no key. Releases turn it
back on.

### The signature is not optional

`UNUserNotificationCenter` refuses an ad-hoc signed app outright: asking for
permission returns denied without ever showing a prompt, and delivery fails
with `UNErrorDomain` 1, "notifications not allowed".

Any ordinary signature satisfies it — it does **not** have to come from a paid
Apple Developer account. A self-signed certificate works, and that is what
both local builds and releases use:

```bash
# once, then it lives in your login keychain
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
  -keyout key.pem -out cert.pem \
  -subj "/CN=Sakina Signing/O=Sakina" \
  -addext "basicConstraints=critical,CA:false" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning"
openssl pkcs12 -export -inkey key.pem -in cert.pem -out id.p12 \
  -passout pass:CHANGEME -name "Sakina Signing" \
  -certpbe PBE-SHA1-3DES -keypbe PBE-SHA1-3DES -macalg sha1
security import id.p12 -k ~/Library/Keychains/login.keychain-db -P CHANGEME -A
```

The legacy PKCS#12 algorithms are deliberate: macOS cannot read what OpenSSL 3
produces by default.

Signing also turns on the hardened runtime, which is why
[`Entitlements.plist`](src-tauri/Entitlements.plist) exists. Without
`com.apple.security.personal-information.location` in it, `locationd` refuses
to raise the permission prompt at all — no error, no dialog, nothing.

macOS keys both permissions to the bundle identifier **and** the signing
certificate, so a build signed with a different certificate is a different app
as far as the system is concerned: permissions reset and the prompts return.
Releases are therefore always signed with the same certificate.

Updates carry a **second, unrelated signature** — Tauri's own, nothing to do
with Apple — which is what lets the app refuse an update it cannot verify.
Both keys are a release's whole identity: lose the certificate and every user
re-grants their permissions, lose the updater key and no further update can be
installed by anyone already running the app.

## Releasing

Raise the version in `package.json` and `src-tauri/tauri.conf.json`, merge, then
push a matching tag:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

[`release.yml`](.github/workflows/release.yml) builds the Mac app and the
Windows installer side by side and publishes them as one release. If either
fails, neither is published.

A tag with a hyphen, like `v0.1.0-test`, becomes a pre-release: a full run of the
workflow that no installed copy is offered.

The Windows installer carries the updater signature but no code-signing
certificate, so SmartScreen warns about it on first install.

## How it is put together

Tauri 2, with a React + TypeScript front end and the logic in Rust.

```
src-tauri/src/
  engine/      prayer times, windows, nudge schedule, prayer state — pure
               functions with no clock of their own, so tests can fix time
  scheduler.rs decides when a reminder is due
  notifier.rs  UNUserNotificationCenter: permission, delivery, the Prayed button
  notifier_windows.rs
               the same functions, through Windows toasts
  presence.rs  whether anyone is there: locked, asleep, switched user
  store.rs     SQLite: prayer logs, Qaza entries, Surah Mulk, settings
  settings.rs  settings, and the migrations that got them here
  today.rs     builds what the Today tab shows
  stats.rs     the month grid, streaks and the Qaza ledger
  location.rs  CoreLocation, and naming a place without disclosing it
  icon.rs      the menu bar star, rasterised at runtime
src/           the panel: Today, Stats, Qaza, Settings, onboarding
```

**The engine takes `now` as an argument.** Nothing in it reads the clock, so
daylight saving, an Isha window crossing midnight, and waking from sleep after
a window closed are all ordinary test cases rather than things to find in
production.

**The scheduler is a Rust loop, not a web view timer.** A hidden web view can
be throttled by App Nap, which would silently stop reminders. A thread
comparing the clock every 30 seconds also handles sleep for free: the first
tick after waking notices what was missed, and fast-forwards to a single
reminder rather than a burst of the ones it slept through.

**Prayer state is derived, not stored.** A logged answer wins; otherwise the
state falls out of `now` against the window. That is what makes closing a
laptop through a whole window correct without any sleep handling.

### Prayer times

The [`salah`](https://crates.io/crates/salah) crate, defaulting to the Karachi
method with Hanafi Asr. Any of eleven methods, either madhab, and a per-prayer
minute shift to match a local timetable.

The crate panics outright on a few extreme high-latitude, near-solstice
locations — Reykjavik in June, for one — so the engine contains that and
returns an error instead of taking the app down.
