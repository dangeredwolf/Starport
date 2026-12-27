using System.Diagnostics;
using StarportCore;

namespace Starport;

public abstract record DriveState
{
    private DriveState() { }

    public sealed record Starting : DriveState;
    /// <param name="Place">Such as <c>Z:\</c>.</param>
    public sealed record Mounted(string Place) : DriveState;
    /// <summary>Not in File Explorer, because nobody wants that. Still uploads what is left.</summary>
    public sealed record Ejected : DriveState;
    public sealed record Failed(Exception Error) : DriveState;
    public sealed record Disconnected : DriveState;
}

/// <summary>One server in File Explorer. The core does the work, see <c>starport-drive</c>.</summary>
public sealed class ServerDrive
{
    private readonly DriveCenter center;
    private Drive? drive;
    /// <summary>The server as it was when <see cref="drive"/> was started, and when it was mounted.</summary>
    private SavedServer? started, mounted;
    /// <summary>Other slots with pending uploads from earlier instances, resumed without mounting.</summary>
    private readonly List<Drive> extras = [];
    /// <summary>Mounting and unmounting take a while, and only one of them can go on at a time.</summary>
    private Task work = Task.CompletedTask;
    private bool isUpdating;
    private readonly List<(RemotePath File, RemotePath Copy)> keptBoth = [];

    private IEnumerable<Drive> AllDrives => drive is null ? extras : [drive, .. extras];

    public Connection Connection { get; }
    public DriveState State { get; private set; } = new DriveState.Starting();
    /// <summary>What the server does not have yet.</summary>
    public DriveReport Report { get; private set; } = new([], 0, 0);
    /// <summary>Files that somebody else has changed as well, and what ours are called now.</summary>
    public IReadOnlyList<(RemotePath File, RemotePath Copy)> KeptBoth => keptBoth;

    /// <summary>Does nothing before <paramref name="endings"/> are over, however that turns out.</summary>
    internal ServerDrive(Connection connection, DriveCenter center, IReadOnlyCollection<Task> endings)
    {
        (Connection, this.center) = (connection, center);
        if (endings.Count > 0) work = Task.WhenAll(endings).ContinueWith(_ => { }, TaskScheduler.Default);
    }

    public string? Place => (State as DriveState.Mounted)?.Place;
    public bool IsDisconnected => State is DriveState.Disconnected;

    internal Task Mount() => InTurn(async () =>
    {
        if (IsDisconnected) return;
        await (Place is null ? MountInTurn() : RenewInTurn());
    });

    /// <summary>Mounts it again if the user calls the server something else by now, or starts in another folder.</summary>
    internal Task Renew() => InTurn(RenewInTurn);

    private async Task RenewInTurn()
    {
        var server = Connection.Server;
        if (drive is null || Place is not { } place
            || (mounted?.Title == server.Title && started?.Folder == server.Folder)) return;
        Show(new DriveState.Starting());
        try { await drive.Unmount(false); }
        catch (StarportException)
        {
            // Some app has a file open there, which matters more. There will be another time.
            Show(new DriveState.Mounted(place));
            return;
        }
        await MountInTurn();
    }

    private async Task MountInTurn()
    {
        Show(new DriveState.Starting());
        try
        {
            var drive = await Started();
            // What was started is put away by whoever has disconnected.
            if (IsDisconnected) return;
            var server = Connection.Server;
            var place = await drive.Mount(server.Title, center.LetterFor(server));
            mounted = server;
            center.Remember(place[..1], server);
            // Disconnecting in the meantime comes after this, and takes care of it.
            Show(new DriveState.Mounted(place));
        }
        catch (Exception error) { Show(new DriveState.Failed(error)); }
    }

    /// <summary>Goes on with what is left to upload, without showing the server in File Explorer.</summary>
    internal Task Resume() => InTurn(async () =>
    {
        if (drive is not null || IsDisconnected) return;
        Show(new DriveState.Starting());
        try
        {
            await Started();
            Show(new DriveState.Ejected());
        }
        catch (Exception error) { Show(new DriveState.Failed(error)); }
    });

