using System.Diagnostics;
using StarportCore;

namespace Starport;

/// <summary>Opens shells on servers, in whichever app the user has for that.</summary>
public static class Terminals
{
    private static IEnumerable<(Opener Opener, string[] Arguments)> Known =>
        from terminal in Functions.Terminals()
        let program = terminal.Ids.Select(Environment.ExpandEnvironmentVariables).FirstOrDefault(File.Exists)
        where program is not null
        select (new Opener(program, terminal.Name), terminal.Arguments ?? []);

    /// <summary>Those that are installed.</summary>
    public static List<Opener> All => [.. Known.Select(known => known.Opener)];

    /// <summary>
    /// What to use without a choice: preferably the one that comes with Windows. If there is none, Windows opens
    /// a window by itself.
    /// </summary>
    public static Opener? Usual => All.FirstOrDefault();

    public static bool CanOpen(SavedServer server) => server.Kind == ServerKind.Sftp;

    public static void Open(SavedServer server, SharedContext app)
    {
        if (server.Address.ShellCommand(app.Servers.Known, new SshSetup.System(app.SshConfig)) is not { } command) return;
        Process.Start(StartInfo([.. command], app.Preferences.Settings.Terminal))?.Dispose();
    }

    /// <param name="chosen">One that is gone is the same as none.</param>
    internal static ProcessStartInfo StartInfo(IReadOnlyList<string> command, string? chosen)
    {
        var known = Known.ToList();
        var index = known.FindIndex(each => each.Opener.Id.Equals(chosen, StringComparison.OrdinalIgnoreCase));
        if (index < 0 && File.Exists(chosen)) return new(chosen!, ["-e", .. command]);
        if (known.Count == 0) return new(command[0], command.Skip(1));
        var (opener, arguments) = known[Math.Max(index, 0)];
        // Windows Terminal starts another command after each of these.
        var isWindowsTerminal = Path.GetFileName(opener.Id).Equals("wt.exe", StringComparison.OrdinalIgnoreCase);
        return new(opener.Id, [.. arguments, .. isWindowsTerminal ? command.Select(part => part.Replace(";", @"\;")) : command]);
    }
}
