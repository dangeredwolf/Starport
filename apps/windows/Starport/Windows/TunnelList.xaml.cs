using System.Collections.ObjectModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using StarportCore;
using Windows.ApplicationModel.DataTransfer;

namespace Starport;

/// <summary>A tunnel, and how it is doing.</summary>
public sealed partial class TunnelItem
{
    internal TunnelReport Report { get; }

    internal TunnelItem(TunnelReport report) => Report = report;

    private bool HasProblem => Report.Problem is not null || Report.Phase is TunnelPhase.Failed or TunnelPhase.Waiting;

    public string Title => Report.Title;
    public string Summary => Report.Summary;
    public string Status => Report.Status;
    public string ToolTip => $"{Report.Summary}\n{Report.Status}" + (Report.Problem is { } problem ? $" {problem}" : "");
    public double IconOpacity => Report.Phase == TunnelPhase.Connected ? 1 : 0.5;
    public Visibility ProblemVisibility => HasProblem ? Visibility.Visible : Visibility.Collapsed;
    public Visibility BusyVisibility =>
        !HasProblem && Report.Phase == TunnelPhase.Connecting ? Visibility.Visible : Visibility.Collapsed;
    public string ToggleTitle => Report.IsActive ? Say("Disconnect") : Say("Connect");
    public string ToggleName => Report.IsActive ? Say($"Disconnect from {Title}") : Say($"Connect to {Title}");
    public string ToggleGlyph => Report.IsActive ? "\uF847" : "\uE768";

    public void Toggle()
    {
        var tunnels = App.Current.Context.Tunnels;
        if (Report.IsActive) tunnels.Stop(Report.Tunnel.Id);
        else tunnels.Start(Report.Tunnel.Id);
    }

    /// <summary>Whether it looks the same. The tunnel itself has lists in it, which are only equal to themselves.</summary>
    internal bool IsLike(TunnelItem other) =>
        Report with { Tunnel = other.Report.Tunnel } == other.Report && Report.Tunnel.Id == other.Report.Tunnel.Id;

    public override string ToString() => $"{Title}, {Status}";
}

/// <summary>The SSH tunnels, below the servers. Not there as long as there are none.</summary>
public sealed partial class TunnelList : UserControl
{
    private readonly Tunnels tunnels = App.Current.Context.Tunnels;
    private readonly ObservableCollection<TunnelItem> items = [];
    private MainWindow window = null!;

    public TunnelList() => InitializeComponent();

    internal void Prepare(MainWindow window)
    {
        this.window = window;
        Heading.Text = Say("Tunnels");
        AutomationProperties.SetName(List, Heading.Text);
        List.ItemsSource = items;
        Command.NewTunnel.Describe(Add);
        Add.Click += (_, _) => window.Run(Command.NewTunnel);
        List.ItemClick += (_, click) =>
        {
            if (click.ClickedItem is TunnelItem item) MenuFor(item).ShowAt((FrameworkElement)List.ContainerFromItem(item));
        };
        List.ContextRequested += (_, request) =>
        {
            if (ItemAt(request.OriginalSource) is not { } item) return;
            var menu = MenuFor(item);
            if (request.TryGetPosition(List, out var point)) menu.ShowAt(List, point);
            else menu.ShowAt((FrameworkElement)List.ContainerFromItem(item));
            request.Handled = true;
        };
        tunnels.Changed += Update;
        Update();
    }

    internal void Close() => tunnels.Changed -= Update;

    private TunnelItem? ItemAt(object source)
    {
        for (var element = source as DependencyObject; element is not null; element = VisualTreeHelper.GetParent(element))
            if (element is ListViewItem container) return List.ItemFromContainer(container) as TunnelItem;
        return null;
    }

    private void Update()
    {
        List<TunnelItem> wanted = [.. tunnels.Reports.Select(report => new TunnelItem(report))];
        Visibility = wanted.Count == 0 ? Visibility.Collapsed : Visibility.Visible;
        // Rows that stay the same are left alone, along with their focus.
        for (var i = 0; i < wanted.Count; i++)
        {
            if (i >= items.Count) items.Add(wanted[i]);
            else if (!items[i].IsLike(wanted[i])) items[i] = wanted[i];
        }
        while (items.Count > wanted.Count) items.RemoveAt(items.Count - 1);
        foreach (var item in items)
            if (List.ContainerFromItem(item) is { } container) AutomationProperties.SetName(container, item.ToString());
    }

    private MenuFlyout MenuFor(TunnelItem item)
    {
        var report = item.Report;
        var menu = new MenuFlyout();
        void AddItem(string text, string? glyph, Action run)
        {
            var entry = new MenuFlyoutItem { Text = text };
            if (glyph is not null) entry.Icon = new FontIcon { Glyph = glyph };
            entry.Click += (_, _) => run();
            menu.Items.Add(entry);
        }
        AddItem(item.ToggleTitle, item.ToggleGlyph, item.Toggle);
        if (report.LocalAddress is { } address)
            AddItem(Say("Copy local address"), Command.CopyPath.Info().Glyph, () =>
            {
                var data = new DataPackage();
                data.SetText(address);
                Clipboard.SetContent(data);
            });
        if (report.Problem is { } problem)
            AddItem(Say("Show problem…"), "\uE7BA", () => App.Current.Context.Interface.Tell(report.Title, problem, null));
        menu.Items.Add(new MenuFlyoutSeparator());
        // What is shown may look the same as before, but what is behind it does not have to.
        AddItem(Say("Edit…"), "\uE70F", () => window.EditTunnel(
            tunnels.Reports.FirstOrDefault(other => other.Tunnel.Id == report.Tunnel.Id)?.Tunnel));
        AddItem(Say("Remove…"), "\uE74D", () => Remove(report));
        return menu;
    }

    private async void Remove(TunnelReport report)
    {
        var answer = await window.Dialogs.Show(dialog => QuestionDialog.Show(
            new(Say($"Remove the tunnel “{report.Title}”?"))
            {
                Choices = [new(Say("Remove"))],
            }, dialog, default), Answer.Cancelled, default);
        if (answer.Choice is null) return;
        await App.Current.Context.Interface.Try(Say("The tunnel couldn't be removed"), null, () =>
        {
            tunnels.Remove(report.Tunnel.Id);
            return Task.CompletedTask;
        });
    }
}
