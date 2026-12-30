using Microsoft.UI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.Windows.Storage.Pickers;
using StarportCore;

namespace Starport;

/// <summary>Asks how to reach a server, to connect to a new one or change a saved one.</summary>
public sealed partial class ServerDialog : ContentDialog
{
    private sealed record Choice(string Title, params (ServerKind Kind, string Title)[] Options);

    /// <summary>The protocols, each with the kinds of encryption to choose from. The first is the safest.</summary>
    private static readonly Choice[] protocols =
    [
        new("SFTP (SSH)", (ServerKind.Sftp, "SSH")),
        new(
            "FTP", (ServerKind.FtpTls, Say("Explicit TLS")),
            (ServerKind.FtpImplicitTls, Say("Implicit TLS (legacy)")),
            (ServerKind.FtpUnencrypted, Say("None (insecure)"))),
        new(Say("S3/compatible"), (ServerKind.S3, "HTTPS"), (ServerKind.S3Unencrypted, Say("None (insecure)"))),
        new(Say("SMB (Windows)"), (ServerKind.Smb, "SMB 3"), (ServerKind.SmbUnencrypted, Say("None (insecure)"))),
        new("WebDAV", (ServerKind.Webdav, "HTTPS"), (ServerKind.WebdavUnencrypted, Say("None (insecure)"))),
        new("NFS", (ServerKind.Nfs, Say("None (insecure)"))),
    ];

    private SavedServer server;
    private readonly ServerList saved = App.Current.Context.Servers;
    private readonly JumpFields through;
    private bool isFilling;

    internal ServerDialog(SavedServer? initial, bool isEditing, WindowId window)
    {
        server = initial ?? new();
        through = new(Say("Connect through"), Say("Jump host"), saved.JumpChoices(server));
        InitializeComponent();
        Way.Children.Add(through.Panel);
        Title = isEditing ? Say("Edit server") : Say("Connect to a server");
        PrimaryButtonText = isEditing ? Say("Save") : Say("Connect");
        CloseButtonText = Say("Cancel");
        Protocol.Header = Say("Protocol");
        Encryption.Header = Say("Encryption");
        Port.Header = Say("Port");
        SshKey.Header = Say("SSH key");
        ChooseKey.Content = Say("Browse…");
        Region.Header = Say("Region");
        SshKey.PlaceholderText = Region.PlaceholderText = Say("Automatic");
        Title_.Header = Say("Name");
        Title_.PlaceholderText = Say("Optional");
        Symbol.Header = Say("Icon");
        Symbol.ItemsSource = ServerIcon.All.ToList();
        SymbolColor.Header = Say("Icon color");
        SymbolColor.ItemsSource = ServerColor.All.ToList();
        Keep.Content = Say("Keep in sidebar");
        Keep.Visibility = isEditing ? Visibility.Collapsed : Visibility.Visible;
        Guard.Content = Say("Require Windows Hello to connect");
        // It goes by the servers in the sidebar.
        Keep.Checked += (_, _) => Guard.IsEnabled = true;
        Keep.Unchecked += (_, _) => Guard.IsEnabled = false;
        Protocol.ItemsSource = protocols.Select(protocol => protocol.Title).ToList();
        Fill();
        Protocol.SelectionChanged += (_, _) =>
        {
            if (!isFilling) Select(protocols[Protocol.SelectedIndex].Options[0].Kind);
        };
        Encryption.SelectionChanged += (_, _) =>
        {
            if (!isFilling && Encryption.SelectedIndex >= 0) KindChanged();
        };
        // One that this version does not know stays, unless the user chooses something. Filling the form does not.
        Symbol.SelectionChanged += (_, _) =>
        {
            if (Symbol.SelectedItem is ServerIcon icon && icon != ServerIcon.Of(server)) server = server with { Icon = icon.Id };
        };
        SymbolColor.SelectionChanged += (_, _) =>
        {
            if (SymbolColor.SelectedItem is ServerColor color && color != ServerColor.Of(server))
                server = server with { IconColor = color.Id };
        };
        Host.TextChanged += (_, _) =>
        {
            TakeAddress();
            Validate();
        };
        Port.TextChanged += (_, _) => Validate();
        User.TextChanged += (_, _) => Validate();
        through.Changed += Validate;
        // What is tried first depends on it.
        SshKey.TextChanged += (_, _) => KindChanged();
        ChooseKey.Click += async (_, _) =>
        {
            // Only one picker at a time, and one that fails must not take the app with it.
            ChooseKey.IsEnabled = false;
            try
            {
                var picker = new FileOpenPicker(window) { CommitButtonText = Say("Choose"), FileTypeFilter = { "*" } };
                if (await picker.PickSingleFileAsync() is { } file) SshKey.Text = InHome(file.Path);
            }
            catch (Exception error)
            {
                App.Current.Record(error);
            }
            finally
            {
                ChooseKey.IsEnabled = true;
            }
        };
        // The first field that can have the keyboard gets it, but few people need another protocol.
        Protocol.IsTabStop = Encryption.IsTabStop = false;
        Host.GotFocus += (_, _) => Protocol.IsTabStop = Encryption.IsTabStop = true;
        if (!isEditing && server.Host.Length > 0 && server.NeedsUser)
            Loaded += (_, _) =>
            {
                Protocol.IsTabStop = Encryption.IsTabStop = true;
                User.Focus(FocusState.Programmatic);
            };
        TextBox[] fields = [Host, Port, User, Folder, SshKey, Region, Title_];
        foreach (var field in fields)
            field.GotFocus += (_, _) =>
            {
                // As in other dialogs of Windows, so that typing replaces what is there.
                if (field.FocusState != FocusState.Pointer) field.SelectAll();
            };
    }

