using StarportCore;

namespace Starport;

/// <summary>A folder on a server that something can be synchronized with.</summary>
public sealed record SyncPlace(Connection Connection, RemotePath Folder)
{
    /// <summary>With the whole path, as others may go by the same name.</summary>
    public string Title
    {
        get
        {
            var server = Connection.Server.Title;
            return Say($"“{Folder}” on {server}");
        }
    }

    /// <summary>The folder that a tab shows. Not as root: files would then belong to somebody else.</summary>
    public static SyncPlace? Of(Browser browser) =>
        browser is { IsReady: true, Folder: { } folder, Connection: { Ordinary: null } connection } && !connection.IsTopList(folder)
            ? new(connection, folder) : null;
}

public enum SyncStage { Setup, Comparing, Review, Working, Done }

public enum SyncOutcome { Success, Incomplete, Stopped, Failure }

/// <summary>A step, or something that is left alone anyway.</summary>
/// <param name="IsOn">Nothing if there is nothing to say yes or no to.</param>
/// <param name="IsConflict">Whether to choose which file to keep.</param>
public sealed record SyncLine(
    string Name, string Detail, bool IsRemoval = false, bool? IsOn = null, bool IsConflict = false, SyncEnd? Kept = null);

/// <summary>Keeps two folders the same: what to do, what that comes down to, and how it went. The first one is on a server.</summary>
public sealed class FolderSync
{
    /// <summary>There is no use in reading more than that.</summary>
    private const int mostProblems = 100;

    /// <summary>What the user can choose between.</summary>
    public static readonly IReadOnlyList<SyncMode> Modes =
    [
        new SyncMode.Both(), new SyncMode.Update(SyncEnd.Second), new SyncMode.Update(SyncEnd.First),
        new SyncMode.Mirror(SyncEnd.Second), new SyncMode.Mirror(SyncEnd.First),
    ];

    private readonly SharedContext app;
    private readonly Heartbeat heartbeat;
    private SyncPlan? plan;
    private SyncStep[] steps = [];
    private SyncNote[] notes = [];
    /// <summary>The step for each line. What needs a decision comes first, and the notes come last.</summary>
    private int[] order = [];
    private SyncLine[] problems = [];
    /// <summary>What the plan is about, as the server may be called something else by now.</summary>
    private (string First, string Second) names;
    private CancellationTokenSource working = new();
    private Action progress = () => { };

    public SyncPlace Place { get; }
    public IReadOnlyList<SyncPlace> Others { get; }
    public SyncPlace? Other { get; private set; }
    public bool IsLocal { get; private set; } = true;

    public void UseLocal() => (IsLocal, Other) = (true, null);

    /// <summary>A server without a folder is still connecting. Never fall back to a remembered local folder.</summary>
    public void UseServer(SyncPlace? place) => (IsLocal, Other) = (false, place);

    public string? Folder { get; set; }
    public SyncMode Mode { get; set; } = Modes[0];
    public bool KeepsNewer { get; set; }
    /// <summary>Patterns with commas in between.</summary>
    public string Excludes { get; set; } = "";
    public bool TrustsSize { get; set; }

    public SyncStage Stage { get; private set; }
    public string Title { get; private set; } = "";
    public string Detail { get; private set; } = "";
    /// <summary>How much is done, if anybody can tell.</summary>
    public double? Fraction { get; private set; }
    public SyncOutcome Outcome { get; private set; }

    /// <summary>Another stage, or something else to review.</summary>
    public event Action? Changed;
    /// <summary>Only the detail and the fraction are different.</summary>
    public event Action? Progressed;

    public FolderSync(SyncPlace place, IReadOnlyList<SyncPlace> others, SharedContext app)
    {
        (Place, Others, this.app) = (place, others, app);
        heartbeat = new(() =>
        {
            progress();
            Progressed?.Invoke();
        });
    }

    private string Storage => Path.Combine(app.Folder, "Syncs.db");

    /// <summary>Suggests what the folder was synchronized with the last time.</summary>
    public async Task SuggestFolder()
    {
        string? last;
        try { last = await Functions.LastSyncedFolder(Storage, Place.Connection.Session, Place.Folder); }
        // Then the user has to know.
        catch (StarportException) { return; }
        if (last is null || Folder is not null || Stage != SyncStage.Setup) return;
        Folder = last;
        Changed?.Invoke();
    }

    public string? DestinationWarning
    {
        get
        {
            if (Other is not { } other) return null;
            if (other.Connection.IsTopList(other.Folder)) return Say("Open a share or bucket to sync.");
            if (Place.Connection.Server.IsSameConnection(other.Connection.Server)
                && (Place.Folder.IsInside(other.Folder) || other.Folder.IsInside(Place.Folder)))
                return Say("Choose separate folders. Neither can contain the other.");
            return null;
        }
    }

