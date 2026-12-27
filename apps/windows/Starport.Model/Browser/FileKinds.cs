using System.Collections.Concurrent;
using StarportCore;

namespace Starport;

/// <summary>
/// Descriptions by file name extension. A server's files are not here to look at, so the extension
/// is all there is to go by.
/// </summary>
public static class FileKinds
{
    private static readonly ConcurrentDictionary<string, string> descriptions = new();

    public static string Describe(FileItem item) => item.Kind switch
    {
        EntryKind.Directory => descriptions.GetOrAdd("/", static _ => Ask("folder", isFolder: true) ?? Say("File folder")),
        EntryKind.Symlink => Say("Link"),
        _ => descriptions.GetOrAdd(item.Extension, static extension =>
            Ask(extension.Length == 0 ? "file" : "file." + extension, isFolder: false)
            ?? OfType(extension.ToUpperInvariant())),
    };

    private static string OfType(string type) => type.Length == 0 ? Say("File") : Say($"{type} File");

    private static unsafe string? Ask(string name, bool isFolder)
    {
        NativeMethods.FileInfo info;
        var result = NativeMethods.SHGetFileInfoW(
            name, isFolder ? NativeMethods.FileAttributeDirectory : NativeMethods.FileAttributeNormal, &info,
            (uint)sizeof(NativeMethods.FileInfo), NativeMethods.UseFileAttributes | NativeMethods.TypeName);
        var text = result == 0 ? "" : new string(info.TypeName);
        // Some have nothing but a name that was never meant for people, like `Some.File` or `sh_auto_file`.
        var isInternal = !text.Contains(' ') && text.AsSpan().IndexOfAny('.', '_') >= 0;
        return text.Length == 0 || isInternal ? null : text;
    }
}
