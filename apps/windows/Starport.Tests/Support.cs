using System.Collections.Concurrent;
using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Runtime.ExceptionServices;
using System.Runtime.InteropServices;
using StarportCore;

// Each brings its own server, folder and main thread.
[assembly: Parallelize(Workers = 6, Scope = ExecutionScope.MethodLevel)]

namespace Starport.Tests;

/// <summary>Something like the main thread of the app.</summary>
internal sealed class MainThread : SynchronizationContext
{
    private readonly BlockingCollection<(SendOrPostCallback Call, object? State)> calls = [];

    public override void Post(SendOrPostCallback call, object? state)
    {
        try { calls.Add((call, state)); }
        // The test is over already.
        catch (InvalidOperationException) { }
    }

    public static Task Run(Func<Task> test)
    {
        var result = new TaskCompletionSource();
        var thread = new Thread(() =>
        {
            var context = new MainThread();
            SetSynchronizationContext(context);
            var task = test();
            task.ContinueWith(_ => context.calls.CompleteAdding(), TaskScheduler.Default);
            foreach (var (call, state) in context.calls.GetConsumingEnumerable()) call(state);
            try
            {
                task.GetAwaiter().GetResult();
                result.SetResult();
            }
            catch (Exception error) { result.SetException(ExceptionDispatchInfo.Capture(error).SourceException); }
        });
        // As in the app, for the shell's sake.
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        return result.Task;
    }
}

