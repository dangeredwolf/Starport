using System.Net.NetworkInformation;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.Windows.AppLifecycle;
using Microsoft.Windows.Storage.Pickers;
using Microsoft.Windows.System.Power;
using StarportCore;
using Windows.Security.Credentials.UI;

namespace Starport;

/// <summary>Every window, and what is left of the app when there are none.</summary>
public sealed partial class App : Application, IUserInterface
{
    private readonly LaunchArguments launch;
    private readonly SynchronizationContext context = SynchronizationContext.Current!;
    /// <summary>The one used last comes first.</summary>
    private readonly List<MainWindow> windows = [];
    private MainWindow? spare;
    private readonly Notices notices = new();
    private TrayIcon? tray;
    private SettingsWindow? settings;
    /// <summary>Only in apps that get any.</summary>
    private Updates? updates;
    private bool hasExplainedTray;
    private bool isExiting;
    /// <summary>The user chose to exit, and not only to close the last window.</summary>
    private bool wantsToExit;
    private int networkChanges;

    internal static new App Current => (App)Application.Current;
    internal static string IconFile => Path.Combine(AppContext.BaseDirectory, "Assets", "Starport.ico");

    internal SharedContext Context { get; }
    internal ColumnLayout Columns { get; }
    internal IReadOnlyList<MainWindow> Windows => windows;

    internal App(LaunchArguments launch)
    {
        this.launch = launch;
        InitializeComponent();
        var folder = launch.SupportFolder
            ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Starport");
        Context = new(folder, this, new CredentialManager(), launch.SshConfig);
        Columns = new(Context.Preferences);
        UnhandledException += (_, error) => Record(error.Exception);
        // Windows come and go, and files that are open elsewhere may still be saved after the last one.
        DispatcherShutdownMode = DispatcherShutdownMode.OnExplicitShutdown;
    }

    /// <summary>Otherwise there would be nothing at all to go by.</summary>
    internal void Record(Exception error)
    {
        try { File.AppendAllText(Path.Combine(Context.Folder, "Crashes.txt"), $"{DateTimeOffset.Now:u}\n{error}\n\n"); }
        catch (Exception problem) when (problem is IOException or UnauthorizedAccessException) { }
    }

    protected override void OnLaunched(LaunchActivatedEventArgs _)
    {
        AppInstance.GetCurrent().Activated += (_, activation) =>
        {
            var arguments = LaunchArguments.From(activation);
            context.Post(_ => Open(arguments), null);
        };
        // Whoever only tries things does not want them to happen every day.
        if (launch.SupportFolder is null) Startup.Reconcile(Context.Preferences);
        Context.Preferences.Changed += PreferencesChanged;
        UpdateTray();
        if (launch.SupportFolder is null && Updates.AreAvailable) updates = new(MayExitForUpdate, ExitForUpdate);
        Open(launch);
        WatchComputer();

        Context.Edits.Complained += edit =>
        {
            if (IsInFront) return;
            var (title, detail) = edit.Describe();
            if (!notices.Show(IdOf(edit), title, detail)) tray?.Say(title, detail);
        };
        Context.Edits.Resolved += edit => notices.Remove(IdOf(edit));
        Context.Drives.Complained += status =>
        {
            if (IsInFront) return;
            var (title, detail) = status.Describe();
            if (!notices.Show(status.Id, title, detail)) tray?.Say(title, detail);
        };
        Context.Drives.Resolved += status => notices.Remove(status.Id);
        Context.Drives.IsShown = connection => windows.Any(window => window.Shows(connection));
        Context.Transfers.Finished += TellAbout;
        Context.Transfers.Failed += TellAbout;
        notices.Clicked += id =>
        {
            Show();
            if (Context.Edits.Edits.FirstOrDefault(edit => IdOf(edit) == id) is { NeedsDecision: true } edit) edit.Ask().Forget();
            else if (Context.Drives.Statuses.FirstOrDefault(status => status.Id == id) is DriveStatus.Stuck stuck)
                Context.Drives.Ask(stuck).Forget();
            else windows.FirstOrDefault()?.ShowTransfers();
        };
        // What was saved while offline, or shortly before the app was closed.
        Context.Edits.Restore();
        Context.Drives.Start();
        Context.Tunnels.StartWanted();
        Task.Run(() => DragOut.CleanUp(Context)).Forget();
    }

    private static string IdOf(Edit edit) => Path.GetFileName(edit.Folder);

    /// <summary>The user may have moved on to something else by the time a transfer is done.</summary>
    private void TellAbout(Transfer transfer)
    {
        if (IsInFront || isExiting || !Context.Preferences.Settings.NotifyWhenDone
            || transfer.Problems.Count == 0 && !Context.Preferences.IsWorthTelling(transfer.Time)) return;
        var (title, detail) = Activity.Describe(transfer);
        if (!notices.Show($"{Guid.NewGuid()}", title, detail)) tray?.Say(title, detail);
    }

