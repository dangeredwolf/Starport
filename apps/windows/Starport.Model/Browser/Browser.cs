using StarportCore;

namespace Starport;

/// <summary>Where a tab is. The folder is unknown until connected, if the server decides where to start.</summary>
public sealed record Location(SavedServer Server, RemotePath? Folder, string? RelativeFolder = null);

public abstract record BrowserState
{
    /// <summary>No server chosen.</summary>
    public sealed record Empty : BrowserState;
    public sealed record Loading : BrowserState;
    public sealed record Ready : BrowserState;
    public sealed record Failed(Exception Error) : BrowserState;
}

/// <summary>Where a tab is, where it has been, and what it is waiting for.</summary>
public sealed class Browser : IDisposable
{
    private readonly SharedContext app;
    private readonly Subscriptions subscriptions = new();
    private readonly List<Location> back = [];
    private readonly List<Location> forward = [];
    private CancellationTokenSource loading = new();

    public Location? Location { get; private set; }
    public Connection? Connection { get; private set; }
    public BrowserState State { get; private set; } = new BrowserState.Empty();
    /// <summary>Also true while a listing that is already shown is being updated.</summary>
    public bool IsLoading { get; private set; }
    public FileList Files { get; }

    public RemotePath? Folder => Location?.Folder;
    public bool IsReady => State is BrowserState.Ready;

    /// <summary>The state, the location or <see cref="IsLoading"/> changed.</summary>
    public event Action? Changed;

    public Browser(SharedContext app)
    {
        this.app = app;
        Files = new(app);
        Files.FolderOpened += folder => Open(folder);
        Files.LocationRevealed += (folder, select) =>
        {
            if (Location?.Server is { } server && server.Tidy(folder) == Folder) Refresh(select);
            else Open(folder, select);
        };
        subscriptions.Add(
            () => app.Connections.FolderChanged += FolderChanged, () => app.Connections.FolderChanged -= FolderChanged);
        subscriptions.Add(() => app.Connections.Closed += Closed, () => app.Connections.Closed -= Closed);
        subscriptions.Add(() => app.NetworkChanged += NetworkChanged, () => app.NetworkChanged -= NetworkChanged);
    }

    public void Dispose()
    {
        ExitSudo(reload: false);
        Connection = null;
        subscriptions.Dispose();
        loading.Cancel();
        Files.Dispose();
    }

    private void FolderChanged(Connection connection, RemotePath folder)
    {
        if (connection == Connection && folder == Folder) Refresh();
    }

    private void Closed(Connection connection)
    {
        if (connection != (Connection?.Ordinary ?? Connection)) return;
        ExitSudo(reload: false);
        loading.Cancel();
        IsLoading = false;
        Connection = null;
        Location = null;
        back.Clear();
        forward.Clear();
        SetState(new BrowserState.Empty());
    }

    private void NetworkChanged()
    {
        if (State is BrowserState.Failed { Error: StarportException { IsTransient: true } }) Reload();
    }

    /// <summary>Whether this folder may open in sudo mode, having been refused without.</summary>
    public bool CanRetryWithSudo =>
        State is BrowserState.Failed { Error: StarportException { Kind: ErrorKind.PermissionDenied } }
        && Connection?.CanElevate == true;

    /// <summary>
    /// Asks whether to enter sudo mode, for something that the user has no permission for or just so, and for the
    /// password. Up to whoever shows this. Returns the elevated counterpart of the connection.
    /// </summary>
    public Func<Connection, string?, Task<Connection?>>? AskSudo
    {
        get => askSudo;
        set
        {
            askSudo = value;
            Files.EnterSudo = value is null ? null : EnterSudo;
        }
    }

    private Func<Connection, string?, Task<Connection?>>? askSudo;
    private Task<Connection?>? entering;

    /// <summary>How often to look whether sudo mode is still used.</summary>
    private static readonly TimeSpan SudoCheck = TimeSpan.FromSeconds(15);

    /// <summary>Whether this is about a connection, or about the same as root.</summary>
    public bool Uses(Connection ordinary) => Connection is { } current && (current == ordinary || current.Ordinary == ordinary);

