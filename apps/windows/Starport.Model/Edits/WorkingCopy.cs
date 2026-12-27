using System.Security.Cryptography;
using StarportCore;

namespace Starport;

/// <summary>
/// A file from a server that is open on this PC, and all there is to know to send it back. It has a
/// folder to itself, which outlives the app, so that no change is lost when Starport quits early.
/// </summary>
public sealed record WorkingCopy
{
    private const string recordName = "edit.json";

    public Guid Id { get; init; } = Guid.NewGuid();
    /// <summary>As it was then. The one in the sidebar may since lead elsewhere.</summary>
    public required SavedServer Server { get; init; }
    /// <summary>Where the file belongs on the server.</summary>
    public required byte[] Path { get; init; }
    /// <summary>
    /// Relative to the folder. Apps show the name, and often that of the folder it is in, which is
    /// why that is called like the server.
    /// </summary>
    public required string File { get; init; }
    /// <summary>What the server had when the two were last the same. Without one it has no such file.</summary>
    public string? Version { get; init; }
    /// <summary>The content back then. Without one the file was never downloaded.</summary>
    public string? Digest { get; init; }
    /// <summary>When it was last opened or uploaded.</summary>
    public DateTimeOffset Used { get; init; } = DateTimeOffset.Now;

    public static WorkingCopy Of(RemotePath path, FileItem item, SavedServer server) => new()
    {
        Server = server,
        Path = path.Bytes,
        File = System.IO.Path.Combine("files", FolderName(server), Functions.LocalName(item.RawName)),
    };

    private static string FolderName(SavedServer server)
    {
        var title = server.Title.Length > 60 ? server.Title[..60] : server.Title;
        return title.Length == 0 ? Say("Server") : Functions.LocalName(RemotePath.From(title).Bytes);
    }

    public static WorkingCopy Load(string folder) =>
        Storage.Load(System.IO.Path.Combine(folder, recordName), Json.Default.WorkingCopy);

    public void Save(string folder) =>
        Storage.Save(System.IO.Path.Combine(folder, recordName), this, Json.Default.WorkingCopy);

    /// <summary>
    /// Whether there is anything in the folder that Starport did not put there, such as something saved
    /// under another name.
    /// </summary>
    public bool HasCompany(string folder)
    {
        var own = System.IO.Path.GetFileName(File);
        var place = System.IO.Path.GetDirectoryName(System.IO.Path.Combine(folder, File))!;
        return Directory.Exists(place) && new DirectoryInfo(place).EnumerateFileSystemInfos()
            .Any(entry => !IsOwnOrBackup(entry, own));
    }

    private static bool IsOwnOrBackup(FileSystemInfo entry, string own)
    {
        if (entry is DirectoryInfo) return false;
        var name = entry.Name;
        if (name.Equals(own, StringComparison.OrdinalIgnoreCase)) return true;
        if (name.Equals("Thumbs.db", StringComparison.OrdinalIgnoreCase)
            || name.Equals("desktop.ini", StringComparison.OrdinalIgnoreCase)
            || name.Equals(".DS_Store", StringComparison.OrdinalIgnoreCase)) return true;
        // Microsoft Office owner and temporary files, e.g. `~$tter.docx` and `~WRL0001.tmp`.
        if (name.StartsWith("~$", StringComparison.Ordinal)
            && string.Equals(System.IO.Path.GetExtension(name), System.IO.Path.GetExtension(own),
                StringComparison.OrdinalIgnoreCase))
            return true;
        if (name.StartsWith("~WR", StringComparison.OrdinalIgnoreCase)
            && name.EndsWith(".tmp", StringComparison.OrdinalIgnoreCase)) return true;
        // Backups, locks and swap files tied to this file: `a.txt~`, `a.txt.bak`, `a.txt.tmp`,
        // `#a.txt#`, `.#a.txt`, `.~lock.a.txt#`, `.a.txt.swp`.
        if (name.Equals(own + "~", StringComparison.OrdinalIgnoreCase)
            || name.Equals(own + ".bak", StringComparison.OrdinalIgnoreCase)
            || name.Equals(own + ".tmp", StringComparison.OrdinalIgnoreCase)
            || name.Equals($"#{own}#", StringComparison.OrdinalIgnoreCase)
            || name.Equals($".#{own}", StringComparison.OrdinalIgnoreCase)
            || name.Equals($".~lock.{own}#", StringComparison.OrdinalIgnoreCase))
            return true;
        if (name.StartsWith($".{own}.", StringComparison.OrdinalIgnoreCase))
        {
            var suffix = name.AsSpan(own.Length + 2);
            if ((suffix.Length == 3 && suffix.StartsWith("sw", StringComparison.OrdinalIgnoreCase))
                || suffix.Equals("un~", StringComparison.OrdinalIgnoreCase))
                return true;
        }
        return false;
    }

    internal static Task<string> DigestOf(string file, CancellationToken cancellation) => Task.Run(async () =>
    {
        await using var stream = Editors.Open(file);
        return Convert.ToHexStringLower(await SHA256.HashDataAsync(stream, cancellation));
    }, cancellation);

    /// <summary>
    /// Apps may save again at any time, so what is uploaded is a copy. Returns its digest.
    /// </summary>
    internal static async Task<string> Copy(string file, string copy, CancellationToken cancellation)
    {
        await Task.Run(async () =>
        {
            await using var source = Editors.Open(file);
            await using var target = System.IO.File.Create(copy);
            await source.CopyToAsync(target, cancellation);
        }, cancellation);
        return await DigestOf(copy, cancellation);
    }
}

/// <summary>
/// Tells whether a file was written to since, without reading it. Some apps write to the file, some
/// put another in its place.
/// </summary>
internal static class Stamp
{
    /// <summary>Nothing if there is no such file.</summary>
    public static FileStamp? Of(string file)
    {
        const uint readAttributes = 0x80;
        // Works even if an app wants the file for itself, as this does not look inside.
        using var handle = NativeMethods.CreateFileW(
            file, readAttributes, FileShare.ReadWrite | FileShare.Delete, 0, FileMode.Open, 0, 0);
        if (handle.IsInvalid || !NativeMethods.GetFileInformationByHandle(handle, out var info)) return null;
        static long Join(uint high, uint low) => (long)((ulong)high << 32 | low);
        return new(
            (ulong)Join(info.IndexHigh, info.IndexLow), (ulong)Join(info.SizeHigh, info.SizeLow),
            Join((uint)info.Written.dwHighDateTime, (uint)info.Written.dwLowDateTime));
    }
}
