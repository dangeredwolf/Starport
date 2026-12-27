using Microsoft.UI.Composition.SystemBackdrops;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using StarportCore;

namespace Starport;

/// <summary>Everything the user can choose, on one page. Changes apply right away.</summary>
internal sealed partial class SettingsWindow : Window
{
    private readonly SharedContext app;
    private readonly Preferences preferences;
    private readonly Updates? appUpdates;
    private readonly StackPanel page = new() { Spacing = 4, MaxWidth = 800, Padding = new(24, 0, 24, 32) };
    /// <summary>Each shows what is set right now.</summary>
    private readonly List<Action> updates = [];
    private bool isUpdating;

    internal nint Handle { get; }

    internal SettingsWindow(SharedContext app, Updates? appUpdates)
    {
        (this.app, preferences, this.appUpdates) = (app, app.Preferences, appUpdates);
        Handle = WinRT.Interop.WindowNative.GetWindowHandle(this);
        Title = Say("Starport settings");
        AppWindow.SetIcon(App.IconFile);

        var root = new Grid
        {
            FlowDirection = IsRightToLeft ? FlowDirection.RightToLeft : FlowDirection.LeftToRight,
            RowDefinitions = { new() { Height = GridLength.Auto }, new() },
        };
        var title = new Grid { Height = 48, Padding = new(24, 0, 0, 0), Background = new SolidColorBrush(Microsoft.UI.Colors.Transparent) };
        title.Children.Add(new TextBlock
        {
            Text = Title, VerticalAlignment = VerticalAlignment.Center, Style = StyleOf("CaptionTextBlockStyle"),
        });
        root.Children.Add(title);
        var scroller = new ScrollViewer { Content = page, HorizontalScrollMode = ScrollMode.Disabled };
        Grid.SetRow(scroller, 1);
        root.Children.Add(scroller);
        Content = root;
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(title);
        if (AppWindowTitleBar.IsCustomizationSupported()) AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
        if (MicaController.IsSupported()) SystemBackdrop = new MicaBackdrop();
        else root.Style = StyleOf("PlainWindowStyle");
        Place();

        Fill();
        Update();
        preferences.Changed += Update;
        // The user may be back from the settings of Windows.
        Activated += (_, activation) =>
        {
            if (activation.WindowActivationState != WindowActivationState.Deactivated) Update();
        };
        Closed += (_, _) => preferences.Changed -= Update;
    }

    private void Place()
    {
        var scale = Interop.GetDpiForWindow(Handle) / 96.0;
        var screen = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var (width, height) = (Math.Min((int)(760 * scale), screen.Width), Math.Min((int)(820 * scale), screen.Height));
        AppWindow.MoveAndResize(new(
            screen.X + (screen.Width - width) / 2, screen.Y + (screen.Height - height) / 2, width, height));
        if (AppWindow.Presenter is not OverlappedPresenter presenter) return;
        presenter.PreferredMinimumWidth = (int)(520 * scale);
        presenter.PreferredMinimumHeight = (int)(360 * scale);
    }

    internal void BringToFront()
    {
        if (AppWindow.Presenter is OverlappedPresenter { State: OverlappedPresenterState.Minimized } presenter) presenter.Restore();
        Activate();
        Interop.SetForegroundWindow(Handle);
    }

    private void Update()
    {
        isUpdating = true;
        updates.ForEach(update => update());
        isUpdating = false;
    }

