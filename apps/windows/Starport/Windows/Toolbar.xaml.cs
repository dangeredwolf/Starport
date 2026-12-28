using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Windows.System;

namespace Starport;

/// <summary>Acts on the tab that is shown.</summary>
public sealed partial class Toolbar : UserControl
{
    /// <summary>The less there is space for, the earlier its text goes.</summary>
    private readonly List<(Command Command, Button Button, TextBlock Text)> buttons = [];
    private MainWindow window = null!;
    private BrowserView? view;
    private bool isUpdating;

    public Toolbar() => InitializeComponent();

    internal void Prepare(MainWindow window)
    {
        this.window = window;
        foreach (var (command, button) in new[]
            { (Command.Sidebar, Sidebar), (Command.Back, Back), (Command.Forward, Forward), (Command.Up, Up), (Command.Refresh, Refresh) })
        {
            button.Content = new FontIcon { Glyph = command.Info().Glyph, FontSize = 16 };
            command.Describe(button);
            button.Click += (_, _) => window.Run(command == Command.Refresh ? RefreshCommand : command);
        }

        Add(Command.NewFolder, Say("New folder"));
        Items.Children.Add(MakeUploadButton());
        Add(Command.Download, Say("Download"));
        Items.Children.Add(new AppBarSeparator());
        Add(Command.Rename, null);
        Add(Command.CopyPath, null);
        Add(Command.Delete, null);
        Items.Children.Add(new AppBarSeparator());
        Items.Children.Add(MakeMenuButton(Say("View"), "\uE890", menu =>
        {
            Menus.AddView(menu.Items, window);
            menu.Items.Add(new MenuFlyoutSeparator());
            var sort = new MenuFlyoutSubItem { Text = Say("Sort by") };
            Menus.AddSorting(sort.Items);
            menu.Items.Add(sort);
        }));
        Items.Children.Add(MakeMenuButton(Say("More"), "\uE712", isShort: true, fill: menu =>
        {
            foreach (var command in new[] { Command.NewTab, Command.NewWindow, Command.Connect, Command.ImportBookmarks, Command.NewTunnel, Command.Disconnect, Command.Home })
                menu.Items.Add(command.MenuItem(window));
            menu.Items.Add(new MenuFlyoutSeparator());
            if (window.IsPossible(Command.NewSymlink)) menu.Items.Add(Command.NewSymlink.MenuItem(window));
            if (window.IsPossible(Command.NewVault)) menu.Items.Add(Command.NewVault.MenuItem(window));
            if (window.IsPossible(Command.LockVault)) menu.Items.Add(Command.LockVault.MenuItem(window));
            if (view is { } tab && tab.Browser.Connection is { } connection && (connection.OffersSudo || connection.Ordinary != null))
            {
                var sudo = new MenuFlyoutItem { Text = connection.Ordinary == null ? Say("Enter sudo mode…") : Say("Exit sudo mode") };
                sudo.Click += (_, _) => tab.ToggleSudo();
                menu.Items.Add(sudo);
            }
            if (window.IsPossible(Command.OpenShell)) menu.Items.Add(Command.OpenShell.MenuItem(window));
            menu.Items.Add(Command.Synchronize.MenuItem(window));
            menu.Items.Add(Command.ShowInExplorer.MenuItem(window));
            menu.Items.Add(new MenuFlyoutSeparator());
            menu.Items.Add(Command.Settings.MenuItem(window));
            if (App.Current.CanCheckForUpdates) menu.Items.Add(Command.CheckForUpdates.MenuItem(window));
            menu.Items.Add(Command.About.MenuItem(window));
        }));

        Command.Transfers.Describe(Transfers);
        TransfersText.Text = Command.Transfers.Info().Title;
        Search.PlaceholderText = Say("Search");
        AutomationProperties.SetName(Search, Say("Search"));
        Transfers.Click += (_, _) => window.Run(Command.Transfers);
        ToolTipService.SetToolTip(Search, Command.Search.Info().ToolTip);
        Search.TextChanged += (_, _) =>
        {
            if (!isUpdating && view is not null) view.Files.SearchText = Search.Text;
        };
        Search.KeyDown += (_, key) =>
        {
            if (key.Key == VirtualKey.Escape) Search.Text = "";
            else if (key.Key is not (VirtualKey.Enter or VirtualKey.Down)) return;
            view?.FocusContent();
            key.Handled = true;
        };
        SizeChanged += (_, size) => Fit(size.NewSize.Width);
    }