    /// <summary>
    /// Asks to enter sudo mode, which this then stays in, and returns the connection of that, or nothing if the
    /// user does not want to. Does not ask if that was done already.
    /// </summary>
    public async Task<Connection?> EnterSudo(Connection ordinary, string? task = null)
    {
        // One answer is enough for everything that was refused at the same time.
        if (entering is { } asked)
        {
            try { return await asked is { } same && same.Ordinary == ordinary ? same : null; }
            catch (Exception) { return null; }
        }
        if (Connection?.Ordinary == ordinary) return Connection;
        if (askSudo is null || Connection != ordinary || !ordinary.CanElevate) return null;
        var entered = new TaskCompletionSource<Connection?>();
        entering = entered.Task;
        try
        {
            if (await askSudo(ordinary, task) is { } elevated)
            {
                if (Connection == ordinary) Enter(elevated);
                else elevated.Close();
            }
            return Connection?.Ordinary == ordinary ? Connection : null;
        }
        finally
        {
            entering = null;
            entered.SetResult(Connection?.Ordinary == ordinary ? Connection : null);
        }
    }

    /// <summary>What is shown stays, as it is the same files.</summary>
    private void Enter(Connection elevated)
    {
        Connection = elevated;
        if (IsReady)
        {
            Files.GoOn(elevated);
            Load(null, fresh: true);
        }
        else Load(null);
        WatchSudo(elevated).Forget();
    }

    /// <summary>Nobody should be root forever just because they forgot about it.</summary>
    private async Task WatchSudo(Connection elevated)
    {
        var limit = Functions.SudoLimitSeconds();
        while (Connection == elevated)
        {
            await Task.Delay(SudoCheck);
            if (Connection == elevated && elevated.Session.IdleSeconds() >= limit
                && !app.Transfers.Active.Any(transfer => transfer.Connection == elevated || transfer.Source == elevated)) ExitSudo();
        }
    }

    public void ExitSudo(bool reload = true)
    {
        if (Connection is not { Ordinary: { } ordinary } elevated) return;
        app.Transfers.CancelDirect(elevated);
        elevated.Close();
        Connection = ordinary;
        if (reload) Load(null);
    }

    public bool CanGoBack => back.Count > 0;
    public bool CanGoForward => forward.Count > 0;
    public bool CanGoUp => Folder is { IsRoot: false };

    public void Open(SavedServer server, RemotePath? folder = null, byte[]? select = null, string? relativeFolder = null)
    {
        if (Location is { } location)
        {
            back.Add(location);
            if (back.Count > 100) back.RemoveAt(0);
        }
        forward.Clear();
        Go(new(server, folder is null ? null : server.Tidy(folder), relativeFolder), select);
    }

    public void Open(RemotePath folder, byte[]? select = null)
    {
        if (Location?.Server is { } server && server.Tidy(folder) != Folder) Open(server, folder, select);
    }

    /// <summary>To what somebody typed, which may be relative to the current folder.</summary>
    public bool Open(string typed)
    {
        typed = typed.Trim();
        if (typed.Length == 0) return true;
        if (SavedServer.FromAddress(typed) is { } address) return OpenAddress(address);
        if (typed.StartsWith('/')) Open(RemotePath.From(typed));
        else if (Folder is { } folder) Open(folder.Child(RemotePath.From(typed).Bytes));
        return true;
    }

    /// <summary>
    /// From a link that was clicked in a browser or another app. Those can come from anywhere, so this returns
    /// <c>false</c> without connecting unless the server is known. The user has to see first where it leads.
    /// </summary>
    public bool OpenLink(SavedServer server) => Known(server) is not null && OpenAddress(server);

    /// <summary>The one that an address means, if it was saved or is in use.</summary>
    private SavedServer? Known(SavedServer server) =>
        // Without a user, an address says nothing about who to log in as.
        app.Servers.Servers.Concat(app.Connections.All.Select(connection => connection.Server))
            .FirstOrDefault(other => server.Address.Means(other.Address));

    /// <summary>
    /// To what the user typed, such as <c>sftp://example.com/var/www</c> or <c>\\nas\files</c>.
    /// Returns <c>false</c> without navigating when the address refers to an unknown server that
    /// cannot connect without more details (such as encrypted SMB with no user name).
    /// </summary>
    public bool OpenAddress(SavedServer server)
    {
        if (Known(server) is not { } known)
        {
            if (server.NeedsUser) return false;
            Open(server);
            return true;
        }
        // The folder is just for this once. Connections start from the one that was saved.
        var folder = server.Folder.StartsWith('/') ? RemotePath.From(server.Folder)
            : server.Kind.HasTopList() && server.Folder.Length > 0 ? RemotePath.From("/" + server.Folder) : null;
        var relative = folder is null && server.Folder.Length > 0 ? server.Folder : null;
        Open(known, folder, relativeFolder: relative);
        return true;
    }

