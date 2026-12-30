using System.Reflection;
using Microsoft.UI.Composition.SystemBackdrops;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using StarportCore;
using Windows.Graphics;

namespace Starport;

/// <summary>Tabs, each showing one folder on one server, and what there is to do with them.</summary>
public sealed partial class MainWindow : Window
{
    private readonly App host;
    private readonly SharedContext app;
    private readonly TaskCompletionSource<XamlRoot> loaded = new();
    private readonly Flyout transfers = new() { Placement = FlyoutPlacementMode.BottomEdgeAlignedRight };
    private readonly DispatcherQueueTimer busyLater;
    private readonly TaskbarProgress taskbar;
    private RectInt32? normalPlace;
    private bool mayClose;
    private bool isAsking;

    internal nint Handle { get; }
    internal DialogQueue Dialogs { get; }

    internal MainWindow(App host, bool isEmpty)
    {
        (this.host, app) = (host, host.Context);
        Handle = WinRT.Interop.WindowNative.GetWindowHandle(this);
        taskbar = new(Handle);
        InitializeComponent();
        if (IsRightToLeft) Root.FlowDirection = FlowDirection.RightToLeft;
        Dialogs = new(() => loaded.Task);
        Root.Loaded += (_, _) =>
        {
            loaded.TrySetResult(Root.XamlRoot);
            // Its content is loaded a bit later.
            DispatcherQueue.TryEnqueue(DispatcherQueuePriority.Low, () => Selected?.FocusContent());
        };

        SetUpFrame();
        Place();
        Tools.Prepare(this);
        Servers.Prepare(this);
        SetUpSidebar();
        SetUpTabs();
        busyLater = DispatcherQueue.CreateTimer();
        busyLater.Interval = TimeSpan.FromMilliseconds(300);
        busyLater.IsRepeating = false;
        busyLater.Tick += (_, _) => Busy.IsActive = Selected?.IsBusy == true;

        transfers.FlyoutPresenterStyle = new Style(typeof(FlyoutPresenter))
        {
            BasedOn = (Style)Application.Current.Resources["DefaultFlyoutPresenterStyle"],
            Setters = { new Setter(Control.PaddingProperty, new Thickness(0)), new Setter(FrameworkElement.MaxWidthProperty, 420.0) },
        };
        transfers.Opening += (_, _) => transfers.Content = new ActivityList();
        transfers.Closed += (_, _) => transfers.Content = null;
        app.Transfers.Changed += ActivityChanged;
        app.Transfers.Progressed += ActivityChanged;
        app.Transfers.Failed += TransferFailed;
        app.Edits.Changed += ActivityChanged;
        app.Edits.Progressed += ActivityChanged;
        app.Drives.Changed += ActivityChanged;
        app.Drives.Progressed += ActivityChanged;
        ActivityChanged();

        Root.KeyDown += (_, key) =>
        {
            if (Commands.For(key.OriginalKey, isGlobal: true) is { } command) key.Handled = Run(command);
        };
        // The buttons on the side of a mouse.
        Root.AddHandler(UIElement.PointerPressedEvent, new PointerEventHandler((_, press) =>
        {
            var properties = press.GetCurrentPoint(Root).Properties;
            if (properties.IsXButton1Pressed) press.Handled = Run(Command.Back);
            if (properties.IsXButton2Pressed) press.Handled = Run(Command.Forward);
        }), handledEventsToo: true);

        AppWindow.Closing += (_, closing) =>
        {
            if (mayClose) return;
            closing.Cancel = true;
            TryClose();
        };
        Closed += (_, _) => CleanUp();
        if (!isEmpty) AddTab();
    }

    private void SetUpFrame()
    {
        AppWindow.SetIcon(App.IconFile);
        Logo.Source = new BitmapImage(new Uri(App.IconFile)) { DecodePixelWidth = 32 };
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(TitleArea);
        if (AppWindowTitleBar.IsCustomizationSupported()) AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
        if (MicaController.IsSupported()) SystemBackdrop = new MicaBackdrop { Kind = MicaKind.BaseAlt };
        // Windows 10 has nothing of the sort.
        else Root.Style = (Style)Application.Current.Resources["PlainWindowStyle"];
        Root.SizeChanged += (_, _) => FitTitle();
        AppWindow.Changed += (_, change) =>
        {
            if (AppWindow.Presenter is OverlappedPresenter { State: OverlappedPresenterState.Restored }
                && (change.DidPositionChange || change.DidSizeChange))
                normalPlace = new(AppWindow.Position.X, AppWindow.Position.Y, AppWindow.Size.Width, AppWindow.Size.Height);
        };
    }

