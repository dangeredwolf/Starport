namespace Starport;

/// <summary>Only the destination's remote folders need their original name bytes for navigation.</summary>
public sealed partial class SyncPreview(string name, bool folder, ulong? size, byte[]? child = null)
{
    public string Name => name;
    public string Glyph => folder ? "\uE8B7" : "\uE8A5";
    public string Size => !folder && size is { } bytes ? Format.Size(bytes) : "";
    internal byte[]? Child => child;

    private static SyncPreview From(FileItem item) =>
        new(item.Name, item.IsFolder, item.Size, item.IsFolder ? item.RawName : null);

    internal static async Task<SyncPreview[]> Remote(IReadOnlyList<FileItem> items)
    {
        var sorted = await new FileOrder(SortKey.Name, false, true).Sort(items).ConfigureAwait(false);
        return sorted.Select(From).ToArray();
    }

    internal static SyncPreview[] Local(string path, CancellationToken cancellation)
    {
        var rows = new List<SyncPreview>();
        foreach (var entry in new DirectoryInfo(path).EnumerateFileSystemInfos())
        {
            cancellation.ThrowIfCancellationRequested();
            rows.Add(new(entry.Name, entry is DirectoryInfo, entry is FileInfo file ? (ulong)file.Length : null));
        }
        rows.Sort((a, b) => a.IsFolder == b.IsFolder
            ? NativeMethods.StrCmpLogicalW(a.Name, b.Name) : a.IsFolder ? -1 : 1);
        return rows.ToArray();
    }

    private bool IsFolder => folder;
}
