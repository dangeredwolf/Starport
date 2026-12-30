using StarportCore;

namespace Starport;

/// <summary>
/// All transfers. The core keeps those that go on after the app was closed. Deleting things and whatever is done
/// as root end with the app, as nobody should do those over because of a list. So does what other apps ask for.
/// </summary>
public sealed class TransferCenter
{
    private readonly SharedContext app;
    private readonly Heartbeat heartbeat;
    private readonly SynchronizationContext context = Threading.Context;
    private readonly TransferQueue queue;
    /// <summary>What there is to say here about those in the queue.</summary>
    private readonly Dictionary<ulong, Transfer> queued = [];
    /// <summary>Those that end with the app, latest first.</summary>
    private readonly List<Transfer> direct = [];
    private IReadOnlyList<Transfer> transfers = [];
    /// <summary>Those that are not in the queue count from here, which the queue will not get to.</summary>
    private ulong nextId = 1UL << 62;
    private int isTold;
    private Task? stopping;
    /// <summary>Folders on servers that need to be looked at again.</summary>
    private readonly HashSet<(Connection Connection, RemotePath Folder)> changed = [];
    private long lastReport = Environment.TickCount64;
    private readonly Sweeper sweeper;

    /// <summary>Transfers were added or removed, or one of them ended.</summary>
    public event Action? Changed;
    public event Action? Progressed;
    /// <summary>One ended with something left undone.</summary>
    public event Action<Transfer>? Failed;
    /// <summary>One has done all it was meant to.</summary>
    public event Action<Transfer>? Finished;

    internal TransferCenter(SharedContext app)
    {
        this.app = app;
        heartbeat = new(Tick);
        sweeper = new(app.Preferences, Tidy);
        // Windows does not move folders of apps around, and nothing here waits in a temporary one.
        queue = new(app.Folder, [], null, app.Preferences.Settings, new Host(this, app));
        app.Preferences.Changed += () => queue.UseSettings(app.Preferences.Settings);
    }

    /// <summary>What the core has to know about servers, and tells about transfers. It does so on any thread.</summary>
    /// <remarks>Weak, as the core holds on to this.</remarks>
    private sealed class Host(TransferCenter center, SharedContext app) : ITransferHost
    {
        private readonly SynchronizationContext context = Threading.Context;
        private readonly WeakReference<TransferCenter> center = new(center);
        private readonly WeakReference<SharedContext> app = new(app);

        public Task<TransferEnd?> Session(TransferServer server, CancellationToken cancellation) => context.Run(() =>
            Task.FromResult(app.TryGetTarget(out var target) ? target.Connections.ForTransfers(server) : null));

        public Task<ConflictAnswer> Resolve(ulong transfer, uint item, CancellationToken cancellation) => context.Run(() =>
            center.TryGetTarget(out var target) && target.Find(transfer) is { } found
                ? target.Resolve(found, item, cancellation) : Task.FromResult(new ConflictAnswer(Resolution.Stop, false)));

        public void Ended(ulong transfer, uint item, bool isOver) => context.Post(_ =>
        {
            if (center.TryGetTarget(out var target) && target.Find(transfer) is { } found) target.Ended(found, item, isOver);
        }, null);

        public void Changed()
        {
            if (center.TryGetTarget(out var target)) target.QueueChanged();
        }
    }

    /// <summary>What is going on comes first, then what is next, and then what is over, with the latest first.</summary>
    public IReadOnlyList<Transfer> Transfers => transfers;
    public IEnumerable<Transfer> Active => transfers.Where(transfer => transfer.IsActive);

    private Task<ConflictAnswer> Resolve(Transfer transfer, uint item, CancellationToken cancellation)
    {
        // It may have been waiting for the server until now.
        Update();
        return transfer.Resolve(item, cancellation);
    }

    private Transfer? Find(ulong id)
    {
        if (!queued.ContainsKey(id)) Update();
        return queued.GetValueOrDefault(id);
    }

    /// <summary>Waits until everything from before is there.</summary>
    internal Task Loaded() => queue.Loaded();

    private Transfer Begin(
        TransferDirection direction, Connection connection, string place, Action<Transfer> fill,
        Connection? source = null, bool isForOtherApp = false)
    {
        Transfer transfer;
        if (isForOtherApp || direction == TransferDirection.Delete
            || connection.Ordinary is not null || source?.Ordinary is not null)
        {
            transfer = new(nextId++, direction, connection, place, app, source);
            direct.Insert(0, transfer);
        }
        else
        {
            transfer = new(queue.Begin(direction, place, EndOf(connection), source is null ? null : EndOf(source)), app);
            queued[transfer.Id] = transfer;
        }
        fill(transfer);
        transfer.Ready();
        Update();
        return transfer;
    }

    private TransferEnd EndOf(Connection connection) =>
        new(app.Servers.ForTransfers(connection.Server), connection.Session, IsOnlyForTransfers: false);