    private double Scale => Root.XamlRoot?.RasterizationScale ?? 1;

    /// <summary>Keeps clear of the buttons that Windows draws, and leaves something to drag the window with.</summary>
    private void FitTitle() => TitleArea.MinWidth = Math.Max(AppWindow.TitleBar.RightInset, 138 * Scale) / Scale + 48;

    /// <summary>Where the last window was, or a bit beside it if it is still there.</summary>
    private void Place()
    {
        if (AppWindow.Presenter is OverlappedPresenter presenter)
        {
            var scale = Interop.GetDpiForWindow(Handle) / 96.0;
            presenter.PreferredMinimumWidth = (int)(520 * scale);
            presenter.PreferredMinimumHeight = (int)(360 * scale);
        }
        if (app.Preferences.Values.Window is not { } saved)
        {
            var scale = Interop.GetDpiForWindow(Handle) / 96.0;
            var screen = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
            var (width, height) = (Math.Min((int)(1100 * scale), screen.Width), Math.Min((int)(680 * scale), screen.Height));
            AppWindow.MoveAndResize(new(
                screen.X + (screen.Width - width) / 2, screen.Y + (screen.Height - height) / 2, width, height));
            return;
        }
        var place = new RectInt32(saved.X, saved.Y, saved.Width, saved.Height);
        const int step = 32;
        while (host.Windows.Any(other => other.AppWindow.Position == new PointInt32(place.X, place.Y)))
            (place.X, place.Y) = (place.X + step, place.Y + step);
        // Screens come and go.
        var area = DisplayArea.GetFromRect(place, DisplayAreaFallback.Nearest).WorkArea;
        place.Width = Math.Min(place.Width, area.Width);
        place.Height = Math.Min(place.Height, area.Height);
        place.X = Math.Clamp(place.X, area.X, area.X + area.Width - place.Width);
        place.Y = Math.Clamp(place.Y, area.Y, area.Y + area.Height - place.Height);
        AppWindow.MoveAndResize(place);
        normalPlace = place;
        if (saved.IsMaximized && host.Windows.Count == 0) (AppWindow.Presenter as OverlappedPresenter)?.Maximize();
    }

    private void SavePlace()
    {
        // One that never had any tabs was never seen, and one that lost them all was moved elsewhere.
        if (normalPlace is not { } place || Selected is null) return;
        var isMaximized = (AppWindow.Presenter as OverlappedPresenter)?.State == OverlappedPresenterState.Maximized;
        app.Preferences.Values = app.Preferences.Values with
        {
            Window = new(place.X, place.Y, place.Width, place.Height, isMaximized),
        };
    }

    internal void BringToFront()
    {
        if (AppWindow.Presenter is OverlappedPresenter { State: OverlappedPresenterState.Minimized } presenter) presenter.Restore();
        Activate();
        Interop.SetForegroundWindow(Handle);
    }

    private void SetUpSidebar()
    {
        var start = 0.0;
        SidebarEdge.Started += () => start = SidebarColumn.ActualWidth;
        SidebarEdge.Moved += distance => SidebarColumn.Width = new(Math.Clamp(start + distance, 140, 400));
        SidebarEdge.Ended += () => app.Preferences.Values = app.Preferences.Values with { SidebarWidth = SidebarColumn.Width.Value };
        app.Preferences.Changed += ShowSidebar;
        ShowSidebar();
    }

    private void ShowSidebar()
    {
        var values = app.Preferences.Values;
        Servers.Visibility = SidebarEdge.Visibility = values.IsSidebarHidden ? Visibility.Collapsed : Visibility.Visible;
        SidebarColumn.Width = new(values.IsSidebarHidden ? 0 : values.SidebarWidth);
    }

