using System.Diagnostics;
using System.Security;
using Microsoft.Win32;
using StarportCore;

namespace Starport;

/// <summary>Has Windows start Starport when the user signs in, if they want that.</summary>
internal static class Startup
{
    public const string InBackground = "--background";
    private const string name = "Starport";
    private const string run = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string approved = @"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    private static string CommandFor(LaunchMode mode) =>
        $"\"{Environment.ProcessPath}\"" + (mode == LaunchMode.Background ? " " + InBackground : "");

    private static string? Registered
    {
        get
        {
            using var key = Registry.CurrentUser.OpenSubKey(run);
            return key?.GetValue(name) as string;
        }
    }

    /// <summary>Whether the user has told Windows not to, for example in Task Manager. That is not ours to change.</summary>
    public static bool IsBlocked => Try(() =>
    {
        using var key = Registry.CurrentUser.OpenSubKey(approved);
        // Odd numbers stand for those that are off.
        return key?.GetValue(name) is byte[] { Length: > 0 } state && (state[0] & 1) == 1;
    });

    /// <summary>Does what the settings say.</summary>
    public static void Update(Preferences preferences) => Try(() =>
    {
        var mode = preferences.Settings.Launch;
        var wanted = mode == LaunchMode.Never ? null : CommandFor(mode);
        if (Registered == wanted) return true;
        using var key = Registry.CurrentUser.CreateSubKey(run);
        if (wanted is null) key.DeleteValue(name, throwOnMissingValue: false);
        else key.SetValue(name, wanted);
        return true;
    });

    /// <summary>
    /// Somebody may have removed it by other means. Then our settings have to follow. Otherwise makes sure
    /// that it is still this app, which may have been moved.
    /// </summary>
    public static void Reconcile(Preferences preferences)
    {
        var isGone = Try(() => Registered is null);
        if (isGone && preferences.Settings.Launch != LaunchMode.Never)
            preferences.Change(new SettingChange.Launch(LaunchMode.Never));
        Update(preferences);
    }

    private static bool Try(Func<bool> action)
    {
        try { return action(); }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or SecurityException)
        {
            Trace.TraceError($"Cannot get at what Windows starts: {error}");
            return false;
        }
    }
}
