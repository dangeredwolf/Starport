using Microsoft.UI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Lets the user choose which servers to take over from other apps.</summary>
internal sealed class ImportDialog
{
    private const double width = 420;

    private readonly ContentDialog dialog;
    private readonly List<(CheckBox Box, Bookmark Bookmark)> rows = [];
    private readonly StackPanel list = new() { Spacing = 4 };
    private readonly CheckBox all = new() { Content = Say("Select all"), IsThreeState = true };
    private readonly ProgressBar progress = new() { IsIndeterminate = true };
    private readonly TextBlock empty = new() { TextWrapping = TextWrapping.Wrap };
    private readonly InfoBar note = new() { IsClosable = false };
    private readonly Button choose = new() { Content = Say("Choose files…") };
    /// <summary>While the boxes are changed by us.</summary>
    private bool isFilling;

    /// <summary>Those to take over.</summary>
    public static async Task<IReadOnlyList<Bookmark>> Show(ServerList servers, WindowId window, DialogQueue.Dialog show)
    {
        var form = new ImportDialog(servers, window);
        form.Load(servers.FindBookmarks());
        return await show(form.dialog) == ContentDialogResult.Primary ? form.Chosen : [];
    }

    private ImportDialog(ServerList servers, WindowId window)
    {
        var parts = new StackPanel { Spacing = 12, Width = width };
        parts.Children.Add(new TextBlock
        {
            Text = Say("Starport can add servers from Cyberduck, Mountain Duck, FileZilla, Transmit, and WinSCP. It doesn't " +
                "import passwords, so you'll enter them when you connect."),
            TextWrapping = TextWrapping.Wrap,
        });
        foreach (var part in new UIElement[] { progress, empty, all, list, note, choose }) parts.Children.Add(part);
        dialog = new()
        {
            Title = Say("Import bookmarks"), PrimaryButtonText = Say("Import"), CloseButtonText = Say("Cancel"),
            DefaultButton = ContentDialogButton.Primary,
            Content = new ScrollViewer
            {
                // With room for the frame around what has the keyboard.
                Content = parts, HorizontalScrollMode = ScrollMode.Disabled, Padding = new(8, 4, 16, 4), Margin = new(-8, -4, -16, -4),
            },
        };
        // A click never leads to the state in between, which only says that there are some of each.
        all.Click += (_, _) => CheckAll(Chosen.Count < rows.Count);
        choose.Click += async (_, _) =>
        {
            var files = await Pickers.Files(window, Say("Choose"));
            if (files.Count > 0) Load(servers.ReadBookmarks(files));
        };
    }

    private IReadOnlyList<Bookmark> Chosen => [.. rows.Where(row => row.Box.IsChecked == true).Select(row => row.Bookmark)];

    private async void Load(Task<Bookmarks> loading)
    {
        Fill([]);
        (empty.Visibility, note.IsOpen, choose.IsEnabled) = (Visibility.Collapsed, false, false);
        progress.Visibility = Visibility.Visible;
        try
        {
            var bookmarks = await loading;
            Fill(bookmarks.Found);
            empty.Text = Say("There are no new bookmarks. If yours are in another place or on another computer, choose the files.");
            empty.Visibility = bookmarks.Found.Length == 0 ? Visibility.Visible : Visibility.Collapsed;
            Tell(bookmarks.Note, InfoBarSeverity.Informational);
        }
        catch (StarportException error) { Tell(error.Message, InfoBarSeverity.Error); }
        progress.Visibility = Visibility.Collapsed;
        choose.IsEnabled = true;
    }

    private void Tell(string message, InfoBarSeverity severity) =>
        (note.Message, note.Severity, note.IsOpen) = (message, severity, message.Length > 0);

    private void Fill(IEnumerable<Bookmark> bookmarks)
    {
        rows.Clear();
        list.Children.Clear();
        foreach (var bookmark in bookmarks)
        {
            var content = new StackPanel();
            content.Children.Add(new TextBlock { Text = bookmark.Title, TextTrimming = TextTrimming.CharacterEllipsis });
            content.Children.Add(new TextBlock
            {
                Text = bookmark.Detail, TextTrimming = TextTrimming.CharacterEllipsis,
                Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"], Opacity = 0.8,
            });
            var box = new CheckBox { Content = content, IsChecked = true, HorizontalAlignment = HorizontalAlignment.Stretch };
            AutomationProperties.SetName(box, bookmark.Title);
            AutomationProperties.SetHelpText(box, bookmark.Detail);
            ToolTipService.SetToolTip(box, bookmark.Detail);
            box.Checked += (_, _) => Changed();
            box.Unchecked += (_, _) => Changed();
            rows.Add((box, bookmark));
            list.Children.Add(box);
        }
        Changed();
    }

    private void CheckAll(bool isChecked)
    {
        isFilling = true;
        foreach (var (box, _) in rows) box.IsChecked = isChecked;
        isFilling = false;
        Changed();
    }

    private void Changed()
    {
        if (isFilling) return;
        var count = Chosen.Count;
        all.IsChecked = count == 0 ? false : count == rows.Count ? true : null;
        all.Visibility = rows.Count > 1 ? Visibility.Visible : Visibility.Collapsed;
        dialog.IsPrimaryButtonEnabled = count > 0;
    }
}
