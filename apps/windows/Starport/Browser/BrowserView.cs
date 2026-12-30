using System.Runtime.InteropServices;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using StarportCore;
using Windows.ApplicationModel.DataTransfer;

namespace Starport;

/// <summary>What is in a tab: the files in a folder, or a message in their place.</summary>
public sealed partial class BrowserView : UserControl
{
    private readonly SharedContext app = App.Current.Context;
    private readonly MessageView message = new() { Visibility = Visibility.Collapsed };
    /// <summary>Says what a search did not get to see.</summary>
    private readonly InfoBar leftOut = new() { IsClosable = false, Severity = InfoBarSeverity.Warning };
    private readonly Button leftOutAction = new();
    private readonly DispatcherQueueTimer reveal;

    /// <summary>Tabs can move from one to another.</summary>
    internal MainWindow Window { get; set; }
    internal TabViewItem Tab { get; }
    internal Browser Browser { get; }
    internal FileListView List { get; }
    internal Drops Drops { get; } = new();
    internal FileList Files => Browser.Files;

    internal BrowserView(MainWindow window)
    {
        Window = window;
        Tab = new() { Tag = this };
        Browser = new(app);
        Browser.AskSudo = AskSudo;
        List = new(this);
        var layers = new Grid { RowDefinitions = { new() { Height = GridLength.Auto }, new() } };
        Grid.SetRow(List, 1);
        Grid.SetRowSpan(message, 2);
        layers.Children.Add(leftOut);
        layers.Children.Add(List);
        layers.Children.Add(message);
        Content = layers;
        leftOut.ActionButton = leftOutAction;
        leftOutAction.Click += (_, _) =>
        {
            if (Files.CanSearchWithSudo) EnterSudo(Say("Searching all folders"));
            else Files.SearchAgain();
        };
        Files.StatusChanged += ShowLeftOut;
        Files.SearchEnded += () => Window.SearchEnded(this);
        // Most folders open at once. Flashing a message in between only makes it feel slower.
        reveal = DispatcherQueue.CreateTimer();
        reveal.Interval = TimeSpan.FromMilliseconds(300);
        reveal.IsRepeating = false;
        reveal.Tick += (_, _) => ShowMessage(isLate: true);
        message.ActionChosen += () =>
        {
            if (Browser.State is BrowserState.Empty) Window.Run(Command.Connect);
            else if (Browser.State is BrowserState.Loading) Browser.Stop();
            else if (Browser.CanRetryWithSudo) ToggleSudo();
            else Browser.Reload();
        };
        Browser.Changed += Changed;
        app.Servers.Changed += ServersChanged;
        PreviewKeyDown += (_, key) =>
        {
            if (Commands.For(key.OriginalKey, isGlobal: false) is not { } command || key.OriginalSource is TextBox) return;
            // Buttons in messages have their own idea of what Enter is for.
            if (Browser.IsReady || command is Command.Back or Command.Stop) key.Handled = Window.Run(command);
        };
        ShowMessage(isLate: false);
    }

    internal void Close()
    {
        reveal.Stop();
        app.Servers.Changed -= ServersChanged;
        List.Dispose();
        Browser.Dispose();
    }

    private void ServersChanged() => ShowMessage(isLate: true);

    private void Changed()
    {
        if (Browser.State is BrowserState.Loading)
        {
            if (message.Visibility == Visibility.Visible) ShowMessage(isLate: true);
            else if (!reveal.IsRunning) reveal.Start();
        }
        else ShowMessage(isLate: false);
    }

    private void ShowMessage(bool isLate)
    {
        if (!isLate) reveal.Stop();
        var text = Message.For(Browser, app.Servers.Servers.Count > 0);
        // What disappears keeps the focus at first, and then loses it to some button far away.
        var isSwapped = message.Visibility == Visibility.Visible != text is not null && HasFocus;
        if (text is not null) message.Show(text);
        message.Visibility = text is null ? Visibility.Collapsed : Visibility.Visible;
        List.Visibility = text is null ? Visibility.Visible : Visibility.Collapsed;
        ShowLeftOut();
        if (isSwapped) FocusContent();
    }

    private void ShowLeftOut()
    {
        var status = List.Visibility == Visibility.Visible ? Files.SearchStatus : null;
        var number = Format.Count((ulong)(status?.Missed ?? 0));
        if (status?.Problem is { } problem) leftOut.Message = Say($"The search was interrupted: {problem}");
        else if (status?.Missed > 0)
            leftOut.Message = Say(
                status.Missed, $"{number} folder couldn't be searched.", $"{number} folders couldn't be searched.");
        leftOutAction.Content = Files.CanSearchWithSudo ? Say("Enter sudo mode…") : Say("Try again");
        leftOutAction.Visibility = status?.Problem is not null || Files.CanSearchWithSudo ? Visibility.Visible : Visibility.Collapsed;
        leftOut.IsOpen = status is { Problem: not null } or { Missed: > 0 };
    }

