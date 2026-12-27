using System.Diagnostics;
using StarportCore;

namespace Starport;

public sealed record ColumnPreference(SortKey Key, double Width, bool IsVisible);

public sealed record WindowPlacement(int X, int Y, int Width, int Height, bool IsMaximized);

/// <summary>
/// What only concerns this app, such as how windows are arranged. Only to be copied, not changed. These are
/// not <c>init</c>, as what is missing in a file from an older version would be zero or null then, whatever
/// it says here.
/// </summary>
public sealed record PreferenceValues
{
    public bool IsCompact { get; set; }
    public SortKey SortKey { get; set; } = SortKey.Name;
    public bool SortsDescending { get; set; }
    public ColumnPreference[]? Columns { get; set; }
    public WindowPlacement? Window { get; set; }
    public double SidebarWidth { get; set; } = 220;
    public bool IsSidebarHidden { get; set; }
    /// <summary>Those that servers had the last time.</summary>
    public Dictionary<string, string> DriveLetters { get; set; } = [];
    /// <summary>What the user chose to always open files with, by extension, which may be empty.</summary>
    public Dictionary<string, string> Editors { get; set; } = [];
}

/// <summary>What the user has set. Most of it means the same in all of Starport's apps, and is kept by the core.</summary>
public sealed class Preferences
{
    private readonly string file;
    private readonly SettingsStore store;
    private PreferenceValues values;

    /// <summary>What all apps have in common.</summary>
    public AppSettings Settings { get; private set; }

    /// <summary>Any of it.</summary>
    public event Action? Changed;

    public Preferences(string folder)
    {
        file = Path.Combine(folder, "Preferences.json");
        values = Storage.LoadIfPossible(file, Json.Default.PreferenceValues) ?? new();
        store = new(folder);
        Settings = store.Current();
    }

    public PreferenceValues Values
    {
        get => values;
        set
        {
            if (values == value) return;
            values = value;
            try
            {
                Storage.Save(file, value, Json.Default.PreferenceValues);
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException)
            {
                // Nothing to bother anybody with.
                Trace.TraceError($"Cannot save {file}: {error}");
            }
            Changed?.Invoke();
        }
    }

    public void Change(SettingChange change)
    {
        if (!store.Change(change)) return;
        Settings = store.Current();
        Changed?.Invoke();
    }

    /// <summary>Whether servers are network drives in File Explorer while they are connected.</summary>
    public bool MountsServers => Settings.Drives != DriveMode.OnRequest;

    /// <summary>The folder that the user has chosen for downloads, unless it is gone.</summary>
    public string Downloads =>
        Settings.DownloadFolder is { } chosen && Directory.Exists(chosen) ? chosen : KnownFolders.Downloads;

    /// <summary>How long transfers stay in the list once they are done. Nothing if they stay.</summary>
    internal TimeSpan? ClearDelay =>
        store.ClearDelayMilliseconds() is { } delay ? TimeSpan.FromMilliseconds(delay) : null;

    /// <summary>What to do with everything whose name is taken. Nothing if the user wants to be asked.</summary>
    internal ConflictAnswer? ConflictAnswer => store.ConflictAnswer();

    /// <summary>Whether to tell the user that something is done, given how long it took.</summary>
    public bool IsWorthTelling(TimeSpan time) => store.IsWorthTelling((ulong)Math.Max(0, time.TotalMilliseconds));
}