/// <summary>A real OpenSSH server running as the current user, serving the folder "files".</summary>
internal sealed partial class TestServer : IDisposable
{
    private static readonly string? tools = new[]
    {
        Environment.GetEnvironmentVariable("STARPORT_OPENSSH"),
        Path.Combine(Environment.SystemDirectory, "OpenSSH"),
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "OpenSSH"),
    }.FirstOrDefault(folder => folder is not null && File.Exists(Path.Combine(folder, "sshd.exe")));

    private static readonly Lock portLock = new();
    private static readonly HashSet<int> usedPorts = [];

    private int port;
    private Process? process;

    public string Root { get; } = Directory.CreateTempSubdirectory("starport-test-").FullName;
    public string Files => At("files");

    private TestServer() => port = ReservePort();

    private static int ReservePort()
    {
        lock (portLock)
        {
            List<TcpListener> held = [];
            try
            {
                for (var attempt = 0; attempt < 100; attempt++)
                {
                    var probe = new TcpListener(IPAddress.Loopback, 0);
                    probe.Start();
                    held.Add(probe);
                    var candidate = ((IPEndPoint)probe.LocalEndpoint).Port;
                    if (usedPorts.Add(candidate)) return candidate;
                }
            }
            finally
            {
                foreach (var probe in held) probe.Stop();
            }
        }
        throw new InvalidOperationException("No free port for sshd");
    }

    private static void ReleasePort(int port)
    {
        lock (portLock) usedPorts.Remove(port);
    }

    public static async Task<TestServer> Start(bool isKnown = true, bool keyIsAccepted = true)
    {
        if (tools is null)
            Assert.Inconclusive(
                "This needs an OpenSSH server. Add it to Windows under Optional features, or set STARPORT_OPENSSH " +
                "to a folder with sshd.exe.");
        var server = new TestServer();
        try
        {
            Directory.CreateDirectory(server.Files);
            foreach (var key in new[] { "host", "key" })
            {
                var start = new ProcessStartInfo(Path.Combine(tools, "ssh-keygen.exe"))
                {
                    CreateNoWindow = true,
                    ArgumentList = { "-q", "-t", "ed25519", "-N", "", "-f", server.At(key) },
                };
                await Process.Start(start)!.WaitForExitAsync();
            }
            server.Write("authorized_keys", keyIsAccepted ? File.ReadAllText(server.At("key.pub")) : "");
            var hostKey = File.ReadAllText(server.At("host.pub"));
            // The version that comes with Windows is too old to know this, and does not start because of it.
            var hasPenalties = await server.Accepts(server.Configuration(withPenalties: true));
            for (var attempt = 0; ; attempt++)
            {
                server.Configure(hasPenalties, isKnown, hostKey);
                var failure = await server.TryStart();
                if (failure is null) return server;
                if (attempt >= 4 || !IsBindFailure(failure))
                    Assert.Fail($"sshd did not start: {failure}");
                server.Stop();
                var previous = server.port;
                server.port = ReservePort();
                ReleasePort(previous);
            }
        }
        catch
        {
            server.Dispose();
            throw;
        }
    }

    private string Configuration(bool withPenalties) => $"""
        ListenAddress 127.0.0.1
        Port {port}
        HostKey "{At("host")}"
        PidFile none
        AuthorizedKeysFile "{At("authorized_keys")}"
        StrictModes no
        {(withPenalties ? "PerSourcePenalties no" : "")}
        PasswordAuthentication no
        KbdInteractiveAuthentication no
        Subsystem sftp "{Path.Combine(tools!, "sftp-server.exe")}" -d "{Files}"
        """;

    private void Configure(bool withPenalties, bool isKnown, string hostKey)
    {
        Write("sshd_config", Configuration(withPenalties));
        // Isolated from the user's own configuration, keys and known hosts.
        Write("ssh_config", $"""
            Host test
            HostName 127.0.0.1
            Port {port}
            IdentityAgent none
            IdentityFile "{At("key")}"
            UserKnownHostsFile "{At("known_hosts")}"
            GlobalKnownHostsFile none

            """);
        if (isKnown)
            Write("known_hosts", $"[127.0.0.1]:{port} {hostKey}");
    }

    private static bool IsBindFailure(string log) =>
        log.Contains("Bind to port", StringComparison.OrdinalIgnoreCase)
        || log.Contains("Cannot bind", StringComparison.OrdinalIgnoreCase)
        || log.Contains("Address already in use", StringComparison.OrdinalIgnoreCase);

    private async Task<bool> Accepts(string configuration)
    {
        Write("sshd_config", configuration);
        using var check = OutOfSight.Start(
            Path.Combine(tools!, "sshd.exe"), "-t", "-f", At("sshd_config"), "-E", At("check"));
        await check.WaitForExitAsync();
        return !File.Exists(At("check")) || !File.ReadAllText(At("check")).Contains("PerSourcePenalties");
    }

    public async Task Start()
    {
        if (await TryStart() is { } failure)
            Assert.Fail($"sshd did not start: {failure}");
    }

    private async Task<string?> TryStart()
    {
        if (File.Exists(At("log"))) File.Delete(At("log"));
        process = OutOfSight.Start(
            Path.Combine(tools!, "sshd.exe"), "-D", "-f", At("sshd_config"), "-E", At("log"));
        string? failure = null;
        await Eventually("the server starts", async () =>
        {
            if (process.HasExited)
            {
                process.WaitForExit();
                failure = File.Exists(At("log")) ? File.ReadAllText(At("log")) : "";
                return true;
            }
            using var client = new TcpClient();
            try { await client.ConnectAsync(IPAddress.Loopback, port); }
            catch (SocketException) { return false; }
            return true;
        });
        return failure;
    }

    /// <summary>As if it had been switched off.</summary>
    public void Stop()
    {
        process?.Kill(entireProcessTree: true);
        process?.WaitForExit();
        process = null;
    }

    public void Dispose()
    {
        Stop();
        if (port != 0)
        {
            ReleasePort(port);
            port = 0;
        }
        for (var attempt = 0; attempt < 10; attempt++)
        {
            try
            {
                Directory.Delete(Root, recursive: true);
                return;
            }
            // Processes take a moment to let go of their files.
            catch (Exception error) when (error is IOException or UnauthorizedAccessException) { Thread.Sleep(100); }
        }
    }

    /// <summary>Existing connections die, but new ones are welcome.</summary>
    public void DropConnections()
    {
        // Only children of this server. Matching by name could end somebody's real SSH session.
        foreach (var child in Process.GetProcesses().Where(other => ParentOf(other) == process!.Id))
            child.Kill(entireProcessTree: true);
    }

    private static unsafe int ParentOf(Process process)
    {
        try
        {
            var info = stackalloc nint[6];
            return NtQueryInformationProcess(process.Handle, 0, info, 6 * sizeof(nint), 0) == 0 ? (int)info[5] : 0;
        }
        catch (Exception error) when (error is System.ComponentModel.Win32Exception or InvalidOperationException)
        {
            return 0;
        }
    }

    [LibraryImport("ntdll")]
    private static unsafe partial int NtQueryInformationProcess(nint process, int what, nint* info, int size, nint used);

    public string At(string name) => Path.Combine(Root, name);
    private void Write(string name, string text) => File.WriteAllText(At(name), text);

    public void Add(string name, string contents = "")
    {
        var file = Path.Combine(Files, name);
        Directory.CreateDirectory(Path.GetDirectoryName(file)!);
        File.WriteAllText(file, contents);
    }

    public string Read(string name) => File.ReadAllText(Path.Combine(Files, name));
    public bool Exists(string name) => Path.Exists(Path.Combine(Files, name));

    /// <summary>What the server calls one of its files.</summary>
    public RemotePath PathOf(string? name = null) =>
        RemotePath.From("/" + Path.Combine(Files, name ?? "").Replace('\\', '/').TrimEnd('/'));

    /// <summary>Waits until a condition holds, while everything else goes on.</summary>
    public static async Task Eventually(string what, Func<Task<bool>> condition, int seconds = 15)
    {
        var limit = Stopwatch.StartNew();
        while (!await condition())
        {
            if (limit.Elapsed.TotalSeconds > seconds) Assert.Fail($"Waited in vain until {what}");
            await Task.Delay(20);
        }
    }

    public static Task Eventually(string what, Func<bool> condition, int seconds = 15) =>
        Eventually(what, () => Task.FromResult(condition()), seconds);
}