    private bool HasFocus
    {
        get
        {
            if (XamlRoot is null) return false;
            for (var element = FocusManager.GetFocusedElement(XamlRoot) as DependencyObject; element is not null;
                 element = VisualTreeHelper.GetParent(element))
                if (element == this) return true;
            return false;
        }
    }

    /// <summary>Has the keyboard work here.</summary>
    internal void FocusContent()
    {
        // Nothing in a new tab can have it before it has a size.
        UpdateLayout();
        if (List.Visibility == Visibility.Visible) List.FocusList();
        else message.Focus(FocusState.Programmatic);
    }

    internal string Title => FolderTitle;
    private string FolderTitle => Browser.Location is not { } location || Browser.State is BrowserState.Empty ? Say("New tab")
        : location.Folder is { IsRoot: false } folder ? folder.DisplayName : location.Server.Title;

    internal string LongTitle => Browser.State is BrowserState.Empty ? "Starport"
        : Browser.Location is { Folder.IsRoot: false } location ? $"{Title} – {location.Server.Title}" : Title;

    internal string Status
    {
        get
        {
            if (!Browser.IsReady) return "";
            var number = Format.Count((ulong)Files.Rows.Count);
            var count = Files.SearchStatus switch
            {
                null => Format.Items(Files.Rows.Count),
                { IsPartial: true } => Say($"The first {number} results"),
                _ => Say(Files.Rows.Count, $"{number} result", $"{number} results"),
            };
            if (Files.Selection.Count == 0) return count;
            number = Format.Count((ulong)Files.Selection.Count);
            var selected = Say(Files.Selection.Count, $"{number} item selected", $"{number} items selected");
            // Nobody knows how much is in a folder.
            if (Files.Selection.All(item => item is { IsFolder: false, Size: not null }))
                selected += "  " + Format.Size(Files.Selection.Aggregate(0UL, (sum, item) => sum + item.Size!.Value));
            return $"{count}   |   {selected}";
        }
    }

    internal bool IsBusy => Browser.IsLoading || Files.IsWorking;

    internal void ToggleSudo()
    {
        if (Browser.Connection?.Ordinary != null) Browser.ExitSudo();
        else EnterSudo();
    }

    /// <param name="task">What for, if that is not up to the user.</param>
    private async void EnterSudo(string? task = null)
    {
        if (Browser.Connection is not { } connection) return;
        await app.Interface.Try(Say("Couldn't enter sudo mode"), connection, () => Browser.EnterSudo(connection, task));
    }

    private async Task<Connection?> AskSudo(Connection connection, string? task)
    {
        if (!connection.CanElevate) return null;
        var request = await connection.Session.PrepareSudo(new Cancellation());
        if (Browser.Connection != connection) return null;
        var isPasswordless = request.IsPasswordless();
        // Sudo asks for the password of whoever is logged in. That cannot be somebody else.
        var user = new TextBox { Header = Say("User"), Text = request.User(), IsEnabled = false };
        var password = new PasswordBox { Header = Say("Sudo password"), Password = request.Password() ?? "" };
        var save = new CheckBox { Content = Say("Remember sudo password in Credential Manager") };
        List<string> lines = [];
        if (task is not null) lines.Add(Say($"{task} requires elevated permissions."));
        lines.Add(Say("You can temporarily enable sudo operations in this tab."));
        lines.Add(isPasswordless
            ? Say($"{request.Account()} has passwordless sudo enabled.") : Say($"Enter the password of {request.Account()}."));
        var parts = new StackPanel { Spacing = 12, Width = 400 };
        parts.Children.Add(new TextBlock
        {
            Text = string.Join("\n\n", lines),
            TextWrapping = TextWrapping.Wrap,
        });
        if (!isPasswordless)
        {
            parts.Children.Add(user);
            parts.Children.Add(password);
            parts.Children.Add(save);
        }
        var dialog = new ContentDialog
        {
            Title = Say("Enter sudo mode?"), Content = parts,
            PrimaryButtonText = Say("Enter sudo mode"),
            CloseButtonText = Say("Cancel"), DefaultButton = ContentDialogButton.Close,
        };
        var result = await Window.Dialogs.Show(show => show(dialog), ContentDialogResult.None, default);
        if (result != ContentDialogResult.Primary || Browser.Connection != connection) return null;
        var session = await request.Confirm(password.Password, save.IsChecked == true, new Cancellation());
        if (Browser.Connection == connection) return new Connection(connection, session);
        session.Disconnect();
        return null;
    }