    public bool CanCompare => IsLocal ? Folder is not null : Other is not null && DestinationWarning is null;

    /// <summary>What the sides are called, which is as much as it takes to tell them apart.</summary>
    public (string First, string Second) Names
    {
        get
        {
            if (Other is not { } other)
            {
                var (server, here) = (Place.Connection.Server, Say("this computer"));
                // Somebody may have called it that.
                return (server.Title == here ? server.Address.TextFor(Place.Folder) : server.Title, here);
            }
            Func<SyncPlace, string>[] ways =
            [
                place => place.Connection.Server.Title, place => Format.Quoted(place.Folder.DisplayName),
                place => Format.Quoted(place.Folder.Text), place => place.Connection.Server.Address.TextFor(place.Folder),
                place => place.Title,
            ];
            return ways.Select(name => (First: name(Place), Second: name(other)))
                .FirstOrDefault(names => names.First != names.Second, (First: Place.Title, Second: other.Title));
        }
    }

    private static string NameOf(SyncEnd end, (string First, string Second) names) =>
        end == SyncEnd.First ? names.First : names.Second;

    public string TitleOf(SyncMode mode)
    {
        switch (mode)
        {
            case SyncMode.Update update:
                var updated = NameOf(update.To, Names);
                return Say($"Update {updated}");
            case SyncMode.Mirror mirror:
                var mirrored = NameOf(mirror.To, Names);
                return Say($"Mirror to {mirrored}");
            default: return Say("Keep both the same");
        }
    }

    /// <summary>What the mode means.</summary>
    public string Explanation
    {
        get
        {
            switch (Mode)
            {
                case SyncMode.Update update:
                {
                    var place = NameOf(update.To, Names);
                    return Say($"Sends new and newer files to {place}. Nothing is deleted.");
                }
                case SyncMode.Mirror mirror:
                {
                    var place = NameOf(mirror.To, Names);
                    return Say($"Makes {place} the same as the other side. Files that only exist there are deleted.");
                }
                default:
                    return Say("What you add, change, or delete on either side is done on the other as well. Nothing is " +
                        "deleted the first time.");
            }
        }
    }

    /// <summary>With a mirror, there is no question which one to keep.</summary>
    public bool CanConflict => Mode is not SyncMode.Mirror;

    /// <summary>Finds out what there is to do. Never fails, as that is a result as well.</summary>
    public async Task Compare()
    {
        if (Stage != SyncStage.Setup || !CanCompare) return;
        SyncSide second = Other is { } other
            ? new SyncSide.There(other.Connection.Session, other.Folder) : new SyncSide.Here(Folder!);
        var pair = new SyncPair(Storage, new SyncSide.There(Place.Connection.Session, Place.Folder), second);
        var options = new SyncOptions(
            Mode, KeepsNewer ? new SyncConflicts.KeepNewer() : new SyncConflicts.Leave(),
            Excludes.Split(',', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries), TrustsSize);
        names = Names;
        var token = Begin(SyncStage.Comparing, Say("Comparing"), () =>
        {
            var now = pair.Progress();
            if (!now.IsReading)
            {
                Tell(Format.Items((int)Math.Min(now.Found, int.MaxValue)));
                return;
            }
            var (done, all) = (Format.Count(now.FilesDone), Format.Count(now.Files));
            Tell(Say($"Reading files that look alike: {done} of {all}"), now.BytesDone, now.Bytes);
        });
        try
        {
            var found = await pair.Compare(options, token);
            // The user went back.
            if (token.IsCancellationRequested) return;
            // There may be a hundred thousand of them.
            var (allSteps, allNotes, summary) = await Task.Run(() => (found.Steps(), found.Notes(), found.Summary()));
            if (token.IsCancellationRequested) return;
            (plan, steps, notes) = (found, allSteps, allNotes);
            order = [.. Enumerable.Range(0, steps.Length).OrderBy(step => steps[step].Reason != SyncReason.ChangedOnBoth)];
            if (steps.Length == 0 && summary.IsEmpty)
            {
                // There may still be something to remember for the next time.
                await Synchronize();
                return;
            }
            heartbeat.IsRunning = false;
            (Stage, Title, Detail) = (SyncStage.Review, Say("Review changes"), Describe(summary));
            Changed?.Invoke();
        }
        catch (Exception error) when (error is StarportException or OperationCanceledException)
        {
            if (!token.IsCancellationRequested) Fail(error);
        }
    }

    /// <summary>What there is to review, or what went wrong.</summary>
    public int LineCount => Stage == SyncStage.Review ? order.Length + notes.Length : problems.Length;

