using System.ComponentModel;
using System.Diagnostics;
using System.Security.Cryptography;
using StarportCore;

namespace Starport;

/// <summary>
/// WinFsp, without which only drivers can show something in File Explorer. Its installer is used the way
/// its author has published and signed it.
/// </summary>
public static class Driver
{
    public const string Site = "https://github.com/winfsp/winfsp";
    /// <summary>Its license asks for this wherever Starport says what it is made of.</summary>
    public const string Notice = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos";

    // Both have to be changed for another version.
    internal const string Installer = $"{Site}/releases/download/v2.2/winfsp-2.2.26323.msi";
    internal const string Digest = "36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19";

    public static bool IsInstalled => Functions.IsDrivePossible();

    /// <summary>Downloads and installs it. Windows asks the user whether that is all right.</summary>
    public static async Task Install()
    {
        var folder = Directory.CreateTempSubdirectory("starport-winfsp-").FullName;
        try
        {
            var file = Path.Combine(folder, "winfsp.msi");
            await Download(file);
            // Nobody gets to exchange it between the check and the installation.
            using var installer = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.Read);
            await Check(installer);
            await Run(file);
        }
        finally
        {
            try { Directory.Delete(folder, recursive: true); }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException) { }
        }
        if (!IsInstalled) throw new IOException(Say("WinFsp was installed, but it cannot be found."));
    }

    private static async Task Download(string file)
    {
        try
        {
            using var client = new HttpClient { Timeout = TimeSpan.FromMinutes(5) };
            await using var source = await client.GetStreamAsync(Installer);
            await using var target = File.Create(file);
            await source.CopyToAsync(target);
        }
        catch (Exception error) when (error is HttpRequestException or OperationCanceledException)
        {
            throw new IOException(Say("WinFsp couldn't be downloaded. Check your internet connection."), error);
        }
    }

    internal static async Task Check(Stream installer)
    {
        if (Convert.ToHexString(await SHA256.HashDataAsync(installer)) != Digest)
            throw new IOException(Say("What was downloaded is not the installer of WinFsp, so it was not run."));
    }

    private static async Task Run(string file)
    {
        const int cancelled = 1602, isFinishedByRestart = 3010, anotherIsRunning = 1618;
        var start = new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "msiexec.exe"))
        {
            ArgumentList = { "/i", file, "/passive", "/norestart" },
        };
        try
        {
            using var process = Process.Start(start)!;
            await process.WaitForExitAsync();
            switch (process.ExitCode)
            {
                case 0 or isFinishedByRestart: return;
                case cancelled: throw new OperationCanceledException(Say("The installation of WinFsp was cancelled."));
                case anotherIsRunning: throw new IOException(Say("Something else is being installed. Try again after that."));
                case var code: throw new IOException(Say($"WinFsp couldn't be installed (error {code})."));
            }
        }
        catch (Win32Exception error)
        {
            throw new IOException(Say($"WinFsp couldn't be installed. {error.Message}"), error);
        }
    }
}
