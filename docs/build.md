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
