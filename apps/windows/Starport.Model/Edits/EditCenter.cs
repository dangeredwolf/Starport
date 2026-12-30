using System.Diagnostics;
using StarportCore;

namespace Starport;

/// <summary>
/// The files from servers that are open in other apps, including those from before Starport was last
/// quit.
/// </summary>
public sealed class EditCenter
{
    /// <summary>
    /// Nothing tells when an app closes a file. So files stay for a while after they were last opened
    /// or saved. An app that still has one open after that can no longer save it, and says so.
    /// </summary>
    internal static readonly TimeSpan ShelfLife = TimeSpan.FromDays(3);

    private readonly SharedContext app;
    private readonly string folder;
    private readonly SynchronizationContext context = Threading.Context;
    private readonly Heartbeat heartbeat;
    private readonly List<Edit> edits = [];
    private readonly Sweeper sweeper;
    private FileSystemWatcher? watcher;
    private int isLooking;

    /// <summary>The one opened last comes first.</summary>
    public IReadOnlyList<Edit> Edits => edits;
    internal IUserInterface Interface => app.Interface;

    public event Action? Changed;
    public event Action? Progressed;
    /// <summary>
    /// A file that somebody saved is not on the server. The user is probably looking at another app,
    /// and believes that it is.
    /// </summary>
    public event Action<Edit>? Complained;
    /// <summary>What was complained about is no longer true.</summary>
    public event Action<Edit>? Resolved;

    // Tests do these their own way.
    internal Func<string, Opener?, Task> Launch { get; set; }
    internal Action<string> Trash { get; set; } = RecycleBin.Add;

    internal EditCenter(SharedContext app, string folder)
    {
        this.app = app;
        this.folder = folder;
        heartbeat = new(() => Progressed?.Invoke());
        sweeper = new(app.Preferences, Tidy);
        Launch = (file, opener) => Editors.Open(file, opener, app.Preferences);
        app.Connections.Moved += (connection, from, to, isFolder) =>
        {
            foreach (var edit in On(connection)) edit.Moved(from, to, isFolder);
        };
        app.Connections.StateChanged += connection =>
        {
            foreach (var edit in On(connection)) edit.TryAgainIfWaiting();
        };
        app.Connections.Closed += connection =>
        {
            foreach (var edit in edits.ToList()) edit.Disconnected(connection);
        };
        app.NetworkChanged += () =>
        {
            foreach (var edit in edits.ToList()) edit.TryAgainIfWaiting();
        };
    }

    private List<Edit> On(Connection connection) =>
        [.. edits.Where(edit => edit.Copy.Server.IsSameConnection(connection.Server))];

    /// <summary>Opens a file from a server in another app. Without one, in what suits it best.</summary>
    public async Task Open(
        RemotePath path, FileItem item, Connection connection, Opener? opener, CancellationToken cancellation) =>
        await Launch(await Prepare(path, item, connection, cancellation), opener);

    /// <summary>Has the file here, ready to be opened. Whoever saves it changes the one on the server.</summary>
    public async Task<string> Prepare(
        RemotePath path, FileItem item, Connection connection, CancellationToken cancellation)
    {
        var sudo = connection.Ordinary is null ? null : connection;
        if (On(connection).Find(edit => edit.RemotePath == path && edit.SudoConnection == sudo) is { } edit)
        {
            await edit.Prepare(cancellation);
            return edit.File;
        }
        await ClearShelf();
        edit = Add(WorkingCopy.Of(path, item, connection.Server));
        edit.SudoConnection = sudo;
        try
        {
            await edit.Prepare(cancellation);
        }
        catch
        {
            // Unless someone else opened it, too, and is luckier.
            if (edit.Copy.Digest is null) await Remove(edit);
            throw;
        }
        return edit.File;
    }

    private Edit Add(WorkingCopy copy)
    {
        var own = Path.Combine(folder, copy.Id.ToString());
        Directory.CreateDirectory(own);
        var edit = new Edit(copy, own, this);
        edits.Insert(0, edit);
        Watch();
        return edit;
    }

    private void Watch()
    {
        if (watcher is not null) return;
        watcher = new(folder)
        {
            IncludeSubdirectories = true,
            NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size,
        };
        // Not what changed: apps save files in so many ways that it is safer to look for oneself.
        void Look() => LookSoon();
        watcher.Changed += (_, _) => Look();
        watcher.Created += (_, _) => Look();
        watcher.Renamed += (_, _) => Look();
        // Too much happened at once to be told about.
        watcher.Error += (_, _) => Look();
        watcher.EnableRaisingEvents = true;
    }

    /// <summary>Called from other threads, and many times for each file.</summary>
    private void LookSoon()
    {
        if (Interlocked.Exchange(ref isLooking, 1) == 1) return;
        context.Post(_ =>
        {
            isLooking = 0;
            Look();
        }, null);
    }

    private void Look()
    {
        foreach (var edit in edits.ToList()) edit.Look();
    }

    internal Connection? ConnectionFor(Edit edit) =>
        app.Connections.All.FirstOrDefault(c => c.Server.IsSameConnection(edit.Copy.Server));

