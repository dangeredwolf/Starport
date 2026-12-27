using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Windows.System;

namespace Starport;

/// <summary>What the button in the toolbar opens: transfers, and files that were edited or saved in other apps.</summary>
public sealed partial class ActivityList : UserControl
{
    /// <summary>Nobody looks further back than this.</summary>
    private const int limit = 100;
    private readonly SharedContext app = App.Current.Context;
    private readonly StackPanel rows = new();
    private readonly TextBlock nothing = new()
    {
        Text = Say("No transfers"), TextWrapping = TextWrapping.Wrap,
        HorizontalTextAlignment = TextAlignment.Center, Margin = new(24, 32, 24, 40), Opacity = 0.7,
    };
    private readonly Button clear = new() { Content = Say("Clear"), Style = (Style)Application.Current.Resources["ToolbarButton"], Padding = new(10, 0, 10, 0) };

    private readonly Button pauseOrResume = new() { Style = (Style)Application.Current.Resources["ToolbarButton"], Padding = new(10, 0, 10, 0) };
    /// <summary>The transfers that the user wants to know more about.</summary>
    private readonly HashSet<ulong> open = [];

    public ActivityList()
    {
        Width = 400;
        var header = new Grid { Padding = new(16, 8, 8, 8) };
        header.Children.Add(new TextBlock
        {
            Text = Say("Transfers"), FontWeight = FontWeights.SemiBold, VerticalAlignment = VerticalAlignment.Center,
        });
        pauseOrResume.Click += (_, _) =>
        {
            if (app.Transfers.CanPauseAny) app.Transfers.PauseAll();
            else app.Transfers.ResumeAll();
        };
        clear.Click += (_, _) =>
        {
            app.Transfers.ClearFinished();
            app.Edits.ClearFinished();
            app.Drives.ClearFinished();
        };
        header.Children.Add(new StackPanel
        {
            Orientation = Orientation.Horizontal, HorizontalAlignment = HorizontalAlignment.Right,
            Children = { pauseOrResume, clear },
        });
        var all = new StackPanel();
        all.Children.Add(header);
        all.Children.Add(nothing);
        all.Children.Add(new ScrollViewer { Content = rows, MaxHeight = 420, HorizontalScrollMode = ScrollMode.Disabled });
        Content = all;
        Loaded += (_, _) =>
        {
            app.Transfers.Changed += Update;
            app.Transfers.Progressed += Update;
            app.Edits.Changed += Update;
            app.Edits.Progressed += Update;
            app.Drives.Changed += Update;
            app.Drives.Progressed += Update;
            Update();
        };
        Unloaded += (_, _) =>
        {
            app.Transfers.Changed -= Update;
            app.Transfers.Progressed -= Update;
            app.Edits.Changed -= Update;
            app.Edits.Progressed -= Update;
            app.Drives.Changed -= Update;
            app.Drives.Progressed -= Update;
        };
    }

    private void Update()
    {
        var activities = Activity.All(app, limit);
        while (rows.Children.Count > activities.Count) rows.Children.RemoveAt(rows.Children.Count - 1);
        for (var i = 0; i < activities.Count; i++)
        {
            if (i == rows.Children.Count) rows.Children.Add(new ActivityRow(Toggle));
            ((ActivityRow)rows.Children[i]).Show(activities[i], activities[i].Transfer is { } transfer && open.Contains(transfer.Id));
        }
        var (canPause, canResume) = (app.Transfers.CanPauseAny, app.Transfers.CanResumeAny);
        pauseOrResume.Visibility = canPause || canResume ? Visibility.Visible : Visibility.Collapsed;
        pauseOrResume.Content = canPause ? Say("Pause all") : Say("Resume all");
        nothing.Visibility = activities.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
        clear.IsEnabled = activities.Any(activity => activity is { Progress: null, Kind: not ActivityKind.Attention });
    }

    /// <summary>Shows or hides what is in a transfer.</summary>
    private void Toggle(Transfer transfer)
    {
        if (!open.Remove(transfer.Id)) open.Add(transfer.Id);
        Update();
    }
}

