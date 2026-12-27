# Transfer benchmarks

## SFTP results

### macOS

All four command-line clients transferred the same files to and from a temporary OpenSSH
server on the same Mac. The 256 MiB test used loopback directly. For the 32 MiB file and
the folder of 16 small files, a proxy added 50 ms each way for 100 ms of round-trip latency.
The proxy does not simulate limited bandwidth, packet loss, or TCP congestion.

The [README chart](../README.md#sftp-performance) shows the median rate of three runs, measured
from the first authenticated SSH session opening until the client exits. Higher is faster.
Both directions share a scale within each test. The 256 MiB test included one unmeasured warmup
per client and direction. The two latency tests had no warmups.

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI |
| --- | --- | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **1,773 MiB/s** | 369 MiB/s | 1,224 MiB/s | 266 MiB/s |
| 256 MiB · local | Download | **1,821 MiB/s** | 317 MiB/s | 694 MiB/s | 260 MiB/s |
| 32 MiB · 100 ms | Upload | **18.3 MiB/s** | 12.0 MiB/s | 10.8 MiB/s | 12.4 MiB/s |
| 32 MiB · 100 ms | Download | **35.6 MiB/s** | 10.7 MiB/s | 12.1 MiB/s | 6.8 MiB/s |
| 16 × 16 KiB · 100 ms | Upload | **43.7 files/s** | 2.6 files/s | 1.9 files/s | 2.8 files/s |
| 16 × 16 KiB · 100 ms | Download | **23.0 files/s** | 1.9 files/s | 3.5 files/s | 2.3 files/s |

<details>
<summary>Transfer times after login</summary>

Median elapsed time in seconds, using the same interval as the chart.

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI |
| --- | --- | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **0.144 s** | 0.693 s | 0.209 s | 0.963 s |
| 256 MiB · local | Download | **0.141 s** | 0.807 s | 0.369 s | 0.985 s |
| 32 MiB · 100 ms | Upload | **1.744 s** | 2.659 s | 2.963 s | 2.586 s |
| 32 MiB · 100 ms | Download | **0.898 s** | 2.983 s | 2.655 s | 4.672 s |
| 16 × 16 KiB · 100 ms | Upload | **0.366 s** | 6.060 s | 8.366 s | 5.759 s |
| 16 × 16 KiB · 100 ms | Download | **0.695 s** | 8.246 s | 4.623 s | 6.822 s |

</details>

<details>
<summary>Transfer times including process startup and SSH login</summary>

These medians use `total_seconds` from the same invocations.

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI |
| --- | --- | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **0.181 s** | 0.741 s | 0.274 s | 1.769 s |
| 256 MiB · local | Download | **0.176 s** | 0.857 s | 0.434 s | 1.808 s |
| 32 MiB · 100 ms | Upload | **2.332 s** | 3.465 s | 3.784 s | 4.188 s |
| 32 MiB · 100 ms | Download | **1.488 s** | 3.782 s | 3.472 s | 6.252 s |
| 16 × 16 KiB · 100 ms | Upload | **0.956 s** | 6.856 s | 9.188 s | 7.368 s |
| 16 × 16 KiB · 100 ms | Download | **1.284 s** | 9.049 s | 5.446 s | 8.447 s |

</details>

[Raw measurements (CSV)](sftp.csv) · [Benchmark source](../crates/starport-cli/benches/transfers)

Tested on an Apple M4 Pro running macOS 27.2.1 with Starport `0bf6612`, OpenSSH 10.5p1,
rclone 1.76.1, and Cyberduck CLI 9.7.0 (46636).

### Windows

WinSCP and FileZilla join the comparison on Windows, against Win32-OpenSSH on the same PC.
The method is the same, except that the 256 MiB test has five measured runs and all tests
have one unmeasured warmup.

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI | WinSCP | FileZilla |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **456 MiB/s** | 217 MiB/s | 145 MiB/s | 58 MiB/s | 102 MiB/s | 120 MiB/s |
| 256 MiB · local | Download | **460 MiB/s** | 225 MiB/s | 194 MiB/s | 64 MiB/s | 84 MiB/s | 116 MiB/s |
| 32 MiB · 100 ms | Upload | **20.4 MiB/s** | 12.2 MiB/s | 11.0 MiB/s | 11.5 MiB/s | 11.6 MiB/s | 13.7 MiB/s |
| 32 MiB · 100 ms | Download | **21.4 MiB/s** | 10.5 MiB/s | 12.2 MiB/s | 6.5 MiB/s | 7.5 MiB/s | 7.0 MiB/s |
| 16 × 16 KiB · 100 ms | Upload | **41.6 files/s** | 2.7 files/s | 1.9 files/s | 2.7 files/s | 3.7 files/s | 5.8 files/s |
| 16 × 16 KiB · 100 ms | Download | **23.4 files/s** | 2.0 files/s | 3.5 files/s | 2.4 files/s | 2.1 files/s | 7.4 files/s |

Starport leads all six tests on Windows, both over local loopback (more than 2× faster than
OpenSSH’s own client in both directions) and with 100 ms of added latency. The rates of the
256 MiB test are far below those on the Mac for all clients, so do not compare the two computers.

<details>
<summary>Transfer times after login</summary>

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI | WinSCP | FileZilla |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **0.561 s** | 1.182 s | 1.764 s | 4.446 s | 2.502 s | 2.131 s |
| 256 MiB · local | Download | **0.557 s** | 1.135 s | 1.319 s | 4.003 s | 3.039 s | 2.204 s |
| 32 MiB · 100 ms | Upload | **1.572 s** | 2.615 s | 2.918 s | 2.791 s | 2.749 s | 2.337 s |
| 32 MiB · 100 ms | Download | **1.494 s** | 3.037 s | 2.623 s | 4.940 s | 4.244 s | 4.560 s |
| 16 × 16 KiB · 100 ms | Upload | **0.384 s** | 5.993 s | 8.286 s | 5.968 s | 4.353 s | 2.768 s |
| 16 × 16 KiB · 100 ms | Download | **0.684 s** | 8.128 s | 4.547 s | 6.734 s | 7.706 s | 2.152 s |

</details>

<details>
<summary>Transfer times including process startup and SSH login</summary>

| Transfer | Direction | Starport | OpenSSH `sftp` | rclone | Cyberduck CLI | WinSCP | FileZilla |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 MiB · local | Upload | **0.655 s** | 1.276 s | 1.909 s | 7.562 s | 2.690 s | 2.444 s |
| 256 MiB · local | Download | **0.634 s** | 1.242 s | 1.470 s | 7.133 s | 3.196 s | 2.521 s |
| 32 MiB · 100 ms | Upload | **2.179 s** | 3.420 s | 3.780 s | 6.723 s | 3.627 s | 3.370 s |
| 32 MiB · 100 ms | Download | **2.107 s** | 3.852 s | 3.500 s | 9.038 s | 5.123 s | 5.602 s |
| 16 × 16 KiB · 100 ms | Upload | **0.996 s** | 6.804 s | 9.155 s | 9.867 s | 5.243 s | 3.804 s |
| 16 × 16 KiB · 100 ms | Download | **1.293 s** | 8.942 s | 5.408 s | 10.696 s | 8.590 s | 3.189 s |

</details>

- **WinSCP** runs a script with its default settings. That uses one connection and transfers files one by one.
- **FileZilla** has no command line for transfers, so the real app works off a prepared queue on a hidden
  desktop, with its default of two transfers at a time. It is spared from listing the folders to download.
  Its times include about 45 ms for closing its window.

[Raw measurements (CSV)](sftp-windows.csv)

Tested on an AMD EPYC 4564P running Windows 11 26H2 with Win32-OpenSSH 10.4p1, rclone 1.76.1,
Cyberduck CLI 9.7.0 (46636), WinSCP 6.7.2, and FileZilla 3.72.1.

## Reproduce the comparison

On macOS or Linux, install [Rust](https://rustup.rs), the OpenSSH client and server,
[rclone](https://rclone.org/sftp/), and [Cyberduck CLI](https://duck.sh/). On macOS,
`brew install rclone duck` installs the two extra clients. Run from the repository root.

```sh
# 256 MiB file over loopback
cargo bench --locked -p starport-cli --bench transfers -- \
    --clients starport,sftp,rclone,duck --workloads large \
    --mib 256 --rtt-ms 0 --exclude-startup \
    --runs 3 --warmups 1 > local.csv

# 32 MiB file and 16 small files with 100 ms of added round-trip latency
cargo bench --locked -p starport-cli --bench transfers -- \
    --clients starport,sftp,rclone,duck --workloads tree,large \
    --files 16 --mib 32 --rtt-ms 100 --exclude-startup \
    --runs 3 --warmups 0 > delayed.csv

# Combine the measurements with one header
cat local.csv > results.csv
tail -n +2 delayed.csv >> results.csv
```

The benchmark builds the release CLI, generates temporary keys, and starts a local server
with compression disabled. Each client gets a fresh process, connection, and empty destination.
Clients rotate starting order across rounds. All read the same deterministic pseudorandom data
with warm filesystem caches. The harness [verifies every name and byte](../crates/starport-cli/benches/transfers/files.rs)
after timing. It disables rclone’s remote shell and hash probes to keep the comparison on SFTP.

With `--exclude-startup`, the timer starts when the harness observes the first session in
the server log. It polls every 250 µs, so scheduling affects very short samples. Protocol setup,
extra connections, and shutdown are included. The CSV records `seconds`, `startup_seconds`,
`total_seconds`, SSH logins, and session counts. One SSH connection can carry multiple channels.

### On Windows

Unpack a [Win32-OpenSSH release](https://github.com/PowerShell/Win32-OpenSSH/releases), which does not need
to be installed, and install [WinSCP](https://winscp.net), [FileZilla](https://filezilla-project.org),
rclone, and Cyberduck CLI. The benchmark finds WinSCP and FileZilla on `PATH` or where their installers
put them. Both run with fresh settings, not yours.

```powershell
$env:STARPORT_OPENSSH = "C:\path\to\OpenSSH-Win64"
$clients = "starport,sftp,rclone,duck,winscp,filezilla"
cargo bench --locked -p starport-cli --bench transfers -- `
    --clients $clients --workloads large --mib 256 --exclude-startup --runs 5 --warmups 1 > local.csv
cargo bench --locked -p starport-cli --bench transfers -- `
    --clients $clients --workloads tree,large --files 16 --mib 32 --rtt-ms 100 `
    --exclude-startup --runs 3 --warmups 1 > delayed.csv
```

## Other SFTP tests

```sh
# Quick check with only Starport and OpenSSH
cargo bench -p starport-cli --bench transfers -- \
    --clients starport,sftp --runs 1 --warmups 0 --mib 8 --files 8

# Full suite with the clients installed on this machine
cargo bench -p starport-cli --bench transfers > transfers.csv
```

Defaults are one warmup, three measured rounds, and timing from process start through exit.
The workloads are `tiny` (one byte), `large` (one 256 MiB file), and `tree` (256 files of 16 KiB,
32 per folder). Optional clients on `PATH` include `duck`, `rclone`, and `rsync`. The last uses
the rsync protocol over SSH. Check `rsync --version` because macOS can ship openrsync.
An explicit `--clients` list requires every named client.

### Variable latency

```sh
for jitter in 0 20; do
    cargo bench -p starport-cli --bench transfers -- \
        --workloads tree --files 16 --exclude-startup --runs 3 --warmups 0 \
        --rtt-ms 100 --jitter-ms "$jitter" > "tree-100-$jitter.csv"
done
```

With 20 ms of jitter, each direction varies between 40 and 60 ms. Clients get the same seeded
delay curve within a round and a new one each round. Jitter cannot exceed the requested round trip.
The proxy delays bytes above TCP, so scheduling can add overhead.

### Warm downloads

```sh
cargo bench -p starport-cli --bench transfers -- --warm-downloads \
    --workloads tree,tiny --files 16 --rtt-ms 100 --runs 5 --warmups 0 > warm.csv
```

This test runs Starport’s download engine in the benchmark process. Each round measures
three downloads into fresh destinations. All start with browsing connected.

- **First** overlaps the download with transfer connection setup.
- **Preconnected** uses a separate session with both SSH connections ready. It still opens new SFTP channels.
- **Repeat** reuses the first session and can reuse its transfer channel.

The median of paired First minus Preconnected times estimates the wait for the second SSH login.
First minus Repeat also includes channel reuse. Each round alternates session order.
Setup, verification, and disconnect are outside the timer. The CSV counts only new logins and channels.
Large transfers can open extra connections even on repeat.

## Other protocols

The [protocol benchmark](../crates/starport-cli/benches/protocols) starts Docker containers from
[tests/servers](../tests/servers). Stop any running test servers first to free their ports.

```sh
cargo bench -p starport-cli --bench protocols > protocols.csv
cargo bench -p starport-cli --bench protocols -- --protocols s3,smb --clients starport,rclone \
    --rtt-ms 50 --mib 32 --files 64 > far.csv
```

| Protocol | Server | Other clients |
| --- | --- | --- |
| FTP | vsftpd, plain FTP | curl, lftp, rclone, duck |
| FTPS | Pure-FTPd, explicit TLS | curl, lftp, rclone, duck |
| S3 | Versity S3 Gateway, HTTPS | rclone, aws, s5cmd |
| WebDAV | Apache, HTTP | curl, rclone, duck |
| SMB | Samba, unencrypted | rclone, duck, smbclient |
| NFS | Linux kernel, v3, in memory | nfs-cp |

The suite detects clients on `PATH`. On macOS, use
`brew install lftp rclone duck awscli s5cmd samba libnfs` for the optional tools.
Folder tests skip curl and nfs-cp. S3 skips duck because it ignores the endpoint port.

These timings include startup, login, transfers, and shutdown. Clients use their usual concurrency
and file replacement behavior. Uploads are checked against the container’s disk after timing.
Each client downloads files uploaded by Starport. Docker port forwarding is included.
With added latency, FTP uses IPv6 loopback proxies on the same ports as the IPv4 server.