    /// <summary>
    /// The connection to use for a server. Makes one if the user has disconnected, as saving a file is
    /// asking for it to be on the server.
    /// </summary>
    internal Connection ConnectionTo(SavedServer server)
    {
        if (app.Connections.All.FirstOrDefault(c => app.Connections.LeadsTo(c, server)) is { } open) return open;
        if (app.Servers.Servers.FirstOrDefault(s => s.IsSameConnection(server)) is { } listed)
            return app.Connections.Open(listed);
        // The address in the sidebar was changed. This is still for the old one.
        if (app.Servers.Find(server.Id) is not null || app.Connections.Find(server.Id) is not null)
            server = server with { Id = Guid.NewGuid() };
        return app.Connections.Open(server);
    }

    /// <summary>Picks up what was left when Starport was last quit.</summary>
    public void Restore()
    {
        if (!Directory.Exists(folder)) return;
        foreach (var own in Directory.GetDirectories(folder))
        {
            if (edits.Exists(edit => edit.Folder == own)) continue;
            try
            {
                edits.Add(new(WorkingCopy.Load(own), own, this));
            }
            catch (FileNotFoundException)
            {
                // A failed cleanup may have removed the record before the user's file.
                try { Directory.Delete(own); } // Only succeeds for an empty directory.
                catch (IOException) { Trace.TraceWarning($"Keeping files without an edit record in {own}"); }
                catch (UnauthorizedAccessException error) { Trace.TraceError($"Cannot clean up {own}: {error}"); }
            }
            catch (Exception error)
            {
                // It may still contain somebody's work.
                Trace.TraceError($"Cannot read the record in {own}: {error}");
            }
        }
        if (edits.Count == 0) return;
        edits.Sort((a, b) => b.Copy.Used.CompareTo(a.Copy.Used));
        Watch();
        Look();
        Tidy().Forget();

        async Task Tidy()
        {
            // Only once it is clear which of them were changed.
            await Task.Delay(Edit.Quiet * 5);
            await ClearShelf();
        }
    }

    private async Task ClearShelf()
    {
        var old = edits.Where(edit => !edit.IsUnsent && edit.State is EditState.Settled
            && DateTimeOffset.Now - edit.Copy.Used > ShelfLife).ToList();
        foreach (var edit in old) await Remove(edit);
    }

    /// <summary>Lets go of a file. What is in it goes to the Recycle Bin if it is not on the server.</summary>
    internal async Task Remove(Edit edit, bool discardingChanges = false)
    {
        var discarded = edit.Folder;
        try
        {
            if (edit.Copy.HasCompany(edit.Folder))
                Trash(Path.GetDirectoryName(edit.File)!);
            else if (discardingChanges)
                await edit.TrashChanges();
            else if (Directory.Exists(edit.Folder))
            {
                // Recursive deletion can remove edit.json before encountering a locked file.
                // Keep watching the original directory if it cannot be moved as a unit.
                if (File.Exists(edit.File))
                {
                    using var check = File.Open(edit.File, FileMode.Open, FileAccess.Read, FileShare.None);
                }
                discarded = Path.Combine(folder, Guid.NewGuid().ToString());
                Directory.Move(edit.Folder, discarded);
            }
        }
        catch (Exception error) when (!discardingChanges)
        {
            // Better to keep it all than to lose something.
            Trace.TraceError($"Cannot remove {edit.Folder}: {error}");
            return;
        }
        edit.Stop();
        edits.Remove(edit);
        Storage.Discard(discarded);
        OnChanged(edit);
    }

    /// <summary>Before quitting. Nothing is lost by it.</summary>
    public void Stop()
    {
        edits.ForEach(edit => edit.Stop());
        watcher?.Dispose();
        watcher = null;
        heartbeat.IsRunning = false;
    }

    public IReadOnlyList<Edit> Unsent => [.. edits.Where(edit => edit.IsUnsent)];

    /// <summary>Those that there is something to say about.</summary>
    public IReadOnlyList<Edit> Noteworthy => [.. edits.Where(edit => edit.IsNoteworthy)];

    public void ClearFinished()
    {
        edits.ForEach(edit => edit.ForgetUpload());
        Changed?.Invoke();
    }

    internal void OnChanged(Edit edit)
    {
        heartbeat.IsRunning = edits.Exists(edit => edit.Job is not null);
        if (!edit.NeedsAttention || !edits.Contains(edit)) Resolved?.Invoke(edit);
        Changed?.Invoke();
        Tidy();
    }

    /// <summary>What has arrived leaves the list like any other transfer. The file itself stays.</summary>
    private void Tidy()
    {
        var old = sweeper.Sweep(
            edits.Where(edit => edit.Uploaded is not null && edit.Job is null && !edit.NeedsAttention),
            edit => edit.Uploaded);
        if (old.Count == 0) return;
        old.ForEach(edit => edit.ForgetUpload());
        Changed?.Invoke();
    }

    internal void Complain(Edit edit)
    {
        Complained?.Invoke(edit);
        if (edit.NeedsDecision) edit.Ask().Forget();
    }
}
