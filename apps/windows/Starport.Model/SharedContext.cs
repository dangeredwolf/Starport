using StarportCore;

namespace Starport;

/// <summary>
/// What the whole app shares. Tests make their own, to stay clear of the user's files and passwords.
/// </summary>
public sealed class SharedContext
{
    public string Folder { get; }
    public IUserInterface Interface { get; }
    public ISecretStore Secrets { get; }
    public TrustedCertificates Certificates { get; }
    public ServerList Servers { get; }
    public Preferences Preferences { get; }
    /// <summary>Used instead of <c>~/.ssh/config</c>.</summary>
    public string? SshConfig { get; }
    public Connections Connections { get; }
    public TransferCenter Transfers { get; }
    public EditCenter Edits { get; }
    public DriveCenter Drives { get; }
    public Tunnels Tunnels { get; }
    /// <summary>How many folders are being synchronized right now.</summary>
    public int Syncs => syncs.Count;
    private readonly Dictionary<FolderSync, Task> syncs = [];

    /// <summary>The network is not what it was a moment ago, or the computer just woke up.</summary>
    public event Action? NetworkChanged;

    public SharedContext(string folder, IUserInterface ui, ISecretStore secrets, string? sshConfig = null)
    {
        Folder = folder;
        Interface = ui;
        Secrets = secrets;
        SshConfig = sshConfig;
        Directory.CreateDirectory(folder);
        Certificates = new(folder);
        Servers = new(folder);
        Preferences = new(folder);
        Connections = new(this);
        Transfers = new(this);
        Edits = new(this, Path.Combine(folder, "Edits"));
        Drives = new(this, Path.Combine(folder, "Drives"));
        Tunnels = new(this);
    }

    /// <summary>
    /// To be asked before a server that is in the list is saved with other details, or removed if there are none.
    /// If this has to do with whether the user must confirm that it is them, they have to do so now. Returns
    /// whether to go on.
    /// </summary>
    public async Task<bool> MayChangeServer(Guid id, SavedServer? replacement)
    {
        if (Servers.Find(id) is not { } current) return true;
        var isLost = current.LosesGuard(replacement);
        var isNew = !current.RequiresPresence && replacement is { RequiresPresence: true };
        if (!isLost && !isNew) return true;
        var presence = await Interface.ConfirmPresence(isLost
            ? Say($"Confirm that it is you to change how “{current.Title}” is protected.")
            : Say($"Confirm that it is you to protect “{current.Title}”."), null);
        if (presence != Presence.Unavailable) return presence == Presence.Confirmed;
        // Nobody could connect like that. Without this, there would be no way out of it.
        if (isLost) return true;
        Interface.Tell(
            Say("Windows Hello is not available"),
            Say("Set it up in the settings of Windows, under Accounts > Sign-in options, and try again."), null);
        return false;
    }

    /// <summary>To be called when it starts. The result is to be called when that is over.</summary>
    internal Action Began(FolderSync sync)
    {
        var ended = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        syncs.Add(sync, ended.Task);
        return () =>
        {
            syncs.Remove(sync);
            ended.SetResult();
        };
    }

    /// <summary>Done once they have written down how far they got.</summary>
    public Task StopSyncs()
    {
        var ending = Task.WhenAll(syncs.Values.ToArray());
        foreach (var sync in syncs.Keys.ToArray()) sync.Stop();
        return ending;
    }

    /// <summary>
    /// Dead connections look fine until used, and then take time to be noticed. So call this when
    /// there is reason to think that they are dead.
    /// </summary>
    public void OnNetworkChanged()
    {
        Connections.NetworkChanged();
        Tunnels.NetworkChanged();
        NetworkChanged?.Invoke();
    }
}