    internal bool IsPossible(Command command) => command switch
    {
        Command.Back => Browser.CanGoBack,
        Command.Forward => Browser.CanGoForward,
        Command.Up => Browser.CanGoUp,
        Command.Home or Command.Refresh => Browser.Location is not null,
        Command.Disconnect => Browser.Connection is not null,
        Command.OpenShell => Browser.Connection is { } connection && Terminals.CanOpen(connection.Server),
        Command.ShowInExplorer => Browser.Connection?.Ordinary == null && Browser.IsReady && Browser.Connection?.IsEstablished == true,
        Command.OpenInEditor => Browser.Connection?.Ordinary == null && Browser.IsReady && Browser.Connection?.IsEstablished == true
            && Files.Selection.All(item => item.IsFolder) && Editors.FolderEditor(app.Preferences) is not null,
        Command.Pin => Browser.IsReady && Browser.Connection is not null && Files.Folder is not null
            && Files.Selection.All(item => item.IsFolder),
        Command.Stop => IsBusy,
        Command.NewFolder or Command.Upload or Command.UploadFolder => Browser.IsReady && Files.CanAdd,
        Command.Synchronize => SyncPlace.Of(Browser) is not null,
        Command.NewSymlink => Browser.IsReady && Files.CanCreateSymlink,
        Command.NewVault => Browser.IsReady && Files.CanCreateVault,
        Command.LockVault => Files.OpenVault is not null,
        Command.ShowOriginal => Browser.IsReady && Files.CanShowOriginal,
        Command.ShowInFolder => Browser.IsReady && Files.CanShowInFolder,
        Command.Paste => Browser.IsReady && Files.CanAdd && Drops.CanPaste,
        Command.Rename => Browser.IsReady && Files.CanChange && Files.Selection.Count == 1,
        Command.Delete => Browser.IsReady && Files.CanChange,
        Command.Open or Command.Download or Command.DownloadTo or Command.CopyPath or Command.Properties =>
            Browser.IsReady && Files.Selection.Count > 0,
        Command.OpenInNewTab => Browser.IsReady && Files.Selection is [{ IsFolder: true }],
        Command.SelectAll => Browser.IsReady && Files.Rows.Count > 0,
        _ => true,
    };

    internal void Run(Command command)
    {
        switch (command)
        {
            case Command.Back: Browser.GoBack(); break;
            case Command.Forward: Browser.GoForward(); break;
            case Command.Up: Browser.GoUp(); break;
            case Command.Home: Browser.GoHome(); break;
            case Command.Refresh:
                Browser.Refresh();
                Files.SearchAgain();
                break;
            case Command.Stop: Browser.Stop(); break;
            case Command.Disconnect: app.Connections.Close(Browser.Connection?.Ordinary ?? Browser.Connection!); break;
            case Command.ShowInExplorer:
                Window.ShowInExplorer(
                    Browser.Connection!, Files.Folder, [.. Files.Selection.Select(Files.PathOf)]);
                break;
            case Command.OpenShell: Window.OpenShell(Browser.Connection!.Server); break;
            case Command.Pin: TogglePin(); break;
            case Command.Open: Files.Open().Forget(); break;
            case Command.OpenInNewTab: Window.OpenInNewTab(Files.PathOf(Files.Selection[0])); break;
            case Command.OpenInEditor: OpenInEditor(); break;
            case Command.ShowOriginal: Files.ShowOriginal(); break;
            case Command.ShowInFolder: Files.ShowInFolder(); break;
            case Command.Download: Files.Download(); break;
            case Command.DownloadTo: DownloadTo(); break;
            case Command.Rename: List.Rename(); break;
            case Command.Properties: Files.ShowProperties(); break;
            case Command.Delete: Files.Delete().Forget(); break;
            case Command.CopyPath: CopyPath(); break;
            case Command.NewFolder: Files.NewFolder(); break;
            case Command.NewSymlink: NewSymlink(); break;
            case Command.NewVault: NewVault(); break;
            case Command.LockVault: Browser.LockVault(); break;
            case Command.Upload: Upload(); break;
            case Command.UploadFolder: UploadFolder(); break;
            case Command.Paste: Drops.Paste(Files).Forget(); break;
            case Command.SelectAll: List.SelectAll(); break;
        }
    }

    /// <summary>The selected folders, or the one that is shown.</summary>
    private IReadOnlyList<RemotePath> TargetFolders => Files.Folder is not { } folder ? []
        : Files.Selection.Count == 0 ? [folder] : [.. Files.Selection.Select(Files.PathOf)];

    /// <summary>Whether these are in the sidebar already.</summary>
    internal bool ArePinned => Browser.Connection is { } connection && TargetFolders is { Count: > 0 } folders
        && folders.All(folder => app.Servers.IsPinned(connection.Server.Id, folder));

