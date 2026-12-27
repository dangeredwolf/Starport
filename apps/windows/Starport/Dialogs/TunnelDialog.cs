using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Sets up an SSH tunnel, or changes one that is there.</summary>
internal sealed class TunnelDialog
{
    private const double width = 420;
    private static readonly ForwardKind[] kinds = [ForwardKind.Local, ForwardKind.Remote, ForwardKind.Dynamic];

    /// <summary>The fields for one port.</summary>
    private sealed class Port
    {
        public StackPanel Panel { get; } = new() { Spacing = 8 };
        public Button Remove { get; } = new()
        {
            Content = new FontIcon { Glyph = "\uE74D", FontSize = 14 }, VerticalAlignment = VerticalAlignment.Bottom,
        };
        private readonly ComboBox kind = new() { HorizontalAlignment = HorizontalAlignment.Stretch, Header = Say("Port leads") };
        private readonly TextBox listen = new() { IsSpellCheckEnabled = false, PlaceholderText = Say("Automatic") };
        private readonly TextBox destination = new() { IsSpellCheckEnabled = false, Header = Say("Destination") };

        public Port(TunnelForward forward, Action changed)
        {
            kind.ItemsSource = new[]
            {
                Say("To a remote service"), Say("From the server to this computer"), Say("SOCKS5 proxy"),
            };
            kind.SelectedIndex = Array.IndexOf(kinds, forward.Kind);
            listen.Text = forward.Listen;
            destination.Text = forward.Destination;
            ToolTipService.SetToolTip(
                listen, Say("Enter an address as well, like 0.0.0.0:8080, to let other devices connect."));
            ToolTipService.SetToolTip(Remove, Say("Remove"));
            AutomationProperties.SetName(Remove, Say("Remove"));
            Panel.Children.Add(Row(new GridLength(1, GridUnitType.Star), kind, GridLength.Auto, Remove));
            Panel.Children.Add(Row(new GridLength(140), listen, new GridLength(1, GridUnitType.Star), destination));
            KindChanged();
            kind.SelectionChanged += (_, _) =>
            {
                KindChanged();
                changed();
            };
            listen.TextChanged += (_, _) => changed();
            destination.TextChanged += (_, _) => changed();
        }

        private ForwardKind Kind => kinds[Math.Max(kind.SelectedIndex, 0)];

        private void KindChanged()
        {
            var isRemote = Kind == ForwardKind.Remote;
            listen.Header = isRemote ? Say("Port on the server") : Say("Local port");
            destination.PlaceholderText = isRemote ? "localhost:3000" : "database.internal:5432";
            destination.Visibility = Kind == ForwardKind.Dynamic ? Visibility.Collapsed : Visibility.Visible;
        }

        public TunnelForward Read() =>
            new(Kind, listen.Text, Kind == ForwardKind.Dynamic ? "" : destination.Text, false);

        public void Focus() => destination.Focus(FocusState.Programmatic);

        private static Grid Row(GridLength first, FrameworkElement one, GridLength second, FrameworkElement other)
        {
            var row = new Grid { ColumnSpacing = 8 };
            row.ColumnDefinitions.Add(new() { Width = first });
            row.ColumnDefinitions.Add(new() { Width = second });
            Grid.SetColumn(other, 1);
            row.Children.Add(one);
            row.Children.Add(other);
            return row;
        }
    }

    private readonly Tunnels tunnels = App.Current.Context.Tunnels;
    private readonly SavedTunnel tunnel;
    private readonly ContentDialog dialog;
    private readonly JumpFields server;
    private readonly List<Port> ports = [];
    private readonly StackPanel portPanel = new() { Spacing = 16 };
    private readonly TextBox name = new() { Header = Say("Name"), PlaceholderText = Say("Optional") };
    private readonly CheckBox starts = new() { Content = Say("Connect when Starport starts") };
    private readonly CheckBox mayExpose = new() { Content = Say("Let other devices connect") };
    /// <summary>What the user has agreed to, or not.</summary>
    private List<TunnelForward> open = [];
    private readonly InfoBar exposed = new()
    {
        Severity = InfoBarSeverity.Warning, IsClosable = false, Title = Say("Let other devices connect?"),
        Message = Say("Anyone who can reach the address you entered will be able to use this tunnel. To use it only on " +
            "the same computer, enter just a port."),
    };
    private readonly InfoBar problem = new() { Severity = InfoBarSeverity.Error, IsClosable = false };

