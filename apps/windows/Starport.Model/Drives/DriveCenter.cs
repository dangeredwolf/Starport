using System.Diagnostics;
using System.Security.Cryptography;
using System.Text;
using StarportCore;

namespace Starport;

/// <summary>Shows every server in File Explorer for as long as it is connected.</summary>
public sealed class DriveCenter
{
    private readonly SharedContext app;
    private readonly string folder;
    private readonly Heartbeat heartbeat;
    private readonly List<ServerDrive> drives = [];
    /// <summary>Those that are just being put away.</summary>
    private readonly Dictionary<ServerDrive, Task> endings = [];
    private bool isRunning;
    /// <summary>While the user is asked about the driver, or it is being installed.</summary>
    private Task<bool>? driver;
    private bool hasAsked;

    /// <summary>Those that are connected, and those that were not done when they still were.</summary>
    public IReadOnlyList<ServerDrive> Drives => drives;
    /// <summary>Whether servers were wanted in File Explorer when we last looked.</summary>
    internal bool IsWanted { get; private set; }
    public bool IsInstalling { get; private set; }

    public event Action? Changed;
    public event Action? Progressed;
    /// <summary>The user is probably looking at File Explorer, and should know about this.</summary>
    public event Action<DriveStatus>? Complained;
    /// <summary>What was complained about is no longer true.</summary>
    public event Action<DriveStatus>? Resolved;

    // Tests do these their own way.
    internal Func<bool> HasDriver { get; set; } = () => Driver.IsInstalled;
    internal Func<Task> InstallDriver { get; set; } = Driver.Install;
    internal Func<string, IReadOnlyList<string>, Task> Reveal { get; set; } = Explorer.Show;
    internal Action<string> Trash { get; set; } = RecycleBin.Add;
    internal Action<string, Opener> Launch { get; set; } = (folder, opener) => opener.Open(folder);

    /// <summary>Whether the user is looking at a server. Others are only connected to finish something.</summary>
    public Func<Connection, bool> IsShown { get; set; } = _ => true;

    /// <summary>Only does something once it is started.</summary>
    internal DriveCenter(SharedContext app, string folder)
    {
        this.app = app;
        this.folder = folder;
        heartbeat = new(() =>
        {
            foreach (var drive in drives.Where(drive => drive.IsUploading).ToList()) drive.Update();
            Progressed?.Invoke();
        });
        app.Connections.StateChanged += connection =>
        {
            Connected(connection);
            // It may have another name or start folder now.
            drives.Find(drive => drive.Connection == connection)?.Renew().Forget();
        };
        app.Connections.Closed += connection =>
        {
            foreach (var drive in drives.Where(drive => drive.Connection == connection).ToList()) Disconnect(drive);
        };
        app.Connections.FolderChangedHere += (connection, folder) =>
            drives.Find(drive => drive.Connection == connection)?.LookAgain(folder);
        app.Preferences.Changed += PreferencesChanged;
        app.NetworkChanged += () =>
        {
            foreach (var drive in drives.ToList()) drive.TryAgain(evenStuck: false);
        };
    }

    public void Start()
    {
        if (isRunning) return;
        isRunning = true;
        IsWanted = app.Preferences.MountsServers;
        foreach (var connection in app.Connections.All.ToList()) Connected(connection);
        ResumeUploads();
    }

    private ServerDrive DriveFor(Connection connection)
    {
        if (drives.Find(drive => drive.Connection == connection) is { } known) return known;
        // This one goes on with what the last one has left.
        drives.RemoveAll(drive => drive.IsDisconnected && drive.Connection.Server.IsSameConnection(connection.Server));
        // Until that is over, what it has left is not free.
        var identity = IdentityOf(connection.Server);
        var drive = new ServerDrive(connection, this,
            [.. endings.Where(ending => IdentityOf(ending.Key.Connection.Server) == identity).Select(ending => ending.Value)]);
        drives.Add(drive);
        return drive;
    }

