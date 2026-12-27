using StarportCore;

namespace Starport;

/// <summary>Ports that lead through SSH servers, as long as the app is running.</summary>
public sealed class Tunnels
{
    /// <summary>The core keeps it for as long as there is a center, so it must not keep that in turn.</summary>
    private sealed class Observer(Tunnels tunnels) : ITunnelObserver
    {
        private readonly SynchronizationContext context = Threading.Context;
        private readonly WeakReference<Tunnels> tunnels = new(tunnels);

        public void TunnelsChanged() => context.Post(_ =>
        {
            if (tunnels.TryGetTarget(out var target)) target.Changed?.Invoke();
        }, null);
    }

    private readonly SharedContext app;
    private readonly TunnelCenter center;

    /// <summary>There are others, or one of them is doing better or worse than before.</summary>
    public event Action? Changed;

    internal Tunnels(SharedContext app)
    {
        this.app = app;
        center = new(app.Folder, new Observer(this));
        app.Servers.Changed += () =>
        {
            // Those that lead through a server that is a different one now have to start over.
            foreach (var id in center.ServersChanged(app.Servers.Known)) Start(id);
            // They show the names of servers.
            Changed?.Invoke();
        };
    }

    /// <summary>In the order in which they were added.</summary>
    public IReadOnlyList<TunnelReport> Reports => center.Reports(app.Servers.Known);

    /// <summary>Whether there is something to stop.</summary>
    public bool AreInUse => Reports.Any(report => report.IsActive);

    /// <summary>To be filled in.</summary>
    public static SavedTunnel New =>
        new($"{Guid.NewGuid()}", "", [], [new(ForwardKind.Local, "", "", false)], false);

    /// <summary>The SSH servers that a tunnel could go to.</summary>
    public JumpChoices ServersFor(SavedTunnel tunnel) => new(null, tunnel.Through, app.Servers.Known, false);

    /// <summary>Adds the tunnel, or updates the one with the same identity. Fails if it could never work.</summary>
    public void Save(SavedTunnel tunnel)
    {
        if (center.Save(tunnel, app.Servers.Known)) Start(tunnel.Id);
    }

    /// <summary>Also stops it.</summary>
    public void Remove(string id) => center.Remove(id);

    /// <summary>Whatever goes wrong is to be found in the report.</summary>
    public void Start(string id)
    {
        if (Reports.FirstOrDefault(report => report.Tunnel.Id == id) is not { } report) return;
        // Questions are about its SSH server.
        var server = new SavedServer { Host = report.Server ?? report.Title };
        center.Start(id, app.Servers.Known, new SshSetup.System(app.SshConfig), new Questions(server, app));
    }

    public void Stop(string id) => center.Stop(id);

    /// <summary>For when the app has started.</summary>
    public void StartWanted()
    {
        foreach (var report in Reports)
            if (report.Tunnel.StartsWithApp) Start(report.Tunnel.Id);
    }

    /// <summary>For when the app is about to end.</summary>
    public Task StopAll() => center.StopAll();

    internal void NetworkChanged() => center.NetworkChanged();
}
