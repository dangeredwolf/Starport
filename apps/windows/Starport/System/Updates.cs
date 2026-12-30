using System.ComponentModel;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security;
using Microsoft.Win32;

namespace Starport;

/// <summary>
/// Looks for new versions of the app with WinSparkle, and installs them. Only <c>Scripts\release.ps1</c> makes apps
/// that do. What people have built themselves should not be replaced behind their back.
/// </summary>
internal sealed partial class Updates
{
    /// <summary>Held as long as the app runs, for the installer to see.</summary>
    public const string Mutex = "com.dangeredwolf.starport.running";
    private const string uninstall = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\com.dangeredwolf.starport_is1";
    private const string settings = @"Software\Starport\Updates";

    private static readonly string feed = Metadata("StarportFeedUrl"), key = Metadata("StarportUpdateKey");
    /// <summary>What the installer has to be told to replace this app, and not one installed the other way.</summary>
    private static readonly string? scope =
        IsInstalledIn(RegistryHive.CurrentUser) ? "/CURRENTUSER" : IsInstalledIn(RegistryHive.LocalMachine) ? "/ALLUSERS" : null;
    private static readonly Version version = Assembly.GetExecutingAssembly().GetName().Version!;
    /// <summary>What WinSparkle calls <c>WINSPARKLE_RETURN_ERROR</c>. It tells the user.</summary>
    private const int failed = -1;
    private static Updates? current;

    private readonly SynchronizationContext context = SynchronizationContext.Current!;
    private readonly Func<Task<bool>> mayExit;
    private readonly Action exit;
    private bool isStarted;
    private string? installer;

    /// <summary>Whether this app is one that gets updates, and was installed.</summary>
    public static bool AreAvailable => feed.Length > 0 && key.Length > 0 && scope is not null;

    /// <param name="mayExit">Asks the user if something would be left undone.</param>
    /// <param name="exit">Has to call <see cref="Stop"/> in the end.</param>
    public unsafe Updates(Func<Task<bool>> mayExit, Action exit)
    {
        (this.mayExit, this.exit) = (mayExit, exit);
        current = this;
        win_sparkle_set_registry_path(settings);
        win_sparkle_set_app_details("Starport", "Starport", version.ToString(3));
        win_sparkle_set_appcast_url(feed);
        // Without a key it would install anything.
        if (win_sparkle_set_eddsa_public_key(key) == 0) throw new InvalidOperationException("The key for updates is not valid.");
        win_sparkle_set_can_shutdown_callback(&MayExit);
        win_sparkle_set_user_run_installer_callback(&TakeInstaller);
        win_sparkle_set_shutdown_request_callback(&ExitNow);
        // It would ask the user otherwise.
        if (!HasChosen) ChecksAutomatically = true;
    }

    private static bool HasChosen
    {
        get
        {
            using var key = Registry.CurrentUser.OpenSubKey(settings);
            return key?.GetValue("CheckForUpdates") is not null;
        }
    }

    public bool ChecksAutomatically
    {
        get => win_sparkle_get_automatic_check_for_updates() != 0;
        set => win_sparkle_set_automatic_check_for_updates(value ? 1 : 0);
    }

    /// <summary>To be called when there is a window. Otherwise one about an update would come out of nowhere.</summary>
    public void Start()
    {
        if (isStarted) return;
        isStarted = true;
        win_sparkle_init();
    }

    /// <summary>Shows what comes of it, even if there is nothing new.</summary>
    public void Check()
    {
        Start();
        win_sparkle_check_update_with_ui();
    }

    /// <summary>The last thing before the app exits. Installs the update, if that is why it does.</summary>
    public async Task Stop()
    {
        // Its window may be waiting for us right now, and this for the window.
        if (isStarted) await Task.WhenAny(Task.Run(win_sparkle_cleanup), Task.Delay(TimeSpan.FromSeconds(2)));
        if (installer is null) return;
        try
        {
            // It waits until this process is gone, and starts the app again after that.
            using var process = Process.Start(new ProcessStartInfo(installer)
            {
                UseShellExecute = true, Arguments = $"/SILENT {scope} /UPDATE={Environment.ProcessId}",
            });
        }
        catch (Win32Exception error)
        {
            Trace.TraceError($"Cannot install the update: {error}");
        }
    }

    private static string Metadata(string name) => Assembly.GetExecutingAssembly()
        .GetCustomAttributes<AssemblyMetadataAttribute>().FirstOrDefault(data => data.Key == name)?.Value ?? "";

    private static bool IsInstalledIn(RegistryHive hive)
    {
        try
        {
            using var root = RegistryKey.OpenBaseKey(hive, RegistryView.Registry64);
            using var key = root.OpenSubKey(uninstall);
            return key?.GetValue("InstallLocation") is string { Length: > 0 } folder && Path.TrimEndingDirectorySeparator(folder)
                .Equals(Path.TrimEndingDirectorySeparator(AppContext.BaseDirectory), StringComparison.OrdinalIgnoreCase);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or SecurityException)
        {
            return false;
        }
    }

    [UnmanagedCallersOnly]
    private static int MayExit()
    {
        var answer = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        current!.context.Post(async _ =>
        {
            try { answer.SetResult(await current.mayExit()); }
            catch (Exception error)
            {
                Trace.TraceError($"Cannot ask whether to exit: {error}");
                answer.SetResult(false);
            }
        }, null);
        return answer.Task.Result ? 1 : 0;
    }

    /// <summary>It would run the installer right away, while the app still has things to finish.</summary>
    [UnmanagedCallersOnly]
    private static unsafe int TakeInstaller(char* path)
    {
        var file = new string(path);
        // Only the installer itself is signed, and not what the feed says about it.
        if (!Installers.IsNewer(file, version))
        {
            Trace.TraceError($"What was downloaded as an update is not newer than {version}");
            return failed;
        }
        current!.installer = file;
        return 1;
    }

    [UnmanagedCallersOnly]
    private static void ExitNow() => current!.context.Post(_ => current.exit(), null);

    [LibraryImport("WinSparkle", StringMarshalling = StringMarshalling.Utf8)]
    private static partial void win_sparkle_set_registry_path(string path);

    [LibraryImport("WinSparkle", StringMarshalling = StringMarshalling.Utf16)]
    private static partial void win_sparkle_set_app_details(string company, string app, string version);

    [LibraryImport("WinSparkle", StringMarshalling = StringMarshalling.Utf8)]
    private static partial void win_sparkle_set_appcast_url(string url);

    [LibraryImport("WinSparkle", StringMarshalling = StringMarshalling.Utf8)]
    private static partial int win_sparkle_set_eddsa_public_key(string key);

    [LibraryImport("WinSparkle")]
    private static unsafe partial void win_sparkle_set_can_shutdown_callback(delegate* unmanaged<int> callback);

    [LibraryImport("WinSparkle")]
    private static unsafe partial void win_sparkle_set_user_run_installer_callback(delegate* unmanaged<char*, int> callback);

    [LibraryImport("WinSparkle")]
    private static unsafe partial void win_sparkle_set_shutdown_request_callback(delegate* unmanaged<void> callback);

    [LibraryImport("WinSparkle")]
    private static partial int win_sparkle_get_automatic_check_for_updates();

    [LibraryImport("WinSparkle")]
    private static partial void win_sparkle_set_automatic_check_for_updates(int state);

    [LibraryImport("WinSparkle")]
    private static partial void win_sparkle_init();

    [LibraryImport("WinSparkle")]
    private static partial void win_sparkle_cleanup();

    [LibraryImport("WinSparkle")]
    private static partial void win_sparkle_check_update_with_ui();
}