    private void Connected(Connection connection)
    {
        if (!isRunning || !connection.IsEstablished || !app.Connections.All.Contains(connection)
            || drives.Exists(drive => drive.Connection == connection)) return;
        if (IsWanted && HasDriver())
        {
            MountNew(connection).Forget();
            return;
        }
        // They were promised to be uploaded, whether anybody gets to see the server in File Explorer or not.
        if (HasLeftovers(connection.Server)) DriveFor(connection).Resume().Forget();
        if (IsWanted) MountAll(connection, insists: false).Forget();
    }

    /// <summary>One that has just been connected.</summary>
    private async Task MountNew(Connection connection)
    {
        var drive = DriveFor(connection);
        await drive.Mount();
        if (app.Preferences.Settings.Drives != DriveMode.MountAndOpen || drive.Place is null || !IsShown(connection))
            return;
        // There may be a lot above it that means nothing to the user.
        try { await Show(connection, await connection.StartFolder(default)); }
        catch (Exception error)
        {
            // The tab that shows the server has more to say about that.
            Trace.TraceError($"Cannot show {connection.Server.Title} in File Explorer: {error}");
        }
    }

    private async Task MountAll(Connection? asking, bool insists)
    {
        if (!await GetDriver(asking, insists) || !isRunning || !IsWanted) return;
        foreach (var connection in app.Connections.All.Where(connection => connection.IsEstablished).ToList())
            DriveFor(connection).Mount().Forget();
    }

    private void Disconnect(ServerDrive drive)
    {
        if (drive.IsDisconnected || endings.ContainsKey(drive)) return;
        endings[drive] = End();

        async Task End()
        {
            await Task.Yield();
            await drive.Close();
            endings.Remove(drive);
            if (drive.Report.Files.Length == 0) drives.Remove(drive);
            OnChanged();
        }
    }

    private void PreferencesChanged()
    {
        // Others are of no interest.
        if (!isRunning || app.Preferences.MountsServers == IsWanted) return;
        IsWanted = !IsWanted;
        if (IsWanted) MountAll(null, insists: true).Forget();
        else foreach (var drive in drives.ToList()) drive.Unmount().Forget();
    }

    internal async void TryAgain(ServerDrive drive)
    {
        if (!IsWanted) await drive.Resume();
        else if (await GetDriver(drive.Connection, insists: true)) await drive.Mount();
    }

    /// <summary>Shows some files in File Explorer, or else what is in <paramref name="folder"/>.</summary>
    public async Task Show(Connection connection, RemotePath? folder = null, IReadOnlyList<RemotePath>? files = null)
    {
        if (await Mounted(connection) is not { Place: { } root } drive) return;
        var place = folder is null ? root : drive.PlaceOf(folder) ?? throw OutOfReach(connection, folder);
        await Reveal(place, [.. (files ?? []).Select(drive.PlaceOf).OfType<string>()]);
    }

    /// <summary>Opens folders in an app that works with whole folders. It uses them like any others on this PC.</summary>
    public async Task Open(Connection connection, IReadOnlyList<RemotePath> folders, Opener opener)
    {
        if (await Mounted(connection) is not { } drive) return;
        // Starting something may take a moment, and it looks at the folder.
        var places = folders.Select(folder => drive.PlaceOf(folder) ?? throw OutOfReach(connection, folder)).ToList();
        await Task.Run(() => places.ForEach(place => Launch(place, opener)));
    }

    /// <summary>Unlike others, Windows has no way out of what the drive shows.</summary>
    private static IOException OutOfReach(Connection connection, RemotePath folder)
    {
        var (path, shown) = (folder.Text, connection.Server.Folder);
        return new(shown.Length == 0
            ? Say($"“{path}” is not on the drive.")
            : Say($"“{path}” is not on the drive, which shows “{shown}”. " +
              $"You can choose another folder where you edit the server."));
    }

