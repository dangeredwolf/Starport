using System.Text.Json.Serialization;
using StarportCore;

namespace Starport;

[JsonConverter(typeof(JsonStringEnumConverter<ServerKind>))]
public enum ServerKind
{
    [JsonStringEnumMemberName("sftp")] Sftp,
    [JsonStringEnumMemberName("ftp-tls")] FtpTls,
    [JsonStringEnumMemberName("ftp-implicit-tls")] FtpImplicitTls,
    [JsonStringEnumMemberName("ftp-unencrypted")] FtpUnencrypted,
    /// <summary>Amazon S3 and everything that works like it.</summary>
    [JsonStringEnumMemberName("s3")] S3,
    [JsonStringEnumMemberName("s3-unencrypted")] S3Unencrypted,
    /// <summary>Windows file sharing.</summary>
    [JsonStringEnumMemberName("smb")] Smb,
    [JsonStringEnumMemberName("smb-unencrypted")] SmbUnencrypted,
    [JsonStringEnumMemberName("nfs")] Nfs,
    [JsonStringEnumMemberName("webdav")] Webdav,
    [JsonStringEnumMemberName("webdav-unencrypted")] WebdavUnencrypted,
}

public static class ServerKinds
{
    public static bool IsS3(this ServerKind kind) => kind is ServerKind.S3 or ServerKind.S3Unencrypted;

    public static bool IsSmb(this ServerKind kind) => kind is ServerKind.Smb or ServerKind.SmbUnencrypted;

    public static bool IsWebdav(this ServerKind kind) => kind is ServerKind.Webdav or ServerKind.WebdavUnencrypted;

    /// <summary>The folders at the top are buckets or shares, and that is where everything starts.</summary>
    public static bool HasTopList(this ServerKind kind) => kind.IsS3() || kind.IsSmb();

    /// <summary>Files have the permissions of Unix there, and those can be changed.</summary>
    public static bool HasPermissions(this ServerKind kind) => !kind.IsS3() && !kind.IsSmb() && !kind.IsWebdav();

    public static bool IsUnencrypted(this ServerKind kind) =>
        kind is ServerKind.FtpUnencrypted or ServerKind.S3Unencrypted or ServerKind.SmbUnencrypted
            or ServerKind.Nfs or ServerKind.WebdavUnencrypted;

    /// <summary>Whether it can be reached through SSH servers.</summary>
    public static bool CanJump(this ServerKind kind) => Functions.CanJump(kind.Scheme());

    /// <summary>Others on the network may even learn the password.</summary>
    public static bool RevealsPassword(this ServerKind kind) => kind.IsUnencrypted() && !kind.IsS3();

    public static ushort DefaultPort(this ServerKind kind) => Functions.DefaultPort(kind.Scheme());

    public static Scheme Scheme(this ServerKind kind) => kind switch
    {
        ServerKind.Sftp => StarportCore.Scheme.Sftp,
        ServerKind.FtpTls => StarportCore.Scheme.FtpTls,
        ServerKind.FtpImplicitTls => StarportCore.Scheme.FtpImplicitTls,
        ServerKind.FtpUnencrypted => StarportCore.Scheme.FtpUnencrypted,
        ServerKind.S3 => StarportCore.Scheme.S3,
        ServerKind.S3Unencrypted => StarportCore.Scheme.S3Unencrypted,
        ServerKind.Smb => StarportCore.Scheme.Smb,
        ServerKind.SmbUnencrypted => StarportCore.Scheme.SmbUnencrypted,
        ServerKind.Nfs => StarportCore.Scheme.Nfs,
        ServerKind.Webdav => StarportCore.Scheme.Webdav,
        ServerKind.WebdavUnencrypted => StarportCore.Scheme.WebdavUnencrypted,
        _ => StarportCore.Scheme.S3Unencrypted,
    };

