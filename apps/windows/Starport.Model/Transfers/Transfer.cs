using StarportCore;

namespace Starport;

/// <summary>
/// Things copied or deleted by one action of the user, such as dropping five files. The core does it, and
/// this is what is known about it on the main thread.
/// </summary>
public sealed class Transfer
{
    private readonly SharedContext app;
    private readonly TransferGroup group;
    /// <summary>Both ends, for what is not in the queue.</summary>
    private readonly (Connection Connection, Connection? Source)? direct;
    private readonly TransferServer? server;
    private readonly TransferServer? source;
    private TransferDetails details;
    private TransferSummary summary;
    private DateTimeOffset began = DateTimeOffset.Now;
    private DateTimeOffset? ended;

    /// <summary>Stays the same after starting the app again, if it is in the queue.</summary>
    public ulong Id { get; }
    public TransferDirection Direction { get; }
    /// <summary>Where things are going to, or being deleted from, for display.</summary>
    public string Place { get; }
    public int Count { get; private set; }
    /// <summary>How far along this was when it was last measured.</summary>
    public TransferProgress Progress { get; private set; }

    /// <summary>One of those in the queue.</summary>
    internal Transfer(TransferGroup group, SharedContext app)
    {
        (this.group, this.app) = (group, app);
        (Id, Direction, Place) = (group.Id(), group.Direction() ?? TransferDirection.Copy, group.Place());
        (server, source) = (group.Server(), group.Source());
        (details, summary, Progress, Count) = (group.Details(), group.Summary(), group.Progress(), (int)group.Count());
    }

    /// <summary>One that ends with the app, see <see cref="TransferCenter"/>.</summary>
    internal Transfer(
        ulong id, TransferDirection direction, Connection connection, string place, SharedContext app, Connection? source)
    {
        (Id, Direction, Place, this.app, direct) = (id, direction, place, app, (connection, source));
        group = new(connection.Session, new Conflicts(this));
        (details, summary, Progress) = (group.Details(), group.Summary(), group.Progress());
    }

    /// <summary>Whether it goes on after the app was closed.</summary>
    public bool IsQueued => direct is null;

    /// <summary>Where things are going to, or else where they come from. Nothing if that is not open.</summary>
    public Connection? Connection => direct is { } ends ? ends.Connection : app.Connections.To(server);

    /// <summary>The other server, if things come from one, and if that is open.</summary>
    public Connection? Source => direct is { } ends ? ends.Source : app.Connections.To(source);

    /// <summary>Whether the server is still saved, whatever its address is.</summary>
    internal bool IsServerKnown => server is null || app.Servers.Find(server) is not null;

    public string ServerTitle => direct is { } ends ? ends.Connection.Server.Title : TitleOf(server);

    /// <summary>What the other server is called, if things come from one.</summary>
    public string? SourceTitle =>
        direct is { } ends ? ends.Source?.Server.Title : source is null ? null : TitleOf(source);

    private string TitleOf(TransferServer? server) =>
        server is null ? "" : app.Servers.Find(server)?.Title ?? server.Name;

    // What is in it

    /// <summary>There can be thousands, so only ask for what is of interest.</summary>
    public IReadOnlyList<TransferItem> Items(int skip = 0, int most = int.MaxValue) => group.Items((uint)skip, (uint)most);

    /// <summary>What is going on in a folder. Of the files that are done, only some.</summary>
    internal Task<TransferFiles?> Files(int item, int most) => group.Files((uint)item, 0, (uint)most);

    /// <summary>Waits for all of it to be over, one way or another.</summary>
    public async Task End()
    {
        for (uint item = 0; item < group.Count(); item++) await group.End(item);
        // The last Follow callback may still be queued when a drop asks for SavedFiles.
        Refresh();
    }

    internal void Upload(string file, RemotePath folder)
    {
        // Whole drives have no name.
        var name = Path.GetFileName(Path.TrimEndingDirectorySeparator(file)) is { Length: > 0 } known ? known : file;
        Added(group.AddUpload(name, Directory.Exists(file), file, folder, Existing.Fail));
    }

    internal void Download(RemotePath path, FileItem item, string local, Existing existing) =>
        Added(group.AddDownload(item.Name, path, item.Kind, local, existing));