    /// <summary>The server, and whether to keep it in the sidebar. Nothing if the user cancelled.</summary>
    internal static async Task<(SavedServer Server, bool Keep)?> Show(
        SavedServer? initial, bool isEditing, WindowId window, DialogQueue.Dialog show)
    {
        var dialog = new ServerDialog(initial, isEditing, window);
        return await show(dialog) == ContentDialogResult.Primary
            ? (dialog.Entered, isEditing || dialog.Keep.IsChecked == true) : null;
    }

    /// <summary>
    /// Starting with <c>~/</c>, as on the Mac and Linux, so that it also works for the same person on
    /// another computer.
    /// </summary>
    private static string InHome(string path)
    {
        var home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile).TrimEnd('\\', '/');
        if (home.Length == 0 || path.Length <= home.Length + 1
            || !path.StartsWith(home, StringComparison.OrdinalIgnoreCase)
            || path[home.Length] is not ('\\' or '/'))
            return path;
        return "~/" + path[(home.Length + 1)..].Replace('\\', '/');
    }

    private void Fill()
    {
        Select(server.Kind);
        Host.Text = server.Host;
        Port.Text = server.Port?.ToString() ?? "";
        User.Text = server.User;
        Folder.Text = server.Folder;
        SshKey.Text = server.SshKey ?? "";
        Region.Text = server.Region ?? "";
        Title_.Text = server.Name;
        Guard.IsChecked = server.RequiresPresence;
        Symbol.SelectedItem = ServerIcon.Of(server);
        SymbolColor.SelectedItem = ServerColor.Of(server);
        KindChanged();
    }

    private ServerKind Kind => protocols[Protocol.SelectedIndex].Options[Encryption.SelectedIndex].Kind;

    private void Select(ServerKind kind)
    {
        isFilling = true;
        Protocol.SelectedIndex = Array.FindIndex(protocols, protocol => protocol.Options.Any(option => option.Kind == kind));
        var options = protocols[Protocol.SelectedIndex].Options;
        Encryption.ItemsSource = options.Select(option => option.Title).ToList();
        Encryption.SelectedIndex = Array.FindIndex(options, option => option.Kind == kind);
        isFilling = false;
        KindChanged();
    }

    private void KindChanged()
    {
        var kind = Kind;
        // There is nothing to choose for some, but it is good to know.
        Encryption.IsEnabled = protocols[Protocol.SelectedIndex].Options.Length > 1;
        KeyRow.Visibility = kind == ServerKind.Sftp ? Visibility.Visible : Visibility.Collapsed;
        Way.Visibility = kind.CanJump() ? Visibility.Visible : Visibility.Collapsed;
        Region.Visibility = kind.IsS3() ? Visibility.Visible : Visibility.Collapsed;
        Host.Header = kind.IsS3() ? Say("Endpoint") : Say("Server");
        User.Header = kind.IsS3() ? Say("Access key") : kind == ServerKind.Nfs ? Say("User ID") : Say("User");
        Folder.Header = kind.IsS3() ? Say("Bucket") : kind.IsSmb() ? Say("Share") : Say("Folder");
        Port.PlaceholderText = kind.DefaultPort().ToString();
        Host.PlaceholderText = kind switch
        {
            ServerKind.Sftp => Say("example.com"),
            _ when kind.IsS3() => SavedServer.Amazon,
            _ => "example.com",
        };
        User.PlaceholderText = kind switch
        {
            ServerKind.Sftp => Say("SSH or Windows username"),
            ServerKind.Smb => Say("Required"),
            ServerKind.SmbUnencrypted => Say("Guest"),
            ServerKind.Nfs => Say("Nobody"),
            _ => Say("Anonymous"),
        };
        Folder.PlaceholderText = kind.IsS3() ? Say("All buckets")
            : kind.IsSmb() ? Say("All shares")
            : kind == ServerKind.Nfs ? Say("All shared folders")
            : kind.IsWebdav() ? Say("From URL")
            : Say("Home folder");
        Note.Severity = kind.IsUnencrypted() ? InfoBarSeverity.Warning : InfoBarSeverity.Informational;
        Note.Message = kind switch
        {
            ServerKind.Sftp when Entered.SshKey is not null =>
                Say("Starport will use this SSH key when connecting"),
            ServerKind.Sftp =>
                Say("Starport will use your default SSH key when connecting"),
            ServerKind.FtpTls =>
                Say("Recommended for most FTP servers. The server must support TLS."),
            ServerKind.FtpImplicitTls =>
                Say("Only for older servers that require it, usually on port 990."),
            ServerKind.FtpUnencrypted or ServerKind.WebdavUnencrypted =>
                Say("Others on this network can read your password and files."),
            ServerKind.S3 =>
                Say("Leave the endpoint blank for Amazon S3. Starport will ask for the secret key when you connect."),
            ServerKind.Webdav =>
                Say("Paste a WebDAV URL or enter a Nextcloud or ownCloud hostname."),
            ServerKind.Nfs =>
                Say("NFS does not support encryption in Starport. It should be used on trusted local networks or remote ones through a VPN."),
            ServerKind.S3Unencrypted =>
                Say("Others on this network can read your files. Your secret key stays private."),
            ServerKind.Smb =>
                Say("The server must support SMB 3 encryption."),
            _ =>
                Say("Others on this network can read your files. Guest access requires this option."),
        };
        Validate();
    }

    /// <summary>Takes apart a whole address that was pasted where only the host belongs.</summary>
    private void TakeAddress()
    {
        // What is there so far is not much of a server yet, but enough for this.
        if ((Entered with { Host = "" }).Pasted(Host.Text) is not { } pasted) return;
        server = pasted;
        Fill();
        Host.Select(Host.Text.Length, 0);
    }

    private ushort? EnteredPort => ushort.TryParse(Port.Text.Trim(), out var port) && port > 0 ? port : null;

    /// <summary>Whether it is clear how to get there.</summary>
    private bool HasWay => !Kind.CanJump() || through.Entered is not null;

    private string? Route(SavedServer server)
    {
        if (server.Through is null || server.Host.Length == 0) return null;
        try { return string.Join(" → ", [.. server.Address.Route(saved.Known), server.Title]); }
        catch (StarportException) { return null; }
    }

    private void Validate()
    {
        var entered = Entered;
        through.ShowRoute(Route(entered));
        // Without a user, we would be a guest, and those cannot use encryption.
        IsPrimaryButtonEnabled =
            entered.Address.IsComplete() && !entered.NeedsUser && HasWay && (Port.Text.Trim().Length == 0 || EnteredPort is not null);
    }

    private SavedServer Entered
    {
        get
        {
            var host = Host.Text.Trim();
            var region = Region.Text.Trim();
            var key = SshKey.Text.Trim();
            return server with
            {
                Kind = Kind, Host = host.Length == 0 && Kind.IsS3() ? SavedServer.Amazon : host, Port = EnteredPort,
                User = User.Text.Trim(), Folder = Folder.Text.Trim(), Name = Title_.Text.Trim(),
                Region = Kind.IsS3() && region.Length > 0 ? region : null,
                SshKey = Kind == ServerKind.Sftp && key.Length > 0 ? key : null,
                Through = SavedJumps.From(Kind.CanJump() ? through.Entered ?? [] : []),
                RequiresPresence = Guard.IsChecked == true && Keep.IsChecked == true,
            };
        }
    }
}
