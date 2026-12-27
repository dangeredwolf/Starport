using StarportCore;

namespace Starport;

public enum ActivityKind { Download, Upload, Copy, Delete, Edit, Drive, Attention }

public enum ActivityVerb
{
    Stop, TryAgain, ShowProblems, ShowInFolder, Resolve, Pause, Resume, TransferFirst, TransferInTurn, MoveUp, MoveDown,
    Remove,
}

public sealed record ActivityAction(ActivityVerb Verb, string Label, Action Run);

/// <summary>What one row of the list says and offers.</summary>
/// <param name="Progress">From 0 to 1, or nothing when nothing is going on.</param>
public sealed record Activity(
    ActivityKind Kind, string Title, string Detail, bool IsProblem, double? Progress,
    IReadOnlyList<ActivityAction> Actions)
{
    /// <summary>What it is about, if that is a transfer.</summary>
    public Transfer? Transfer { get; private init; }

    /// <summary>What there is in the menu, in groups.</summary>
    public IReadOnlyList<IReadOnlyList<ActivityAction>> Menu { get; private init; } = [];

    public static Activity Of(Transfer transfer, SharedContext app)
    {
        var kind = transfer.Direction switch
        {
            TransferDirection.Download => ActivityKind.Download,
            TransferDirection.Upload => ActivityKind.Upload,
            TransferDirection.Copy or TransferDirection.Move => ActivityKind.Copy,
            _ => ActivityKind.Delete,
        };
        var (title, detail) = Describe(transfer);
        var center = app.Transfers;
        ActivityAction stop = new(ActivityVerb.Stop, Say("Stop"), transfer.Cancel);
        ActivityAction resume = new(ActivityVerb.Resume, Say("Resume"), () => center.Resume(transfer));
        ActivityAction pause = new(ActivityVerb.Pause, Say("Pause"), transfer.Pause);
        ActivityAction tryAgain = new(ActivityVerb.TryAgain, Say("Try again"), () => center.Resume(transfer));
        ActivityAction remove = new(ActivityVerb.Remove, Say("Remove from list"), () => center.Remove(transfer));
        if (!transfer.IsOver)
        {
            List<ActivityAction> control = [];
            if (transfer.CanPause) control.Add(pause);
            if (transfer.CanResume) control.Add(resume);
            control.Add(stop);
            List<ActivityAction> order = [];
            if (transfer.CanBeMoved)
                order.Add(transfer.IsPrioritized
                    ? new(ActivityVerb.TransferInTurn, Say("Don't transfer first"), () => center.Prioritize(transfer, false))
                    : new(ActivityVerb.TransferFirst, Say("Transfer first"), () => center.Prioritize(transfer, true)));
            if (center.CanShift(transfer, isUp: true))
                order.Add(new(ActivityVerb.MoveUp, Say("Move up"), () => center.Shift(transfer, isUp: true)));
            if (center.CanShift(transfer, isUp: false))
                order.Add(new(ActivityVerb.MoveDown, Say("Move down"), () => center.Shift(transfer, isUp: false)));
            return new(kind, title, detail, false, transfer.Progress.Fraction() ?? 0, control)
            {
                Transfer = transfer, Menu = [control, order],
            };
        }

        var problems = transfer.Problems;
        List<ActivityAction> actions = [];
        if (problems.Count > 0)
            actions.Add(new(ActivityVerb.ShowProblems, Say("Show problems"), () => app.Interface.Ask(
                new(title) { Cancel = Say("Close"), Evidence = ("", string.Join("\n", problems)) },
                transfer.Connection).Forget()));
        if (transfer.CanRetry) actions.Add(tryAgain);
        if (transfer.SavedFiles is { Count: > 0 } files)
            actions.Add(new(ActivityVerb.ShowInFolder, Say("Show in folder"), () => Explorer.Reveal(files)));
        return new(kind, title, detail, problems.Count > 0, null, actions)
        {
            Transfer = transfer, Menu = [actions, [remove]],
        };
    }

    public static Activity Of(Edit edit)
    {
        var (title, detail) = edit.Describe();
        IReadOnlyList<ActivityAction> actions =
            edit.Job is not null ? [new(ActivityVerb.Stop, Say("Stop"), edit.Stop)]
            : edit.NeedsDecision ? [new(ActivityVerb.Resolve, Say("Resolve…"), () => edit.Ask().Forget())]
            : edit.NeedsAttention ? [new(ActivityVerb.TryAgain, Say("Try again"), edit.TryAgain)]
            : [];
        return new(
            edit.NeedsAttention ? ActivityKind.Attention : ActivityKind.Edit, title, detail,
            edit.NeedsAttention && edit.Job is null, edit.Job is { } job ? job.Totals().Progress().Fraction() ?? 0 : null,
            actions);
    }

    public static Activity Of(DriveStatus status, SharedContext app)
    {
        var (title, detail) = status.Describe();
        IReadOnlyList<ActivityAction> actions = status switch
        {
            DriveStatus.Stuck => [new(ActivityVerb.Resolve, Say("Resolve…"), () => app.Drives.Ask(status).Forget())],
            DriveStatus.Failure => [new(ActivityVerb.TryAgain, Say("Try again"), () => status.Drive.TryAgain(evenStuck: true))],
            DriveStatus.KeptBoth it => [new(ActivityVerb.ShowInFolder, Say("Show in File Explorer"), () => app.Drives.ShowCopy(it))],
            _ => [],
        };
        return new(
            status.IsProblem ? ActivityKind.Attention : status is DriveStatus.Uploads ? ActivityKind.Upload : ActivityKind.Drive,
            title, detail, status.IsProblem, status.Totals is { } totals ? totals.Progress().Fraction() ?? 0 : null, actions);
    }

    /// <summary>Everything there is something to say about.</summary>
    public static IReadOnlyList<Activity> All(SharedContext app, int finishedLimit)
    {
        List<Activity> all = [];
        if (app.Drives.IsInstalling) all.Add(new(ActivityKind.Drive, Say("Installing WinFsp"), Say("Windows asks you to allow it."), false, 0, []));
        all.AddRange(app.Drives.Statuses.Select(status => Of(status, app)));
        all.AddRange(app.Edits.Noteworthy.Select(Of));
        all.AddRange(Visible(app.Transfers.Transfers, finishedLimit).Select(transfer => Of(transfer, app)));
        return all;
    }

    /// <summary>Keeps everything that is not over, and limits only the completed history.</summary>
    public static IReadOnlyList<Transfer> Visible(IEnumerable<Transfer> transfers, int finishedLimit)
    {
        List<Transfer> visible = [];
        var finished = 0;
        foreach (var transfer in transfers)
        {
            if (!transfer.IsOver) visible.Add(transfer);
            else if (finished < finishedLimit)
            {
                finished++;
                visible.Add(transfer);
            }
        }
        return visible;
    }

    public static (string Title, string Detail) Describe(Transfer transfer)
    {
        var place = transfer.Place;
        var skipped = transfer.IsOver ? transfer.Skipped : 0;
        var isPartial = skipped > 0 && skipped < transfer.Count;
        // There can be thousands, and mostly it is enough to know how many.
        var count = isPartial ? transfer.Count - skipped : transfer.Count;
        var what = count != 1 ? Format.Items(count) : Format.NameOrCount(
            [.. transfer.Items().Where(item => !isPartial || item.State is not TransferState.Skipped)], item => item.Name);
        if (!transfer.IsOver) return (Doing(transfer.Direction, what, place), Waiting(transfer) ?? transfer.Progress.Text());
        var problems = transfer.Problems;
        var left = isPartial ? " – " + Say(skipped, $"{skipped} skipped", $"{skipped} skipped") : "";
        if (problems.Count > 0)
        {
            var (number, first) = (problems.Count, problems[0]);
            return (
                transfer.HasFailed ? NotDone(transfer.Direction, what, place) : DoneWithProblems(transfer.Direction, what),
                (number == 1 ? first : Say(number, $"{number} problem. {first}", $"{number} problems. {first}")) + left);
        }
        if (skipped > 0 && !isPartial) return (Say($"Skipped {what}"), "");
        return (
            transfer.WasCancelled ? Say($"Stopped: {what}") : Done(transfer.Direction, what, place),
            transfer.Progress.Totals.Amount() + left);
    }

    /// <summary>Why a transfer does not go on right now. Nothing if it does.</summary>
    private static string? Waiting(Transfer transfer)
    {
        var name = transfer.ServerTitle;
        return transfer.Phase switch
        {
            TransferPhase.Queued => WithAmount(Say("Waiting for other transfers")),
            TransferPhase.Pausing => Say("Pausing…"),
            TransferPhase.Paused => WithAmount(Say("Paused")),
            TransferPhase.WaitingForConnection => (transfer.Trouble, transfer.TriesAgain) switch
            {
                ({ } reason, true) => Say($"{reason}. Trying again soon"),
                ({ } reason, false) => reason,
                _ => WithAmount(Say($"Waiting for “{name}”")),
            },
            TransferPhase.WaitingForUser => transfer.Need switch
            {
                TransferNeed.SignIn => Say($"Resume to sign in to “{name}”"),
                TransferNeed.Conflict => Say("Something with this name already exists"),
                TransferNeed.Consent when transfer.Direction == TransferDirection.Move =>
                    Say("Interrupted. Resume to go on moving, which deletes the originals"),
                TransferNeed.Consent => Say("Interrupted. Resume to go on replacing files, which may have changed since"),
                TransferNeed.Server when transfer.IsServerKnown =>
                    Say($"“{name}” has another address now. Resume if it is still the same server"),
                TransferNeed.Server => Say($"“{name}” is not saved any more"),
                _ => null,
            },
            _ => null,
        };

        string WithAmount(string text)
        {
            var progress = transfer.Progress;
            var hasBegun = progress.Totals.BytesDone > 0 || progress.Totals.FilesDone > 0;
            return hasBegun ? $"{text} – {(progress with { Speed = null, SecondsLeft = null }).Text()}" : text;
        }
    }

    /// <summary>Where things come from and where they are going to.</summary>
    public static string Route(Transfer transfer)
    {
        var (name, place) = (transfer.ServerTitle, transfer.Place);
        return transfer.Direction switch
        {
            TransferDirection.Download => Say($"From “{name}” to “{place}”"),
            TransferDirection.Delete => Say($"On “{name}”"),
            _ when transfer.SourceTitle is { } source => Say($"From “{source}” to “{place}” on “{name}”"),
            _ => Say($"To “{place}” on “{name}”"),
        };
    }

    // Whole sentences, as other languages put the words in another order.

    internal static string Doing(TransferDirection direction, string what, string place) => direction switch
    {
        TransferDirection.Download => Say($"Downloading {what}"),
        TransferDirection.Upload => Say($"Uploading {what} to “{place}”"),
        TransferDirection.Copy => Say($"Copying {what} to “{place}”"),
        TransferDirection.Move => Say($"Moving {what} to “{place}”"),
        _ => Say($"Deleting {what}"),
    };

    private static string Done(TransferDirection direction, string what, string place) => direction switch
    {
        TransferDirection.Download => Say($"Downloaded {what}"),
        TransferDirection.Upload => Say($"Uploaded {what} to “{place}”"),
        TransferDirection.Copy => Say($"Copied {what} to “{place}”"),
        TransferDirection.Move => Say($"Moved {what} to “{place}”"),
        _ => Say($"Deleted {what}"),
    };

    private static string DoneWithProblems(TransferDirection direction, string what) => direction switch
    {
        TransferDirection.Download => Say($"Downloaded {what}, with problems"),
        TransferDirection.Upload => Say($"Uploaded {what}, with problems"),
        TransferDirection.Copy => Say($"Copied {what}, with problems"),
        TransferDirection.Move => Say($"Moved {what}, with problems"),
        _ => Say($"Deleted {what}, with problems"),
    };

    private static string NotDone(TransferDirection direction, string what, string place) => direction switch
    {
        TransferDirection.Download => Say($"Couldn't download {what}"),
        TransferDirection.Upload => Say($"Couldn't upload {what} to “{place}”"),
        TransferDirection.Copy => Say($"Couldn't copy {what} to “{place}”"),
        TransferDirection.Move => Say($"Couldn't move {what} to “{place}”"),
        _ => Say($"Couldn't delete {what}"),
    };
}

public sealed record ActivitySummary(int Active, double Progress, bool HasProblems)
{
    public static ActivitySummary Of(SharedContext app)
    {
        var active = app.Transfers.Active.Select(transfer => transfer.Progress.Totals)
            .Concat(app.Edits.Edits.Select(edit => edit.Job?.Totals()).OfType<Totals>())
            .Concat(app.Drives.Statuses.Select(status => status.Totals).OfType<Totals>()).ToArray();
        return new(
            active.Length, Functions.OverallProgress(active, null).Fraction() ?? 0,
            app.Transfers.Transfers.Any(transfer => transfer.NeedsUser || transfer.IsOver && transfer.Problems.Count > 0)
                || app.Edits.Edits.Any(edit => edit.NeedsAttention)
                || app.Drives.Statuses.Any(status => status.IsProblem));
    }
}
