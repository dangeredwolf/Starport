namespace Starport;

public static class QuitWarning
{
    /// <summary>
    /// Nothing if all work is done, or goes on the next time. <paramref name="transfers"/> is how many do not. The names
    /// are of files that were changed but are not on the server.
    /// </summary>
    public static Question? For(int transfers, IReadOnlyList<string> unsent)
    {
        if (transfers == 0 && unsent.Count == 0) return null;
        List<string> lines = [];
        if (transfers > 0)
            lines.Add(Say(
                transfers, $"{transfers} transfer is still running and will be stopped.",
                $"{transfers} transfers are still running and will be stopped."));
        if (unsent is [var file])
            lines.Add(Say($"You changed “{file}”, but it hasn't finished uploading to the server yet. We'll try uploading again when you reopen Starport."));
        else if (unsent.Count > 0)
            lines.Add(Say(
                unsent.Count,
                $"You changed {unsent.Count} file, but it hasn't finished uploading to the server yet. We'll try uploading again when you reopen Starport.",
                $"You changed {unsent.Count} files, but it hasn't finished uploading to the server yet. We'll try uploading again when you reopen Starport."));
        return new(
            transfers > 0
                ? Say("Exit while files are being transferred?") : Say("Exit before your changes are on the server?"),
            string.Join("\n\n", lines))
        {
            Choices = [new(Say("Exit"))],
        };
    }
}