    public Transfer Upload(IEnumerable<string> files, RemotePath folder, Connection connection) =>
        Begin(TransferDirection.Upload, connection, folder.DisplayName, transfer =>
        {
            foreach (var file in files) transfer.Upload(file, folder);
        });

    /// <summary>Into a folder, under the names they have on the server as far as that is possible here.</summary>
    public Transfer Download(
        IEnumerable<(RemotePath Path, FileItem Item)> files, Connection connection, string folder,
        Existing existing, string? place = null)
    {
        var all = files.ToList();
        var names = Functions.LocalNames(folder, [.. all.Select(file => new RemoteName(file.Item.RawName, file.Item.IsFolder))]);
        return Download(
            all.Zip(names, (file, name) => (file.Path, file.Item, Path.Combine(folder, name))),
            connection, existing, place ?? Path.GetFileName(folder));
    }

    /// <summary>Each to its own path on this PC. What another app waits for is of no use to it later.</summary>
    internal Transfer Download(
        IEnumerable<(RemotePath Path, FileItem Item, string Local)> files, Connection connection,
        Existing existing, string place, bool isForOtherApp = false) =>
        Begin(TransferDirection.Download, connection, place, transfer =>
        {
            foreach (var (path, item, local) in files) transfer.Download(path, item, local, existing);
        }, isForOtherApp: isForOtherApp);

    /// <summary>
    /// From <paramref name="source"/> into a folder on another server. To move things, the originals are
    /// deleted once everything has arrived.
    /// </summary>
    public Transfer Copy(
        IEnumerable<(RemotePath Path, FileItem Item)> files, Connection source, RemotePath folder,
        Connection connection, bool isMove = false) =>
        Begin(isMove ? TransferDirection.Move : TransferDirection.Copy, connection, folder.DisplayName, transfer =>
        {
            foreach (var (path, item) in files) transfer.Copy(path, item, folder, source);
        }, source);

    public Transfer Delete(IEnumerable<(RemotePath Path, FileItem Item)> files, Connection connection) =>
        Begin(TransferDirection.Delete, connection, connection.Server.Title, transfer =>
        {
            foreach (var (path, item) in files) transfer.Delete(path, item);
        });

    /// <summary>
    /// Asks to enter sudo mode for what the server did not permit, and then goes on with only that. This takes
    /// the place of the first attempt, unless there is more to say about that.
    /// </summary>
    private Task OfferSudo(Transfer transfer, Connection connection) =>
        app.Interface.Try(Say("Couldn't enter sudo mode"), connection, async () =>
        {
            var elevated = await app.Interface.EnterSudo(connection, transfer.DeniedTask);
            // It may have been taken care of while the user was being asked.
            if (elevated is null || transfer.Denied.Count == 0 || !transfers.Contains(transfer)) return;
            Begin(transfer.Direction, elevated, transfer.Place, retry => retry.TakeOverDenied(transfer));
            if (transfer.WasOnlyDenied) Remove(transfer);
        });

    /// <summary>Something of a transfer has ended. If <paramref name="isOver"/>, that was all of it.</summary>
    internal void Ended(Transfer transfer, uint number, bool isOver)
    {
        transfer.Refresh();
        if (transfer.Items((int)number, 1) is [var item])
        {
            // Nobody looks at servers that are not open.
            if (item.Changes is { } folder && transfer.Connection is { } target) changed.Add((target, folder));
            if (transfer.Direction == TransferDirection.Move && item.Removes is { } moved && transfer.Source is { } source)
                changed.Add((source, moved.Parent()));
        }
        if (isOver)
        {
            ReportChanges();
            if (transfer.Problems.Count > 0)
            {
                Failed?.Invoke(transfer);
                if (transfer.Denied.Count > 0 && transfer.Connection is { CanElevate: true } connection)
                    OfferSudo(transfer, connection).Forget();
            }
            else if (transfer.IsSettled && !transfer.WasCancelled) Finished?.Invoke(transfer);
        }
        Update();
        Tidy();
    }

    /// <summary>Lets go of what is done, if the user wants that to happen by itself.</summary>
    private void Tidy()
    {
        var old = sweeper.Sweep(transfers.Where(transfer => transfer.IsSettled), transfer => transfer.EndTime);
        foreach (var transfer in old) Forget(transfer);
        if (old.Count > 0) Update();
    }

    /// <summary>So that windows showing these folders are up to date.</summary>
    private void ReportChanges()
    {
        lastReport = Environment.TickCount64;
        var report = changed.ToList();
        changed.Clear();
        foreach (var (connection, folder) in report) connection.Changed(folder);
    }

    /// <summary>The queue says so on any thread, and rather often.</summary>
    private void QueueChanged()
    {
        if (Interlocked.Exchange(ref isTold, 1) == 1) return;
        context.Post(async _ =>
        {
            await Task.Delay(30);
            Volatile.Write(ref isTold, 0);
            Update();
        }, null);
    }