    private async Task<Drive> Started()
    {
        var server = Connection.Server;
        if (drive is not null && started?.Folder == server.Folder) return drive;
        // One that starts elsewhere, if any. The new one goes on with what it has left.
        CloseAll();
        var listener = new Listener(this);
        var storages = center.StoragesToUse(server);
        var start = server.TidyFolder;
        var claimed = 0;
        for (var i = 0; ; i++)
        {
            try
            {
                drive = await Connection.Session.StartDrive(start, storages[i], listener, CancellationToken.None);
                started = server;
                claimed = i;
                break;
            }
            // Two servers in the list may lead to the same place, and another Starport may be running.
            catch (StarportException error) when (error.Kind is ErrorKind.AlreadyExists && i + 1 < storages.Count) { }
        }
        // Any other free slot with pending uploads must be recovered in the same session too.
        for (var i = claimed + 1; i < storages.Count && !IsDisconnected; i++)
        {
            if (!DriveCenter.HasLeftovers(storages[i])) continue;
            try
            {
                extras.Add(await Connection.Session.StartDrive(start, storages[i], listener, CancellationToken.None));
            }
            catch (StarportException error) when (error.Kind is ErrorKind.AlreadyExists) { }
        }
        Update();
        return drive;
    }

    /// <summary>Puts it away, but goes on with uploading.</summary>
    internal Task Unmount() => InTurn(async () =>
    {
        if (drive is null || Place is null || center.IsWanted) return;
        await Unmount(drive);
        Show(new DriveState.Ejected());
    });

    /// <summary>Before the connection goes away, or right after. What was not uploaded is kept for the next time.</summary>
    internal async Task Close()
    {
        if (IsDisconnected) return;
        Update();
        Show(new DriveState.Disconnected());
        await InTurn(async () =>
        {
            if (drive is null && extras.Count == 0) return;
            if (drive is { } ending) await Unmount(ending);
            Report = CombinedReport();
            CloseAll();
            center.OnChanged();
        });
    }

    private void CloseAll()
    {
        drive?.Close();
        drive = null;
        foreach (var extra in extras) extra.Close();
        extras.Clear();
    }

    private static async Task Unmount(Drive drive)
    {
        try
        {
            try { await drive.Unmount(false); }
            // Some app has a file open there. It would have to do without the server anyway.
            catch (StarportException) { await drive.Unmount(true); }
        }
        catch (StarportException error)
        {
            Trace.TraceError($"A drive stays: {error}");
        }
    }

    private Task InTurn(Func<Task> step)
    {
        return work = Next(work);

        async Task Next(Task previous)
        {
            await previous;
            await step();
        }
    }

    private void Show(DriveState state)
    {
        // There is no way back from that.
        if (IsDisconnected) return;
        State = state;
        center.OnChanged();
    }

    /// <summary>Where something on the server is in File Explorer, if it is on the drive.</summary>
    public string? PlaceOf(RemotePath path) => Place is null ? null : drive?.Place(path);

    /// <summary>Whoever is looking at the folder in File Explorer gets to see that it has changed.</summary>
    internal void LookAgain(RemotePath folder)
    {
        if (Place is not null) drive?.LookAgain(folder).Forget();
    }

    /// <summary>Passes on what the core says, which it does in its own threads.</summary>
    private sealed class Listener(ServerDrive owner) : IDriveObserver
    {
        private readonly SynchronizationContext context = Threading.Context;

        private void Tell(Action action) => context.Post(_ => action(), null);

        public void FolderChanged(RemotePath folder) => Tell(() => owner.Connection.ChangedByDrive(folder));
        public void Moved(RemotePath from, RemotePath to, bool isFolder) =>
            Tell(() => owner.Connection.MovedByDrive(from, to, isFolder));
        public void StatusChanged() => Tell(() => owner.UpdateSoon().Forget());
        public void KeptBoth(RemotePath file, RemotePath copy) => Tell(() => owner.HasKeptBoth(file, copy));
    }