    private void PreferencesChanged()
    {
        if (launch.SupportFolder is null) Startup.Update(Context.Preferences);
        if (!isExiting) UpdateTray();
    }

    private void Open(LaunchArguments arguments)
    {
        if (arguments.Addresses.Count == 0)
        {
            // There is an icon to open one with.
            if (arguments.IsInBackground && StaysInBackground) return;
            // Starting it again is how people ask for another window.
            OpenWindow().Activate();
            return;
        }
        // Those that ask about a server look idle until there is an answer.
        List<BrowserView> asking = [];
        foreach (var address in arguments.Addresses)
        {
            if (SavedServer.FromAddress(address) is not { } server) continue;
            var window = windows.FirstOrDefault() ?? OpenWindow();
            var tab = window.Selected is { Browser.State: BrowserState.Empty } idle && !asking.Contains(idle)
                ? idle : window.AddTab();
            window.BringToFront();
            if (tab.Browser.OpenLink(server)) continue;
            asking.Add(tab);
            window.Connect(server, tab);
        }
        if (windows.Count == 0) OpenWindow().Activate();
    }

    /// <summary>Dead connections look fine until somebody tries to use them.</summary>
    private void WatchComputer()
    {
        NetworkChange.NetworkAddressChanged += (_, _) => Changed();
        PowerManager.SystemSuspendStatusChanged += (_, _) =>
        {
            if (PowerManager.SystemSuspendStatus is SystemSuspendStatus.AutoResume or SystemSuspendStatus.ManualResume)
                Changed();
        };

        // These come in groups. Only the last one says that things have settled.
        void Changed()
        {
            var change = Interlocked.Increment(ref networkChanges);
            context.Post(async _ =>
            {
                await Task.Delay(500);
                if (change == networkChanges) Context.OnNetworkChanged();
            }, null);
        }
    }

    internal MainWindow OpenWindow()
    {
        var window = new MainWindow(this, isEmpty: false);
        Add(window);
        return window;
    }

    /// <summary>
    /// Out of sight and without tabs, for one that may be dragged out of its window. It has to be
    /// there as soon as the mouse goes down on a tab, which mostly comes to nothing.
    /// </summary>
    internal MainWindow SpareWindow => spare ??= new(this, isEmpty: true);

    /// <summary>For when it was given a tab, and is a window like all others.</summary>
    internal void TakeSpare(MainWindow window)
    {
        if (window != spare) return;
        spare = null;
        Add(window);
    }

    private void Add(MainWindow window)
    {
        windows.Insert(0, window);
        UpdateTray();
        updates?.Start();
        window.Activated += (_, activation) =>
        {
            if (activation.WindowActivationState == WindowActivationState.Deactivated) return;
            windows.Remove(window);
            windows.Insert(0, window);
        };
        window.Closed += (_, _) =>
        {
            windows.Remove(window);
            if (windows.Count == 0 && !isExiting) StayOrExit();
        };
    }

    internal void ShowSettings()
    {
        if (settings is null)
        {
            settings = new(Context, updates);
            settings.Closed += (_, _) =>
            {
                settings = null;
                // It may have been the last of them.
                if (windows.Count == 0 && !isExiting) StayOrExit();
            };
        }
        settings.BringToFront();
    }

    private void Show() => (windows.FirstOrDefault() ?? OpenWindow()).BringToFront();

    private bool IsInFront
    {
        get
        {
            var front = Interop.GetForegroundWindow();
            return settings?.Handle == front || windows.Any(window => window.Handle == front);
        }
    }

    /// <summary>Whether the user wants the icon to be there all the time, and the app with it.</summary>
    private bool StaysInBackground => Context.Preferences.Settings.StayInBackground;

    /// <summary>Whether closing the last window would take something away.</summary>
    private bool IsNeeded =>
        Context.Transfers.WouldBeLost > 0 || Context.Syncs > 0 ||
        Context.Drives.IsInUse || Context.Tunnels.AreInUse || Context.Edits.Edits.Any(edit => edit.IsInUse);

    private void UpdateTray()
    {
        var tip = StaysInBackground ? "Starport"
            : windows.Count > 0 || !IsNeeded ? null
            : Context.Drives.IsInUse ? Say("Starport – shows your servers in File Explorer")
            : Context.Tunnels.AreInUse ? Say("Starport – keeps your SSH tunnels open")
            : Context.Transfers.WouldBeLost > 0 || Context.Syncs > 0 ? Say("Starport – transferring files")
            : Say("Starport – uploads files when you save them");
        if (tray?.Tip == tip) return;
        tray?.Dispose();
        tray = tip is null ? null : new(tip, TrayMenu);
    }