    public static ServerKind Kind(this Scheme scheme) => scheme switch
    {
        StarportCore.Scheme.Sftp => ServerKind.Sftp,
        StarportCore.Scheme.FtpTls => ServerKind.FtpTls,
        StarportCore.Scheme.FtpImplicitTls => ServerKind.FtpImplicitTls,
        StarportCore.Scheme.FtpUnencrypted => ServerKind.FtpUnencrypted,
        StarportCore.Scheme.S3 => ServerKind.S3,
        StarportCore.Scheme.S3Unencrypted => ServerKind.S3Unencrypted,
        StarportCore.Scheme.Smb => ServerKind.Smb,
        StarportCore.Scheme.SmbUnencrypted => ServerKind.SmbUnencrypted,
        StarportCore.Scheme.Nfs => ServerKind.Nfs,
        StarportCore.Scheme.Webdav => ServerKind.Webdav,
        StarportCore.Scheme.WebdavUnencrypted => ServerKind.WebdavUnencrypted,
        _ => ServerKind.S3Unencrypted,
    };
}

/// <summary>An SSH server on the way to another: one of those that are saved, or how to reach it.</summary>
public sealed record SavedJump
{
    public Guid? Server { get; init; }
    public string? Host { get; init; }
    public ushort? Port { get; init; }
    public string? User { get; init; }
    public string? SshKey { get; init; }

    [JsonIgnore] internal Jump Jump => new(Server?.ToString(), Host ?? "", Port, User ?? "", SshKey);

    internal static SavedJump From(Jump jump) => jump.Server is { } server
        ? new() { Server = Guid.Parse(server) }
        : new() { Host = jump.Host, Port = jump.Port, User = jump.User.Length > 0 ? jump.User : null, SshKey = jump.SshKey };
}

/// <summary>Those are the same as any others that lead the same way.</summary>
public sealed class SavedJumps : List<SavedJump>, IEquatable<SavedJumps>
{
    /// <summary>Nothing, if there are none.</summary>
    public static SavedJumps? From(Jump[] jumps) => jumps.Length == 0 ? null : [.. jumps.Select(SavedJump.From)];

    public bool Equals(SavedJumps? other) => other is not null && this.SequenceEqual(other);
    public override bool Equals(object? other) => Equals(other as SavedJumps);
    public override int GetHashCode() => this.Aggregate(0, HashCode.Combine);
}

/// <summary>
/// How to reach a server, as entered by the user. Never contains secrets. Is saved in the same
/// format as on the Mac.
/// </summary>
public sealed record SavedServer
{
    public const string Amazon = "s3.amazonaws.com";

