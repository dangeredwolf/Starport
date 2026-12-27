<h1 align="center">
  <img src="docs/images/starport.png" width="128" height="128" alt=""><br>
  Starport
</h1>

<p align="center">
  A fast, reliable file transfer client for macOS, Windows, Linux, iOS, and Android.
</p>

<p align="center">
  <a href="https://github.com/dangeredwolf/Starport/releases"><strong>Download</strong></a> ·
  <a href="docs/build.md">Build from source</a> ·
  <a href="docs/guide.md">Guide</a> ·
  <a href="docs/cli.md">CLI</a> ·
  <a href="docs/development.md">Development</a>
</p>

<p align="center">
  <img src="docs/images/starport-macos.png" width="680" alt="Starport on macOS showing an expanded remote folder and a sidebar of saved servers">
</p>

Starport supports **SFTP, FTP, FTPS, WebDAV, SMB, NFS, and S3-compatible storage**.


- **Browse and search** remote folders, pin favorites, or [open an SSH session](docs/servers.md#open-a-terminal) from the desktop app.
- **Reach private servers** through [SSH jump hosts](docs/servers.md#jump-hosts), and open [tunnels](docs/servers.md#tunnels) for other programs on desktop.
- **Quit or restart at any time.** [Transfers continue](docs/guide.md#pause-quit-and-continue) where they left off, without needing to send finished files again.
- **Copy between servers** by dragging files and folders across different server types.
- **Edit remote files** in your usual apps through [network drives](docs/guide.md#network-drives) on desktop, Files on iPhone and iPad, or Android’s file picker.
- **Use encrypted vaults** with [Cryptomator vaults](docs/guide.md#cryptomator-vaults) on any server.

<a id="sftp-performance"></a>
<picture>
  <source media="(max-width: 640px)" srcset="docs/images/sftp-mobile.svg">
  <img src="docs/images/sftp.svg" width="100%" alt="Starport had the highest median upload and download rates in all three SFTP tests against OpenSSH, rclone, and Cyberduck CLI. See the results table for exact rates.">
</picture>

Test using SFTP with local OpenSSH server, macOS 27.2.1, M4 Pro. Higher is faster. Rates are medians of three CLI runs, normalized by excluding application startup and SSH login.

[Results table](docs/benchmarks.md#sftp-results) · [Windows, with WinSCP and FileZilla](docs/benchmarks.md#windows) · [Raw CSV](docs/sftp.csv) · [Run the benchmarks](docs/benchmarks.md#reproduce-the-comparison)

---

Licensed under [GPLv3](LICENSE) with an [app store exception](APP-STORE-EXCEPTION.md).