    /// <summary>A new one is started right away.</summary>
    public static async Task Show(SavedTunnel? tunnel, DialogQueue.Dialog show) =>
        await show(new TunnelDialog(tunnel).dialog);

    private TunnelDialog(SavedTunnel? initial)
    {
        tunnel = initial ?? Tunnels.New;
        server = new(Say("SSH server"), Say("Server"), tunnels.ServersFor(tunnel));
        name.Text = tunnel.Name;
        starts.IsChecked = tunnel.StartsWithApp;
        exposed.Content = mayExpose;

        var add = new Button { Content = Say("Add another port") };
        add.Click += (_, _) => Add(Tunnels.New.Forwards[0]).Focus();
        var parts = new StackPanel { Spacing = 16, Width = width };
        foreach (var part in new UIElement[] { server.Panel, portPanel, add, name, starts, exposed, problem })
            parts.Children.Add(part);
        dialog = new()
        {
            Title = initial is null ? Say("New SSH tunnel") : Say("Edit SSH tunnel"),
            PrimaryButtonText = initial is null ? Say("Connect") : Say("Save"),
            CloseButtonText = Say("Cancel"), DefaultButton = ContentDialogButton.Primary,
            Content = new ScrollViewer
            {
                // With room for the frame around what has the keyboard.
                Content = parts, HorizontalScrollMode = ScrollMode.Disabled, Padding = new(8, 4, 16, 4), Margin = new(-8, -4, -16, -4),
            },
        };
        foreach (var forward in tunnel.Forwards) Add(forward);
        mayExpose.IsChecked = tunnel.Forwards.Any(forward => forward.IsExposed);
        server.Changed += Changed;
        mayExpose.Checked += (_, _) => Changed();
        mayExpose.Unchecked += (_, _) => Changed();
        dialog.PrimaryButtonClick += (_, click) => click.Cancel = !Save(isNew: initial is null);
        Changed();
    }

    private Port Add(TunnelForward forward)
    {
        var port = new Port(forward, Changed);
        port.Remove.Click += (_, _) =>
        {
            ports.Remove(port);
            portPanel.Children.Remove(port.Panel);
            Changed();
        };
        ports.Add(port);
        portPanel.Children.Add(port.Panel);
        Changed();
        return port;
    }

    private void Changed()
    {
        problem.IsOpen = false;
        // There has to be one.
        foreach (var port in ports) port.Remove.Visibility = ports.Count > 1 ? Visibility.Visible : Visibility.Collapsed;
        List<TunnelForward> open = [.. ports.Select(port => port.Read()).Where(forward => forward.IsOpenToOthers())];
        // One that is new or different takes agreeing to again.
        if (open.Except(this.open).Any()) mayExpose.IsChecked = false;
        this.open = open;
        exposed.IsOpen = open.Count > 0;
        dialog.IsPrimaryButtonEnabled = !exposed.IsOpen || mayExpose.IsChecked == true;
    }

    private bool Save(bool isNew)
    {
        try
        {
            tunnels.Save(tunnel with
            {
                Name = name.Text.Trim(), Through = server.Read(), StartsWithApp = starts.IsChecked == true,
                // It takes a click to get here with one that is.
                Forwards = [.. ports.Select(port => port.Read()).Select(port => port with { IsExposed = port.IsOpenToOthers() })],
            });
        }
        catch (StarportException error)
        {
            problem.Message = error.Message;
            problem.IsOpen = true;
            problem.StartBringIntoView();
            return false;
        }
        if (isNew) tunnels.Start(tunnel.Id);
        return true;
    }
}