    /// <summary>Nothing if the user does not want the driver, or has disconnected.</summary>
    private async Task<ServerDrive?> Mounted(Connection connection)
    {
        if (!await GetDriver(connection, insists: true) || !app.Connections.All.Contains(connection)) return null;
        var drive = DriveFor(connection);
        await drive.Mount();
        if (drive.State is DriveState.Failed { Error: var error }) throw error;
        return drive.Place is null ? null : drive;
    }

    /// <summary>
    /// Whether there is one. If not, the user may want to install it, but is only asked once unless they
    /// insist on something that needs it.
    /// </summary>
    private Task<bool> GetDriver(Connection? connection, bool insists)
    {
        if (HasDriver()) return Task.FromResult(true);
        if (driver is not null) return driver;
        if (hasAsked && !insists) return Task.FromResult(false);
        hasAsked = true;
        return driver = Ask();

        async Task<bool> Ask()
        {
            await Task.Yield();
            try
            {
                var answer = await app.Interface.Ask(new(
                    Say("Show your servers in File Explorer?"),
                    Say("While connected to a server, it can be mounted as network drive on your PC. This " +
                    "functionality requires installing WinFsp."))
                {
                    Choices =
                    [
                        new(Say("Install WinFsp"), Say("Downloads 2 MB. Windows asks you to allow the installation.")),
                        new(Say("Do not show servers there"), Say("You can change that later in the settings.")),
                    ],
                    Cancel = Say("Not now"),
                    Link = (Driver.Notice, Driver.Site),
                }, connection);
                if (answer.Choice == 1)
                    app.Preferences.Change(new SettingChange.Drives(DriveMode.OnRequest));
                if (answer.Choice != 0) return false;
                IsInstalling = true;
                OnChanged();
                await InstallDriver();
                return true;
            }
            catch (Exception error)
            {
                if (!error.IsCancellation())
                    app.Interface.Tell(Say("Servers cannot be shown in File Explorer yet"), error.Message, connection);
                return false;
            }
            finally
            {
                IsInstalling = false;
                driver = null;
                OnChanged();
            }
        }
    }

    /// <summary>The same for the same server, whatever it is called and wherever it starts.</summary>
    private string IdentityOf(SavedServer server)
    {
        var isSftp = server.Kind == ServerKind.Sftp;
        var host = isSftp ? server.Host : ToAsciiLower(server.Host);
        var port = isSftp ? $"{server.Port}" : $"{server.Port ?? server.Kind.DefaultPort()}";
        var region = server.Region ?? "";
        var key = isSftp && !string.IsNullOrEmpty(server.SshKey) ? server.SshKey : "";
        string[] identity = [$"{server.Kind}", host, port, server.User, region, key];
        // Private networks often use the same names for different servers.
        foreach (var jump in WayTo(server.Address))
            identity = [.. identity, jump.Server ?? "", jump.Host, $"{jump.Port}", jump.User, jump.SshKey ?? ""];
        return Convert.ToHexStringLower(SHA256.HashData(Encoding.UTF8.GetBytes(string.Join('\0', identity))))[..20];
    }

    /// <summary>Where the servers on the way are, as a saved one may be changed to be another server.</summary>
    private Jump[] WayTo(ServerAddress address)
    {
        try { return address.RoutedJumps(app.Servers.Known); }
        catch (StarportException) { return address.Jumps; }
    }

    private static string ToAsciiLower(string text) => string.Create(text.Length, text, static (chars, source) =>
    {
        for (var i = 0; i < source.Length; i++)
            chars[i] = source[i] is >= 'A' and <= 'Z' ? (char)(source[i] + 32) : source[i];
    });

    /// <summary>What has not been uploaded is kept there. There are several as only one drive can use each.</summary>
    internal IReadOnlyList<string> Storages(SavedServer server) =>
        [.. Enumerable.Range(1, 3).Select(number => Path.Combine(folder, $"{IdentityOf(server)}-{number}"))];