    private void Update()
    {
        if (stopping is not null) return;
        List<Transfer> all = [.. direct];
        HashSet<ulong> known = [];
        foreach (var group in queue.Transfers())
        {
            var id = group.Id();
            known.Add(id);
            if (!queued.TryGetValue(id, out var transfer)) queued[id] = transfer = new(group, app);
            all.Add(transfer);
        }
        foreach (var gone in queued.Keys.Where(id => !known.Contains(id)).ToList()) queued.Remove(gone);
        foreach (var transfer in all) transfer.Refresh();
        // Leaves those in order that this says nothing about.
        transfers = [.. all.OrderBy(t => t.IsOver).ThenBy(t => !t.IsOver && !t.IsActive)
            .ThenByDescending(t => t.IsOver ? t.EndTime?.ToUnixTimeSeconds() : null)];
        heartbeat.IsRunning = Active.Any();
        Changed?.Invoke();
    }

    private void Tick()
    {
        foreach (var transfer in Active) transfer.Measure();
        // Not after each of a thousand files.
        if (changed.Count > 0 && Environment.TickCount64 - lastReport > 2000) ReportChanges();
        Progressed?.Invoke();
    }

    /// <summary>Goes on with what is paused, waiting, or did not work out.</summary>
    public void Resume(Transfer transfer)
    {
        transfer.Resume();
        Update();
    }

    public void PauseAll() => queue.PauseAll();
    public void ResumeAll() => queue.ResumeAll();
    public bool CanPauseAny => transfers.Any(transfer => transfer.CanPause);
    public bool CanResumeAny => transfers.Any(transfer => transfer.CanResume);

    /// <summary>Goes before everything else that has not begun yet.</summary>
    public void Prioritize(Transfer transfer, bool isPrioritized) => queue.Prioritize(transfer.Id, isPrioritized);

    /// <summary>Whether there is one to change places with.</summary>
    public bool CanShift(Transfer transfer, bool isUp)
    {
        var waiting = Waiting;
        return waiting.IndexOf(transfer) is >= 0 and var index && (isUp ? index > 0 : index + 1 < waiting.Count);
    }

    /// <summary>Changes places with the one that is next to it.</summary>
    public void Shift(Transfer transfer, bool isUp)
    {
        if (!CanShift(transfer, isUp)) return;
        var waiting = Waiting;
        var before = waiting.ElementAtOrDefault(waiting.IndexOf(transfer) + (isUp ? -1 : 2));
        queue.MoveBefore(transfer.Id, before?.Id);
    }

    private List<Transfer> Waiting => [.. transfers.Where(transfer => transfer.CanBeMoved)];

    /// <summary>Takes a transfer off the list. If it is not over, this also stops it.</summary>
    public void Remove(Transfer transfer)
    {
        transfer.Cancel();
        Forget(transfer);
        Update();
    }

    private void Forget(Transfer transfer)
    {
        if (transfer.IsQueued) queue.Remove(transfer.Id);
        else direct.Remove(transfer);
    }

    /// <summary>What is paused, or could still be finished, stays.</summary>
    public void ClearFinished()
    {
        direct.RemoveAll(transfer => transfer.IsClearable);
        queue.ClearFinished();
        Update();
    }

    /// <summary>The server let us in, so what was waiting for that goes on.</summary>
    internal void Connected(Connection connection) => queue.Connected(EndOf(connection));

    /// <summary>What was going on waits until the user connects again, or until the app is started the next time.</summary>
    internal void Disconnected(Connection connection)
    {
        CancelDirect(connection);
        queue.Disconnected(app.Servers.ForTransfers(connection.Server));
    }

    /// <summary>The computer woke up or changed networks.</summary>
    internal void NetworkChanged() => queue.NetworkChanged();

    /// <summary>Whether something is going on that closing the app would not only interrupt.</summary>
    public int WouldBeLost => direct.Count(transfer => transfer.IsActive);

    /// <summary>Ends those that do not go on later.</summary>
    internal void CancelDirect(Connection? connection = null)
    {
        var affected = direct.Where(t => connection is null || t.Connection == connection || t.Source == connection);
        foreach (var transfer in affected.ToList()) transfer.Cancel();
    }

    /// <summary>
    /// Stops everything because the app is about to end. What is in the queue goes on the next time. Not for use
    /// afterwards.
    /// </summary>
    public Task Stop()
    {
        return stopping ??= End();

        async Task End()
        {
            var wasDeleting = WouldBeLost > 0;
            CancelDirect();
            heartbeat.IsRunning = false;
            // Gives uploads as root a moment to remove their temporary files from the server.
            await Task.WhenAll(queue.Close(3000), Task.Delay(wasDeleting ? 1000 : 0)).ConfigureAwait(false);
        }
    }
}
