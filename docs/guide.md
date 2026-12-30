# Using Starport

[Servers](servers.md) · [Copying](#copy-and-move-files) · [Synchronizing](#synchronize-folders) · [Transfers](#pause-quit-and-continue) · [Network drives](#network-drives) · [Editing](#edit-remote-files) · [Vaults](#cryptomator-vaults)

## Connect and find a folder

Choose **Connect to Server**, select a [protocol](servers.md), and enter the server address.
You can paste a URL such as `sftp://user@example.com/var/www` to fill in the connection details.
Save the server with a name and starting folder to return to it later.
You can also choose an **Icon** and its color when adding or editing a server. On macOS and Windows, both are
in the server’s menu in the sidebar as well.
On desktop, you can also [import bookmarks](servers.md#import-from-other-apps) from Cyberduck, Mountain Duck,
FileZilla, Transmit, and WinSCP.

Search includes subfolders. If the server denies access, Starport reports how many folders
it skipped. On SFTP, you can [continue with sudo](servers.md#sudo-mode).

If a server is only reachable from another SSH server, choose that one under **Connect Through**.
See [jump hosts](servers.md#jump-hosts). On desktop, you can also open [tunnels](servers.md#tunnels)
for other programs, such as a database client.

Pin a folder from its menu to put it under its server in the sidebar or server list.
Pinning also saves the server. Pins follow moves and renames made in Starport. If someone
else moves the folder or you delete it, remove the old pin manually. Removing a saved server
removes its pins.

Drag saved servers in the sidebar or server list to rearrange them. On touch screens, hold a server first.
Its pinned folders move along with it.

On SFTP and NFS, choose **New Symbolic Link** and enter a name and a server path.
A relative path such as `../photos` starts in the link’s folder. The target can be created
later. **Show Original** reveals the target.

Choose **Properties** on Windows and Linux, **Get Info** on Mac, iPhone, and iPad, or **Info** on Android to see
how large files and folders are. Folders are added up in the background with everything in them, without following
links. You can keep browsing and transferring in the meantime. Folders that you may not open are not included. On
SFTP, FTP, and NFS you can also change Unix permissions there.

### Confirm that it is you before connecting

For servers with sensitive data, you can have Starport check who is there before it connects. Turn this on when
you add or edit a saved server. It is off by default.

| System | What it is called | How you confirm |
| --- | --- | --- |
| macOS | **Require Touch ID or password to connect** | Touch ID or the password of your Mac account |
| iPhone and iPad | **Require Face ID**, **Touch ID**, or **Passcode** | Face ID, Touch ID, or the passcode |
| Windows | **Require Windows Hello to connect** | Face, fingerprint, or PIN, once Windows Hello is set up |
| Android | **Require screen lock to connect** | Fingerprint, face, PIN, pattern, or password |
| Linux | **Require Authentication** | Whatever polkit is set up for, such as a fingerprint or your password |

Starport asks once per connection, before it contacts the server. That covers browsing, network drives, transfers,
and tunnels, and lasts until you disconnect or quit. It also applies if you enter the same server again or use it as
a jump host. Turning the option off, changing where the server leads, or removing it needs a confirmation too.

- Work without you, such as queued transfers and Shortcuts, waits or fails until you have connected.
- The server is not offered in the Files app on iPhone and iPad, or in the file picker of other Android apps.
- The option syncs with iCloud. Devices with an older version of Starport ignore changes to such a server until
  they are updated.
- On Linux, this needs polkit and Starport installed from a package.

This keeps others from opening the server in Starport while your device is unlocked. It does not encrypt anything.
Drives stay open to everybody at the device until you disconnect, and other programs that know the password or SSH
key, including `ssh` in a terminal, can still connect.

### Calculate hashes

To check a file against a published checksum, choose **Calculate Hash** from its menu, then MD5, SHA-1, SHA-256,
SHA-512, or BLAKE3. If you select several files, the result has a line for each, which tools such as
`sha256sum --check` can read. Files from different folders are listed with their path below the folder they share.

Over SFTP, the server calculates the hash itself, so the file is not downloaded. This takes shell access and a
program such as `sha256sum`, or `b3sum` for BLAKE3. Otherwise, and with all other protocols, Starport downloads the
file to calculate the hash on your device, and keeps no copy. This is also done in sudo mode, in vaults, and with
Windows servers. The result says which one it was.

### Sync with iCloud

On Mac, iPhone, and iPad, turn on **Sync with iCloud** in **Settings** on each device to share your
saved servers, their order, and pinned folders between them. Changes made offline are combined later. If
two devices changed the same detail, the last one to connect wins. Servers that are already on several
devices are matched by their address and starting folder.

**Sync passwords with iCloud Keychain** is a separate switch, off by default. Turn it on in Starport
on each device and enable **Passwords & Keychain** in your iCloud settings. Starport shares saved
server passwords and S3 secret keys through iCloud Keychain. SSH keys and their passphrases, the
choice of SSH key, sudo passwords, and vault passwords stay on each device.

When you turn password sync on, Starport adds existing passwords without replacing ones already
in iCloud Keychain. On a Mac, older login keychain entries are added when you first use them.
Turning the switch off stops Starport from reading or updating synced passwords on this device.
It keeps local copies of passwords you saved or used and leaves iCloud Keychain entries intact.

Tunnels, transfers, and other settings do not sync. Removing a server removes it from all devices
that sync. Turning the option off keeps the list as it is on that device. Servers that you remove while it
is off come back when you turn it on again.

Starport encrypts the server details it stores in iCloud. To delete them, use the iCloud storage settings
of your device.

## Copy and move files

Drag files or folders between server tabs or windows, even if the servers use different protocols.
Keep your device connected to both servers. Data passes through the device, and files of unknown
size use temporary local storage.

| Platform | To move instead of copy |
| --- | --- |
| macOS | Hold ⌘ while dragging. |
| Windows | Hold Shift while dragging. |
| Linux | Choose **Move** after dropping. |
| iPhone, iPad, Android | Choose **Copy to Server…** from the file menu, then select the move option. |

Starport [checks the copy](../crates/starport-core/src/tree/moving.rs) before deleting the original.
If a file fails to copy or a new one appears in the source folder during the transfer,
Starport keeps the original. Copies follow links to files and skip links to folders.

In **Settings**, choose how to handle name conflicts and [transfers](#transfer-settings). Desktop apps also let you choose a download folder, notifications, editors, a terminal, and whether
Starport should start at login or keep running when you close the last window.

## Synchronize folders

Available on Mac, Windows, Linux, and the [command line](cli.md#synchronize-folders). To bring a folder on a server
in line with one on your computer or on another server, open it and choose **Synchronize…** from the **File** menu
on Mac, the **More** menu (**…**) on Windows, or the **+** menu on Linux. Folders in other tabs are offered as the
other side.

| Option | What it does |
| --- | --- |
| **Keep both the same** | Whatever you add, change, or delete on either side is done on the other too. Nothing is deleted the first time. |
| **Update** | Sends new and newer files to one side. Nothing is deleted, and files that are newer there stay. |
| **Mirror** | Makes one side the same as the other. Files that only exist there are deleted. |

Starport compares the folders and lists every change before it makes any. Clear the box next to those you do not
want. If a file was changed on both sides, choose which one to keep, or leave both alone and decide later.

- Files that are replaced or deleted this way are gone. There is no trash on most servers.
- If a file changes after you have looked at the list, Starport leaves it alone and says so. The same goes for
  something that was to be deleted and is on the other side again.
- If names only differ in case, and one side does not tell them apart, both files stay until you rename one.
- Some FTP servers only give the minute in which a file was changed. If such a file is less than two days old, it
  is not deleted when it is gone from the other side, and changes to the other one have to be confirmed.
- Nothing happens in folders that could not be read. If a whole folder is missing that was there the last time,
  such as on a disk that is not connected, Starport stops instead of deleting everything on the other side.
- Links and special files are left alone. Permissions are not synchronized, and most servers do not keep the
  dates of files.
- If you rename something, it is sent again under its new name.
- The first time, files of the same size with different dates are read on both sides to see whether they are the
  same. **Compare by Size Only** skips that.
- Changes are only noticed when you synchronize. It does not run in the background.

If you stop or lose the connection, synchronize again to go on. Files that have arrived are not sent again, but
one that was only partly sent starts over.

## Pause, quit, and continue

Uploads, downloads, and copies between servers go into a queue that Starport saves before they begin.
If you quit, if the app or the computer crashes, or if the connection drops, they continue the next
time. Starport connects in the background for this and only asks for a password if it is not saved.
Passwords, keys, and tokens are never part of the queue.

Open **Transfers** to see what is going on. Each transfer has these actions, in its row or its menu:

- **Pause** keeps what is there and waits until you choose **Resume**, even after a restart.
- **Stop** ends a transfer for good and removes partial files, or does so the next time you connect to
  that server. It never starts again by itself.
- **Try Again** only repeats what failed or is missing. Finished files stay as they are.
- **Transfer First**, **Move Up**, and **Move Down** change what comes next.
- **Show Details** lists the files of a folder, with those in progress and those that failed first.
  You can stop single items of a transfer there.

**Pause All** and **Resume All** apply to the whole list. Disconnecting from a server makes its
transfers wait until you connect again or restart Starport. Other servers are not affected.

### What Starport guarantees

- A file only gets its final name, or counts as finished, once all of it has arrived. Where servers have to
  replace files in place, an interrupted replacement can leave an incomplete file until it is resumed.
- Finished files are not transferred again. If Starport was ended right after a file arrived, before it
  could take note, it recognizes the file instead of making a second copy.
- Partial files are only continued if the source is still the same. Otherwise, the file starts over.
- Names chosen by **Keep Both**, and your answers about conflicts, are remembered.
- Nothing is replaced or deleted without you after a restart. If a file at the destination has changed,
  Starport asks again. A move that was interrupted, or a transfer that was replacing files, waits
  for you to choose **Resume**.

How much of a partial file has to be sent again depends on the server:

| Server | Interrupted upload | Interrupted download |
| --- | --- | --- |
| SFTP, FTP, FTPS, NFS | Continues if the server allows it | Continues |
| S3 | Keeps the parts that have arrived | Continues |
| SMB, WebDAV | Starts that file over | Continues if the server allows it |

Some things are not in the queue, because they should not happen later without you. Deleting, everything
done in [sudo mode](servers.md#sudo-mode), and files dragged to other apps end when you quit.
Starport warns you before that. Edits and [network drives](#network-drives) keep track of their own changes.

If a file is missing, a drive is not connected, or the disk is full, the transfer says so and stays
in the list. Fix the problem, then choose **Try Again**. If the queue file is damaged or was written by a
newer version, Starport sets it aside and starts with an empty list.

### Transfer settings

| Setting | Default | |
| --- | --- | --- |
| Resume when Starport opens | On | If off, unfinished transfers are paused after a restart. |
| Try again automatically | On | When a connection is lost, with longer and longer pauses. |
| Transfers at once | 5 | A folder counts as one transfer. |
| At once per server | 3 | Keeps one server from holding up the others. |
| Clear finished transfers | Never | Removes them from the list some time after they finish. |
| Keep finished transfers | Until Starport quits | Or for a day, a week, or forever. |

Clearing the list never removes transfers that are paused, waiting, or could still be finished.

## Network drives

On desktop, Starport can mount each connected server automatically, open it in a file manager,
or wait until you ask. A drive starts in the folder you chose for that server.

| System | Where to find it | Local copies awaiting upload |
| --- | --- | --- |
| macOS | Finder sidebar | `~/Library/Application Support/Starport/Drives` |
| Windows | A drive letter in File Explorer | `%LOCALAPPDATA%\Starport\Drives` |
| Linux | `~/Starport` | `~/.local/share/starport/Drives` |

**Check Transfers before disconnecting.** Your file manager can finish writing locally while
Starport is still uploading. Pending writes stay on disk and resume when the drive reconnects.
If the remote file changed in the meantime, Starport keeps both copies. Deleting from a drive
bypasses the Trash or Recycle Bin.

### macOS

Choose **File → Show in Finder**. Starport uses a local NFS server and needs no extra driver.
Ejecting leaves the Starport session connected. Quitting removes the drives.

Remote changes can take a minute to appear. Finder metadata such as tags and `.DS_Store` stays
local. FTP links cannot be followed in Finder. If a server cannot report free space, Finder shows
a placeholder of about 1 PB.

### Windows

Choose **More → Show in File Explorer**. Drives require [WinFsp](https://github.com/winfsp/winfsp).
Use Starport to disconnect. Closing the last window leaves mounted drives available until you exit
from the notification area.

File Explorer can only browse below the configured starting folder. Starport adapts incompatible
file names for Windows and filters out `desktop.ini` and `Thumbs.db`. Windows may flag files as
coming from the internet and Office may open them in Protected View.

### Linux

Choose **Show in File Manager**. Drives require `fusermount3` from FUSE 3. If a drive is missing
from the sidebar, open `~/Starport` directly. Refresh with F5 to see remote changes. Ejecting
leaves the session connected. Enable **Run in Background** to keep drives after closing the last window.

Dragging to another app uses a temporary read-only FUSE mount. Starport downloads each requested
file in full before the other app reads it. Check progress in Starport. Without FUSE, use Ctrl+D
to download. Disable thumbnails in your file manager to avoid downloads just for previews.

## Edit remote files

**macOS and Windows.** Open a file in your preferred editor and save as usual. Starport uploads
the changes and asks before replacing a file that someone else changed. Pending changes stay
in the `Edits` folder next to `Drives`. On macOS, **File → Open With** lets you choose an editor.
Hold Option to make it the default. Use **Open in…** on a folder to open a project.

On Mac, press Space for Quick Look. Starport asks before downloading previews larger than
100 MB by default. Share files to Starport or drop them on its Dock icon, then choose the destination.
Enable the Share extension under **System Settings → General → Login Items & Extensions → Sharing** if needed.

**Linux.** Open files from the mounted drive or press Ctrl+E in Starport for the text editor.
**Open in…** opens a folder as a project. Starport downloads executables and archives instead of
launching them and opens scripts as text.

### iPhone and iPad

Edit text, annotate pictures and PDFs, or open remote files from another app through **Files**.
Enable Starport under Locations in Files if necessary. The extension needs an SSH key or a saved
password. Offline edits upload when the connection returns. If both copies changed, Files keeps both.

When you switch apps, transfers have about 30 seconds to finish. On iOS and iPadOS 26 or later,
longer transfers can continue in the background for as long as the system allows. What it stops waits and
continues when you return or open Starport again. Files you pick are copied into Starport first, so
uploads do not depend on the other app. Files shared to Starport upload while the share sheet is open.

### Android

Edit text in Starport or choose **Open with…**. Apps that use the system file picker can open,
save, and create remote files. Starport uploads edits when an app closes its copy. Some apps save
a separate copy that Starport cannot see. Pending edits survive restarts, and conflicts keep both
versions. Access while disconnected requires a key or saved password.

Background transfers appear in a notification, where you can pause them. Downloads go to `Download/Starport`.
Files you pick are copied into Starport first and removed once they have arrived. If Android ends the app
before that, transfers continue when you open it again.
On Android 17 and later, allow nearby device access to reach servers on your local network.

### Apple Shortcuts

The Shortcuts app on Mac, iPhone, and iPad can open servers, list or create folders, and transfer
files. Actions run without prompting. Save the server and credentials first or connect before running
the shortcut.

## Cryptomator vaults

Choose **New Vault…** to create a vault on any supported server. For an existing vault,
open the virtual `decrypted.cryptomator` folder and enter the vault password. Browse, search,
and edit files there as usual. Starport encrypts file names and contents on your device.
Moving files across the vault boundary transfers them again, even on the same server.

**Lock Vault** clears the active key. Disconnecting locks all vaults. If you saved the password,
opening the folder unlocks it again automatically. Drives show decrypted files only while the vault
is open in Starport. The iOS and iPadOS Files extension does not show the decrypted folder.

Keep the password safe. Starport does not generate a recovery key. You can get one by opening
the vault in [Cryptomator](https://cryptomator.org).

Starport [reads and writes](../crates/starport-core/src/vault) formats 7 and 8, including
`SIV_GCM` and `SIV_CTRMAC`. New vaults use format 8 with `SIV_GCM`. Upgrade older vaults in
Cryptomator first. Nested vaults and Cryptomator Hub are unsupported. Entries with names that
cannot be decrypted, including some sync conflicts, are hidden.
