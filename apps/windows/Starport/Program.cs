using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.Windows.AppLifecycle;
using Windows.ApplicationModel.Activation;

namespace Starport;

/// <summary>What the app was started with.</summary>
/// <param name="Addresses">Places to open.</param>
/// <param name="SupportFolder">Where to keep servers and settings, to try things without touching one's own.</param>
/// <param name="SshConfig">Used instead of <c>~/.ssh/config</c>.</param>
/// <param name="IsInBackground">Windows has started it, and nobody is waiting for a window.</param>
internal sealed record LaunchArguments(IReadOnlyList<string> Addresses, string? SupportFolder, string? SshConfig, bool IsInBackground = false)
{
    public static LaunchArguments Parse(IReadOnlyList<string> arguments)
    {
        List<string> addresses = [];
        string? folder = null, config = null;
        var isInBackground = false;
        for (var i = 0; i < arguments.Count; i++)
        {
            switch (arguments[i])
            {
                case "--support-folder" when i + 1 < arguments.Count: folder = Path.GetFullPath(arguments[++i]); break;
                case "--ssh-config" when i + 1 < arguments.Count: config = Path.GetFullPath(arguments[++i]); break;
                case Startup.InBackground: isInBackground = true; break;
                // Nothing after it is an option. Links from elsewhere come this way.
                case "--": addresses.AddRange(arguments.Skip(i + 1)); return new(addresses, folder, config, isInBackground);
                case var other: addresses.Add(other); break;
            }
        }
        return new(addresses, folder, config, isInBackground);
    }

    /// <summary>What another instance passed on to this one.</summary>
    public static LaunchArguments From(AppActivationArguments activation) => activation.Data switch
    {
        IProtocolActivatedEventArgs protocol => new([protocol.Uri.OriginalString], null, null),
        // The whole command line. The first is the app itself.
        ILaunchActivatedEventArgs launch => Parse(Split(launch.Arguments).Skip(1).ToList()),
        _ => new([], null, null),
    };

    private static unsafe string[] Split(string commandLine)
    {
        if (string.IsNullOrWhiteSpace(commandLine)) return [];
        var arguments = Interop.CommandLineToArgvW(commandLine, out var count);
        var result = new string[count];
        for (var i = 0; i < count; i++) result[i] = new(arguments[i]);
        Interop.LocalFree((nint)arguments);
        return result;
    }
}

internal static class Program
{
    [STAThread]
    private static void Main(string[] arguments)
    {
        WinRT.ComWrappersSupport.InitializeComWrappers();
        var launch = LaunchArguments.Parse(arguments);
        // One at a time, as two would get in each other's way when both upload the same file.
        var main = AppInstance.FindOrRegisterForKey(launch.SupportFolder ?? "Starport");
        if (!main.IsCurrent)
        {
            Interop.AllowSetForegroundWindow(main.ProcessId);
            var activation = AppInstance.GetCurrent().GetActivatedEventArgs();
            // Waiting for this on the main thread would block it for good.
            Task.Run(() => main.RedirectActivationToAsync(activation).AsTask()).Wait();
            return;
        }
        Localization.Start();
        // Until the process is gone.
        using var running = new Mutex(false, Updates.Mutex);
        Application.Start(parameters =>
        {
            SynchronizationContext.SetSynchronizationContext(
                new DispatcherQueueSynchronizationContext(DispatcherQueue.GetForCurrentThread()));
            var app = new App(launch);
        });
    }
}