public sealed partial class ActivityRow : UserControl
{
    private readonly FontIcon icon = new() { FontSize = 16, VerticalAlignment = VerticalAlignment.Top, Margin = new(0, 2, 0, 0) };
    private readonly TextBlock title = new() { TextTrimming = TextTrimming.CharacterEllipsis };
    private readonly TextBlock detail = new()
    {
        Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"], TextTrimming = TextTrimming.CharacterEllipsis,
        TextWrapping = TextWrapping.Wrap, MaxLines = 2,
    };
    private readonly ProgressBar bar = new() { Maximum = 1, Margin = new(0, 6, 0, 4) };
    private readonly StackPanel actions = new() { Orientation = Orientation.Horizontal, VerticalAlignment = VerticalAlignment.Top };
    private readonly StackPanel details = new() { Spacing = 4, Margin = new(0, 6, 0, 0), Visibility = Visibility.Collapsed };
    private readonly MenuFlyout menu = new();
    private readonly Action<Transfer> toggle;
    private Activity? shown;
    private bool isOpen;
    private bool isLoading;
    private bool needsReload;

    /// <param name="toggle">Shows or hides the details of a transfer.</param>
    public ActivityRow(Action<Transfer> toggle)
    {
        this.toggle = toggle;
        var texts = new StackPanel();
        texts.Children.Add(title);
        texts.Children.Add(bar);
        texts.Children.Add(detail);
        texts.Children.Add(details);
        var grid = new Grid
        {
            Padding = new(16, 10, 8, 10), ColumnSpacing = 12, MinHeight = 60,
            ColumnDefinitions = { new() { Width = GridLength.Auto }, new(), new() { Width = GridLength.Auto } },
            BorderThickness = new(0, 1, 0, 0), Style = (Style)Application.Current.Resources["ActivityRowStyle"],
        };
        Grid.SetColumn(texts, 1);
        Grid.SetColumn(actions, 2);
        grid.Children.Add(icon);
        grid.Children.Add(texts);
        grid.Children.Add(actions);
        Content = grid;
        UseSystemFocusVisuals = true;
        menu.Opening += (_, _) => FillMenu();
        ContextFlyout = menu;
        Tapped += (_, tap) =>
        {
            if (shown?.Transfer is not { } transfer) return;
            tap.Handled = true;
            toggle(transfer);
        };
        // Otherwise one of them would also open the details.
        actions.Tapped += (_, tap) => tap.Handled = true;
        KeyDown += Pressed;
    }

    private void Pressed(object sender, KeyRoutedEventArgs press)
    {
        // Not while one of the buttons in it has the focus.
        if (!ReferenceEquals(press.OriginalSource, this) || shown?.Transfer is not { } transfer) return;
        switch (press.Key)
        {
            case VirtualKey.Enter: toggle(transfer); break;
            case VirtualKey.Space: Run(ActivityVerb.Pause, ActivityVerb.Resume); break;
            case VirtualKey.Delete: Run(ActivityVerb.Remove); break;
            default: return;
        }
        press.Handled = true;
    }

    /// <summary>The first of these that is possible.</summary>
    private void Run(params ActivityVerb[] verbs) =>
        shown?.Menu.SelectMany(group => group).FirstOrDefault(action => verbs.Contains(action.Verb))?.Run();

    private void FillMenu()
    {
        menu.Items.Clear();
        if (shown?.Transfer is { } transfer)
            Add(isOpen ? Say("Hide details") : Say("Show details"), () => toggle(transfer));
        foreach (var group in shown?.Menu ?? [])
        {
            if (group.Count == 0) continue;
            if (menu.Items.Count > 0) menu.Items.Add(new MenuFlyoutSeparator());
            foreach (var action in group) Add(action.Label, action.Run);
        }
        if (menu.Items.Count == 0) menu.Hide();

        void Add(string label, Action run)
        {
            var item = new MenuFlyoutItem { Text = label };
            item.Click += (_, _) => run();
            menu.Items.Add(item);
        }
    }

    /// <summary>What is in the transfer. Asks for it on the side, as there can be a lot.</summary>
    private async void LoadDetails(Transfer transfer)
    {
        const int most = 20;
        if (isLoading)
        {
            needsReload = true;
            return;
        }
        isLoading = true;
        try
        {
            for (;;)
            {
                needsReload = false;
                var parts = await TransferParts.Of(transfer, most);
                // The row may show another one by now.
                if (isOpen && shown?.Transfer == transfer) ShowDetails(transfer, parts);
                if (!needsReload || !isOpen || shown?.Transfer is not { } next) break;
                transfer = next;
            }
        }
        finally
        {
            isLoading = false;
            needsReload = false;
        }
    }