    public SyncLine Line(int index)
    {
        if (Stage != SyncStage.Review) return problems[index];
        if (index >= order.Length) return Describe(notes[index - order.Length]);
        var step = steps[order[index]];
        var detail = Explain(step);
        if (step.Size > 0) detail += $" – {Format.Size(step.Size)}";
        var isConflict = step.Reason == SyncReason.ChangedOnBoth;
        // What is not replaced is kept.
        SyncEnd? kept = !isConflict || step.Action is not SyncAction.Copy copy ? null
            : (copy.To == SyncEnd.First) == step.IsOn ? SyncEnd.Second : SyncEnd.First;
        return new(
            step.IsFolder ? step.Name + "/" : step.Name, detail, step.Action is SyncAction.Remove,
            isConflict ? null : step.IsOn, isConflict, kept);
    }

    public void Set(int line, bool isOn)
    {
        if (Stage != SyncStage.Review || line < 0 || line >= order.Length) return;
        plan!.SetOn((uint)order[line], isOn);
        Reviewed();
    }

    /// <summary>Without an end, both files stay as they are.</summary>
    public void Keep(int line, SyncEnd? end)
    {
        if (Stage != SyncStage.Review || line < 0 || line >= order.Length) return;
        plan!.Resolve((uint)order[line], end);
        Reviewed();
    }

    private void Reviewed()
    {
        // Others may have followed.
        steps = plan!.Steps();
        Detail = Describe(plan.Summary());
        Changed?.Invoke();
    }

    /// <summary>The choices for a conflict, beginning with neither.</summary>
    public IReadOnlyList<string> KeepTitles
    {
        get
        {
            return [Say("Decide later"), Title(names.First), Title(names.Second)];
            static string Title(string place) => Say($"Keep the one on {place}");
        }
    }

    /// <summary>
    /// The side that is about to lose most of its files. To be asked about, as more often than not somebody has picked
    /// the wrong folder.
    /// </summary>
    public string? DrasticSide =>
        Stage == SyncStage.Review && plan!.Summary().Drastic is { } end ? NameOf(end, names) : null;

    private string Explain(SyncStep step)
    {
        if (step.Reason == SyncReason.ChangedOnBoth && !step.IsOn) return Say("Changed on both sides");
        string what, place;
        switch (step.Action)
        {
            case SyncAction.MakeFolder make:
                place = NameOf(make.On, names);
                what = Say($"New folder on {place}");
                break;
            case SyncAction.Copy copy:
                place = NameOf(copy.To, names);
                what = (copy.To == SyncEnd.First ? step.First : step.Second) is null
                    ? Say($"Copy to {place}") : Say($"Replace on {place}");
                break;
            case SyncAction.Remove remove:
                place = NameOf(remove.From, names);
                what = Say($"Delete from {place}");
                break;
            default: return Say("Changed on both sides");
        }
        return step.Reason switch
        {
            SyncReason.ReplacesNewer => $"{what} – {Say("the one there is newer or was changed")}",
            SyncReason.ChangedAndDeleted => $"{what} – {Say("was deleted there, but has changed since")}",
            _ => what,
        };
    }

    private static SyncLine Describe(SyncNote note)
    {
        var why = note.Obstacle switch
        {
            SyncObstacle.Unreadable unreadable => unreadable.Message,
            SyncObstacle.Link => Say("it is a link"),
            SyncObstacle.NotAFile => Say("it is neither a file nor a folder"),
            SyncObstacle.SameName => Say("there are several by that name"),
            SyncObstacle.Unseen => Say("it seems to lead back to a folder that it is in"),
            SyncObstacle.OtherKind => Say("it is a file on one side and a folder on the other"),
            SyncObstacle.ImpossibleName => Say("such a name is not possible on this computer"),
            _ => Say("Starport keeps track of both sides in it"),
        };
        return new(note.Name, Say($"Left alone: {why}"));
    }

    private string Describe(SyncSummary summary)
    {
        List<string> said = [];
        foreach (var (changes, place) in new[] { (summary.First, names.First), (summary.Second, names.Second) })
        {
            var count = Format.Count(changes.Files);
            var size = Format.Size(changes.Bytes);
            if (changes.Files > 0)
                said.Add(Say(changes.Files, $"{count} file to {place} ({size})", $"{count} files to {place} ({size})"));
            count = Format.Count(changes.Folders);
            if (changes.Folders > 0)
                said.Add(Say(changes.Folders, $"{count} new folder on {place}", $"{count} new folders on {place}"));
            count = Format.Count(changes.Removals);
            if (changes.Removals > 0)
                said.Add(Say(
                    changes.Removals, $"{count} item will be deleted from {place}", $"{count} items will be deleted from {place}"));
        }
        if (summary.Conflicts > 0)
        {
            var count = Format.Count(summary.Conflicts);
            said.Add(Say(
                summary.Conflicts, $"{count} file was changed on both sides and needs a decision",
                $"{count} files were changed on both sides and need a decision"));
        }
        return said.Count == 0 ? Say("There is nothing to do.") : string.Join("\n", said);
    }

