using System.Collections.ObjectModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using StarportCore;

namespace Starport;

/// <summary>A server and whether it is in use, or a folder that is pinned there.</summary>
public sealed partial record SidebarItem
{
    internal SavedServer Server { get; }
    internal bool IsConnected { get; }
    internal RemotePath? Folder { get; }

    internal SidebarItem(SavedServer server, bool isConnected, RemotePath? folder = null) =>
        (Server, IsConnected, Folder) = (server, isConnected, folder);

    public string Title => Folder?.DisplayName ?? Server.Title;
    /// <summary>The name can be cut off, and does not say where the server or the folder is.</summary>
    public string ToolTip => Folder is not null ? $"{Folder.Text}\n{Server.Title}"
        : Server.Subtitle == Title ? Title : $"{Title}\n{Server.Subtitle}";
    public string Glyph => Folder is not null ? "\uE8B7" : Server.Glyph;
    public Style? IconStyle => Folder is not null ? null : IconStyles.Of(Server);
    /// <summary>Folders are below the name of their server.</summary>
    public Thickness Indentation => new(Folder is null ? 0 : 28, 0, 0, 0);
    public string DisconnectToolTip => Say("Disconnect");
    public string DisconnectTitle => Say($"Disconnect from {Title}");
    public Visibility DisconnectVisibility =>
        IsConnected && Folder is null ? Visibility.Visible : Visibility.Collapsed;

    public void Disconnect()
    {
        var connections = App.Current.Context.Connections;
        if (connections.Find(Server.Id) is { } connection) connections.Close(connection);
    }

    public override string ToString() =>
        Folder is { DisplayName: var folder } ? Say($"{folder} on {Server.Title}") : IsConnected ? Say($"{Title}, connected") : Title;
}

/// <summary>The saved servers, each with its pinned folders, and any others that are in use.</summary>
public sealed partial class Sidebar : UserControl
{
    private readonly SharedContext app = App.Current.Context;
    private readonly ObservableCollection<SidebarItem> items = [];
    private MainWindow window = null!;
    private (Guid? Server, RemotePath? Folder) selected;
    private bool isDragging;

    public Sidebar() => InitializeComponent();

    internal void Prepare(MainWindow window)
    {
        this.window = window;
        Heading.Text = Say("Servers");
        AutomationProperties.SetName(List, Heading.Text);
        List.ItemsSource = items;
        Command.Connect.Describe(Add);
        Add.Click += (_, _) => window.Run(Command.Connect);
        // Also when it is selected already, to get back to where the server starts.
        List.ItemClick += (_, click) =>
        {
            if (click.ClickedItem is SidebarItem item) window.Open(item.Server, item.Folder);
        };
        List.DragItemsStarting += (_, drag) =>
        {
            // Pinned folders stay with their server.
            if (drag.Items is [SidebarItem { Folder: not null }]) drag.Cancel = true;
            else isDragging = true;
        };
        List.DragItemsCompleted += (_, drag) =>
        {
            isDragging = false;
            if (drag.Items is [SidebarItem { Folder: null } moved] && app.Servers.Find(moved.Server.Id) is not null)
            {
                var index = items.TakeWhile(item => item != moved).Count(item => item.Folder is null);
                window.Try(() => app.Servers.Move(moved.Server.Id, index));
            }
            Update();
        };
        List.ContextRequested += (_, request) =>
        {
            if (ItemAt(request.OriginalSource) is not { } item) return;
            var menu = MenuFor(item);
            if (request.TryGetPosition(List, out var point)) menu.ShowAt(List, point);
            else menu.ShowAt((FrameworkElement)List.ContainerFromItem(item));
            request.Handled = true;
        };
        app.Servers.Changed += Update;
        app.Connections.Changed += Update;
        app.Connections.StateChanged += StateChanged;
        Tunnels.Prepare(window);
        Update();
    }

    internal void Close()
    {
        app.Servers.Changed -= Update;
        app.Connections.Changed -= Update;
        app.Connections.StateChanged -= StateChanged;
        Tunnels.Close();
    }

    private void StateChanged(Connection _) => Update();

    private SidebarItem? ItemAt(object source)
    {
        for (var element = source as DependencyObject; element is not null; element = VisualTreeHelper.GetParent(element))
            if (element is ListViewItem container) return List.ItemFromContainer(container) as SidebarItem;
        return null;
    }

    /// <summary>Marks the folder if it is pinned, or else its server.</summary>
    internal void Select(Guid? server, RemotePath? folder)
    {
        selected = (server, folder);
        var rows = items.Where(item => item.Server.Id == server).ToList();
        List.SelectedItem = rows.Find(item => item.Folder is not null && item.Folder == folder) ?? rows.FirstOrDefault();
    }