    public Guid Id { get; init; } = Guid.NewGuid();
    /// <summary>Shown instead of the host.</summary>
    public string Name { get; init; } = "";
    public ServerKind Kind { get; init; }
    public string Host { get; init; } = "";
    public ushort? Port { get; init; }
    /// <summary>For S3, the access key. For NFS, the number of a user.</summary>
    public string User { get; init; } = "";
    /// <summary>
    /// Where to start. Empty for the home folder, which for S3 is the list of buckets, and for SMB that of
    /// shares. For NFS where the shares are. For WebDAV, the path in the address of the server.
    /// </summary>
    public string Folder { get; init; } = "";
    /// <summary>Only for S3, and rarely needed there.</summary>
    public string? Region { get; init; }
    /// <summary>Only for SFTP: the file of the one key to log in with, instead of whatever SSH would use.</summary>
    public string? SshKey { get; init; }
    /// <summary>The SSH servers to go through. Without any, that is up to the SSH configuration.</summary>
    public SavedJumps? Through { get; init; }
    /// <summary>The <see cref="ServerIcon.Id"/> that the user has chosen, which this version may not know.</summary>
    public string? Icon { get; init; }
    /// <summary>The <see cref="ServerColor.Id"/> of the icon, in the same way.</summary>
    public string? IconColor { get; init; }
    /// <summary>The user has to confirm that it is them before anything connects to it.</summary>
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)]
    public bool RequiresPresence { get; init; }

    [JsonIgnore]
    public string Glyph => ServerIcon.Of(this) is { Id: not null } icon ? icon.Glyph : Kind.IsS3() ? "\uE753" : "\uE968";

    [JsonIgnore] public string Title => Name.Length == 0 ? Host : Name;

    [JsonIgnore]
    public string Subtitle
    {
        get
        {
            var address = User.Length == 0 ? Host : $"{User}@{Host}";
            return Port is { } port ? $"{address}:{port}" : address;
        }
    }

    /// <summary>What the core needs to know. It also has the rules for all of this.</summary>
    [JsonIgnore]
    public ServerAddress Address => new(
        // It may have been another kind of server before.
        Kind.Scheme(), Host, Port, User, Region, Folder, SshKey, Kind.CanJump() ? [.. (Through ?? []).Select(jump => jump.Jump)] : []);

    /// <summary>Encrypted SMB requires a user name; guests can only use unencrypted SMB.</summary>
    [JsonIgnore]
    public bool NeedsUser => Kind == ServerKind.Smb && User.Length == 0;

    /// <summary>Whether both lead to the same place, whatever they are called and wherever they start.</summary>
    public bool IsSameConnection(SavedServer other) => Address.IsSameConnection(other.Address);

    /// <summary>
    /// Whether anybody could connect without confirming that it is them if this was replaced, or removed if
    /// there is nothing to replace it with.
    /// </summary>
    internal bool LosesGuard(SavedServer? replacement) =>
        RequiresPresence && !(replacement is { RequiresPresence: true } && IsSameConnection(replacement));

    /// <summary>
    /// A folder the way it is compared here, without <c>..</c> and the like. S3 has no folders, so there
    /// these are names like any other.
    /// </summary>
    internal RemotePath Tidy(RemotePath folder) => Kind.IsS3() ? folder.WithoutTrailingSlashes() : folder.Normalized();

    /// <summary>The folder as it is in the paths that are shown.</summary>
    internal string TidyFolder => Folder.StartsWith('/') ? Tidy(RemotePath.From(Folder)).Text : Folder;

    private SavedServer At(ServerAddress address) => this with
    {
        Kind = address.Scheme.Kind(), Host = address.Host, Port = address.Port, User = address.User,
        Folder = address.Folder, Region = address.Region, SshKey = address.SshKey,
        Through = SavedJumps.From(address.Jumps),
    };

    /// <summary>
    /// What a form that says this should say after somebody has put <paramref name="text"/> where the
    /// host goes, if that is a whole address.
    /// </summary>
    public SavedServer? Pasted(string text) => Address.Pasted(text) is { } address ? At(address) : null;

    /// <summary>
    /// From an address like <c>sftp://user@example.com:2222/var/www</c>. For S3 it is either like
    /// that, or <c>s3://bucket/folder</c>. Those of web servers are taken for S3 as well.
    /// <c>\\server\share</c> is an address too.
    /// </summary>
    public static SavedServer? FromAddress(string address) =>
        Functions.ParseAddress(address) is { } parsed ? new SavedServer().At(parsed) : null;

    /// <summary>One that was never saved, as a transfer remembers it.</summary>
    internal static SavedServer From(TransferServer server) => new SavedServer { Name = server.Name }.At(server.Address);

    /// <summary>A new one, with what another app knows about it.</summary>
    internal static SavedServer From(Bookmark bookmark) => new SavedServer { Name = bookmark.Name }.At(bookmark.Address);
}

/// <summary>The servers in the sidebar, and the folders that are pinned below them.</summary>
public sealed class ServerList(string folder)
{
    private readonly string file = Path.Combine(folder, "Servers.json");
    private readonly PinStore pins = new(folder);

    public IReadOnlyList<SavedServer> Servers { get; private set; } =
        Storage.LoadIfPossible(Path.Combine(folder, "Servers.json"), Json.Default.ListSavedServer) ?? [];

    /// <summary>Either of them.</summary>
    public event Action? Changed;