    /// <summary>Without a folder, wherever the server starts.</summary>
    internal void Open(SavedServer server, RemotePath? folder = null)
    {
        var tab = Selected ?? AddTab();
        var isThere = folder is not null && tab.Browser.IsReady && tab.Browser.Folder == folder
            && tab.Browser.Connection?.Server.Id == server.Id;
        if (!isThere) tab.Browser.Open(server, folder);
        tab.FocusContent();
    }

    /// <summary>For small changes to files of our own.</summary>
    internal void Try(Action change)
    {
        try { change(); }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            app.Interface.Tell(Say("Your changes couldn't be saved"), error.Message, Selected?.Browser.Connection);
        }
    }

    private void Connect() => AskForServer(null, isEditing: false);
    internal void Connect(SavedServer initial, BrowserView? target = null) =>
        AskForServer(initial, isEditing: false, target);
    internal void EditServer(SavedServer server) => AskForServer(server, isEditing: true);

    private async void AskForServer(SavedServer? initial, bool isEditing, BrowserView? target = null)
    {
        var answer = await Dialogs.Show(
            show => ServerDialog.Show(initial, isEditing, AppWindow.Id, show), null, default);
        if (answer is not var (server, keep)) return;
        if (keep)
        {
            if (!await app.MayChangeServer(server.Id, server))
            {
                // With what was entered, which may have been a lot.
                AskForServer(server, isEditing, target);
                return;
            }
            Try(() => app.Servers.Save(server));
        }
        if (!isEditing)
        {
            var tab = target is not null && Views.Contains(target) ? target : Selected ?? AddTab();
            tab.Browser.Open(server);
            tab.FocusContent();
        }
        else if (Selected?.Browser.Location?.Server.Id == server.Id) Open(server);
    }

    /// <summary>Or sets up a new one.</summary>
    internal async void EditTunnel(SavedTunnel? tunnel) => await Dialogs.Show(async show =>
    {
        await TunnelDialog.Show(tunnel, show);
        return true;
    }, false, default);

    private async void ImportBookmarks()
    {
        var chosen = await Dialogs.Show(show => ImportDialog.Show(app.Servers, AppWindow.Id, show), [], default);
        if (chosen.Count > 0) Try(() => app.Servers.Import(chosen));
    }

    /// <summary>While it is open.</summary>
    private SyncDialog? syncDialog;

    /// <summary>Whether files are on their way. If so, says that this has to end before the window can close.</summary>
    internal bool IsHeldBySync => syncDialog?.HoldsWindow() == true;

    private async void Synchronize()
    {
        if (Selected is not { } tab || SyncPlace.Of(tab.Browser) is not { } place) return;
        // What other tabs show is most likely what it should be the same as.
        var others = host.Windows.SelectMany(window => window.Views).Select(view => SyncPlace.Of(view.Browser))
            .OfType<SyncPlace>().Where(other => other != place).Distinct().ToList();
        var sync = new FolderSync(place, others, app);
        if (syncDialog is not null) return;
        syncDialog = new(sync, AppWindow.Id, app);
        try { await syncDialog.Show(Dialogs); }
        finally { syncDialog = null; }
    }

    internal void ShowTransfers()
    {
        if (!transfers.IsOpen && Tools.TransfersButton.XamlRoot is not null) transfers.ShowAt(Tools.TransfersButton);
    }

    private void ActivityChanged()
    {
        var summary = ActivitySummary.Of(app);
        Tools.Show(summary);
        taskbar.Show(summary);
    }

    private void TransferFailed(Transfer transfer)
    {
        if (transfer.Connection is not { } connection || connection != Selected?.Browser.Connection) return;
        if (Interop.GetForegroundWindow() != Handle) Interop.Flash(Handle);
        // Otherwise the user is about to be asked whether to enter sudo mode.
        else if (transfer.Denied.Count == 0 || !connection.CanElevate) ShowTransfers();
    }

    internal bool IsPossible(Command command) => command switch
    {
        Command.NextTab or Command.PreviousTab => Tabs.TabItems.Count > 1,
        Command.EditAddress or Command.Connect or Command.ImportBookmarks or Command.NewTunnel or Command.Transfers
            or Command.Sidebar or Command.HiddenFiles or Command.FoldersOnTop or Command.Compact or Command.NewTab
            or Command.NewWindow or Command.CloseTab
            or Command.Settings or Command.About => true,
        Command.CheckForUpdates => host.CanCheckForUpdates,
        _ => Selected?.IsPossible(command) == true,
    };

    /// <summary>Returns whether there was anything to do.</summary>
    internal bool Run(Command command)
    {
        // Escape means one thing after the other.
        if (command == Command.Stop && !IsPossible(command))
        {
            if (Selected is not { } tab) return false;
            if (tab.Files.SearchText.Length > 0) Tools.ClearSearch();
            else tab.List.ClearSelection();
            return true;
        }
        if (!IsPossible(command)) return false;
        var (values, settings) = (app.Preferences.Values, app.Preferences.Settings);
        switch (command)
        {
            case Command.EditAddress: Tools.EditAddress(); break;
            case Command.Search: Tools.FocusSearch(); break;
            case Command.Connect: Connect(); break;
            case Command.ImportBookmarks: ImportBookmarks(); break;
            case Command.NewTunnel: EditTunnel(null); break;
            case Command.Synchronize: Synchronize(); break;
            case Command.Transfers:
                if (transfers.IsOpen) transfers.Hide();
                else ShowTransfers();
                break;
            case Command.Sidebar: app.Preferences.Values = values with { IsSidebarHidden = !values.IsSidebarHidden }; break;
            case Command.HiddenFiles: app.Preferences.Change(new SettingChange.ShowHiddenFiles(!settings.ShowHiddenFiles)); break;
            case Command.FoldersOnTop: app.Preferences.Change(new SettingChange.FoldersOnTop(!settings.FoldersOnTop)); break;
            case Command.Compact: app.Preferences.Values = values with { IsCompact = !values.IsCompact }; break;
            case Command.NewTab: AddTab().FocusContent(); break;
            case Command.NewWindow: host.OpenWindow().Activate(); break;
            case Command.CloseTab: CloseTab(Selected); break;
            case Command.NextTab: SwitchTab(1); break;
            case Command.PreviousTab: SwitchTab(-1); break;
            case Command.Settings: host.ShowSettings(); break;
            case Command.CheckForUpdates: host.CheckForUpdates(); break;
            case Command.About: ShowAbout(); break;
            default: Selected!.Run(command); break;
        }
        return true;
    }

    internal void SearchEnded(BrowserView view)
    {
        if (view == Selected) Tools.ClearSearch();
    }

    internal async void ShowInExplorer(Connection connection, RemotePath? folder = null, IReadOnlyList<RemotePath>? files = null) =>
        await app.Interface.Try(Say($"“{connection.Server.Title}” couldn't be shown in File Explorer"), connection,
            () => app.Drives.Show(connection, folder, files));

    /// <summary>Works without a connection as well, as <c>ssh</c> makes its own.</summary>
    internal async void OpenShell(SavedServer server) =>
        await app.Interface.Try(Say("The SSH session couldn't be opened"), app.Connections.Find(server.Id), () =>
        {
            Terminals.Open(server, app);
            return Task.CompletedTask;
        });

    private void ShowAbout()
    {
        var version = Assembly.GetExecutingAssembly().GetName().Version?.ToString(3);
        app.Interface.Ask(new(
            Say($"Starport {version}"),
            Say("Free client for SFTP, FTP, WebDAV and more\n"))
            {
                Cancel = Say("Close"), Link = (Driver.Notice, Driver.Site),
            }, Selected?.Browser.Connection).Forget();
    }

    internal async void TryClose()
    {
        if (isAsking) return;
        isAsking = true;
        mayClose = await host.MayClose(this);
        isAsking = false;
        if (mayClose) Close();
    }

    private void CleanUp()
    {
        SavePlace();
        Dialogs.Close();
        app.Preferences.Changed -= ShowSidebar;
        app.Transfers.Changed -= ActivityChanged;
        app.Transfers.Progressed -= ActivityChanged;
        app.Transfers.Failed -= TransferFailed;
        app.Edits.Changed -= ActivityChanged;
        app.Edits.Progressed -= ActivityChanged;
        app.Drives.Changed -= ActivityChanged;
        app.Drives.Progressed -= ActivityChanged;
        Servers.Close();
        foreach (var view in Views) view.Close();
    }
}
