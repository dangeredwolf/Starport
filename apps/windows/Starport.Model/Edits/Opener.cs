using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;

namespace Starport;

public sealed partial class Opener
{
    private readonly IAssocHandler? handler;

    /// <summary>Stays the same when the app is updated.</summary>
    public string Id { get; }
    public string Name { get; }
    /// <summary>A program, or a picture inside of a package.</summary>
    public string IconPath { get; }
    public int IconIndex { get; }

    private Opener(IAssocHandler handler, string path, string name, string icon, int iconIndex)
    {
        this.handler = handler;
        (Id, Name, IconPath, IconIndex) = (IdFor(path), name, icon, iconIndex);
    }

    /// <summary>For a program that does not say that it opens files. If need be, it can tell its name itself.</summary>
    public Opener(string program, string? name = null)
    {
        name ??= File.Exists(program) ? FileVersionInfo.GetVersionInfo(program).FileDescription : null;
        (Id, IconPath) = (program, program);
        Name = string.IsNullOrWhiteSpace(name) ? Path.GetFileNameWithoutExtension(program) : name;
    }

    // Packages are in folders named after their versions.
    [GeneratedRegex(@"\\WindowsApps\\([^\\_]+)_[^\\]*__([^\\]+)\\", RegexOptions.IgnoreCase)]
    private static partial Regex PackageFolder { get; }

    internal static string IdFor(string path) => PackageFolder.Replace(path, @"\WindowsApps\$1_$2\");

    public override bool Equals(object? other) =>
        other is Opener opener && opener.Id.Equals(Id, StringComparison.OrdinalIgnoreCase);

    public override int GetHashCode() => StringComparer.OrdinalIgnoreCase.GetHashCode(Id);

    /// <summary>Those that say they can open files with an extension, in no particular order.</summary>
    internal static IReadOnlyList<Opener> For(string extension)
    {
        NativeMethods.SHAssocEnumHandlers("." + extension, NativeMethods.OnlyRecommended, out var handlers);
        return Read(handlers);
    }

    internal static IReadOnlyList<Opener> Browsers()
    {
        NativeMethods.SHAssocEnumHandlersForProtocolByApplication(
            "https", typeof(IEnumAssocHandlers).GUID, out var handlers);
        return Read(handlers);
    }

    private static List<Opener> Read(IEnumAssocHandlers? handlers)
    {
        List<Opener> openers = [];
        while (handlers is not null && handlers.Next(1, out var handler, out var fetched) == 0 && fetched == 1)
        {
            if (handler is null || handler.GetName(out var path) < 0 || path is null) continue;
            if (handler.GetUIName(out var name) < 0 || name is null) name = Path.GetFileNameWithoutExtension(path);
            if (handler.GetIconLocation(out var icon, out var index) < 0 || icon is null) (icon, index) = (path, 0);
            openers.Add(new(handler, path, name, icon, index));
        }
        return openers;
    }

    /// <summary>What Explorer would open such files with.</summary>
    internal static Opener? UsualFor(string extension)
    {
        var all = For(extension);
        // Not everything has a program. Those that come from the Store may only have a name.
        var program = Ask(NativeMethods.AssociatedProgram, extension) is { } path ? IdFor(path) : null;
        var name = Ask(NativeMethods.FriendlyAppName, extension);
        return all.FirstOrDefault(opener => opener.Id.Equals(program, StringComparison.OrdinalIgnoreCase))
            ?? all.FirstOrDefault(opener => opener.Name == name);
    }

    internal static unsafe string? Ask(int what, string extension)
    {
        uint length = 1024;
        var text = stackalloc char[(int)length];
        return NativeMethods.AssocQueryStringW(0, what, "." + extension, null, text, ref length) == 0
            ? new(text) : null;
    }

    /// <summary>A file, or a folder if the app can work with those.</summary>
    public void Open(string file)
    {
        if (handler is null)
        {
            Process.Start(new ProcessStartInfo(Id) { ArgumentList = { file } })?.Dispose();
            return;
        }
        Marshal.ThrowExceptionForHR(
            NativeMethods.SHCreateItemFromParsingName(file, 0, typeof(IShellItem).GUID, out var item));
        item!.BindToHandler(0, NativeMethods.DataObjectHandler, NativeMethods.DataObjectId, out var data);
        try { handler.Invoke(data); }
        finally { Marshal.Release(data); }
    }

    /// <summary>Lets the user pick any app for a file, in the dialog Explorer has for that.</summary>
    public static unsafe void Ask(string file, nint window)
    {
        const int open = 4, onlyOnce = 0x20;
        fixed (char* path = file)
        {
            var info = new NativeMethods.OpenAsInfo { File = path, Flags = open | onlyOnce };
            var result = NativeMethods.SHOpenWithDialog(window, &info);
            const int cancelled = unchecked((int)0x800704C7);
            if (result != cancelled) Marshal.ThrowExceptionForHR(result);
        }
    }
}
