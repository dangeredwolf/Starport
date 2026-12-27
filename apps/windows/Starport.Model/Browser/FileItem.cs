using System.Text;
using System.Text.Json.Serialization;
using StarportCore;

namespace Starport;

public sealed class FileItem
{
    /// <summary>What the server calls it. Not necessarily UTF-8, so use this and not the name to refer to it.</summary>
    public byte[] RawName { get; }
    /// <summary>Stands for the raw name where things are looked up or compared.</summary>
    public string Key { get; }
    public string Name { get; }
    public EntryKind Kind { get; }
    public ulong? Size { get; }
    public DateTimeOffset? Modified { get; }
    public uint? Mode { get; }
    /// <summary>In lower case, without the dot. Names that start with their only dot have none.</summary>
    public string Extension { get; }
    /// <summary>Like <c>rwxr-xr-x</c>.</summary>
    public string? Permissions { get; }
    /// <summary>Where it is, if a search has found it. Otherwise it is in the folder that is shown.</summary>
    public RemotePath? Path { get; }
    /// <summary>The folder that a search has found it in, for display.</summary>
    public string? Location { get; }

    private FileItem(Entry entry, RemotePath path, string location) : this(entry)
    {
        Path = path;
        Location = location;
        // Many folders may have something of the same name.
        Key = KeyFor(path.Bytes, IsFolder);
    }

    public static FileItem Found(SearchHit hit) => new(hit.Entry, hit.Path, hit.Location);

    public FileItem(Entry entry)
    {
        RawName = entry.Name;
        Name = entry.Text;
        Kind = entry.Kind;
        Key = KeyFor(RawName, Name, IsFolder);
        Size = entry.Size;
        Modified = entry.Modified;
        Mode = entry.Mode;
        Extension = entry.Extension;
        Permissions = entry.Permissions;
    }

    public static string KeyFor(byte[] name, bool isFolder = false) =>
        KeyFor(name, Encoding.UTF8.GetString(name), isFolder);

    /// <summary>
    /// One character per byte, which unlike UTF-8 works for all of them. Folders keep a trailing slash
    /// so S3 objects and same-named folders stay distinct.
    /// </summary>
    private static string KeyFor(byte[] raw, string name, bool isFolder)
    {
        var key = Ascii.IsValid(raw) ? name : Encoding.Latin1.GetString(raw);
        return isFolder ? key + "/" : key;
    }

    /// <summary>The same for files that are here.</summary>
    public static string ExtensionOf(string name)
    {
        var dot = name.LastIndexOf('.');
        return dot <= 0 || dot == name.Length - 1 ? "" : name[(dot + 1)..].ToLowerInvariant();
    }

    /// <param name="shown">The folder that is shown.</param>
    public RemotePath PathIn(RemotePath shown) => Path ?? shown.Child(RawName);
    public RemotePath FolderIn(RemotePath shown) => Path?.Parent() ?? shown;

    /// <summary>Without what is inside of something else in there, as a search finds both.</summary>
    public static IReadOnlyList<FileItem> Separate(IReadOnlyList<FileItem> items)
    {
        var folders = items.Where(item => item is { IsFolder: true, Path: not null }).Select(item => item.Path!).ToHashSet();
        return folders.Count == 0 ? items
            : [.. items.Where(item => item.Path is null || !item.Path.Ancestry().SkipLast(1).Any(folders.Contains))];
    }

    public bool IsFolder => Kind == EntryKind.Directory;
    public bool IsHidden => RawName.Length > 0 && RawName[0] == (byte)'.';
}

[JsonConverter(typeof(JsonStringEnumConverter<SortKey>))]
public enum SortKey { Name, Modified, Size, Kind, Permissions }

public readonly record struct FileOrder(SortKey Key, bool Descending, bool FoldersOnTop)
{
    /// <summary>On another thread, as comparing names the way Explorer does takes a while.</summary>
    public Task<IReadOnlyList<FileItem>> Sort(IReadOnlyList<FileItem> items)
    {
        var order = this;
        return Task.Run<IReadOnlyList<FileItem>>(() =>
        {
            var sorted = items.ToArray();
            Array.Sort(sorted, order.Compare);
            return sorted;
        });
    }

    private int Compare(FileItem a, FileItem b)
    {
        if (FoldersOnTop && a.IsFolder != b.IsFolder) return a.IsFolder ? -1 : 1;
        var order = Key switch
        {
            // What is not known sorts first, like the smallest value.
            SortKey.Modified => Nullable.Compare(a.Modified, b.Modified),
            SortKey.Size => Nullable.Compare(a.IsFolder ? null : a.Size, b.IsFolder ? null : b.Size),
            SortKey.Kind => NativeMethods.StrCmpLogicalW(FileKinds.Describe(a), FileKinds.Describe(b)),
            SortKey.Permissions => Nullable.Compare(a.Mode, b.Mode),
            _ => 0,
        };
        if (order != 0) return Descending ? -order : order;
        // Equal rows go by name, always the same way up.
        order = NativeMethods.StrCmpLogicalW(a.Name, b.Name);
        if (order == 0) order = string.CompareOrdinal(a.Key, b.Key);
        return Key == SortKey.Name && Descending ? -order : order;
    }
}
