# Desktop packaging and releases

To run a local build, follow the [build guide](build.md). Local builds skip automatic updates.
The release scripts package the apps, publish the artifacts on GitHub, and update each platform’s feed.

## Windows installer

Install [Inno Setup 7](https://jrsoftware.org/isinfo.php) and the [Windows build tools](build.md#windows).
From the repository root, run the commands for the architectures you need.

```powershell
winget install JRSoftware.InnoSetup.7
apps/windows/Scripts/make-installer.ps1
apps/windows/Scripts/make-installer.ps1 -Platform ARM64
```

Installers appear in `apps/windows/build/installers`. They are unsigned, so SmartScreen may warn.
The [installer](../apps/windows/Installer/Starport.iss) offers a per-user install or a system-wide
install with administrator rights. For a silent install, use
`Starport-1.1.0-x64-setup.exe /VERYSILENT /CURRENTUSER` or substitute `/ALLUSERS`.

Updates preserve that choice. The installer registers Starport for server URLs. Change existing
associations under **Settings → Apps → Default apps**. Uninstalling leaves saved servers, settings,
and pending uploads in `%LOCALAPPDATA%\Starport`. WinFsp is installed separately.

## Linux package repositories

The [packaging scripts](../apps/linux/Packaging) build x86-64 and ARM64 packages for distributions
with GTK 4.14 and libadwaita 1.5 or later. Once a release is published, use the commands for your
distribution to install it and receive updates through the system package manager.

**Debian 13 and Ubuntu 24.04 or later**

```sh
sudo apt install curl
sudo curl -fsSL -o /etc/apt/sources.list.d/starport.sources https://starport.dangeredwolf.com/updates/linux/starport.sources
sudo apt update && sudo apt install starport
```

**Fedora 40 or later**

```sh
sudo curl -fsSL -o /etc/yum.repos.d/starport.repo https://starport.dangeredwolf.com/updates/linux/starport.repo
sudo dnf install starport
```

**openSUSE Tumbleweed**

```sh
sudo zypper addrepo https://starport.dangeredwolf.com/updates/linux/starport.repo
sudo zypper install starport
```

Release packages from GitHub also configure updates, except on openSUSE.
Disable the repository in its configuration file to opt out.

## Publishing a release

| Platform | Script | Version setting | Updates |
| --- | --- | --- | --- |
| macOS | [release.sh](../apps/mac/Scripts/release.sh) | `MARKETING_VERSION` in [Project.xcconfig](../apps/mac/Config/Project.xcconfig) | [Sparkle](https://sparkle-project.org) |
| Windows | [release.ps1](../apps/windows/Scripts/release.ps1) | `Version` in [Directory.Build.props](../apps/windows/Directory.Build.props) | [WinSparkle](https://winsparkle.org) |
| Linux | [release.sh](../apps/linux/Scripts/release.sh) | `workspace.package.version` in [Cargo.toml](../Cargo.toml) | apt, dnf, zypper |

### One-time setup

- Log in with `gh auth login` and `wrangler login`. Set `CLOUDFLARE_ACCOUNT_ID` if you have multiple accounts.
- For macOS, get a Developer ID Application certificate in Xcode and an app-specific password from
  [Apple](https://account.apple.com). Configure notarization with
  `xcrun notarytool store-credentials starport-notary --team-id V4MZKCA3P6 --apple-id YOURS`.
- For iCloud in the direct Mac download, set up the App ID and container as in the
  [build guide](build.md#icloud-on-mac-iphone-and-ipad), install a Developer ID provisioning profile for it, and
  set `STARPORT_MAC_PROFILE` to the name of that profile. Without it, `release.sh` builds the app without syncing.
- For Windows, set up both installer architectures. For Linux, install Docker or Podman on Linux or macOS.
- The macOS and Linux scripts share [publish.sh](../apps/Scripts/publish.sh). They source it, so it does
  nothing when run by itself.
- Each platform uses a separate signing key. For a new feed, run the platform script with `key` once,
  back up the private key, and commit the public key. For an existing feed, use the original private key
  so installed apps can verify updates.
- Keep the Linux signing key outside the checkout. The default is `~/.starport/updates-linux.key`.
  To use another location, set `STARPORT_LINUX_KEY` to a path without commas. Only the signing
  container mounts the key, read-only, with networking disabled.

### Each release

1. Set the platform version and write shared notes in `release-notes/VERSION.md`. Commit the changes,
   including `Cargo.lock` when the workspace version changes.
2. Run the platform script with `build` and test the resulting disk image, installers, or packages.
3. Push the commit to `main`, then run the script with `publish`. It creates or extends the GitHub
   release and verifies the downloads before updating the feed.

The feeds live under `https://starport.dangeredwolf.com/updates/` at `mac/appcast.xml`,
`windows/appcast.xml`, and `linux/`. Windows checks daily. System-wide updates require administrator rights.