    private void ShowDetails(Transfer transfer, TransferParts parts)
    {
        List<(string Text, bool IsProblem)> lines = [(Activity.Route(transfer), false)];
        foreach (var part in parts.Parts) lines.Add(($"{part.Name} – {part.Detail}", part.IsProblem));
        if (parts.Others > 0)
            lines.Add((Say(parts.Others, $"{parts.Others} more item", $"{parts.Others} more items"), false));
        while (details.Children.Count > lines.Count) details.Children.RemoveAt(details.Children.Count - 1);
        for (var i = 0; i < lines.Count; i++)
        {
            if (i == details.Children.Count)
                details.Children.Add(new TextBlock { TextTrimming = TextTrimming.CharacterEllipsis });
            var line = (TextBlock)details.Children[i];
            var (text, isProblem) = lines[i];
            line.Style = (Style)Application.Current.Resources[isProblem ? "ActivityProblemStyle" : "FileValueStyle"];
            line.Text = text;
            ToolTipService.SetToolTip(line, text);
        }
    }

    internal void Show(Activity activity, bool isOpen)
    {
        var before = shown;
        (shown, this.isOpen) = (activity, isOpen);
        IsTabStop = activity.Transfer is not null;
        if (before?.Transfer != activity.Transfer || !isOpen) details.Children.Clear();
        details.Visibility = isOpen ? Visibility.Visible : Visibility.Collapsed;
        if (isOpen && activity.Transfer is { } transfer) LoadDetails(transfer);
        else needsReload = false;
        icon.Glyph = activity.IsProblem ? "\uE7BA" : activity.Kind switch
        {
            ActivityKind.Download => "\uE896",
            ActivityKind.Upload => "\uE898",
            ActivityKind.Copy => "\uE8AB",
            ActivityKind.Delete => "\uE74D",
            ActivityKind.Drive => "\uE8CE",
            _ => "\uE70F",
        };
        title.Text = activity.Title;
        detail.Text = activity.Detail;
        detail.Visibility = activity.Detail.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        detail.Style = (Style)Application.Current.Resources[activity.IsProblem ? "ActivityProblemStyle" : "FileValueStyle"];
        detail.TextWrapping = TextWrapping.Wrap;
        ToolTipService.SetToolTip(this, activity.Detail.Length > 0 ? $"{activity.Title}\n{activity.Detail}" : activity.Title);
        bar.Visibility = activity.Progress is null ? Visibility.Collapsed : Visibility.Visible;
        bar.Value = activity.Progress ?? 0;
        AutomationProperties.SetName(this, $"{activity.Title}. {activity.Detail}");

        // This happens several times per second, and must not take a button away from under the mouse.
        if (before is not null && before.Actions.Select(action => action.Label).SequenceEqual(activity.Actions.Select(action => action.Label))) return;
        actions.Children.Clear();
        for (var i = 0; i < activity.Actions.Count; i++)
        {
            var (index, action) = (i, activity.Actions[i]);
            var button = new Button
            {
                Style = (Style)Application.Current.Resources["ToolbarButton"], MinWidth = 32,
                Content = action.Verb == ActivityVerb.Resolve ? action.Label : new FontIcon
                {
                    FontSize = 14,
                    Glyph = action.Verb switch
                    {
                        ActivityVerb.Stop => "\uE711",
                        ActivityVerb.Pause => "\uE769",
                        ActivityVerb.Resume => "\uE768",
                        ActivityVerb.TryAgain => "\uE72C",
                        ActivityVerb.ShowInFolder => "\uE838",
                        _ => "\uE946",
                    },
                },
            };
            if (action.Verb == ActivityVerb.Resolve) button.Padding = new(8, 0, 8, 0);
            ToolTipService.SetToolTip(button, action.Label);
            AutomationProperties.SetName(button, action.Label);
            button.Click += (_, _) => shown?.Actions[index].Run();
            actions.Children.Add(button);
        }
    }
}