    private IReadOnlyList<TrayItem?> TrayMenu()
    {
        List<TrayItem?> items = [new(Say("Open Starport"), Show), null];
        // More than that are easier to find in a window.
        const int most = 12;
        foreach (var server in Context.Servers.Servers.Take(most))
            items.Add(new(server.Title, () => Show(server), Context.Connections.Find(server.Id)?.IsEstablished == true));
        if (items.Count > 2) items.Add(null);
        if (updates is not null) items.Add(new(Say("Check for updates…"), updates.Check));
        items.Add(new(Say("Settings"), ShowSettings));
        items.Add(new(Say("Exit"), ExitFromTray));
        return items;
    }

    /// <summary>Unless a window shows the server already.</summary>
    private void Show(SavedServer server)
    {
        var window = windows.FirstOrDefault(window => Context.Connections.Find(server.Id) is { } known && window.Shows(known));
        if (window is null)
        {
            window = windows.FirstOrDefault() ?? OpenWindow();
            var tab = window.Selected is { Browser.State: BrowserState.Empty } idle ? idle : window.AddTab();
            tab.Browser.Open(server);
        }
        window.BringToFront();
    }

    /// <summary>
    /// The window to do something about a connection in. Opens one if all are closed, as there may
    /// still be files to upload that are open in other apps.
    /// </summary>
    private MainWindow WindowFor(Connection? connection)
    {
        var window = windows.FirstOrDefault(window => connection is not null && window.Shows(connection))
            ?? windows.FirstOrDefault();
        if (window is null)
        {
            window = OpenWindow();
            window.Activate();
        }
        return window;
    }

    public Task<Answer> Ask(Question question, Connection? connection, CancellationToken cancellation = default)
    {
        var window = WindowFor(connection);
        if (window.Handle != Interop.GetForegroundWindow()) Interop.Flash(window.Handle);
        return window.Dialogs.Ask(question, cancellation);
    }

    public async Task<Presence> ConfirmPresence(
        string reason, Connection? connection, CancellationToken cancellation = default)
    {
        try
        {
            switch (await UserConsentVerifier.CheckAvailabilityAsync())
            {
                case UserConsentVerifierAvailability.Available: break;
                case UserConsentVerifierAvailability.DeviceBusy: return Presence.Declined;
                default: return Presence.Unavailable;
            }
            cancellation.ThrowIfCancellationRequested();
            // Before Windows 11, it cannot be told which window this is about.
            var result = await (OperatingSystem.IsWindowsVersionAtLeast(10, 0, 22000)
                ? UserConsentVerifierInterop.RequestVerificationForWindowAsync(WindowFor(connection).Handle, reason)
                : UserConsentVerifier.RequestVerificationAsync(reason)).AsTask(cancellation);
            return result switch
            {
                UserConsentVerificationResult.Verified => Presence.Confirmed,
                UserConsentVerificationResult.DeviceNotPresent or UserConsentVerificationResult.NotConfiguredForUser
                    or UserConsentVerificationResult.DisabledByPolicy => Presence.Unavailable,
                _ => Presence.Declined,
            };
        }
        catch (OperationCanceledException)
        {
            return Presence.Declined;
        }
        catch (Exception error)
        {
            Record(error);
            return Presence.Unavailable;
        }
    }

    public Task<ModeEdit?> ShowProperties(FileProperties properties, Connection? connection) =>
        WindowFor(connection).Dialogs.Show(show => PropertiesDialog.Show(properties, show), null, default);

    public Task ShowHashes(string title, Hashing hashing, Connection? connection) =>
        WindowFor(connection).Dialogs.Show(show => HashDialog.Show(title, hashing, show), false, default);

    public async Task<string?> AskWhereToSave(string name, Connection? connection)
    {
        var extension = Path.GetExtension(name);
        var type = extension.TrimStart('.').ToUpperInvariant();
        var picker = new FileSavePicker(WindowFor(connection).AppWindow.Id) { SuggestedFileName = name };
        // It wants to know at least one.
        picker.FileTypeChoices.Add(
            type.Length > 0 ? Say($"{type} File") : Say("File"),
            [extension.Length > 1 ? extension : "."]);
        return (await picker.PickSaveFileAsync())?.Path;
    }