    public void GoBack() => Retrace(back, forward);
    public void GoForward() => Retrace(forward, back);

    private void Retrace(List<Location> from, List<Location> to)
    {
        if (from.Count == 0 || Location is not { } left) return;
        var target = from[^1];
        from.RemoveAt(from.Count - 1);
        to.Add(left);
        Go(target, NameOfChild(target, left));
    }

    public void GoUp()
    {
        if (CanGoUp && Folder is { } folder) Open(folder.Parent(), folder.Name());
    }

    /// <summary>Forgets the password of the vault that is shown, and leaves it.</summary>
    public void LockVault()
    {
        if (Folder is not { } folder || Connection is not { } connection
            || connection.Session.OpenVault(folder) is not { } vault) return;
        connection.LockVault(vault);
        Open(vault);
    }

    public void GoHome()
    {
        if (Location is { } location) Open(location.Server);
    }

    /// <summary>So that going back selects what was just left.</summary>
    private static byte[]? NameOfChild(Location target, Location left) =>
        target.Server.Id == left.Server.Id && target.Folder is { } parent ? left.Folder?.NameBelow(parent) : null;

    private void Go(Location location, byte[]? select)
    {
        Location = location;
        try
        {
            var ordinary = app.Connections.Open(location.Server);
            if (Connection?.Ordinary != ordinary)
            {
                ExitSudo(reload: false);
                Connection = ordinary;
            }
        }
        catch (StarportException error)
        {
            ExitSudo(reload: false);
            Connection = null;
            Fail(error);
            return;
        }
        Load(select);
    }

    /// <summary>Asks again. What is shown stays until the answer is there.</summary>
    public void Refresh(byte[]? select = null)
    {
        if (!IsReady) Reload();
        else if (Connection is not null) Load(select, fresh: true);
    }

    /// <summary>Starts over after a failure, with a new connection if the old one was given up.</summary>
    public void Reload()
    {
        if (Location is { } location) Go(location, null);
    }

    public void Stop()
    {
        Files.Stop();
        if (!IsLoading) return;
        loading.Cancel();
        IsLoading = false;
        SetState(State is BrowserState.Loading ? new BrowserState.Failed(new OperationCanceledException()) : State);
    }

    private async void Load(byte[]? select, bool fresh = false)
    {
        if (Connection is not { } connection || Location is not { } location) return;
        loading.Cancel();
        loading = new();
        var cancellation = loading.Token;
        IsLoading = true;
        var isUpdate = fresh && IsReady;
        var known = isUpdate || location.Folder is null ? null : connection.LastKnownContents(location.Folder);
        SetState(isUpdate ? State : new BrowserState.Loading());
        var selectedFromKnown = select is not null && known is not null
            && known.Any(item => item.RawName.SequenceEqual(select));
        try
        {
            if (known is not null)
            {
                await Files.Show(known, location.Folder!, connection, select, cancellation);
                SetState(new BrowserState.Ready());
            }
            if (location.Folder is not { } folder)
            {
                folder = await connection.StartFolder(cancellation, location.RelativeFolder ?? location.Server.Folder);
                cancellation.ThrowIfCancellationRequested();
                Location = location with { Folder = folder, RelativeFolder = null };
                Changed?.Invoke();
            }
            var items = await connection.Contents(folder, fresh, cancellation);
            await Files.Show(items, folder, connection, selectedFromKnown ? null : select, cancellation);
            IsLoading = false;
            SetState(new BrowserState.Ready());
        }
        catch (Exception error)
        {
            // Otherwise somebody else has taken over.
            if (!cancellation.IsCancellationRequested) Fail(error);
        }
    }

    private void Fail(Exception error)
    {
        IsLoading = false;
        SetState(new BrowserState.Failed(error));
    }

    private void SetState(BrowserState state)
    {
        State = state;
        if (state is BrowserState.Empty or BrowserState.Failed) Files.Clear();
        Changed?.Invoke();
    }
}
