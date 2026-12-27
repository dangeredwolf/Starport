using StarportCore;

namespace Starport;

/// <summary>A server in use, shared by every window that shows it. Stays until the user disconnects.</summary>
public sealed class Connection
{
    private readonly Connections owner;
    /// <summary>What was made of the latest listing of each folder. The core knows which ones are still good.</summary>
    private readonly Dictionary<RemotePath, (ulong Revision, IReadOnlyList<FileItem> Items)> known = [];

    /// <summary>Its name and the folder where it opens may change while it is in use.</summary>
    public SavedServer Server { get; private set; }
    public Session Session { get; }
    /// <summary>What this is the elevated counterpart of, if it is one.</summary>
    public Connection? Ordinary { get; }
    /// <summary>It was given up, and is not for use any more.</summary>
    internal bool IsClosed { get; private set; }
    public bool CanElevate => Server.Kind == ServerKind.Sftp && Ordinary is null;
    /// <summary>There is no reason to suggest sudo before the server has refused something.</summary>
    public bool OffersSudo => CanElevate && Session.WasDenied();

    internal Connection(Connection ordinary, Session session)
    {
        Ordinary = ordinary;
        Server = ordinary.Server;
        owner = ordinary.owner;
        Session = session;
    }

    /// <summary>
    /// Whether the server has answered yet. The core reconnects by itself, so this is not about any
    /// particular connection.
    /// </summary>
    public bool IsEstablished => Session.IsEstablished();

    internal Connection(SavedServer server, SharedContext app, Connections owner)
    {
        Server = server;
        this.owner = owner;
        Session = new(
            server.Address, app.Servers.Known, new SshSetup.System(app.SshConfig), new Questions(server, app) { Connection = this });
    }

    /// <summary>The server let us in, for the first time.</summary>
    internal void Established() => owner.OnEstablished(this);

    /// <summary>Takes on what makes no difference to the connection.</summary>
    internal void Update(SavedServer server)
    {
        if (server == Server || !server.IsSameConnection(Server)) return;
        Server = server;
        owner.OnStateChanged(this);
    }

    /// <summary>
    /// If both lead to the same server, the one to use for what is between them, such as moving something from one
    /// tab to another. Only one of them may be elevated.
    /// </summary>
    internal Connection? InCommon(Connection? other) =>
        other is null || (Ordinary ?? this) != (other.Ordinary ?? other) ? null : Ordinary is null ? other : this;

    internal async Task<RemotePath> StartFolder(CancellationToken cancellation, string? folder = null) =>
        Server.Tidy(await Session.StartFolder(folder ?? Server.Folder, cancellation));

    /// <summary>
    /// Whether this is the list of buckets or shares. They are managed elsewhere, and there are no files next to
    /// them, so nothing can be changed there.
    /// </summary>
    public bool IsTopList(RemotePath folder) => Server.Kind.HasTopList() && folder == RemotePath.Root;

    internal IReadOnlyList<FileItem>? LastKnownContents(RemotePath folder)
    {
        if (Session.Known(folder) is not { } listing)
        {
            known.Remove(folder);
            return null;
        }
        var revision = listing.Revision();
        if (known.TryGetValue(folder, out var last) && last.Revision == revision) return last.Items;
        var items = ItemsIn(listing);
        known[folder] = (revision, items);
        return items;
    }

    /// <summary>
    /// Asks the server. Anybody else already waiting for the same folder shares the answer, unless
    /// it has to be <paramref name="fresh"/> because something was just changed.
    ///
    /// If the caller is cancelled, the listing may still finish on its own, as stopping it would
    /// cost a connection.
    /// </summary>
    internal async Task<IReadOnlyList<FileItem>> Contents(
        RemotePath folder, bool fresh = false, CancellationToken cancellation = default)
    {
        var listing = await Session.Contents(folder, fresh, cancellation);
        var revision = listing.Revision();
        if (known.TryGetValue(folder, out var last) && last.Revision == revision) return last.Items;
        // There may be a hundred thousand of them.
        var items = await Task.Run(() => ItemsIn(listing), cancellation);
        if (!known.TryGetValue(folder, out last) || last.Revision < revision) known[folder] = (revision, items);
        return items;
    }

    private static FileItem[] ItemsIn(Listing listing) =>
        Array.ConvertAll(listing.Entries(), entry => new FileItem(entry));

    /// <summary>For the folder of a vault that is open.</summary>
    internal void LockVault(RemotePath folder)
    {
        Ordinary?.LockVault(folder);
        Session.LockVault(folder);
        // Nobody should find in here what they need a password for elsewhere.
        foreach (var path in known.Keys.Where(path => path.IsInside(folder)).ToList()) known.Remove(path);
    }

    /// <summary>Call after changing what is in <paramref name="folder"/>.</summary>
    internal void Changed(RemotePath folder)
    {
        Ordinary?.Changed(folder);
        Session.Changed(folder);
        owner.OnFolderChanged(this, folder);
        owner.OnFolderChangedHere(this, folder);
    }

