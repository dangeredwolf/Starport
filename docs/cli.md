# Starport on the command line

The `starport` command uses the same Rust transfer engine as the apps. Install
[Rust](https://rustup.rs), then run these commands from the repository root.

```sh
cargo build --release -p starport-cli
./target/release/starport --help
```

The examples below assume `target/release` is on your `PATH`. Replace the sample hosts and
usernames with your own. Run `starport help get` or substitute another command for its options.

## Connect and transfer files

```sh
starport check sftp://user@example.com
starport ls sftp://user@example.com/var/www
starport get sftp://user@example.com/var/www
starport put page.html ftp://user@example.com/public_html
starport symlink releases/v2 sftp://user@example.com/var/www/current
```

SFTP reads `~/.ssh/config`. Use `-F` to select another configuration or
`-i ~/.ssh/work` to offer a single key. Paths are absolute unless they begin with `/~/`,
which starts at the user’s home folder.

## Passwords

Starport prompts for a password when needed. To run it unattended, set `STARPORT_PASSWORD`:

- It is offered once to the server in the command. If it is rejected, Starport prompts.
- It is never offered to jump hosts.
- `cp` ignores it unless both locations have the same scheme, user, host, and port, so that neither
  server receives the other’s password. Starport prompts for each one instead.
- It is removed from the environment of `ssh` and of any `ProxyCommand`.

Passwords in locations, `-J`, or the server of `tunnel`, such as `sftp://user:password@example.com`,
are rejected, since command lines end up in shell history and process lists. The error does not repeat
what you typed. If a user name for SSH contains a colon, set it as `User` in `~/.ssh/config` and use the alias.

## Jump hosts

```sh
starport ls -J user@bastion sftp://internal-server/
starport get -J bastion1,bastion2 sftp://internal-server/file.zip
starport ls -J user@bastion:2222 davs://user@cloud.internal/files
```

`-J` takes SSH servers or aliases, separated by commas in the order they are passed. It applies to every
server in the command and works with all protocols except NFS. Without it, SFTP follows
`ProxyJump` and `ProxyCommand` from the SSH configuration. Starport asks before running a `ProxyCommand`.
`-i` selects the key for the destination only. See [jump hosts](servers.md#jump-hosts) for details.

## Tunnels

```sh
starport tunnel -L 5433:database.internal:5432 user@bastion
starport tunnel -R 8080:localhost:3000 user@bastion
starport tunnel -D 1080 user@bastion
```

`-L`, `-R`, and `-D` follow `ssh` and can be combined or repeated. Port `0` picks a free one.
The tunnel reconnects after an interruption and stays open until you press Ctrl+C. To let other
computers connect, give an address such as `0.0.0.0:1080` and add `--expose`.

## Copy between servers

```sh
starport cp sftp://user@example.com/var/www s3://ACCESSKEY@s3.amazonaws.com/bucket
starport ls s3://ACCESSKEY@s3.amazonaws.com/bucket/www
starport link --hours 24 s3://ACCESSKEY@s3.amazonaws.com/bucket/www/page.html
```

Add `--move` to `cp` to remove the original after a successful copy.
Anyone with the signed S3 link can download the file until the link expires.

## Server addresses

```sh
starport ls smb://user@server/share/folder
starport ls davs://user@cloud.example.com/remote.php/webdav
starport ls nfs://1000:100@nas.local/volume1/photo
```

| Scheme | Connection |
| --- | --- |
| `sftp` | SSH |
| `ftp` / `ftps` | Explicit / implicit TLS |
| `s3` / `davs` | HTTPS |
| `smb` | Encrypted SMB |
| `nfs` | NFS on a trusted network |

NFS has no passwords. The part before the `@` is a numeric `uid:gid`, or only a `uid`.

The unencrypted variants are `ftp+insecure`, `s3+insecure`, `dav+insecure`, and `smb+insecure`.
See [server settings](servers.md) for provider details. Set `STARPORT_LOG=starport_core=debug`
for diagnostic output.