    private void Fill()
    {
        AddHeader(Say("Startup"));
        var blocked = new HyperlinkButton
        {
            Content = Say("Turned off in Windows"), NavigateUri = new("ms-settings:startupapps"), Padding = new(8, 4, 8, 4),
        };
        ToolTipService.SetToolTip(blocked, Say("Open Windows startup settings"));
        var launch = Choice(
            [
                (LaunchMode.Never, Say("Do not start")), (LaunchMode.Background, Say("Start in background")),
                (LaunchMode.Window, Say("Open a window")),
            ],
            () => preferences.Settings.Launch, value => new SettingChange.Launch(value));
        AddCard("\uE7E8", Say("At sign-in"), null, blocked, launch);
        updates.Add(() => blocked.Visibility = preferences.Settings.Launch != LaunchMode.Never && Startup.IsBlocked
            ? Visibility.Visible : Visibility.Collapsed);
        AddCard(
            "\uE8FC", Say("Keep Starport in the notification area"),
            Say("Servers stay connected after you close all windows."),
            Switch(() => preferences.Settings.StayInBackground, value => new SettingChange.StayInBackground(value)));

        if (appUpdates is not null)
        {
            AddHeader(Say("Updates"));
            AddCard("\uE895", Say("Check for updates automatically"), null,
                Switch(() => appUpdates.ChecksAutomatically, value => appUpdates.ChecksAutomatically = value));
        }

        AddHeader(Say("File list"));
        AddCard("\uE7B3", Say("Show hidden files"), null,
            Switch(() => preferences.Settings.ShowHiddenFiles, value => new SettingChange.ShowHiddenFiles(value)));
        AddCard("\uE8B7", Say("Keep folders on top"), null,
            Switch(() => preferences.Settings.FoldersOnTop, value => new SettingChange.FoldersOnTop(value)));
        AddCard("\uE8FD", Say("Compact view"), null,
            Switch(() => preferences.Values.IsCompact, value => preferences.Values = preferences.Values with { IsCompact = value }));
        AddCard("\uE8B0", Say("Double-click a file"), null, Choice(
            [(ClickAction.Open, Say("Open")), (ClickAction.Download, Say("Download"))],
            () => preferences.Settings.DoubleClick, value => new SettingChange.DoubleClick(value)));

        AddHeader(Say("Apps"));
        AddCard("\uE70F", Say("Text editor"), null, AppChoice(
            () => Editors.SuggestedTextEditors, () => Editors.UsualTextEditor,
            () => preferences.Settings.TextEditor, value => new SettingChange.TextEditor(value)));
        AddCard("\uE943", Say("Folder editor"), null, AppChoice(
            () => Editors.FolderEditors, () => Editors.FolderEditors.FirstOrDefault(),
            () => preferences.Settings.FolderEditor, value => new SettingChange.FolderEditor(value)));
        AddCard("\uE756", Say("Terminal"), Say("Used for SSH sessions"), AppChoice(
            () => Terminals.All, () => Terminals.Usual,
            () => preferences.Settings.Terminal, value => new SettingChange.Terminal(value)));

        AddHeader(Say("File Explorer"));
        AddCard("\uEC50", Say("On connection"), null, Choice(
            [
                (DriveMode.Mount, Say("Map drive")), (DriveMode.MountAndOpen, Say("Map and open drive")),
                (DriveMode.OnRequest, Say("Do nothing")),
            ],
            () => preferences.Settings.Drives, value => new SettingChange.Drives(value)));

        // The core allows as many as this.
        (uint, string)[] counts = [.. Enumerable.Range(1, 20).Select(count => ((uint)count, $"{count}"))];
        AddHeader(Say("Transfers"));
        AddDownloadFolder();
        AddCard("\uE8C8", Say("If a file exists"), null, Choice(
            [
                (ConflictRule.Ask, Say("Ask")), (ConflictRule.KeepBoth, Say("Keep both")), (ConflictRule.Replace, Say("Replace")),
                (ConflictRule.Skip, Say("Skip")),
            ],
            () => preferences.Settings.Conflicts, value => new SettingChange.Conflicts(value)));
        AddCard(
            "\uE768", Say("Resume when Starport opens"),
            Say("Unfinished transfers go on by themselves. Otherwise, they are paused."),
            Switch(() => preferences.Settings.ResumeTransfers, value => new SettingChange.ResumeTransfers(value)));
        AddCard("\uE72C", Say("Try again automatically"), Say("When the connection to a server is lost"),
            Switch(() => preferences.Settings.RetryTransfers, value => new SettingChange.RetryTransfers(value)));
        AddCard("\uE8CB", Say("Transfers at once"), null, Choice(
            counts, () => preferences.Settings.MaxTransfers, value => new SettingChange.MaxTransfers(value)));
        AddCard("\uE968", Say("At once per server"), null, Choice(
            counts, () => preferences.Settings.MaxTransfersPerServer, value => new SettingChange.MaxTransfersPerServer(value)));
        AddCard("\uE894", Say("Clear finished transfers from list"), null, Choice(
            [
                (ClearRule.Never, Say("Never")), (ClearRule.WhenDone, Say("Immediately")), (ClearRule.AfterFiveMinutes, Say("After 5 minutes")),
                (ClearRule.AfterOneHour, Say("After 1 hour")),
            ],
            () => preferences.Settings.ClearTransfers, value => new SettingChange.ClearTransfers(value)));
        AddCard(
            "\uE81C", Say("Keep finished transfers"), Say("What is not finished always stays until you remove it."), Choice(
            [
                (HistoryRule.UntilQuit, Say("Until Starport exits")), (HistoryRule.OneDay, Say("For 1 day")),
                (HistoryRule.OneWeek, Say("For 1 week")), (HistoryRule.Forever, Say("Forever")),
            ],
            () => preferences.Settings.TransferHistory, value => new SettingChange.TransferHistory(value)));
        AddCard("\uEA8F", Say("Background notifications"), null,
            Switch(() => preferences.Settings.NotifyWhenDone, value => new SettingChange.NotifyWhenDone(value)));
    }

    private void AddDownloadFolder()
    {
        var reset = new Button { Content = Say("Reset") };
        reset.Click += (_, _) => preferences.Change(new SettingChange.DownloadFolder(null));
        var change = new Button { Content = Say("Change…") };
        AutomationProperties.SetName(change, Say("Change download folder"));
        change.Click += async (_, _) =>
        {
            if (await Pickers.Folder(AppWindow.Id, Say("Choose")) is { } folder)
                preferences.Change(new SettingChange.DownloadFolder(folder));
        };
        var place = AddCard("\uE896", Say("Download folder"), "", reset, change);
        updates.Add(() =>
        {
            place.Text = preferences.Downloads;
            reset.Visibility = preferences.Settings.DownloadFolder is null ? Visibility.Collapsed : Visibility.Visible;
        });
    }