    private void TogglePin()
    {
        if (Browser.Connection is not { } connection) return;
        var folders = TargetFolders;
        if (ArePinned) app.Servers.Unpin(connection.Server.Id, folders);
        else Window.Try(() => app.Servers.Pin(connection.Server, folders));
    }

    private async void OpenInEditor()
    {
        if (Browser.Connection is not { } connection || TargetFolders is not { Count: > 0 } folders
            || Editors.FolderEditor(app.Preferences) is not { } editor) return;
        await app.Interface.Try(Say($"Couldn't open the folder in {editor.Name}"), connection,
            () => app.Drives.Open(connection, folders, editor));
    }

    private async void DownloadTo()
    {
        if (await Pickers.Folder(Window.AppWindow.Id, Say("Download")) is { } folder) Files.Download(folder);
    }

    private async void NewSymlink()
    {
        var (connection, folder) = (Files.Connection, Files.Folder);
        var name = new TextBox { Header = Say("Name") };
        var target = new TextBox { Header = Say("Target path"), PlaceholderText = Say("Relative paths start in this folder.") };
        var dialog = new ContentDialog
        {
            Title = Say("New symbolic link"),
            Content = new StackPanel { Spacing = 12, Children = { name, target } },
            PrimaryButtonText = Say("Create"), CloseButtonText = Say("Cancel"), IsPrimaryButtonEnabled = false,
            DefaultButton = ContentDialogButton.Primary,
        };
        void Validate(object sender, TextChangedEventArgs args) =>
            dialog.IsPrimaryButtonEnabled = FileList.IsValidSymlink(name.Text, target.Text);
        name.TextChanged += Validate;
        target.TextChanged += Validate;
        name.Loaded += (_, _) => name.Focus(FocusState.Programmatic);
        var result = await Window.Dialogs.Show(show => show(dialog), ContentDialogResult.None, default);
        if (result == ContentDialogResult.Primary && connection == Files.Connection && folder == Files.Folder)
            Files.NewSymlink(name.Text, target.Text);
    }

    private async void NewVault()
    {
        var (connection, folder) = (Files.Connection, Files.Folder);
        var name = new TextBox { Header = Say("Name") };
        var password = new PasswordBox { Header = Say("Password"), PlaceholderText = Say("At least 8 characters") };
        var again = new PasswordBox { Header = Say("Repeat password") };
        var remember = new CheckBox { Content = Say("Remember in Credential Manager"), IsChecked = true };
        var text = new TextBlock
        {
            Text = Say("Everything in it is encrypted on this computer, including names. Cryptomator can open it as " +
                "well. Without the password, nobody can recover the files."),
            TextWrapping = TextWrapping.Wrap,
        };
        var dialog = new ContentDialog
        {
            Title = Say("New vault"),
            Content = new StackPanel { Spacing = 12, Children = { text, name, password, again, remember } },
            PrimaryButtonText = Say("Create"), CloseButtonText = Say("Cancel"), IsPrimaryButtonEnabled = false,
            DefaultButton = ContentDialogButton.Primary,
        };
        void Validate() =>
            dialog.IsPrimaryButtonEnabled = FileList.IsValidVault(name.Text, password.Password, again.Password);
        name.TextChanged += (_, _) => Validate();
        password.PasswordChanged += (_, _) => Validate();
        again.PasswordChanged += (_, _) => Validate();
        name.Loaded += (_, _) => name.Focus(FocusState.Programmatic);
        var result = await Window.Dialogs.Show(show => show(dialog), ContentDialogResult.None, default);
        if (result == ContentDialogResult.Primary && connection == Files.Connection && folder == Files.Folder)
            Files.NewVault(name.Text, password.Password, remember.IsChecked == true);
    }

    private async void Upload()
    {
        var (connection, target) = (Files.Connection, Files.Folder);
        Files.Upload(await Pickers.Files(Window.AppWindow.Id, Say("Upload")), target, connection);
    }

    private async void UploadFolder()
    {
        var (connection, target) = (Files.Connection, Files.Folder);
        if (await Pickers.Folder(Window.AppWindow.Id, Say("Upload")) is { } folder) Files.Upload([folder], target, connection);
    }

    private void CopyPath() =>
        Copy(string.Join("\n", Files.Selection.Select(item => Files.PathOf(item).Text)));

    internal static async void Copy(string text)
    {
        // Only one app can use the clipboard at a time, and usually not for long.
        for (var attempts = 10; ; attempts--)
        {
            try
            {
                var data = new DataPackage();
                data.SetText(text);
                Clipboard.SetContent(data);
                // So that it is still there after the app was closed.
                Clipboard.Flush();
                return;
            }
            catch (COMException error)
            {
                if (attempts <= 1)
                {
                    App.Current.Tell(Say("Couldn't copy"), error.Message, null);
                    return;
                }
            }
            await Task.Delay(50);
        }
    }
}