internal static class Make
{
    /// <summary>As the core would say it.</summary>
    public static FileItem Item(string name, EntryKind kind = EntryKind.File, ulong? size = null) => new(new(
        RemotePath.From(name).Bytes, name, kind == EntryKind.Directory ? "" : FileItem.ExtensionOf(name), kind, size,
        null, null, null));
}

/// <summary>Instead of the Credential Manager.</summary>
internal sealed class MemorySecrets : ISecretStore
{
    public Dictionary<SecretPurpose, string> Secrets { get; } = [];

    public Task<string?> Find(SecretPurpose purpose) => Task.FromResult(Secrets.GetValueOrDefault(purpose));

    public Task Store(string secret, SecretPurpose purpose)
    {
        Secrets[purpose] = secret;
        return Task.CompletedTask;
    }
}

/// <summary>Instead of windows. Like those, it shows one question at a time.</summary>
internal sealed class TestInterface : IUserInterface
{
    private readonly List<(Question Question, TaskCompletionSource<Answer> Answer)> open = [];

    public Question? Current => open.Count > 0 ? open[0].Question : null;
    public string? SaveTarget { get; set; }

    public async Task<Answer> Ask(Question question, Connection? connection, CancellationToken cancellation = default)
    {
        var entry = (question, Answer: new TaskCompletionSource<Answer>());
        open.Add(entry);
        using (cancellation.Register(() => entry.Answer.TrySetResult(Answer.Cancelled)))
        {
            var answer = await entry.Answer.Task;
            open.Remove(entry);
            return answer;
        }
    }

    /// <summary>What Windows would say about who is there, one after another, and what it was asked for.</summary>
    public Queue<Presence> Presence { get; } = [];
    public List<string> PresenceReasons { get; } = [];

    public Task<Presence> ConfirmPresence(string reason, Connection? connection, CancellationToken cancellation = default)
    {
        PresenceReasons.Add(reason);
        return Task.FromResult(Presence.Dequeue());
    }

    /// <summary>What the user is shown, and what they make of it.</summary>
    public Func<FileProperties, Task<ModeEdit?>> Properties { get; set; } = _ => Task.FromResult<ModeEdit?>(null);

    public Task<ModeEdit?> ShowProperties(FileProperties properties, Connection? connection) => Properties(properties);

    /// <summary>What was calculated, with the title that it is shown under.</summary>
    public List<(string Title, Hashes Hashes)> Hashes { get; } = [];

    public async Task ShowHashes(string title, Hashing hashing, Connection? connection) =>
        Hashes.Add((title, await hashing.Calculate(CancellationToken.None)));

    public Task<string?> AskWhereToSave(string name, Connection? connection) => Task.FromResult(SaveTarget);

    public Task<Connection?> EnterSudo(Connection ordinary, string task, bool opensTab = false) =>
        Task.FromResult<Connection?>(null);

    public async Task<Question> Next()
    {
        await TestServer.Eventually("a question appears", () => Current is not null);
        return Current!;
    }

    /// <summary>Presses a button, once there is one.</summary>
    public async Task Press(string title, string text = "", bool? option = null)
    {
        var question = await Next();
        var choice = question.Choices.ToList().FindIndex(choice => choice.Title == title);
        if (choice < 0)
            Assert.AreEqual(question.Cancel, title, $"Not among {string.Join(", ", question.Choices.Select(c => c.Title))}");
        var entry = open[0];
        entry.Answer.TrySetResult(new(choice < 0 ? null : choice, text, option ?? question.IsOptionOn));
        await TestServer.Eventually("the question goes away", () => !open.Contains(entry));
    }
}

/// <summary>Everything but the windows of the app, connected to a test server.</summary>
internal sealed class TestApp : IDisposable
{
    public TestServer Server { get; }
    public TestInterface Interface { get; } = new();
    public MemorySecrets Secrets { get; } = new();
    public SharedContext Context { get; private set; }
    public Browser Browser { get; private set; }
    public SavedServer Saved { get; }
    /// <summary>Files that would have been opened, and the apps that were asked for.</summary>
    public List<(string File, Opener? Opener)> Launched { get; } = [];
    /// <summary>What would be shown in File Explorer.</summary>
    public List<(string Folder, IReadOnlyList<string> Files)> Revealed { get; } = [];
    /// <summary>What would be in the Recycle Bin.</summary>
    public List<string> Trashed { get; } = [];
    /// <summary>What the user would have been told while in another app.</summary>
    public List<string> Notices { get; } = [];

