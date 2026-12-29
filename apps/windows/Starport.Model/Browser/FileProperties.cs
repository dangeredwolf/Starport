using StarportCore;

namespace Starport;

/// <summary>
/// What there is to know about some files and folders. How large folders are is added up while this is shown,
/// next to everything else that goes on.
/// </summary>
public sealed class FileProperties : IDisposable
{
    private readonly IReadOnlyList<FileItem> items;
    private readonly Measure measure;
    private readonly CancellationTokenSource following = new();

    /// <summary>The name if it is only one, or how many there are.</summary>
    public string What { get; }
    /// <summary>The folder that they are in, or <c>null</c> if there are several.</summary>
    public string? Location { get; }
    /// <summary><c>null</c> if there are none that could be changed.</summary>
    public ModeEdit? Permissions { get; }
    /// <summary>Why there are none, if there should be some.</summary>
    public string? PermissionsProblem { get; }
    public MeasuredTotals Contents { get; private set; }

    /// <summary>Some more was added up.</summary>
    public event Action? Changed;

    public FileProperties(
        IReadOnlyList<FileItem> items, RemotePath folder, Session session, ModeEdit? permissions = null, string? problem = null)
    {
        this.items = items;
        What = Format.NameOrCount(items, item => item.Name);
        var folders = items.Select(item => item.FolderIn(folder)).Distinct().Take(2).ToList();
        Location = folders is [var only] ? only.Text : null;
        (Permissions, PermissionsProblem) = (permissions, problem);
        measure = session.Measure([.. items.Select(item => new MeasuredItem(item.PathIn(folder), item.Kind, item.Size))]);
        Contents = measure.State();
        if (Contents.IsRunning) Follow(following.Token);
    }

    private async void Follow(CancellationToken cancellation)
    {
        try
        {
            while (Contents.IsRunning)
            {
                var contents = await measure.Changed(Contents.Revision, cancellation);
                if (cancellation.IsCancellationRequested) return;
                Contents = contents;
                Changed?.Invoke();
            }
        }
        catch (Exception error) when (error.IsCancellation()) { }
    }

    public void Dispose()
    {
        following.Cancel();
        measure.End();
    }

    private FileItem? Single => items is [var only] ? only : null;

    public string? Kind => Single is { } item ? FileKinds.Describe(item) : null;
    public string? Modified => Single?.Modified is { } date ? Format.Date(date) : null;

    /// <summary><c>null</c> if there is nothing that has one, or if the server does not say.</summary>
    public string? Size
    {
        get
        {
            if (Single is { Kind: EntryKind.Symlink }) return null;
            if (Contents.Files > 0 && Contents.Unknown == Contents.Files) return null;
            if (Contents is { IsRunning: true, Files: 0 }) return Say("Calculating…");
            var (size, exact) = (Format.Size(Contents.Bytes), Format.Bytes(Contents.Bytes));
            // Small ones are in bytes already.
            return Contents.Bytes < 1024 ? exact : Say($"{size} ({exact})");
        }
    }

    /// <summary><c>null</c> if it is a single file.</summary>
    public string? Contains
    {
        get
        {
            if (Single is { IsFolder: false }) return null;
            var (fileCount, folderCount) = (Format.Count(Contents.Files), Format.Count(Contents.Folders));
            var files = Say(Contents.Files, $"{fileCount} file", $"{fileCount} files");
            var folders = Say(Contents.Folders, $"{folderCount} folder", $"{folderCount} folders");
            return Say($"{files}, {folders}");
        }
    }

    /// <summary>Why there may be more than that.</summary>
    public string? Note
    {
        get
        {
            if (Contents.Failure is { Kind: not ErrorKind.Cancelled } failure)
                return Say($"The size couldn't be calculated: {failure.Message}");
            var number = Format.Count(Contents.Missed);
            if (Contents.Missed > 0)
                return Say(
                    Contents.Missed, $"{number} folder couldn't be opened and is not included.",
                    $"{number} folders couldn't be opened and are not included.");
            number = Format.Count(Contents.Unknown);
            return Contents.Unknown == 0 || Size is null ? null
                : Say(
                    Contents.Unknown, $"The server doesn't say how large {number} file is.",
                    $"The server doesn't say how large {number} files are.");
        }
    }
}
