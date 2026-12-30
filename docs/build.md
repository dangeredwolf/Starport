# Build Starport

[macOS](#macos) · [Windows](#windows) · [Linux](#linux) · [iPhone and iPad](#iphone-and-ipad) · [Android](#android) · [Command line](cli.md)

Install [Rust with rustup](https://rustup.rs) and run commands from the repository root.
Each app builds the shared Rust libraries automatically.

## macOS

Requires Xcode and macOS 14 or later. Open [Starport.xcodeproj](../apps/mac/Starport.xcodeproj)
in Xcode and choose **Run**. The default signing settings let you run the app on your Mac.
For developer signing, see [Project.xcconfig](../apps/mac/Config/Project.xcconfig).

Universal release builds need both architectures. Install them once with
`rustup target add aarch64-apple-darwin x86_64-apple-darwin`.

### Mac App Store

Use the **StarportStore** scheme. Run uses **StoreDebug** with its own bundle identifier
and sandbox container. Archive uses **AppStore**, the release Rust profile and the production
bundle identifier. The **Starport** scheme still uses Debug and Release for direct distribution.

```sh
xcodebuild -project apps/mac/Starport.xcodeproj -scheme StarportStore \
    -configuration StoreDebug -destination 'platform=macOS' build
apps/mac/Scripts/SandboxTests/run.sh
```

The test needs a logged-in desktop. It launches a signed sandboxed helper to check that an
upload file and a writable download folder can be reopened after quitting.

For distribution, configure your Apple Developer team and signing for the app and StarportShare
extension, then use **Product → Archive** and distribute through App Store Connect in Organizer.
The default ad hoc identity is for local testing. The Store target excludes Sparkle and uses
[Store.entitlements](../apps/mac/Config/Store.entitlements). Keep the direct release script for
Developer ID builds.

The Store app keeps its own settings, servers, transfer queue and SSH host trust in its container.
It does not automatically import an existing direct installation. Select private keys in the server
sheet or grant access to a trusted SSH folder in **Settings → General**. Use **Copy SSH Command**
to run a session in your terminal. Network drives still use local NFS, without requesting a kernel
extension load. Before shipping, test mounting after reboot, saving from a sandboxed editor,
and restarting during a queued transfer on a Mac signed into the intended distribution account.

### iCloud on Mac, iPhone, and iPad

iPhone and iPad device builds include [Sync with iCloud](guide.md#sync-with-icloud). Users turn it on in
Settings. Simulator and local Mac builds hide the setting by default. If your team does not have a
matching profile, set `STARPORT_ICLOUD = NO` in `apps/ios/Config/Local.xcconfig`.

1. In [Certificates, Identifiers & Profiles](https://developer.apple.com/account/resources), give the App ID
   `STARPORT_BUNDLE_IDENTIFIER` the capabilities **iCloud** with CloudKit and **Push Notifications**. Create
   the container `iCloud.STARPORT_BUNDLE_IDENTIFIER` and assign it. The extensions do not need either.
   For password sync, sign the Mac app, iOS app and iOS extensions with the same App ID prefix.
   Their profiles must allow the shared Keychain group `$(AppIdentifierPrefix)$(STARPORT_BUNDLE_IDENTIFIER).passwords`.
2. For local Mac builds, put `STARPORT_ICLOUD = YES` in `Local.xcconfig`, next to your signing settings. You can name
   a profile with `STARPORT_PROFILE` if Xcode does not manage signing.
3. Run the app, turn on syncing, and save a server. This creates the record type `Server` with the encrypted
   field `content` in the development environment.
4. Before the first release, choose **Deploy Schema Changes** for the container in the
   [CloudKit Console](https://icloud.developer.apple.com). App Store, TestFlight, and Developer ID builds use
   the production environment, where apps cannot create record types.

Mac App Store builds need `STARPORT_ICLOUD = YES` and
`STARPORT_APS_ENVIRONMENT = production`. For direct downloads, see [releases](releases.md#one-time-setup).

## Windows

Requires Windows 10 version 1809 or later, the [.NET 10 SDK](https://dotnet.microsoft.com/download),
and the **Desktop development with C++** workload in Visual Studio or Visual Studio Build Tools.
Open [Starport.slnx](../apps/windows/Starport.slnx) or run the following in PowerShell.

```powershell
dotnet run --project apps/windows/Starport
```

For ARM64, add the MSVC ARM64/ARM64EC build tools and C++ Clang Compiler for Windows.
Run `rustup target add aarch64-pc-windows-msvc` once.

[WinFsp](https://github.com/winfsp/winfsp) enables network drives in File Explorer.
Starport offers to install it on the first connection. You can browse and transfer files without it.

## Linux

Requires GTK 4.14 and libadwaita 1.5 or later. Install FUSE 3 for network drives and dragging
files into other apps. On Ubuntu 24.04 or later, run the following.

```sh
sudo apt install build-essential cmake pkg-config libgtk-4-dev libadwaita-1-dev fuse3
cargo run --release -p starport-gtk
```

To build local DEB and RPM packages, run `apps/linux/Scripts/make-packages.sh` with Docker
or Podman. It writes to `apps/linux/build/packages`. Pass `amd64`, `arm64`, or both to select
architectures. The default is the host architecture.

## iPhone and iPad

Requires iOS or iPadOS 18 or later and Xcode on an Apple silicon Mac.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
```

Open [Starport.xcodeproj](../apps/ios/Starport.xcodeproj), select a simulator, and choose **Run**.
For a physical device, set your development team, signing identity, and bundle identifier in
`apps/ios/Config/Local.xcconfig` as described in [Project.xcconfig](../apps/ios/Config/Project.xcconfig).
Your team needs access to App Groups so Starport can share data with its Files and Share extensions.

## Android

Requires a 64-bit device or emulator with Android 11 or later, the Android SDK,
NDK 28.2.13676358, and JDK 21. Install the Rust targets with
`rustup target add aarch64-linux-android x86_64-linux-android`.

Open [apps/android](../apps/android) in Android Studio and choose **Run**, or use Gradle.

```sh
cd apps/android
./gradlew installDebug
./gradlew assembleRelease
```

Gradle checks `rustls-platform-verifier` against [verification-metadata.xml](../apps/android/gradle/verification-metadata.xml).
Whenever `rustls-platform-verifier-android` changes in `Cargo.lock`, update the version and checksums there.

Use `installDebug` to test on a device with the debug key. Without signing configuration,
`assembleRelease` produces an unsigned APK in `app/build/outputs/apk/release`. It must be
signed before installation.

For distribution, create the Git-ignored file `apps/android/signing.properties` with
nonblank values for `storeFile`, `storePassword`, `keyAlias`, and `keyPassword`, one
`name=value` per line. Use an absolute path or a path relative to `apps/android` for
`storeFile`. Keep the release keystore and credentials out of version control.

Gradle signs release builds when this file is present. From `apps/android`, run
`./gradlew assembleRelease -PrequireReleaseSigning` for distribution so the build fails
if the file is missing. An incomplete file fails Gradle configuration.

See [development and testing](development.md) or [desktop packaging and releases](releases.md).