    private void Add(Command command, string? text)
    {
        var button = MakeButton(command.Info().Glyph!, text, out var label);
        command.Describe(button);
        button.Click += (_, _) => window.Run(command);
        buttons.Add((command, button, label));
        Items.Children.Add(button);
    }

    private static Button MakeButton(string glyph, string? text, out TextBlock label, bool hasMenu = false)
    {
        var content = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        content.Children.Add(new FontIcon { Glyph = glyph, FontSize = 16 });
        label = new TextBlock { Text = text ?? "", Visibility = text is null ? Visibility.Collapsed : Visibility.Visible };
        content.Children.Add(label);
        if (hasMenu) content.Children.Add(new FontIcon { Glyph = "\uE70D", FontSize = 8, Margin = new(-2, 2, 0, 0) });
        return new()
        {
            Content = content, Padding = new(10, 0, 10, 0), Style = (Style)Application.Current.Resources["ToolbarButton"],
        };
    }

    private Button MakeUploadButton()
    {
        var button = MakeMenuButton(Say("Upload"), "\uE898", menu =>
        {
            menu.Items.Add(Command.Upload.MenuItem(window, Say("Files…")));
            menu.Items.Add(Command.UploadFolder.MenuItem(window, Say("Folder…")));
        });
        buttons.Add((Command.Upload, button, (TextBlock)((StackPanel)button.Content).Children[1]));
        return button;
    }

    private static Button MakeMenuButton(string text, string glyph, Action<MenuFlyout> fill, bool isShort = false)
    {
        var button = MakeButton(glyph, isShort ? null : text, out _, hasMenu: !isShort);
        AutomationProperties.SetName(button, text);
        ToolTipService.SetToolTip(button, text);
        var menu = new MenuFlyout { Placement = FlyoutPlacementMode.BottomEdgeAlignedLeft };
        menu.Opening += (_, _) =>
        {
            menu.Items.Clear();
            fill(menu);
        };
        // It does not open without anything in it.
        menu.Items.Add(new MenuFlyoutSeparator());
        button.Flyout = menu;
        return button;
    }

    private void Fit(double width)
    {
        Search.Width = width < 640 ? 120 : 200;
        const double enoughForText = 660;
        foreach (var (_, _, text) in buttons)
            text.Visibility = text.Text.Length > 0 && width >= enoughForText ? Visibility.Visible : Visibility.Collapsed;
        TransfersText.Visibility = width >= enoughForText ? Visibility.Visible : Visibility.Collapsed;
        Progress.MinWidth = 24;
    }

    internal void Show(BrowserView view)
    {
        isUpdating = true;
        if (this.view != view) Search.Text = view.Files.SearchText;
        this.view = view;
        isUpdating = false;
        Search.PlaceholderText = view.Browser.IsReady ? Say($"Search {view.Title}") : Say("Search");
        Address.Show(view);
        UpdateButtons();
    }

    private Command RefreshCommand => view?.Browser.IsLoading == true ? Command.Stop : Command.Refresh;

    internal void UpdateButtons()
    {
        if (view is null) return;
        Back.IsEnabled = view.IsPossible(Command.Back);
        Forward.IsEnabled = view.IsPossible(Command.Forward);
        Up.IsEnabled = view.IsPossible(Command.Up);
        var refresh = RefreshCommand;
        Refresh.IsEnabled = view.IsPossible(refresh);
        ((FontIcon)Refresh.Content).Glyph = refresh.Info().Glyph;
        refresh.Describe(Refresh);
        foreach (var (command, button, _) in buttons) button.IsEnabled = view.IsPossible(command);
    }

    internal void EditAddress() => Address.Edit();

    internal void FocusSearch()
    {
        Search.Focus(FocusState.Programmatic);
        Search.SelectAll();
    }

    internal void ClearSearch() => Search.Text = "";

    internal FrameworkElement TransfersButton => Transfers;

    internal void Show(ActivitySummary summary)
    {
        Trouble.Visibility = summary.HasProblems ? Visibility.Visible : Visibility.Collapsed;
        Progress.Visibility = summary.Active > 0 ? Visibility.Visible : Visibility.Collapsed;
        Progress.Value = summary.Progress;
        AutomationProperties.SetItemStatus(
            Transfers, summary.Active > 0 ? Say(summary.Active, $"{summary.Active} active", $"{summary.Active} active") : summary.HasProblems ? Say("Problems") : "");
    }
}