    /// <summary>From the other server. To move something, the original is deleted once everything has arrived.</summary>
    internal void Copy(RemotePath path, FileItem item, RemotePath folder, Connection source) => Added(group.AddCopy(
        item.Name, source.Session, path, item.Kind, folder, Existing.Fail, Direction == TransferDirection.Move));

    internal void Delete(RemotePath path, FileItem item) => Added(group.AddDelete(item.Name, path, item.Kind));

    /// <summary>Goes on with what the server did not permit another transfer, over the connection of this one.</summary>
    internal void TakeOverDenied(Transfer other)
    {
        foreach (var number in other.summary.Denied)
            if (group.TakeOver(other.group, number) is { } added) Added(added);
    }

    private void Added(uint number)
    {
        if (!IsQueued) Follow(number).Forget();
    }

    /// <summary>The queue says by itself when something has ended.</summary>
    private async Task Follow(uint number)
    {
        await group.End(number);
        Refresh();
        app.Transfers.Ended(this, number, !IsActive);
    }

    /// <summary>Nothing begins before this.</summary>
    internal void Ready()
    {
        group.Ready();
        Refresh();
    }

    // State

    /// <summary>Finds out what has changed.</summary>
    internal void Refresh()
    {
        (details, summary, Count) = (group.Details(), group.Summary(), (int)group.Count());
        Measure();
        if (IsActive || !details.IsOver) ended = null;
        else ended ??= details.Ended is { } time ? DateTimeOffset.FromUnixTimeSeconds(time) : DateTimeOffset.Now;
    }

    /// <summary>Call regularly while this is active.</summary>
    internal void Measure() => Progress = group.Progress();

    public TransferPhase Phase => details.Phase;

    /// <summary>What the user has to do, if it waits for them.</summary>
    public TransferNeed? Need => details.Need;

    /// <summary>Why it does not go on right now.</summary>
    internal string? Trouble => details.Trouble;

    internal bool TriesAgain => details.RetriesInSeconds is not null;

    /// <summary>Whether it goes on without the user, or is about to ask them something.</summary>
    public bool IsActive => details.IsActive;

    /// <summary>Whether nothing is going to happen any more, unless the user wants it to.</summary>
    public bool IsOver => details.IsOver;

    /// <summary>Whether it does not go on without the user, although it could.</summary>
    public bool NeedsUser => Phase == TransferPhase.WaitingForUser && Need != TransferNeed.Conflict;

    /// <summary>Whether it is over, with nothing left to say or do about it.</summary>
    public bool IsSettled => IsOver && summary.IsSettled;

    /// <summary>Whether clearing the list takes it off.</summary>
    internal bool IsClearable => IsQueued ? details.IsClearable : !IsActive;

    public TimeSpan Time => (ended ?? DateTimeOffset.Now) - began;

    /// <summary>When the last item ended. Nothing while there is more to do.</summary>
    internal DateTimeOffset? EndTime => ended;

    /// <summary>Everything that did not work out, in sentences.</summary>
    public IReadOnlyList<string> Problems => summary.Problems;

    /// <summary>Whether there is nothing to show for it at all.</summary>
    public bool HasFailed => summary.HasFailed;

    public bool WasCancelled => summary.WasCancelled;

    public int Skipped => (int)summary.Skipped;

    public bool CanRetry => IsOver && summary.CanRetry;

    public bool CanPause => IsQueued && details.CanPause;

    public bool CanResume => IsQueued && details.CanResume;

    /// <summary>Whether the user can change when it begins.</summary>
    public bool CanBeMoved => IsQueued && !IsOver && Phase is not (TransferPhase.Preparing or TransferPhase.Transferring);

    public bool IsPrioritized => details.IsPrioritized;

    /// <summary>What the server did not permit, once everything is over.</summary>
    public IReadOnlyList<TransferItem> Denied => IsActive ? [] : [.. summary.Denied.SelectMany(number => Items((int)number, 1))];

    /// <summary>Whether that is all that went wrong.</summary>
    internal bool WasOnlyDenied => summary.WasOnlyDenied;

    /// <summary>What sudo mode would be for.</summary>
    internal string DeniedTask => Activity.Doing(Direction, Format.NameOrCount(Denied, item => item.Name), Place);

    public IReadOnlyList<string> SavedFiles => summary.SavedFiles;

    // Control

    public void Cancel() => group.Cancel();

    /// <summary>Leaves out one of the things in it.</summary>
    public void Cancel(int item) => group.CancelItem((uint)item);