    /// <summary>Somebody has changed it in File Explorer. The core knows that already.</summary>
    internal void ChangedByDrive(RemotePath folder) => owner.OnFolderChanged(this, folder);
    internal void MovedByDrive(RemotePath from, RemotePath to, bool isFolder) => owner.OnMoved(this, from, to, isFolder);

    /// <summary>Call after renaming or moving something.</summary>
    internal void Moved(RemotePath from, RemotePath to, bool isFolder)
    {
        Ordinary?.Session.Gone(from);
        Session.Gone(from);
        owner.OnMoved(this, from, to, isFolder);
    }

    /// <summary>Ends what is going on. Not for use afterwards.</summary>
    internal void Close()
    {
        IsClosed = true;
        known.Clear();
        // Finished transfers still refer to this, so it will not go away by itself.
        Session.Disconnect();
    }
}

public sealed class Connections
{
    private readonly SharedContext app;
    private readonly List<Connection> all = [];

    internal Connections(SharedContext app)
    {
        this.app = app;
        app.Servers.Changed += () =>
        {
            foreach (var server in app.Servers.Servers) Find(server.Id)?.Update(server);
        };
        Moved += (connection, from, to, isFolder) => app.Servers.Moved(connection.Server, from, to, isFolder);
    }

    public IReadOnlyList<Connection> All => all;

    public event Action? Changed;
    public event Action<Connection>? Closed;
    public event Action<Connection>? StateChanged;
    /// <summary>Something in the folder changed, by our own doing.</summary>
    public event Action<Connection, RemotePath>? FolderChanged;
    /// <summary>The same, unless it happened in File Explorer.</summary>
    internal event Action<Connection, RemotePath>? FolderChangedHere;
    /// <summary>
    /// What was at the first path is now at the second, by our own doing. The last one is whether it is a folder, as
    /// on S3, a file and a folder may have the same name.
    /// </summary>
    public event Action<Connection, RemotePath, RemotePath, bool>? Moved;

    internal void OnStateChanged(Connection connection) => StateChanged?.Invoke(connection);

    internal void OnEstablished(Connection connection)
    {
        // Nobody gets to see those that are only there for transfers.
        if (!Has(connection)) return;
        app.Transfers.Connected(connection);
        OnStateChanged(connection);
    }

    internal void OnFolderChanged(Connection connection, RemotePath folder) => FolderChanged?.Invoke(connection, folder);
    internal void OnFolderChangedHere(Connection connection, RemotePath folder) => FolderChangedHere?.Invoke(connection, folder);
    internal void OnMoved(Connection connection, RemotePath from, RemotePath to, bool isFolder) =>
        Moved?.Invoke(connection, from, to, isFolder);

    /// <summary>Whether it is still in use, be it as root or not.</summary>
    internal bool Has(Connection connection) => !connection.IsClosed && all.Contains(connection.Ordinary ?? connection);

    public Connection? Find(Guid id) => all.Find(connection => connection.Server.Id == id);

    /// <summary>Not if a server on the way there was changed.</summary>
    internal bool LeadsTo(Connection connection, SavedServer server) =>
        connection.Server.IsSameConnection(server) && connection.Session.LeadsTo(server.Address, app.Servers.Known);

    /// <summary>The one to a server that a transfer is about, if it is open.</summary>
    internal Connection? To(TransferServer? server) =>
        server is null ? null
            : Guid.TryParse(server.Id, out var id) && Find(id) is { } known ? known
            : all.Find(connection => connection.Server.Address.IsSameConnection(server.Address));

    /// <summary>
    /// How to get to a server that something is still to be sent to, or to be fetched from. If the user has not
    /// opened it, it does not show up anywhere. Nothing if the server is not saved any more.
    /// </summary>
    internal TransferEnd? ForTransfers(TransferServer server)
    {
        if (app.Servers.Find(server) is not { } saved) return null;
        var open = Find(saved.Id) ?? To(server);
        var connection = open ?? new Connection(saved, app, this);
        return new(app.Servers.ForTransfers(connection.Server), connection.Session, IsOnlyForTransfers: open is null);
    }

    /// <summary>The connection to a server, which is not contacted until it is asked for something.</summary>
    public Connection Open(SavedServer server)
    {
        if (Find(server.Id) is { } existing)
        {
            // Where it starts is no reason to stop what is going on.
            if (LeadsTo(existing, server)) return existing;
            Close(existing);
        }
        var connection = new Connection(server, app, this);
        all.Add(connection);
        Changed?.Invoke();
        return connection;
    }

    public void Close(Connection connection)
    {
        if (!all.Remove(connection)) return;
        app.Transfers.Disconnected(connection);
        connection.Close();
        Closed?.Invoke(connection);
        Changed?.Invoke();
    }

    internal void NetworkChanged()
    {
        all.ForEach(connection => connection.Session.NetworkChanged());
        app.Transfers.NetworkChanged();
    }
}
