# Developing Starport

[Build an app](build.md) · [Run tests](#testing) · [Benchmark transfers](benchmarks.md) · [Publish a release](releases.md)

Contributions use the same [GPLv3 license](../LICENSE) and [app store exception](../APP-STORE-EXCEPTION.md) as Starport.

## Project layout

The native apps share a Rust workspace. Start with [starport-core](../crates/starport-core/src/lib.rs)
for protocols and transfers, or [starport-client](../crates/starport-client/src/lib.rs) for behavior
shared by the apps, including authentication prompts, search, caching, edits, and transfer queues.

| App | Interface | Entry point |
| --- | --- | --- |
| macOS | Swift and AppKit | [AppDelegate.swift](../apps/mac/Starport/App/AppDelegate.swift) |
| iPhone and iPad | Swift, UIKit, and SwiftUI | [AppDelegate.swift](../apps/ios/Starport/App/AppDelegate.swift) |
| Android | Kotlin and Jetpack Compose | [AppModel.kt](../apps/android/app/src/main/kotlin/com/dangeredwolf/starport/model/AppModel.kt) |
| Windows | C# and WinUI 3 | [App.xaml.cs](../apps/windows/Starport/App.xaml.cs) |
| Linux | Rust, GTK, and libadwaita | [main.rs](../apps/linux/src/main.rs) |
| Command line | Rust | [main.rs](../crates/starport-cli/src/main.rs) |

- SSH connections are made in [connection.rs](../crates/starport-core/src/sftp/connection.rs). A
  [route](../crates/starport-core/src/route.rs) opens the streams that protocols run on, either directly
  or through a [gateway](../crates/starport-core/src/sftp/gateway.rs), which is a shared connection to
  a jump host. New protocols must open every connection through their route.
- [starport-ffi](../crates/starport-ffi) exposes the core and client to Swift, Kotlin, and C# through
  [UniFFI](https://mozilla.github.io/uniffi-rs/). [starport-bindgen](../crates/starport-bindgen)
  generates the bindings, including the [C# generator](../crates/starport-bindgen/src/csharp.rs).
- [apps/apple](../apps/apple) contains shared Swift code and Shortcuts actions.
  [starport-mirror](../crates/starport-mirror) tracks remote changes for the iOS Files extension.
- [starport-sync](../crates/starport-sync/src/lib.rs) synchronizes two folders for the desktop apps and the
  command line. It compares both, [plans](../crates/starport-sync/src/plan.rs) without touching anything, and then applies
  the plan through an [Exchange](../crates/starport-core/src/tree/exchange.rs). The
  [bindings](../crates/starport-ffi/src/sync.rs) for macOS and Windows have it as `SyncPair`.
  `FolderSync` in each app is what its dialog shows.
- [starport-drive](../crates/starport-drive/src/lib.rs) implements network drives for macOS, Windows, and Linux.
  Windows keeps its UI-independent logic in [Starport.Model](../apps/windows/Starport.Model).
- [starport-app](../crates/starport-app) contains Linux app logic. GTK implements the
  [Host trait](../crates/starport-app/src/host.rs).
- [starport-text](../crates/starport-text) and its [macros](../crates/starport-text-macros) handle translations.

## Settings and local data

`Settings.json` stores overrides, `Pins.json` pinned folders, and `Tunnels.json` SSH tunnels alongside saved servers.
Restart to load manual changes. To add a setting, update `AppSettings` and `SettingChange`
in [starport-client](../crates/starport-client/src/settings.rs), expose it in
[starport-ffi](../crates/starport-ffi/src/settings.rs), and add controls in the relevant apps.

`Transfers.db` is the SQLite database of the [transfer queue](../crates/starport-client/src/queue.rs), which all apps
share. Apps only implement `TransferHost` for sessions and dialogs, and never open the file themselves. To change
its tables, raise the version in [store.rs](../crates/starport-client/src/queue/store.rs) and add a migration there.
It has no secrets. Files staged for uploads are in `Staging` next to it, and stay for as long as a transfer needs them.
iOS and Android keep both outside of backups, and iOS also outside of the app group.

`Syncs.db` has what both sides of synchronized folders had when they were last the same. Without it, the
next time is like the first: keeping both the same deletes nothing, and files that differ are conflicts. It has the names of files and servers, but no secrets.

- **Linux** uses `~/.local/share/starport` and the desktop keyring. Set `STARPORT_SETTINGS` to
  a separate folder for an isolated instance, `STARPORT_SSH_CONFIG` to select an SSH configuration,
  or `STARPORT_LOG=debug` for logging. GNOME notifications need the installed desktop file.
  Servers that require authentication need the [polkit policy](../apps/linux/Packaging/com.dangeredwolf.starport.policy)
  in `/usr/share/polkit-1/actions`.
- **Windows** uses `%LOCALAPPDATA%\Starport` and Credential Manager. The app accepts server URLs,
  `--support-folder`, and `--ssh-config`.
- **Apple** apps keep separate sync state next to the servers in `Sync-Development.json` for Debug and
  `Sync.json` for distribution builds. Each file records what [iCloud](../apps/apple/Shared/Sync/CloudSync.swift)
  had the last time. [ServerSync](../apps/apple/Shared/Sync/ServerSync.swift) compares the list with it to find
  changes, and can be tested without an account.
- **Apple** apps use Keychain. On iOS, the app and extensions share data through an app group.
  Mac builds with the `com.apple.application-identifier` entitlement use the Data Protection
  Keychain. Local copies remain available for background transfers after
  the first unlock. On first use, Starport copies a matching login keychain entry if needed.
  macOS may ask for permission then. The original stays in place for other apps and older
  builds. Builds without that entitlement (including ad hoc builds) use the login keychain.
  Password sync uses a separate synchronizable item in the shared `.passwords` Keychain group.
  Only server passwords and S3 secret keys are eligible. No secrets go into CloudKit.
- **Android** encrypts stored credentials with a device key and excludes them from backups.

The [macOS icon](images/starport.png) in the README is the 256 px rendition of the
[Apple app icon](../apps/apple/Icon/AppIcon.icon). To refresh it, run `iconutil -c iconset`
on a macOS build’s `Starport.app/Contents/Resources/AppIcon.icns` and copy
`icon_128x128@2x.png` to `docs/images/starport.png`.

## Translations

English strings live in source, except for Android’s resource files. All apps show messages
from the Rust core, so include the shared translation when adding a language.

| Target | Where to translate |
| --- | --- |
| Core, Linux, Windows | Copy [starport.pot](../crates/starport-text/po/starport.pot) to a sibling file such as `de.po`. Fill in `Language` and `Plural-Forms`. |
| macOS and iOS | Add the language in Xcode to `Localizable.xcstrings` and `InfoPlist.xcstrings` in [macOS](../apps/mac/Starport) and [iOS](../apps/ios/Common). |
| Apple Shortcuts | [AppShortcuts.xcstrings](../apps/apple/Intents/AppShortcuts.xcstrings) |
| Android | Translate [strings.xml](../apps/android/app/src/main/res/values/strings.xml) in Android Studio, under `values-LANGUAGE`. |

Use complete sentences and add translator comments for ambiguous words. Use `// Translators:`
in Rust and C#, `comment:` in Swift, and XML comments on Android.

| Language | String | Plurals |
| --- | --- | --- |
| Rust | `text!("Delete {what}?", what = name)` | `plural!(count, "{count} file", "{count} files")` |
| C# | `Say($"Delete {name}?")` | `Say(count, "{count} file", "{count} files")` |
| Swift | `String(localized: "Delete \(name)?")` | Choose **Vary by Plural** in the catalog, including English. |
| Kotlin | `localized(R.string.delete, name)` or `stringResource` | `localizedCount(R.plurals.files, count)` |

Regenerate the template after editing Rust or C# strings with
`STARPORT_UPDATE_TEMPLATE=1 cargo test -p starport-text`. Run `cargo test -p starport-text`
to check placeholders. Xcode updates catalogs during builds.

To spot untranslated text, use `LANG=en_US.UTF-8 LANGUAGE=en_XA starport-gtk`, Android’s
**English (XA)** in debug builds, or Xcode’s pseudolanguage scheme options. The CLI, logs,
and Keychain labels remain in English.

## Testing

Run commands from the repository root. The [CI workflow](../.github/workflows/tests.yml)
lists the jobs and dependencies. [Address](../tests/addresses.json) and [text](../tests/texts.json)
fixtures keep behavior consistent across platforms.

```sh
cargo test --locked
tests/servers/run.sh
cargo test -p starport-core --test vaults -- --ignored cryptomator_agrees
```

The SFTP tests start their own OpenSSH server. macOS includes it. On Ubuntu, install
`openssh-server` and `fuse3`. The system SSH service does not need to be running.
The [server suite](../tests/servers) uses Docker for FTP, S3, SMB, WebDAV, NFS, and password logins.
Some NFS tests use privileged containers and require kernel support for NFSv3, v4.0, and v4.1.
The [Cryptomator compatibility test](../tests/cryptomator) uses Docker or Podman.
To run both container suites with one Cargo build, use `tests/servers/run.sh --with-vaults`.

CI [caches Rust builds](../.github/actions/rust-cache/action.yml) in two layers. A Cargo cache hit
restores dependencies. For Starport’s own crates, check the sccache statistics at the end of each
job. Compare runs on the same platform and toolchain. Linking test binaries still runs locally on
the runner, even when the libraries are cache hits.

### Apple platforms

```sh
cargo test -p starport-drive --test drive -- --ignored
xcodebuild -project apps/mac/Starport.xcodeproj -scheme Starport test
xcodebuild -project apps/ios/Starport.xcodeproj -scheme Starport \
    -destination 'platform=iOS Simulator,name=iPhone 17' test
```

macOS may ask for permission to mount a test drive. For the Mac app’s additional protocol tests,
run `docker compose up --build --detach` in `tests/servers` first.
For iOS, substitute a simulator installed on your Mac.

Tests with post-quantum SSH keys are skipped unless OpenSSH is 10.6 or later. To use one that is not
installed, set `STARPORT_OPENSSH` to a folder with its `ssh`, `sshd`, `ssh-keygen`, `ssh-agent`,
and `ssh-add`.

### Windows

```powershell
cargo test -p starport-drive --test windows
dotnet test apps/windows/Starport.Tests
```

Install the OpenSSH Server optional feature or point `STARPORT_OPENSSH` to an unpacked
[Win32-OpenSSH release](https://github.com/PowerShell/Win32-OpenSSH/releases).
[WinFsp](build.md#windows) is required for the Rust drive tests. The app suite skips drive
tests when it is missing.

### Android

Run `apps/android/Scripts/test.sh` with a connected device or emulator. Device tests use
the computer’s OpenSSH server and leave your saved servers and files alone.
CI builds the device tests and runs the local tests.