    private void Update()
    {
        if (isDragging) return;
        var servers = app.Servers.Servers;
        var temporary = app.Connections.All.Select(connection => connection.Server)
            .Where(server => app.Servers.Find(server.Id) is null);
        List<SidebarItem> wanted = [.. servers.Concat(temporary).SelectMany(server =>
        {
            var isConnected = app.Connections.Find(server.Id)?.IsEstablished == true;
            return app.Servers.Pinned(server.Id).Select(folder => new SidebarItem(server, isConnected, folder))
                .Prepend(new(server, isConnected));
        })];
        // Rows that stay the same are left alone, along with their focus.
        for (var i = 0; i < wanted.Count; i++)
        {
            if (i >= items.Count) items.Add(wanted[i]);
            else if (items[i] != wanted[i]) items[i] = wanted[i];
        }
        while (items.Count > wanted.Count) items.RemoveAt(items.Count - 1);
        Select(selected.Server, selected.Folder);
        foreach (var item in items)
            if (List.ContainerFromItem(item) is { } container) AutomationProperties.SetName(container, item.ToString());
    }

    private MenuFlyout MenuFor(SidebarItem item)
    {
        var server = item.Server;
        var menu = new MenuFlyout();
        void AddItem(string text, string? glyph, Action run)
        {
            var entry = new MenuFlyoutItem { Text = text };
            if (glyph is not null) entry.Icon = new FontIcon { Glyph = glyph };
            entry.Click += (_, _) => run();
            menu.Items.Add(entry);
        }
        AddItem(Say("Open"), "\uE8E5", () => window.Open(server, item.Folder));
        AddItem(Say("Open in new tab"), null, () => window.AddTab().Browser.Open(server, item.Folder));
        AddItem(Say("Open in new window"), null, () =>
        {
            var other = App.Current.OpenWindow();
            other.Activate();
            other.Open(server, item.Folder);
        });
        if (app.Connections.Find(server.Id) is { IsEstablished: true } connection)
            AddItem(Say("Show in File Explorer"), Command.ShowInExplorer.Info().Glyph, () => window.ShowInExplorer(connection, item.Folder));
        if (item.Folder is null && Terminals.CanOpen(server))
            AddItem(Command.OpenShell.Info().Title, Command.OpenShell.Info().Glyph, () => window.OpenShell(server));
        menu.Items.Add(new MenuFlyoutSeparator());
        if (item.Folder is { } folder)
        {
            AddItem(Say("Unpin from sidebar"), "\uE77A", () => app.Servers.Unpin(server.Id, [folder]));
            return menu;
        }
        AddItem(Say("Edit…"), "\uE70F", () => window.EditServer(server));
        if (app.Servers.Find(server.Id) is { } saved)
        {
            menu.Items.Add(IconMenu(saved));
            menu.Items.Add(IconColorMenu(saved));
        }
        if (app.Connections.Find(server.Id) is not null)
            AddItem(Say("Disconnect"), Command.Disconnect.Info().Glyph, item.Disconnect);
        if (app.Servers.Find(server.Id) is not null) AddItem(Say("Remove…"), "\uE74D", () => Remove(item));
        return menu;
    }

    private MenuFlyoutSubItem IconMenu(SavedServer server)
    {
        var menu = new MenuFlyoutSubItem { Text = Say("Icon") };
        foreach (var icon in ServerIcon.All)
        {
            var entry = new RadioMenuFlyoutItem { Text = icon.Title, GroupName = "Icon", IsChecked = icon == ServerIcon.Of(server) };
            if (icon.Id is not null) entry.Icon = new FontIcon { Glyph = icon.Glyph };
            entry.Click += (_, _) =>
            {
                // It may have been changed or removed while the menu was open.
                if (app.Servers.Find(server.Id) is { } current)
                    window.Try(() => app.Servers.Save(current with { Icon = icon.Id }));
            };
            menu.Items.Add(entry);
            if (icon.Id is null) menu.Items.Add(new MenuFlyoutSeparator());
        }
        return menu;
    }

    private MenuFlyoutSubItem IconColorMenu(SavedServer server)
    {
        var menu = new MenuFlyoutSubItem { Text = Say("Icon color") };
        foreach (var color in ServerColor.All)
        {
            var entry = new RadioMenuFlyoutItem { Text = color.Title, GroupName = "IconColor", IsChecked = color == ServerColor.Of(server) };
            if (color.Id is not null) entry.Icon = new FontIcon { Glyph = color.Glyph, Style = IconStyles.Find(color.Style) };
            entry.Click += (_, _) =>
            {
                // It may have been changed or removed while the menu was open.
                if (app.Servers.Find(server.Id) is { } current)
                    window.Try(() => app.Servers.Save(current with { IconColor = color.Id }));
            };
            menu.Items.Add(entry);
            if (color.Id is null) menu.Items.Add(new MenuFlyoutSeparator());
        }
        return menu;
    }

    private async void Remove(SidebarItem item)
    {
        var answer = await window.Dialogs.Show(dialog => QuestionDialog.Show(
            new(Say($"Remove “{item.Title}” from the sidebar?"), app.Drives.HasLeftovers(item.Server)
                ? Say("Some changes in its drive haven't been uploaded. They stay on this computer until you add the server again.")
                : "")
            {
                Choices = [new(Say("Remove"))],
            }, dialog, default), Answer.Cancelled, default);
        if (answer.Choice is null || !await app.MayChangeServer(item.Server.Id, null)) return;
        item.Disconnect();
        window.Try(() => app.Servers.Remove(item.Server.Id));
    }
}