    private static Style StyleOf(string name) => (Style)Application.Current.Resources[name];

    private void AddHeader(string title)
    {
        var header = new TextBlock
        {
            Text = title, Style = StyleOf("BodyStrongTextBlockStyle"), Margin = new(1, page.Children.Count == 0 ? 0 : 24, 0, 4),
        };
        AutomationProperties.SetHeadingLevel(header, AutomationHeadingLevel.Level2);
        page.Children.Add(header);
    }

    /// <summary>Returns the text below the title.</summary>
    private TextBlock AddCard(string glyph, string title, string? detail, params FrameworkElement[] controls)
    {
        var card = new Grid
        {
            Style = StyleOf("SettingCardStyle"),
            ColumnDefinitions = { new() { Width = GridLength.Auto }, new(), new() { Width = GridLength.Auto } },
        };
        card.Children.Add(new FontIcon { Glyph = glyph, FontSize = 20 });
        var below = new TextBlock
        {
            Text = detail ?? "", Style = StyleOf("SettingDetailStyle"), TextWrapping = TextWrapping.Wrap,
            Visibility = detail is null ? Visibility.Collapsed : Visibility.Visible,
        };
        var text = new StackPanel
        {
            VerticalAlignment = VerticalAlignment.Center,
            Children = { new TextBlock { Text = title, TextWrapping = TextWrapping.Wrap }, below },
        };
        Grid.SetColumn(text, 1);
        card.Children.Add(text);
        var right = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, VerticalAlignment = VerticalAlignment.Center };
        foreach (var control in controls)
        {
            // They have no label of their own that a screen reader could say.
            if (control is ComboBox or ToggleSwitch) AutomationProperties.SetName(control, title);
            right.Children.Add(control);
        }
        Grid.SetColumn(right, 2);
        card.Children.Add(right);
        page.Children.Add(card);
        return below;
    }

    private ToggleSwitch Switch(Func<bool> get, Func<bool, SettingChange> change) =>
        Switch(get, value => preferences.Change(change(value)));

    private ToggleSwitch Switch(Func<bool> get, Action<bool> set)
    {
        // It leaves room for longer words than these otherwise.
        var control = new ToggleSwitch { MinWidth = 0 };
        control.Toggled += (_, _) =>
        {
            if (!isUpdating) set(control.IsOn);
        };
        updates.Add(() => control.IsOn = get());
        return control;
    }

    private ComboBox Choice<T>((T Value, string Title)[] choices, Func<T> get, Func<T, SettingChange> change)
    {
        var control = new ComboBox { MinWidth = 200, ItemsSource = choices.Select(choice => choice.Title).ToList() };
        control.SelectionChanged += (_, _) =>
        {
            if (!isUpdating && control.SelectedIndex >= 0) preferences.Change(change(choices[control.SelectedIndex].Value));
        };
        updates.Add(() =>
            control.SelectedIndex = Array.FindIndex(choices, choice => EqualityComparer<T>.Default.Equals(choice.Value, get())));
        return control;
    }

    /// <param name="usual">What is used without a choice.</param>
    private ComboBox AppChoice(
        Func<IReadOnlyList<Opener>> suggested, Func<Opener?> usual, Func<string?> get, Func<string?, SettingChange> change)
    {
        var control = new ComboBox { MinWidth = 200, MaxWidth = 280 };
        // Looking for apps takes a moment, and they do not come and go while this is open.
        IReadOnlyList<Opener> known = suggested();
        var automatic = usual() is { } app ? Say($"Automatic ({app.Name})") : Say("Automatic");
        List<Opener> shown = [];
        control.SelectionChanged += async (_, _) =>
        {
            var index = control.SelectedIndex;
            if (isUpdating || index < 0) return;
            if (index <= shown.Count)
            {
                preferences.Change(change(index == 0 ? null : shown[index - 1].Id));
                return;
            }
            // Until there is something else to show.
            Update();
            if (await Pickers.Program(AppWindow.Id) is { } program) preferences.Change(change(program));
        };
        updates.Add(() =>
        {
            var id = get();
            var isKnown = id is null || known.Any(opener => opener.Id.Equals(id, StringComparison.OrdinalIgnoreCase));
            List<Opener> all = isKnown || !File.Exists(id) ? [.. known] : [.. known, new Opener(id!)];
            if (control.Items.Count == 0 || !all.SequenceEqual(shown))
            {
                shown = all;
                control.ItemsSource = shown.Select(opener => opener.Name).Prepend(automatic).Append(Say("Choose another app…")).ToList();
            }
            // One that is gone is the same as none.
            control.SelectedIndex = 1 + shown.FindIndex(opener => opener.Id.Equals(id, StringComparison.OrdinalIgnoreCase));
        });
        return control;
    }
}