    /// <summary>For whatever may lead through some of them.</summary>
    public KnownServer[] Known =>
        [.. Servers.Select(server => new KnownServer(
            server.Id.ToString(), server.Title, server.Address, server.RequiresPresence))];

    /// <summary>What to choose from for the way to a server.</summary>
    public JumpChoices JumpChoices(SavedServer server) =>
        new(server.Id.ToString(), server.Address.Jumps, Known, true);

    public SavedServer? Find(Guid id) => Servers.FirstOrDefault(server => server.Id == id);

    /// <summary>
    /// The server of a transfer as it is now, which may have another address. Nothing if it was removed since.
    /// </summary>
    internal SavedServer? Find(TransferServer server) =>
        Guid.TryParse(server.Id, out var id) ? Find(id) : SavedServer.From(server);

    /// <summary>What transfers remember a server by. Those that are not saved have no identity.</summary>
    internal TransferServer ForTransfers(SavedServer server) =>
        new(Find(server.Id) is null ? "" : server.Id.ToString(), server.Title, server.Address);

    /// <summary>Adds the server, or updates the one with the same identity.</summary>
    public void Save(SavedServer server)
    {
        List<SavedServer> updated = [.. Servers];
        var index = updated.FindIndex(other => other.Id == server.Id);
        if (index >= 0) updated[index] = server;
        else updated.Add(server);
        Write(updated);
    }

    private ServerAddress[] Addresses => [.. Servers.Select(server => server.Address)];

    /// <summary>What the user has saved in other apps and not here.</summary>
    public Task<Bookmarks> FindBookmarks() => Functions.FindBookmarks(Addresses);

    /// <summary>The same for files that the user has chosen.</summary>
    public Task<Bookmarks> ReadBookmarks(IEnumerable<string> files) => Functions.ReadBookmarks([.. files], Addresses);

    /// <summary>Puts them into our own list.</summary>
    public void Import(IEnumerable<Bookmark> bookmarks) =>
        Write([.. Servers, .. bookmarks.Select(SavedServer.From)]);

    public void Remove(Guid id)
    {
        pins.Forget(id.ToString());
        Write([.. Servers.Where(server => server.Id != id)]);
    }

    /// <summary>To the place that another server has now.</summary>
    public void Move(Guid id, int index)
    {
        if (Find(id) is not { } server) return;
        List<SavedServer> updated = [.. Servers.Where(other => other.Id != id)];
        updated.Insert(Math.Clamp(index, 0, updated.Count), server);
        if (!updated.SequenceEqual(Servers)) Write(updated);
    }

    public IReadOnlyList<RemotePath> Pinned(Guid id) => pins.Folders(id.ToString());

    public bool IsPinned(Guid id, RemotePath folder) => pins.Contains(id.ToString(), folder);

    /// <summary>Also saves the server if it was only in use for now, or there would be nothing to pin them to.</summary>
    public void Pin(SavedServer server, IEnumerable<RemotePath> folders)
    {
        if (Find(server.Id) is null) Save(server);
        foreach (var folder in folders) pins.Pin(server.Id.ToString(), folder);
        Changed?.Invoke();
    }

    public void Unpin(Guid id, IEnumerable<RemotePath> folders)
    {
        foreach (var folder in folders) pins.Unpin(id.ToString(), folder);
        Changed?.Invoke();
    }

    /// <summary>Something was moved on a server, which may be in the list under several names.</summary>
    internal void Moved(SavedServer server, RemotePath from, RemotePath to, bool isFolder)
    {
        // On S3, there may be a folder with the same name as a file, which stays where it is.
        if (!isFolder && server.Kind.IsS3()) return;
        // Not `Any`, which would stop at the first.
        if (Servers.Where(other => other.IsSameConnection(server))
                .Count(other => pins.Moved(other.Id.ToString(), from, to)) > 0) Changed?.Invoke();
    }

    private void Write(List<SavedServer> updated)
    {
        Storage.Save(file, updated, Json.Default.ListSavedServer);
        Servers = updated;
        Changed?.Invoke();
    }
}
