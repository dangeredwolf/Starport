# Connecting to servers

[Import](#import-from-other-apps) · [SFTP](#sftp) · [Jump hosts](#jump-hosts) · [Tunnels](#tunnels) · [FTP and FTPS](#ftp-and-ftps) · [S3](#s3) · [SMB](#smb) · [WebDAV](#webdav) · [NFS](#nfs)

Paste a server address into **Connect to Server** or enter the details separately.
For terminal examples, see the [command-line guide](cli.md).

## Import from other apps

On desktop, choose **Import Bookmarks** from the menu to add servers from Cyberduck, Mountain Duck,
FileZilla, Transmit 4 and 5, or WinSCP. Starport lists what it finds on this computer and is not
in your list yet. Uncheck anything you do not want.

If nothing is found, or the bookmarks are from another computer, choose the files yourself:

| App | Files |
| --- | --- |
| Cyberduck, Mountain Duck | `.duck` files, which you can also drag out of the bookmark list |
| FileZilla | `sitemanager.xml`, or what **File → Export** saves |
| Transmit 5 | `.favoriteMetadata` files in `~/Library/Application Support/Transmit/Metadata` |
| Transmit 4 | `Favorites.xml` in `~/Library/Application Support/Transmit/Favorites` |
| WinSCP | `WinSCP.ini`, or what **Tools → Export/Backup Configuration** saves |

- Passwords are not imported. Starport asks for them when you connect.
- SSH keys are kept if their file is on this computer, including those in PuTTY’s format. Otherwise
  Starport looks for keys as usual.
- WinSCP tunnels become [jump hosts](#jump-hosts).
- Sites without encryption stay that way and are marked in the list. FileZilla’s **Use explicit FTP over
  TLS if available** becomes explicit TLS, so a server without it needs **None (insecure)**.
- Services that Starport does not support, such as Dropbox or Google Drive, are left out.
- On macOS, the system can ask whether Starport may access data from other apps. If it does not allow this,
  click **Open Folder**, which opens the folder with the bookmarks, and then **Open** without
  choosing anything else.

## SFTP

Use an address like `sftp://user@example.com:2222/var/www`. On desktop, Starport looks for keys
in `~/.ssh`, in `~/.ssh/config`, and in the SSH agent. On mobile, create or import keys in
**Settings → SSH Keys**. Choose a specific **SSH key** in the connection form to offer only
that key. If the file contains only a public key, the agent needs the corresponding private key.

Starport supports post-quantum `ssh-mldsa44-ed25519` keys, for which servers need OpenSSH 10.6 or
later. On mobile, choose **ML-DSA** when generating a key. If a server you already know has other
host keys, Starport records them after the server proves that it has them, unless `UpdateHostKeys` is off
in your SSH configuration. From then on, it prefers a post-quantum one.

### Open a terminal

On desktop, choose **Open SSH Session** from the server’s menu, even before connecting.
Starport launches `ssh` in your preferred terminal with the server, port, user, and key.
The terminal reads the rest of your SSH configuration and prompts for passwords itself.
SSH aliases work in Starport. If you chose a [jump host](#jump-hosts) for the server, the
terminal goes through it too. The exception is a route where a jump host other than the last one has
its own **SSH key** chosen in Starport, as `ssh` has no option for that. Set the key in `~/.ssh/config` instead.

### Sudo mode

If access is denied, choose **Enter Sudo Mode**. Confirm the account and enter its sudo
password if prompted. Starport asks for confirmation even with passwordless sudo. It checks for a
saved sudo password first, then the SSH password. A remembered sudo password is stored separately
after a successful login.

Starport retries the denied operations and searches skipped folders. File operations in that tab
now run as root. Other tabs and mounted drives keep their usual permissions. If an external editor
cannot save, you can retry through sudo on macOS and Windows. Linux editors use the mounted drive.

Choose **Exit Sudo Mode** to return to your normal login. A lost connection or 15 minutes of
inactivity ends the elevated session. It does not time out during an active transfer.

The server must allow SSH commands and let your account use `/usr/bin/sudo` to run an external
OpenSSH `sftp-server` as root without a terminal. An SFTP-only account cannot do this.
Direct root login over SSH can stay disabled.

## Jump hosts

If you can only reach a server from another SSH server, choose that server under
**Connect Through** in the connection form.

- **Direct Connection** is the default. SFTP servers still follow `ProxyJump` in your
  SSH configuration.
- Any **saved SFTP server** can be a jump host. Starport uses its port, user, and key, and its own
  jump host if it has one.
- **Other SSH Server** takes an address or SSH alias without saving it as a server.
  Separate several hops with commas, in the order you pass them.

| To reach | Enter |
| --- | --- |
| One jump host | `me@bastion.example.com` |
| A different port | `me@bastion.example.com:2222` |
| Two hops | `me@bastion.example.com, admin@10.0.0.5` |
| An alias from `~/.ssh/config` | `work-bastion` |

The form shows the whole route when it has more than one step. The last jump host looks up the
name of the server, so private names such as `files.internal` work.

Starport checks the identity of every server on the way and logs in to each one separately. Prompts
name the server they are about. Passwords are never tried on another server, and your SSH agent is not
forwarded. A jump host only has to allow TCP forwarding. It does not need SFTP or a shell.
If a jump host fails, so does the connection. Starport does not try to connect directly instead.

### Other protocols

FTP, FTPS, S3, SMB, and WebDAV servers also have **Connect Through**. TLS certificates are still
checked against the name of the server itself. For FTP, passive data connections take the same route.
SMB shares that redirect to another server through DFS do not work through a jump host.
NFS is not available, as it needs several services on ports that can change.

### SSH configuration

On desktop, Starport follows `ProxyJump`, including aliases and several hops, as reported by
`ssh -G`. A choice under **Connect Through** takes precedence.

`ProxyCommand` runs a program on your computer. Starport shows the full command and asks before
running it for the first time. Reconnecting does not ask again until you close the connection. It only runs commands from your SSH configuration, never
from a pasted address. Mobile apps have no SSH configuration and do not support `ProxyCommand`.

### If it does not connect

| Message | What to check |
| --- | --- |
| **could not get through the jump host** | The rest of the message says why that server failed. Check its address and login. |
| **does not allow connections to** | The jump host forbids forwarding. Its administrator can change `AllowTcpForwarding` or `PermitOpen` in `sshd_config`. |
| **cannot connect to** | The jump host cannot reach the next server. Check the name and port as seen from the jump host. |
| **the identity of … was not accepted** | You declined the server’s key, or it differs from the one in `known_hosts`. Ask its administrator before accepting a new one. |
| **was not allowed to run** | You declined the `ProxyCommand`. Connect again to be asked again. |

## Tunnels

On desktop, a tunnel lets other programs reach a service through an SSH server. Choose
**New SSH Tunnel**, pick the server, and add one or more ports.

For example, to open a private database in a program on your computer:

| Setting | Value |
| --- | --- |
| Name | Production Database |
| SSH Server | Bastion |
| Local Port | `5433` |
| Destination | `database.internal:5432` |

Then point the program to `127.0.0.1:5433`.

- **To a remote service** opens a local port that leads to a host the SSH server can reach.
- **From the server to this computer** opens a port on the SSH server that leads to a host
  your computer can reach, such as `localhost:3000`. The server must allow remote forwarding.
- **SOCKS5 proxy** opens a local port that programs with proxy support can use to reach any host.
  Names are looked up by the SSH server if the program sends them, as in `socks5h://127.0.0.1:1080`.

Leave the port empty to have a free one chosen. Saved tunnels appear under **Tunnels** in the
sidebar, where you can connect, disconnect, edit, or copy the local address. After a network
interruption, Starport reconnects by itself. Tunnels close when you quit the app.
**Connect When Starport Starts** opens a tunnel again the next time.

By default, only programs on the same computer can use a tunnel. To let other devices connect, enter an
address before the port, such as `0.0.0.0:5433`, and confirm. Anyone who can reach that address can
then use the tunnel. For ports on the SSH server, `GatewayPorts` in its `sshd_config` also has to allow it.

If **another program is using the port**, choose a different one or leave it empty. Tunnels are not
available on iPhone, iPad, or Android, but [jump hosts](#jump-hosts) are.

## FTP and FTPS

Choose explicit TLS for most servers. It starts a regular FTP connection and upgrades it to TLS.
Implicit TLS is a legacy option for older servers that expect TLS immediately, usually on port
990. In [CLI addresses](cli.md#server-addresses), use `ftp://` for explicit TLS, `ftps://` for
implicit TLS, and `ftp+insecure://` for plain FTP.

## S3

Leave the endpoint blank for Amazon S3 or enter your provider’s S3-compatible endpoint.
Starport asks the server for the region. If your access key cannot list buckets, specify
a bucket in the connection form. Enter credentials directly. Starport does not currently read
`~/.aws` or support temporary credentials with session tokens.

- Buckets appear as top-level folders. Manage buckets with your provider.
- Empty folders are zero-byte objects with a trailing slash. Renaming a folder copies its
  objects to the new prefix and deletes the originals, which can take time.
- Replacing a file keeps its content type, metadata, storage class, and public access setting.
  It drops object tags.
- **Copy Link** creates a signed download link for one hour, one day, or seven days. Anyone who
  can reach the endpoint and has the link can download the file. Links cannot be revoked individually.
  Without an access key, the link is the public object URL.
- Large uploads use multiple parts and can resume after a dropped connection or a restart, without sending
  finished parts again. Stopping an upload removes its parts. If Starport never gets to do that,
  billable parts can stay on the server. A lifecycle rule can clean up incomplete uploads.

## SMB

Use `smb://user@server/share/folder` or `\\server\share`. Enter the share name if the server
does not list shares. Create, rename, or delete shares in the server’s settings.
For a domain account, use `DOMAIN\user`. Starport uses NTLM. Kerberos and SMB 1 are unsupported.

Starport requests SMB 3 encryption by default. Some NAS devices require enabling it first.
**None (insecure)** allows guest access and servers without encryption. In this mode other
people on the network can read the files in transit. Existing files are replaced in place
to retain permissions. Starport uses the Rust [smb2](https://github.com/vdavid/smb2) library.

## WebDAV

Paste the WebDAV URL from your provider. For Nextcloud and ownCloud, you can enter just
the hostname. With two-factor authentication, create an app password in your account settings.
Use HTTPS because some servers require sending the password directly.

Downloads can resume after a disconnect. Uploads restart. New files get their final name once
complete. Starport replaces existing files in place to preserve sharing and version history.
An interrupted replacement can leave an incomplete file. Servers that ignore conditional writes
can lose edits made during an upload. Folders are deleted one file at a time, so Nextcloud can
show many individual entries in its trash.

## NFS

Starport connects directly without a system mount. It prefers NFSv3 and can also use v4.0 or v4.1.
Use a trusted network. Starport’s NFS client sends unencrypted requests with numeric user and
group IDs and does not support Kerberos.

- On macOS and Linux, Starport defaults to your local user ID. Other platforms default to
  65534. Run `id` on the server to find the correct values and enter a UID or a UID and GID
  together, such as `1000:100`.
- If a share is missing, enter the path directly, for example `/volume1/photo`. NFSv4 servers
  choose their own export paths. Parent folders shown for navigation can be read-only.
- Some servers require a client port below 1024. If the operating system prevents this, check
  whether your NAS allows higher source ports. Linux exports call that option `insecure`.
- NFSv4 uses port 2049. NFSv3 generally also needs port 111 and the mount service port.
  For a tunnel, specify the mount service port with `--mount-port` in the CLI.
- After a server restart, uploads resume from the data the server saved. NFSv4 recovery can
  temporarily block opening or deleting files.
