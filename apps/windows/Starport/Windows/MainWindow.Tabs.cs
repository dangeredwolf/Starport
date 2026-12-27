using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

// Each page brings its own tab, so that both can be dragged to another window together.
public sealed partial class MainWindow
{
    private IEnumerable<BrowserView> Views => Tabs.TabItems.Select(ViewOf).OfType<BrowserView>();
    private static BrowserView? ViewOf(object? tab) => (tab as TabViewItem)?.Tag as BrowserView;

    internal BrowserView? Selected => ViewOf(Tabs.SelectedItem);

    internal bool Shows(Connection connection) => Selected?.Browser.Uses(connection.Ordinary ?? connection) == true;

    /// <summary>A tab that uses a connection, as root or not. Preferably the one that is shown.</summary>
    internal BrowserView? TabUsing(Connection ordinary) =>
        Views.OrderByDescending(view => view == Selected).FirstOrDefault(view => view.Browser.Uses(ordinary));

    private void SetUpTabs()
    {
        Tabs.AddTabButtonClick += (_, _) => Run(Command.NewTab);
        Tabs.TabCloseRequested += (_, close) => CloseTab(ViewOf(close.Tab));
        Tabs.SelectionChanged += (_, _) => ShowSelected();

        // Dragging a tab out of the window makes another one, which it can also be dropped on.
        Tabs.TabTearOutWindowRequested += (_, tear) => tear.NewWindowId = host.SpareWindow.AppWindow.Id;
        Tabs.TabTearOutRequested += (_, tear) =>
        {
            var target = host.SpareWindow;
            host.TakeSpare(target);
            foreach (var view in tear.Tabs.Select(ViewOf).OfType<BrowserView>().ToList()) target.Take(view, 0);
        };
        Tabs.ExternalTornOutTabsDropping += (_, drop) => drop.AllowDrop = drop.Tabs.All(tab => ViewOf(tab) is not null);
        Tabs.ExternalTornOutTabsDropped += (_, drop) =>
        {
            var index = drop.DropIndex;
            foreach (var view in drop.Tabs.Select(ViewOf).OfType<BrowserView>().ToList()) Take(view, index++);
        };
    }

    internal BrowserView AddTab()
    {
        var view = new BrowserView(this);
        Insert(view, Tabs.TabItems.Count);
        return view;
    }

    private void Insert(BrowserView view, int index)
    {
        view.Window = this;
        view.Browser.Changed += TabChanged;
        view.Files.StatusChanged += TabChanged;
        Pages.Children.Add(view);
        Tabs.TabItems.Insert(Math.Clamp(index, 0, Tabs.TabItems.Count), view.Tab);
        Tabs.SelectedItem = view.Tab;
        ShowSelected();
    }

    private void Remove(BrowserView view)
    {
        view.Browser.Changed -= TabChanged;
        view.Files.StatusChanged -= TabChanged;
        Pages.Children.Remove(view);
        Tabs.TabItems.Remove(view.Tab);
    }

    /// <summary>From another window.</summary>
    private void Take(BrowserView view, int index)
    {
        var from = view.Window;
        from.Remove(view);
        Insert(view, index);
        if (from.Tabs.TabItems.Count == 0) from.Close();
        DispatcherQueue.TryEnqueue(DispatcherQueuePriority.Low, view.FocusContent);
    }

    private void CloseTab(BrowserView? view)
    {
        if (view is null) return;
        if (Tabs.TabItems.Count == 1)
        {
            TryClose();
            return;
        }
        Remove(view);
        view.Close();
        ShowSelected();
        Selected?.FocusContent();
    }

    private void SwitchTab(int direction)
    {
        var count = Tabs.TabItems.Count;
        Tabs.SelectedIndex = (Tabs.SelectedIndex + direction + count) % count;
        Selected?.FocusContent();
    }

    internal void OpenInNewTab(RemotePath folder)
    {
        if (Selected?.Browser.Location?.Server is { } server) AddTab().Browser.Open(server, folder);
    }

    private void ShowSelected()
    {
        foreach (var view in Views) view.Visibility = view == Selected ? Visibility.Visible : Visibility.Collapsed;
        TabChanged();
    }

    private void TabChanged()
    {
        foreach (var other in Views) Describe(other);
        if (Selected is not { } view) return;
        Title = view.LongTitle;
        Tools.Show(view);
        Servers.Select(view.Browser.Connection?.Server.Id, view.Browser.Folder);
        Status.Text = view.Status;
        // Only after a moment, as most things are done by then.
        if (!view.IsBusy)
        {
            busyLater.Stop();
            Busy.IsActive = false;
        }
        else if (!Busy.IsActive && !busyLater.IsRunning) busyLater.Start();
    }

    private static void Describe(BrowserView view)
    {
        var tab = view.Tab;
        if (tab.Header as string != view.Title) tab.Header = view.Title;
        ToolTipService.SetToolTip(tab, view.LongTitle);
        AutomationProperties.SetName(tab, view.LongTitle);
        var glyph = view.Browser.State is BrowserState.Empty ? "\uE774"
            : view.Browser.Location is { Folder: null or { IsRoot: true } } ? "\uE968" : "\uE8B7";
        if ((tab.IconSource as FontIconSource)?.Glyph != glyph) tab.IconSource = new FontIconSource { Glyph = glyph };
    }
}
