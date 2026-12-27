using StarportCore;

namespace Starport;

/// <summary>
/// Finds the right app for a file.
///
/// That is not always what Explorer would use. Double-clicking <c>index.html</c> on a server is
/// meant to change it, and a browser is no help with that. And nothing from a server should be run
/// by accident, which is what Windows does with scripts.
/// </summary>
public static class Editors
{
    /// <summary>Text, but Windows or something that is installed would run it.</summary>
    private static readonly HashSet<string> scripts =
    [
        "bash", "bat", "cgi", "cmd", "command", "csh", "fish", "hta", "inf", "js", "jse", "ksh", "lua", "mjs", "php",
        "pl", "ps1", "ps1xml", "psc1", "psd1", "psm1", "py", "pyw", "r", "rb", "reg", "sct", "sh", "tcl", "vb",
        "vbs", "wsc", "wsf", "wsh", "zsh",
    ];

    /// <summary>
    /// Opening these is not what the user wants, as opposed to having them. Archives would only be
    /// unpacked out of sight. The others do something, or lead somewhere. Windows knows more.
    /// </summary>
    private static readonly HashSet<string> notToOpen =
    [
        "7z", "apk", "appimage", "appinstaller", "application", "appref-ms", "appx", "appxbundle", "bin", "bz2",
        "cab", "chm", "com", "cpl", "deb", "desktop", "diagcab", "dll", "dmg", "exe", "gz", "img", "ipa", "iso",
        "jar", "library-ms", "lnk", "lz", "lzma", "msi", "msix", "msixbundle", "msp", "pif", "pkg", "rar", "rdp",
        "rpm", "scf", "scr", "search-ms", "settingcontent-ms", "so", "sys", "tar", "tbz", "tgz", "theme",
        "themepack", "txz", "url", "vhd", "vhdx", "vmdk", "war", "webloc", "website", "xz", "zip", "zst",
    ];

    /// <summary>Text of a kind that there are better apps for than text editors.</summary>
    private static readonly HashSet<string> notJustText =
    [
        "csproj", "csv", "drawio", "dxf", "eps", "gpx", "ics", "ipynb", "kml", "md", "obj", "pdf", "ps", "rtf", "sln",
        "slnx", "srt", "stl", "svg", "tex", "tsv", "vcf", "vcxproj", "vtt",
    ];

    /// <summary>What Windows takes a file for, going by its name.</summary>
    private enum Perceived { Image = 2, Compressed = 5, Document = 6, System = 7, Application = 8, Contacts = 10 }

    private static Perceived PerceivedType(string extension) =>
        NativeMethods.AssocGetPerceivedType("." + extension, out var type, out _, 0) >= 0 ? (Perceived)type : 0;

    /// <summary>Whether opening a file is likely to be what the user wants, as opposed to having it.</summary>
    public static bool Opens(string file)
    {
        var extension = FileItem.ExtensionOf(file);
        if (extension.Length == 0 || scripts.Contains(extension)) return true;
        return !notToOpen.Contains(extension) && !NativeMethods.AssocIsDangerous("." + extension)
            && PerceivedType(extension) is not (Perceived.Compressed or Perceived.System or Perceived.Application);
    }

    /// <summary>What the user chose to always open such files with.</summary>
    public static Opener? Chosen(string file, Preferences preferences)
    {
        var extension = FileItem.ExtensionOf(file);
        if (!preferences.Values.Editors.TryGetValue(extension, out var id)) return null;
        return Installed(id, All(file));
    }

    /// <summary>Without an app, back to what suits them.</summary>
    public static void Choose(Opener? opener, IEnumerable<string> files, Preferences preferences)
    {
        var editors = new Dictionary<string, string>(preferences.Values.Editors);
        foreach (var extension in files.Select(FileItem.ExtensionOf))
        {
            if (opener is null) editors.Remove(extension);
            else editors[extension] = opener.Id;
        }
        preferences.Values = preferences.Values with { Editors = editors };
    }

    /// <summary>What the user wants for all text that they have not chosen something else for.</summary>
    public static Opener? PreferredTextEditor(Preferences preferences) =>
        Installed(preferences.Settings.TextEditor, SuggestedTextEditors);

    /// <summary>What to use for text if they do not.</summary>
    public static Opener UsualTextEditor => TextEditor(SuggestedTextEditors);

    /// <summary>What people edit text with, as opposed to everything that can show some.</summary>
    public static List<Opener> SuggestedTextEditors => ByName(TextEditors(Opener.Browsers()));

    public static Opener? FolderEditor(Preferences preferences)
    {
        var all = FolderEditors;
        return Installed(preferences.Settings.FolderEditor, all) ?? all.FirstOrDefault();
    }