    public FileList Files => Browser.Files;
    public string[] Rows => [.. Files.Rows.Select(row => row.Name)];
    public string[] Selected => [.. Files.Selection.Select(row => row.Name)];

    static TestApp()
    {
        Edit.Quiet = TimeSpan.FromMilliseconds(100);
        Edit.FirstRetry = TimeSpan.FromMilliseconds(300);
    }

    public TestApp(TestServer server)
    {
        Server = server;
        (Context, Browser) = Make();
        Saved = new() { Name = "Test Server", Host = "test" };
        if (Context.Servers.Servers is [var existing, ..]) Saved = existing;
        else Context.Servers.Save(Saved);
    }

    private (SharedContext, Browser) Make()
    {
        var context = new SharedContext(Server.At("support"), Interface, Secrets, Server.At("ssh_config"));
        // Keeps it from opening apps, and from filling the user's Recycle Bin.
        context.Edits.Launch = (file, opener) =>
        {
            Launched.Add((file, opener));
            return Task.CompletedTask;
        };
        context.Edits.Trash = context.Drives.Trash = file =>
        {
            var target = Path.Combine(Server.At("trash"), Guid.NewGuid().ToString(), Path.GetFileName(file));
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            Directory.Move(file, target);
            Trashed.Add(target);
        };
        context.Edits.Complained += edit => Notices.Add(edit.Describe().Title);
        context.Drives.Complained += status => Notices.Add(status.Describe().Title);
        context.Drives.Reveal = (folder, files) =>
        {
            Revealed.Add((folder, files));
            return Task.CompletedTask;
        };
        return (context, new(context));
    }

    public static async Task<TestApp> With(params (string Name, string Contents)[] files)
    {
        var server = await TestServer.Start();
        foreach (var (name, contents) in files) server.Add(name, contents);
        var app = new TestApp(server);
        await app.Open();
        return app;
    }

    public static Task<TestApp> With(params string[] names) => With([.. names.Select(name => (name, ""))]);

    public async Task Open(string? folder = null)
    {
        Browser.Open(Saved, folder is null ? null : Server.PathOf(folder));
        await Ready();
    }

    public Task Ready() => TestServer.Eventually("the folder is shown", () =>
    {
        if (Browser.State is BrowserState.Failed failed) throw failed.Error;
        return Browser.IsReady && !Browser.IsLoading;
    });

    public Task Shows(params string[] rows) =>
        TestServer.Eventually($"{string.Join(", ", rows)} is shown", () => Rows.SequenceEqual(rows));

    public void Select(params string[] names)
    {
        var rows = Files.Rows.Where(row => names.Contains(row.Name)).ToList();
        Assert.HasCount(names.Length, rows, $"among {string.Join(", ", Rows)}");
        Files.Select(rows);
    }

    public FileItem Row(string name) => Files.Rows.Single(row => row.Name == name);

    public Task TransfersEnd() => TestServer.Eventually(
        "the transfers end", () => Context.Transfers.Transfers.Count > 0 && !Context.Transfers.Active.Any(), 30);

    /// <summary>Those that were there before the app was opened again are read on the side.</summary>
    public async Task<Transfer> Restored()
    {
        await TestServer.Eventually("a transfer is back", () => Context.Transfers.Transfers.Count > 0);
        return Context.Transfers.Transfers[0];
    }

    /// <summary>Something on this PC to upload.</summary>
    public string Local(string name, string contents)
    {
        var file = Path.Combine(Server.At("local"), name);
        Directory.CreateDirectory(Path.GetDirectoryName(file)!);
        File.WriteAllText(file, contents);
        return file;
    }

    /// <summary>Quits and opens the app again.</summary>
    public async Task Relaunch(Func<Task> meanwhile)
    {
        await Context.Transfers.Stop();
        Quit();
        await meanwhile();
        (Context, Browser) = Make();
        Context.Edits.Restore();
    }

    private void Quit()
    {
        Context.Edits.Stop();
        foreach (var connection in Context.Connections.All.ToList()) Context.Connections.Close(connection);
        Browser.Dispose();
    }

    public void Dispose()
    {
        // Nobody else can use its files before that.
        Context.Transfers.Stop().Wait(TimeSpan.FromSeconds(5));
        Quit();
        Server.Dispose();
    }
}