    /// <summary>
    /// In the order in which to try them. Those with something left to upload come first, or else nobody
    /// would ever get to it.
    /// </summary>
    internal IReadOnlyList<string> StoragesToUse(SavedServer server) =>
        [.. Storages(server).OrderBy(storage => HasLeftovers(storage) ? 0 : 1)];

    internal static bool HasLeftovers(string storage) =>
        Directory.Exists(storage) && Directory.EnumerateFiles(storage, "*.json").Any();

    /// <summary>Whether changes that were made in the drive of this server are not on it yet.</summary>
    public bool HasLeftovers(SavedServer server) => Storages(server).Any(HasLeftovers);

    /// <summary>Connects to the servers that do not have everything yet.</summary>
    private void ResumeUploads()
    {
        foreach (var server in app.Servers.Servers.Where(HasLeftovers))
            app.Connections.Open(server).StartFolder(default).Forget();
    }

    /// <summary>
    /// The letter that a server had the last time. Others get one that no server is used to, so that
    /// letters mean the same thing every day.
    /// </summary>
    internal string? LetterFor(SavedServer server)
    {
        var known = app.Preferences.Values.DriveLetters;
        if (known.TryGetValue(IdentityOf(server), out var letter)) return letter;
        var taken = Environment.GetLogicalDrives().Select(drive => drive[..1]).Concat(known.Values).ToHashSet();
        return Enumerable.Range('D', 'Z' - 'D' + 1).Reverse().Select(letter => $"{(char)letter}")
            .FirstOrDefault(letter => !taken.Contains(letter));
    }

    internal void Remember(string letter, SavedServer server)
    {
        var values = app.Preferences.Values;
        // If somebody else had it for once, it can still have it again the next time.
        if (values.DriveLetters.ContainsKey(IdentityOf(server))) return;
        app.Preferences.Values = values with
        {
            DriveLetters = new(values.DriveLetters) { [IdentityOf(server)] = letter },
        };
    }

    /// <summary>Before quitting. Nothing is lost by it. Returns what to wait for, if there is anything.</summary>
    public Task? Stop()
    {
        isRunning = false;
        foreach (var drive in drives.ToList()) Disconnect(drive);
        heartbeat.IsRunning = false;
        return endings.Count == 0 ? null : Task.WhenAll(endings.Values.ToList());
    }

    /// <summary>Whether something in File Explorer would be gone without us.</summary>
    public bool IsInUse => drives.Exists(
        drive => drive.State is DriveState.Starting or DriveState.Mounted || drive.IsUploading);

    public IReadOnlyList<string> Unsent =>
        [.. drives.Where(drive => !drive.IsDisconnected).SelectMany(drive => drive.Unsent).Select(file => file.Path.DisplayName)];

    /// <summary>Everything there is something to say about.</summary>
    public IReadOnlyList<DriveStatus> Statuses => [.. drives.SelectMany(DriveStatus.Of)];

    public void ClearFinished()
    {
        drives.ForEach(drive => drive.ForgetKeptBoth());
        drives.RemoveAll(drive => drive.IsDisconnected && !endings.ContainsKey(drive));
        OnChanged();
    }

    internal void OnChanged()
    {
        heartbeat.IsRunning = drives.Exists(drive => drive.IsUploading);
        Changed?.Invoke();
    }

    internal void Complain(DriveStatus status) => Complained?.Invoke(status);
    internal void Resolve(DriveStatus status) => Resolved?.Invoke(status);

    internal Task Ask(DriveStatus status) => status.Ask(app.Interface);

    /// <summary>For the list of transfers.</summary>
    internal void ShowCopy(DriveStatus.KeptBoth status) =>
        Show(status.Drive.Connection, status.Copy.Parent(), [status.Copy]).Forget();
}