    public async Task<Connection?> EnterSudo(Connection ordinary, string task, bool opensTab = false)
    {
        var view = windows.Select(window => window.TabUsing(ordinary)).FirstOrDefault(view => view is not null);
        if (view is null)
        {
            if (!opensTab) return null;
            view = WindowFor(ordinary).AddTab();
            view.Browser.Open(ordinary.Server);
        }
        if (view.Window.Handle != Interop.GetForegroundWindow()) Interop.Flash(view.Window.Handle);
        return await view.Browser.EnterSudo(ordinary, task);
    }

    /// <summary>Whether the last window may close. Asks if something would be left undone.</summary>
    internal async Task<bool> MayClose(MainWindow window)
    {
        if (isExiting) return true;
        if (window.IsHeldBySync)
        {
            wantsToExit = false;
            return false;
        }
        if (windows.Count > 1 && !wantsToExit) return true;
        // Drives stay without a window, and go on with their uploads.
        if (!wantsToExit && (StaysInBackground || WarningFor(Context.Drives.IsInUse ? [] : Context.Drives.Unsent) is null))
            return true;
        if (WarningFor(Context.Drives.Unsent) is { } warning)
        {
            var answer = await window.Dialogs.Show(
                root => QuestionDialog.Show(warning, root, default), Answer.Cancelled, default);
            wantsToExit = false;
            if (answer.Choice is null) return false;
        }
        isExiting = true;
        // Before the windows let go of the servers, as that would be a reason to wait.
        var ending = Context.Transfers.Stop();
        foreach (var other in windows.Where(other => other != window).ToList()) other.Close();
        window.AppWindow.Hide();
        await ending;
        Exit();
        return true;
    }

    private Question? WarningFor(IReadOnlyList<string> onDrives) => QuitWarning.For(
        Context.Transfers.WouldBeLost + Context.Syncs, [.. Context.Edits.Unsent.Select(edit => edit.Name), .. onDrives]);

    /// <summary>After the last window was closed.</summary>
    private void StayOrExit()
    {
        if (settings is not null) return;
        spare?.Close();
        spare = null;
        if (!StaysInBackground && !IsNeeded)
        {
            Exit();
            return;
        }
        UpdateTray();
        // Whoever has asked for it knows.
        if (hasExplainedTray || StaysInBackground) return;
        hasExplainedTray = true;
        tray?.Say(
            Say("Starport is still here"),
            Context.Drives.IsInUse
                ? Say("Your servers are still available in File Explorer. To disconnect them all, right-click this icon and choose Exit.")
                : Context.Tunnels.AreInUse
                ? Say("Your SSH tunnels are still open. To disconnect them all, right-click this icon and choose Exit.")
                : Context.Transfers.WouldBeLost > 0 || Context.Syncs > 0
                ? Say("Starport is still transferring files.")
                : Say("Files from your servers may still be open in other apps. Starport uploads them when you save."));
    }

    private void ExitFromTray()
    {
        // Its window is the place to ask.
        if (WarningFor(Context.Drives.Unsent) is null)
        {
            CloseAllAndExit();
            return;
        }
        wantsToExit = true;
        var window = windows.FirstOrDefault() ?? OpenWindow();
        window.BringToFront();
        window.TryClose();
    }

    private void CloseAllAndExit()
    {
        isExiting = true;
        Context.Transfers.Stop().Forget();
        // They remember where they were.
        foreach (var open in windows.ToList()) open.Close();
        Exit();
    }

    internal bool CanCheckForUpdates => updates is not null;

    internal void CheckForUpdates() => updates?.Check();

    /// <summary>The user has already said that they want the update, so this is only about what they may have forgotten.</summary>
    private async Task<bool> MayExitForUpdate()
    {
        if (isExiting) return false;
        return WarningFor(Context.Drives.Unsent) is not { } warning || (await Ask(warning, null)).Choice is not null;
    }

    private async void ExitForUpdate()
    {
        if (isExiting) return;
        isExiting = true;
        await Context.Transfers.Stop();
        CloseAllAndExit();
    }

    private new async void Exit()
    {
        isExiting = true;
        settings?.Close();
        // Whoever starts it again from now on gets a new one.
        AppInstance.GetCurrent().UnregisterKey();
        Context.Edits.Stop();
        tray?.Dispose();
        notices.Dispose();
        await Context.Transfers.Stop();
        // They write down what they have done.
        await Task.WhenAny(Context.StopSyncs(), Task.Delay(TimeSpan.FromSeconds(3)));
        // So that the ports on the servers are free again.
        await Task.WhenAny(Context.Tunnels.StopAll(), Task.Delay(TimeSpan.FromSeconds(3)));
        // Apps may still use files there. But that is no reason to stay forever.
        if (Context.Drives.Stop() is { } ending) await Task.WhenAny(ending, Task.Delay(TimeSpan.FromSeconds(8)));
        if (updates is not null) await updates.Stop();
        base.Exit();
    }
}
