using StarportCore;

namespace Starport;

/// <summary>Something in a transfer, for whoever wants to know all about it.</summary>
/// <param name="Progress">From 0 to 1, if it is on its way.</param>
/// <param name="Stop">Leaves out only this one, if that is possible.</param>
public sealed record TransferPart(string Name, string Detail, double? Progress, bool IsProblem, Action? Stop = null);

/// <param name="Others">How many files there are that are not mentioned.</param>
public sealed record TransferParts(IReadOnlyList<TransferPart> Parts, ulong Others)
{
    /// <summary>
    /// Some of what is in a transfer, with the most interesting first. These are files if it is a single folder, and
    /// otherwise whatever the user has picked.
    /// </summary>
    public static async Task<TransferParts> Of(Transfer transfer, int most)
    {
        if (transfer.Count == 1 && transfer.Items() is [{ IsFolder: true } folder])
            return await transfer.Files(0, most) is { } files ? Of(files, folder, most) : new([], 0);
        var ranked = transfer.Items().Select((item, index) => (Item: item, Index: index)).OrderBy(it => it.Item.State switch
        {
            TransferState.Running => 0,
            TransferState.Failed or TransferState.Done { Problems.Length: > 0 } => 1,
            TransferState.Waiting or TransferState.Interrupted => 2,
            _ => 3,
        });
        var parts = ranked.Take(most).Select(it => Of(it.Item, () => transfer.Cancel(it.Index))).ToList();
        return new(parts, (ulong)(transfer.Count - parts.Count));
    }

    private static TransferPart Of(TransferItem item, Action stop)
    {
        var totals = item.Totals;
        var isOpen = item.State is TransferState.Running or TransferState.Waiting or TransferState.Interrupted;
        var (detail, isProblem) = item.State switch
        {
            TransferState.Running when totals.FilesDone == 0 && totals.BytesDone == 0 => (Say("Preparing…"), false),
            TransferState.Running => (Format.Part(totals.BytesDone, totals.Bytes), false),
            TransferState.Waiting => (Say("Waiting…"), false),
            TransferState.Interrupted => (Say("Interrupted"), false),
            TransferState.Skipped => (Say("Skipped"), false),
            TransferState.Cancelled => (Say("Stopped"), false),
            TransferState.Failed it => (Functions.WithoutPath(it.Message, item.Name), true),
            TransferState.Done { Problems: [var first, ..] } => (first.Message, true),
            _ => (Say("Done"), false),
        };
        double? progress = item.State is TransferState.Running && totals is { Counted: true, Bytes: > 0 }
            ? (double)totals.BytesDone / totals.Bytes : null;
        return new(item.Name, detail, progress, isProblem, isOpen ? stop : null);
    }

    private static TransferParts Of(TransferFiles files, TransferItem folder, int most)
    {
        var current = files.Current.Select(file => new TransferPart(
            file.Path, Format.Part(file.Done, file.Size), file.Size > 0 ? Math.Min(1, (double)file.Done / file.Size) : null, false));
        var problems = files.Problems.Select(problem => new TransferPart(
            problem.Path, Functions.WithoutPath(problem.Message, problem.Path), null, true));
        var done = files.Done.Select(path => new TransferPart(path, Say("Done"), null, false));
        List<TransferPart> parts = [.. current.Concat(problems).Concat(done).Take(most)];
        var all = folder.Totals.Files;
        return new(parts, all > (ulong)parts.Count ? all - (ulong)parts.Count : 0);
    }
}