    private async Task UpdateSoon()
    {
        // There may be thousands of these when copying a folder.
        if (isUpdating) return;
        isUpdating = true;
        await Task.Delay(200);
        isUpdating = false;
        Update();
    }

    private void HasKeptBoth(RemotePath file, RemotePath copy)
    {
        keptBoth.Add((file, copy));
        center.Complain(new DriveStatus.KeptBoth(this, file, copy));
        center.OnChanged();
    }

    internal void Update()
    {
        if (drive is null && extras.Count == 0) return;
        var before = Stuck;
        Report = CombinedReport();
        var now = Stuck;
        foreach (var file in now.Where(file => !before.Any(other => SameFile(other, file))))
            center.Complain(new DriveStatus.Stuck(this, file));
        foreach (var file in before.Where(file => !now.Any(other => SameFile(other, file))))
            center.Resolve(new DriveStatus.Stuck(this, file));
        // Windows, or the driver, has taken it away.
        if (Place is not null && drive?.Mounted() is null && !IsDisconnected)
        {
            Show(new DriveState.Ejected());
            InTurn(async () =>
            {
                if (drive is not null && Place is null) await Unmount(drive);
            }).Forget();
        }
        center.OnChanged();
    }

    private DriveReport CombinedReport()
    {
        if (extras.Count == 0) return drive?.Report() ?? new([], 0, 0);
        List<DriveFile> files = [];
        ulong bytes = 0, bytesDone = 0;
        foreach (var each in AllDrives)
        {
            var part = each.Report();
            files.AddRange(part.Files);
            bytes += part.Bytes;
            bytesDone += part.BytesDone;
        }
        files.Sort((a, b) => a.Path.Bytes.AsSpan().SequenceCompareTo(b.Path.Bytes));
        return new([.. files], bytes, bytesDone);
    }

    private static bool SameFile(DriveFile a, DriveFile b) => a.Id == b.Id && a.Path == b.Path;

    private Drive? OwnerOf(DriveFile file) =>
        AllDrives.FirstOrDefault(each => each.Report().Files.Any(other => SameFile(other, file)))
        ?? AllDrives.FirstOrDefault(each => each.Report().Files.Any(other => other.Id == file.Id))
        ?? drive;

    /// <summary>What the server does not have at this very moment. <see cref="Report"/> may be a little behind.</summary>
    public IReadOnlyList<DriveFile> Unsent => (drive is null && extras.Count == 0 ? Report : CombinedReport()).Files;

    public IReadOnlyList<DriveFile> Stuck => [.. Report.Files.Where(file => file.IsStuck)];

    public bool IsUploading => !IsDisconnected && Report.Files.Any(file => !file.IsStuck);

    internal void TryAgain(bool evenStuck)
    {
        if (State is DriveState.Failed && evenStuck) center.TryAgain(this);
        foreach (var each in AllDrives) each.Retry(evenStuck);
        // If it does not help, that is news.
        Update();
    }

    internal void ForgetKeptBoth() => keptBoth.Clear();

    internal async Task Save(DriveFile file, string target)
    {
        if (OwnerOf(file) is not { } owner) throw new OperationCanceledException();
        // Whoever wants it there has agreed to replace what is there. If this fails, that stays.
        var temporary = Path.Combine(Path.GetDirectoryName(target)!, $"{Guid.NewGuid()}.tmp");
        try
        {
            await owner.Export(file.Id, temporary);
            File.Move(temporary, target, overwrite: true);
        }
        finally { File.Delete(temporary); }
    }

    /// <summary>Goes back to what the server has. Ours goes to the Recycle Bin.</summary>
    internal async Task Discard(DriveFile file)
    {
        if (OwnerOf(file) is not { } owner) throw new OperationCanceledException();
        var folder = Directory.CreateTempSubdirectory("starport-").FullName;
        try
        {
            var copy = Path.Combine(folder, Functions.LocalName(file.Path.Name() ?? []));
            await owner.Export(file.Id, copy);
            center.Trash(copy);
            await owner.Discard(file.Id);
        }
        finally { Directory.Delete(folder, recursive: true); }
        Update();
    }
}