    /// <summary>Carries out the plan. Never fails, as that is a result as well.</summary>
    public async Task Synchronize()
    {
        if (Stage is not (SyncStage.Review or SyncStage.Comparing) || plan is not { } current) return;
        List<(Connection Connection, RemotePath Folder)> touched =
            [.. current.Touched(SyncEnd.First).Select(folder => (Place.Connection, folder))];
        if (Other is { } other) touched.AddRange(current.Touched(SyncEnd.Second).Select(folder => (other.Connection, folder)));
        var token = Begin(SyncStage.Working, Say("Synchronizing"), () =>
        {
            var now = current.Progress();
            var (done, all) = (Format.Count(now.FilesDone), Format.Count(now.Files));
            var files = Say($"{done} of {all} files");
            if (now.Bytes > 0) Tell($"{files}\n{Format.Part(now.BytesDone, now.Bytes)}", now.BytesDone, now.Bytes);
            else Tell(files, now.FilesDone, now.Files);
        });
        var ended = app.Began(this);
        SyncReport? report = null;
        Exception? failure = null;
        try { report = await current.Apply(token); }
        catch (Exception error) when (error is StarportException or OperationCanceledException) { failure = error; }
        finally
        {
            ended();
            // Even if that was cut short.
            foreach (var (connection, folder) in touched) connection.Changed(folder);
        }
        if (report is null) Fail(failure!);
        else Finish(report, hasConflicts: current.Summary().Conflicts > 0);
    }

    private void Finish(SyncReport report, bool hasConflicts)
    {
        List<string> said = [];
        var count = Format.Count(report.Copied);
        if (report.Copied > 0) said.Add(Say(report.Copied, $"{count} file copied", $"{count} files copied"));
        count = Format.Count(report.Created);
        if (report.Created > 0) said.Add(Say(report.Created, $"{count} folder created", $"{count} folders created"));
        count = Format.Count(report.Removed);
        if (report.Removed > 0) said.Add(Say(report.Removed, $"{count} item deleted", $"{count} items deleted"));
        problems =
        [
            .. report.Problems.Take(mostProblems).Select(problem => new SyncLine(problem.Path, problem.Message)),
            .. notes.Take(mostProblems).Select(Describe),
        ];
        count = Format.Count((ulong)report.Problems.Length);
        End(
            report.Problems.Length > 0 ? SyncOutcome.Incomplete : SyncOutcome.Success,
            report.Problems.Length > 0
                ? Say(report.Problems.Length, $"{count} item was left out", $"{count} items were left out")
                : hasConflicts ? Say("Synchronized, except for conflicts")
                : said.Count > 0 ? Say("Synchronized") : Say("Nothing had to be done"),
            string.Join(" – ", said));
    }

    private void Fail(Exception error)
    {
        problems = [];
        if (error.IsCancellation())
            End(SyncOutcome.Stopped, Say("Stopped"), Say("What was done until now stays. Synchronize again to go on with the rest."));
        else End(SyncOutcome.Failure, Say("Couldn't synchronize"), Format.Capitalized(error.Message));
    }

    private void End(SyncOutcome outcome, string title, string detail)
    {
        heartbeat.IsRunning = false;
        (Stage, Outcome, Title, Detail) = (SyncStage.Done, outcome, title, detail);
        Changed?.Invoke();
    }

    private CancellationToken Begin(SyncStage stage, string title, Action progress)
    {
        working = new();
        (Stage, Title, this.progress) = (stage, title, progress);
        progress();
        heartbeat.IsRunning = true;
        Changed?.Invoke();
        return working.Token;
    }

    private void Tell(string text, ulong done = 0, ulong all = 0) =>
        (Detail, Fraction) = (text, all > 0 ? (double)done / all : null);

    /// <summary>To choose something else.</summary>
    public void GoBack()
    {
        if (Stage is not (SyncStage.Comparing or SyncStage.Review)) return;
        working.Cancel();
        heartbeat.IsRunning = false;
        plan = null;
        Stage = SyncStage.Setup;
        Changed?.Invoke();
    }

    /// <summary>Whatever was done until then is remembered, and comparing again finds the rest.</summary>
    public void Stop()
    {
        working.Cancel();
        // Nothing comes of a comparison then, while synchronizing still has a result.
        if (Stage == SyncStage.Comparing) heartbeat.IsRunning = false;
    }
}