    /// <summary>Stays like this until the user wants it to go on, even if the app is started again.</summary>
    public void Pause() => group.Pause();

    /// <summary>Picks up where it ended, or goes on with what is paused or waiting.</summary>
    internal void Resume()
    {
        (began, ended) = (DateTimeOffset.Now, null);
        foreach (var number in group.Retry(false)) Added(number);
        Refresh();
    }

    /// <summary>
    /// Asks what to do with something whose name is taken. Weak because the core holds on to this for as
    /// long as there is the transfer.
    /// </summary>
    private sealed class Conflicts(Transfer transfer) : IConflictPrompter
    {
        private readonly SynchronizationContext context = Threading.Context;
        private readonly WeakReference<Transfer> transfer = new(transfer);

        public Task<ConflictAnswer> Resolve(uint item, CancellationToken cancellation) => context.Run(() =>
            transfer.TryGetTarget(out var target)
                ? target.Resolve(item, cancellation) : Task.FromResult(new ConflictAnswer(Resolution.Stop, false)));
    }

    internal async Task<ConflictAnswer> Resolve(uint item, CancellationToken cancellation)
    {
        if (cancellation.IsCancellationRequested) return new(Resolution.Stop, false);
        // The user may have settled that once and for all.
        if (app.Preferences.ConflictAnswer is { } settled) return settled;
        var answer = await app.Interface.Ask(QuestionAbout(Items((int)item, 1)[0]), Connection, cancellation);
        var resolution = answer.Choice switch
        {
            0 => Resolution.Replace,
            1 => Resolution.KeepBoth,
            2 => Resolution.Skip,
            _ => Resolution.Stop,
        };
        return new(resolution, answer.IsOptionOn);
    }

    private Question QuestionAbout(TransferItem item)
    {
        List<Choice> choices =
        [
            item.IsFolder
                ? new(Say("Merge"), Say("Replaces only files with matching names."))
                : new(Say("Replace")),
            new(Say("Keep both"), Say("Adds a number to the new name.")),
        ];
        if (Count > 1) choices.Add(new(Say("Skip")));
        return new(Say($"“{item.Name}” already exists in “{Place}”"))
        {
            Choices = choices,
            Option = Count > 1 ? Say("Apply to all conflicts") : null,
        };
    }
}

public static class TransferExtensions
{
    /// <summary>For something that goes on by itself.</summary>
    public static TransferProgress Progress(this Totals totals) => Functions.OverallProgress([totals], null);

    /// <summary>From 0 to 1, or nothing if there is no telling yet.</summary>
    public static double? Fraction(this TransferProgress progress) => progress.Permille / 1000.0;

    public static string Amount(this Totals totals)
    {
        // Empty folders.
        if (totals.FilesDone == 0) return "";
        var count = Format.Count(totals.FilesDone);
        var files = Say(totals.FilesDone, $"{count} file", $"{count} files");
        var size = Format.Size(totals.BytesDone);
        return totals.Bytes == 0 ? files : Say($"{files}, {size}");
    }

    public static string Text(this TransferProgress progress)
    {
        var totals = progress.Totals;
        if (totals.Files == 0) return Say("Preparing…");
        List<string> parts = [];
        var (done, all) = (Format.Count(totals.FilesDone), Format.Count(totals.Files));
        if (!totals.Counted)
        {
            if (totals.FilesDone == 0) return SoFar(all);
            parts.Add(Say(totals.Files, $"{done} of {all}+ file", $"{done} of {all}+ files"));
            if (totals.BytesDone > 0) parts.Add(Format.Size(totals.BytesDone));
        }
        else
        {
            if (totals.Files > 1)
                parts.Add(Say(totals.Files, $"{done} of {all} file", $"{done} of {all} files"));
            if (totals.Bytes > 0) parts.Add(Format.Part(totals.BytesDone, totals.Bytes));
        }
        if (progress.Speed is { } speed && (!totals.Counted || totals.Bytes > totals.BytesDone))
            parts.Add(PerSecond(Format.Size(speed)));
        if (progress.SecondsLeft is { } left) parts.Add(Format.TimeLeft(TimeSpan.FromSeconds(left)));
        return parts.Count == 0 ? Say("Waiting…") : string.Join(" – ", parts);

        string SoFar(string count) => Say(totals.Files, $"{count} file so far…", $"{count} files so far…");
        static string PerSecond(string size) => Say($"{size}/s");
    }
}