    /// <summary>
    /// Those that are installed, with the one to use if the user has no preference coming first. There is no
    /// asking Windows for them.
    /// </summary>
    public static List<Opener> FolderEditors =>
    [
        .. Functions.FolderEditors()
            .Select(editor => (editor.Name, Program: editor.Ids.Select(Environment.ExpandEnvironmentVariables).FirstOrDefault(File.Exists)))
            .Where(editor => editor.Program is not null).Select(editor => new Opener(editor.Program!, editor.Name)),
    ];

    private static Opener? Installed(string? id, IEnumerable<Opener> known)
    {
        if (id is null) return null;
        return known.FirstOrDefault(opener => opener.Id.Equals(id, StringComparison.OrdinalIgnoreCase))
            ?? (File.Exists(id) ? new Opener(id) : null);
    }

    private static List<Opener> ByName(IEnumerable<Opener> openers) =>
        [.. openers.Distinct().OrderBy(opener => opener.Name, StringComparer.CurrentCultureIgnoreCase)];

    /// <summary>
    /// The app to open files of this name with. It takes looking inside to know what a file is that
    /// Windows has never heard of, or mistakes for something else: <c>.ts</c> is a kind of video as
    /// far as it is concerned.
    /// </summary>
    public static Opener? Find(string file, bool isText, Preferences preferences)
    {
        if (Chosen(file, preferences) is { } chosen) return chosen;
        var extension = FileItem.ExtensionOf(file);
        var usual = extension.Length == 0 ? null : Opener.UsualFor(extension);
        var isRisky = scripts.Contains(extension) || !Opens(file);
        if (!isText) return isRisky ? null : usual;

        var browsers = Opener.Browsers();
        var editors = TextEditors(browsers);
        var preferred = PreferredTextEditor(preferences);
        if (usual is not null)
        {
            if (preferred is null && editors.Contains(usual)) return usual;
            var isBetter = notJustText.Contains(extension)
                || PerceivedType(extension) is Perceived.Image or Perceived.Document or Perceived.Contacts;
            // Unless it is what the user has just been moving away from.
            var isPlain = preferred is not null && usual.Equals(Opener.UsualFor("txt"));
            if (isBetter && !isRisky && !isPlain && !browsers.Contains(usual)) return usual;
        }
        return preferred ?? TextEditor(editors);
    }

    /// <summary>Browsers open text as well, but not to edit it.</summary>
    private static List<Opener> TextEditors(IReadOnlyList<Opener> browsers) =>
        [.. Opener.For("txt").Where(opener => !browsers.Contains(opener))];

    /// <summary>
    /// What the user opens other text with. Something that is made for code is preferred, as that is
    /// what most text on servers is.
    /// </summary>
    private static Opener TextEditor(List<Opener> editors)
    {
        var candidates = new[] { "txt", "css", "json", "xml", "yml", "md", "ini", "log" }
            .Select(Opener.UsualFor).OfType<Opener>().Where(editors.Contains).ToList();
        return candidates.FirstOrDefault(opener => !opener.Id.EndsWith(@"\notepad.exe", StringComparison.OrdinalIgnoreCase))
            ?? candidates.FirstOrDefault() ?? editors.FirstOrDefault()
            ?? new Opener(Path.Combine(Environment.SystemDirectory, "notepad.exe"));
    }

    /// <summary>All apps that can open such a file, by name.</summary>
    public static IReadOnlyList<Opener> All(string file)
    {
        var extension = FileItem.ExtensionOf(file);
        var openers = extension.Length == 0 ? [] : Opener.For(extension);
        // A picture is not text, but most of what nobody has heard of is.
        if (extension.Length == 0 || PerceivedType(extension) is not (Perceived.Image or Perceived.Compressed))
            openers = [.. openers, .. TextEditors(Opener.Browsers())];
        return ByName(openers);
    }

    internal static async Task Open(string file, Opener? opener, Preferences preferences)
    {
        opener ??= Find(Path.GetFileName(file), await LooksLikeText(file), preferences);
        if (opener is null)
            throw new InvalidOperationException(
                Say("There is no app for files of this type. You can choose one with “Open with”."));
        opener.Open(file);
    }

    internal static Task<bool> LooksLikeText(string file) => Task.Run(() =>
    {
        using var stream = Open(file);
        var start = new byte[8192];
        var length = stream.ReadAtLeast(start, start.Length, throwOnEndOfStream: false);
        ReadOnlySpan<byte> text = start.AsSpan(0, length);
        // Notepad used to save it like this, two bytes per letter.
        if (text.StartsWith((ReadOnlySpan<byte>)[0xFF, 0xFE]) || text.StartsWith((ReadOnlySpan<byte>)[0xFE, 0xFF]))
            return true;
        // Whatever the encoding, other text has no control characters but these.
        foreach (var b in text)
            if (b < 0x20 && b is not (>= 0x08 and <= 0x0d or 0x1b)) return false;
        return true;
    });

    /// <summary>For reading, whatever other apps are doing with it.</summary>
    internal static FileStream Open(string file) => new(
        file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1 << 16);
}
