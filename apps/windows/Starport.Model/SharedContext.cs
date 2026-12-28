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
    public int Syncs { get; internal set; }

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
