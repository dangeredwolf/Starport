using System.Runtime.CompilerServices;
using System.Text.Json;
using StarportCore;

namespace Starport.Tests;

[TestClass]
public sealed class ConnectingTests
{
    [TestMethod]
    public Task Keys_are_enough() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("hello.txt");
        CollectionAssert.AreEqual(new[] { "hello.txt" }, app.Rows);
        Assert.IsTrue(app.Browser.Connection!.IsEstablished);
        Assert.IsNull(app.Interface.Current);
    });

    [TestMethod]
    public Task Unknown_servers_are_asked_about_once() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start(isKnown: false);
        server.Add("hello.txt");
        using (var app = new TestApp(server))
        {
            app.Browser.Open(app.Saved);
            var question = await app.Interface.Next();
            Assert.StartsWith("Trust the server “", question.Title);
            Assert.StartsWith("SHA256:", question.Evidence!.Value.Text);
            await app.Interface.Press("Trust and connect");
            await app.Ready();
            // The answer is in known_hosts, for ssh to use as well.
            await app.Relaunch(() => Task.CompletedTask);
            await app.Open();
            CollectionAssert.AreEqual(new[] { "hello.txt" }, app.Rows);
        }
    });

    [TestMethod]
    public Task Declining_a_question_leaves_the_tab_usable() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start(isKnown: false);
        using var app = new TestApp(server);
        app.Browser.Open(app.Saved);
        await app.Interface.Press("Cancel");
        await TestServer.Eventually("it says so", () => Message.For(app.Browser)?.Title.Contains("was not accepted") == true);
        app.Browser.Reload();
        await app.Interface.Press("Trust and connect");
        await app.Ready();
    });

    [TestMethod]
    public Task Moving_on_takes_the_question_away() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start(isKnown: false);
        using var app = new TestApp(server);
        app.Browser.Open(app.Saved);
        await app.Interface.Next();
        app.Browser.Stop();
        await TestServer.Eventually("the question goes away", () => app.Interface.Current is null);
        Assert.AreEqual("Stopped", Message.For(app.Browser)!.Title);
    });

    [TestMethod]
    public Task Refused_keys_are_explained() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start(keyIsAccepted: false);
        using var app = new TestApp(server);
        app.Browser.Open(app.Saved);
        await TestServer.Eventually("it fails", () => app.Browser.State is BrowserState.Failed);
        var message = Message.For(app.Browser)!;
        Assert.AreEqual("Couldn't log in to “Test Server”", message.Title);
        Assert.Contains("key: refused by the server", message.Detail);
        Assert.IsNull(app.Interface.Current);
    });

    [TestMethod]
    public Task A_dead_server_can_be_left_at_any_time() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start();
        server.Add("hello.txt");
        using var app = new TestApp(server);
        // Reserved for documentation, so nothing answers and nothing says so either.
        app.Browser.Open(new SavedServer { Name = "Dead", Host = "192.0.2.1" });
        await Task.Delay(500);
        Assert.AreEqual("Connecting to “Dead”…", Message.For(app.Browser)!.Title);
        await app.Open();
        CollectionAssert.AreEqual(new[] { "hello.txt" }, app.Rows);
        app.Browser.GoBack();
        app.Browser.Stop();
        Assert.AreEqual("Stopped", Message.For(app.Browser)!.Title);
    });

    [TestMethod]
    public Task Recovers_when_the_server_drops_the_connection() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("folder/hello.txt");
        app.Server.DropConnections();
        await app.Open("folder");
        CollectionAssert.AreEqual(new[] { "hello.txt" }, app.Rows);
    });

    [TestMethod]
    public Task Disconnecting_empties_the_tab() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("one/two/x");
        app.Browser.Open("one");
        await app.Ready();
        app.Browser.Open("two");
        await app.Ready();
        app.Browser.GoBack();
        await app.Ready();
        Assert.IsTrue(app.Browser.CanGoBack);
        Assert.IsTrue(app.Browser.CanGoForward);

        app.Context.Connections.Close(app.Browser.Connection!);
        Assert.IsEmpty(app.Rows);
        Assert.AreEqual("No server selected", Message.For(app.Browser, hasServers: true)!.Title);
        Assert.IsNull(app.Browser.Location);
        Assert.IsFalse(app.Browser.CanGoBack);
        Assert.IsFalse(app.Browser.CanGoForward);
        Assert.IsFalse(app.Browser.CanGoUp);
        app.Browser.GoBack();
        app.Browser.GoForward();
        app.Browser.GoUp();
        app.Browser.GoHome();
        app.Browser.Reload();
        Assert.IsEmpty(app.Context.Connections.All);

        app.Browser.Open(app.Saved);
        await app.Ready();
        Assert.IsFalse(app.Browser.CanGoBack);
        Assert.IsFalse(app.Browser.CanGoForward);
    });

    // When to look for them, when to ask and when to save is up to the core, which has its own tests.

    [TestMethod]
    public Task Passwords_are_found_where_they_were_saved() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var (ui, secrets) = (new TestInterface(), new MemorySecrets());
        var questions = new Questions(
            new() { Kind = ServerKind.FtpTls, Host = "example.com", User = "alice" }, folder.App(ui, secrets));
        var purpose = new SecretPurpose.Password("alice", "example.com", 21, Scheme.FtpTls);

        async Task<SecretAnswer?> Ask(bool retry, bool remember)
        {
            var result = questions.Secret(new SecretRequest.Password("alice", "example.com", 21, [], retry), null, default);
            var question = await ui.Next();
            Assert.Contains(retry ? "not accepted" : "Password for alice", question.Title);
            Assert.IsTrue(question.Field!.IsSecret);
            await ui.Press("Connect", "secret", remember);
            return await result;
        }
        Assert.IsNull(await questions.SavedSecret(purpose, default));
        Assert.AreEqual(new SecretAnswer("secret", false), await Ask(retry: false, remember: false));
        Assert.AreEqual(new SecretAnswer("secret", true), await Ask(retry: true, remember: true));
        Assert.IsEmpty(secrets.Secrets);
        await questions.SaveSecret(purpose, "secret", default);
        Assert.AreEqual("secret", await questions.SavedSecret(purpose, default));
    });

    [TestMethod]
    public Task Unencrypted_connections_come_with_a_warning() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var ui = new TestInterface();
        var questions = new Questions(
            new() { Kind = ServerKind.FtpUnencrypted, Host = "example.com", User = "alice" },
            folder.App(ui, new MemorySecrets()));
        var pending = questions.Secret(new SecretRequest.Password("alice", "example.com", 21, [], false), null, default);
        Assert.Contains("not encrypted", (await ui.Next()).Text);
        await ui.Press("Cancel");
        Assert.IsNull(await pending);
    });

    [TestMethod]
    public void Passwords_go_by_everything_that_matters()
    {
        string Target(ushort port, Scheme scheme) =>
            new SecretPurpose.Password("alice", "example.com", port, scheme).Target();
        var schemes = Enum.GetValues<Scheme>();
        Assert.HasCount(schemes.Length, schemes.Select(scheme => Target(21, scheme)).Distinct().ToList());
        Assert.AreNotEqual(Target(2201, Scheme.Sftp), Target(2202, Scheme.Sftp));
        // These are found where they have always been.
        Assert.AreEqual("Starport:sftp://alice@example.com:22", Target(22, Scheme.Sftp));
        Assert.AreEqual("Starport:ftp-tls://alice@example.com:21", Target(21, Scheme.FtpTls));
        Assert.AreEqual("Starport:smb://alice@example.com:445", Target(445, Scheme.Smb));
        Assert.AreEqual(@"Starport:key:C:\key", new SecretPurpose.KeyFile(@"C:\key").Target());
        Assert.AreEqual("Starport:vault:abc", new SecretPurpose.Vault("abc").Target());
    }

    [TestMethod]
    public Task Another_start_folder_does_not_stop_transfers() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"), ("sub/x.txt", "x"));
        var connection = app.Browser.Connection!;
        var transfer = app.Context.Transfers.Upload([app.Local("a.txt", "mine")], app.Server.PathOf(), connection);
        await app.Interface.Next();
        var edited = app.Saved with { Name = "Renamed", Folder = app.Server.PathOf("sub").Text };
        app.Context.Servers.Save(edited);
        Assert.AreSame(connection, app.Context.Connections.Open(edited));
        Assert.AreEqual(edited, connection.Server);
        app.Browser.Open(edited);
        await app.Shows("x.txt");
        Assert.IsTrue(transfer.IsActive);
        await app.Interface.Press("Replace");
        await app.TransfersEnd();
        Assert.AreEqual("mine", app.Server.Read("a.txt"));
        // Somewhere else is another matter.
        Assert.AreNotSame(connection, app.Context.Connections.Open(edited with { User = "somebody-else" }));
    });

    [TestMethod]
    public Task Closed_connections_can_be_collected() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start();
        server.Add("hello.txt");
        using var app = new TestApp(server);
        var (weakConnection, weakSession) = await OpenAndClose(app);

        await TestServer.Eventually("the closed connection and session are collected", () =>
        {
            GC.Collect();
            GC.WaitForPendingFinalizers();
            GC.Collect();
            return !weakConnection.TryGetTarget(out _) && !weakSession.TryGetTarget(out _);
        });
    });

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static async Task<(WeakReference<Connection>, WeakReference<Session>)> OpenAndClose(TestApp app)
    {
        var connection = app.Context.Connections.Open(app.Saved);
        var items = await connection.Contents(app.Server.PathOf());
        Assert.HasCount(1, items);
        var refs = (new WeakReference<Connection>(connection), new WeakReference<Session>(connection.Session));
        app.Context.Connections.Close(connection);
        return refs;
    }

    [TestMethod]
    public Task Certificates_can_be_trusted_for_good() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var ui = new TestInterface();
        var questions = new Questions(
            new() { Kind = ServerKind.FtpTls, Host = "example.com" }, folder.App(ui, new MemorySecrets()));
        var question = new TrustQuestion.Certificate("example.com", "AA:BB", "It has expired.");
        var first = questions.Trust(question, null, default);
        Assert.IsTrue((await ui.Next()).IsRisky);
        await ui.Press("Connect anyway", option: true);
        Assert.AreEqual(TrustDecision.Once, await first);
        Assert.AreEqual(TrustDecision.Always, await questions.Trust(question, null, default));
        Assert.IsTrue(new TrustedCertificates(folder.Path).Contains("AA:BB", "example.com"));
    });

    [TestMethod]
    public async Task The_credential_manager_keeps_secrets()
    {
        var purpose = new SecretPurpose.Password("alice", $"test-{Guid.NewGuid()}", 22, Scheme.Sftp);
        var store = new CredentialManager();
        Assert.IsNull(await store.Find(purpose));
        try
        {
            await store.Store("pässwörd 🔑", purpose);
            Assert.AreEqual("pässwörd 🔑", await store.Find(purpose));
            await store.Store("", purpose);
            Assert.AreEqual("", await store.Find(purpose));
        }
        finally
        {
            using var process = System.Diagnostics.Process.Start(new System.Diagnostics.ProcessStartInfo("cmdkey.exe")
            {
                ArgumentList = { $"/delete:{purpose.Target()}" }, CreateNoWindow = true, RedirectStandardOutput = true,
            })!;
            await process.WaitForExitAsync();
        }
        Assert.IsNull(await store.Find(purpose));
    }

    /// <summary>The same as for every other app.</summary>
    [TestMethod]
    public void Addresses_mean_the_same_everywhere()
    {
        using var cases = JsonDocument.Parse(File.ReadAllText(Path.Combine(AppContext.BaseDirectory, "addresses.json")));
        foreach (var item in cases.RootElement.EnumerateArray())
        {
            string? Part(string name) => item.TryGetProperty(name, out var value) ? value.GetString() : null;
            var text = Part("text")!;
            var address = Functions.ParseAddress(text);
            if (Part("scheme") is not { } scheme)
            {
                Assert.IsNull(address, text);
                Assert.IsNull(SavedServer.FromAddress(text), text);
                continue;
            }
            var expected = new ServerAddress(
                Enum.Parse<Scheme>(scheme.Replace("-", ""), ignoreCase: true), Part("host")!,
                item.TryGetProperty("port", out var port) ? port.GetUInt16() : null, Part("user") ?? "", null,
                Part("folder") ?? "", null, []);
            Assert.IsEmpty(address!.Jumps, "an address must not decide on the way there");
            // Arrays are only equal to themselves.
            Assert.AreEqual(expected with { Jumps = address.Jumps }, address, text);
            Assert.AreEqual(Part("written") ?? text, expected.Text());
            var server = SavedServer.FromAddress(text)!;
            Assert.AreEqual(
                (expected.Scheme.ToString(), expected.Host, expected.Port, expected.User, expected.Folder),
                (server.Kind.ToString(), server.Host, server.Port, server.User, server.Folder), text);
        }
    }

    [TestMethod]
    public void Servers_are_saved_as_on_the_Mac()
    {
        using var folder = new TemporaryFolder();
        var file = Path.Combine(folder.Path, "Servers.json");
        File.WriteAllText(file, """
            [{"folder":"","host":"example.com","id":"0B6E2F5A-55B5-4F8C-8F0D-1B0C5D2E7A11","kind":"ftp-implicit-tls","name":"","user":"alice"}]
            """);
        var list = new ServerList(folder.Path);
        Assert.AreEqual((ServerKind.FtpImplicitTls, "alice"), (list.Servers[0].Kind, list.Servers[0].User));
        Assert.IsNull(list.Servers[0].SshKey);
        list.Save(list.Servers[0] with { Port = 991 });
        list.Save(new() { Host = "other", SshKey = "~/.ssh/work" });
        list.Move(list.Servers[1].Id, 0);
        var again = new ServerList(folder.Path);
        CollectionAssert.AreEqual(list.Servers.ToList(), again.Servers.ToList());
        CollectionAssert.AreEqual(new[] { "other", "example.com" }, again.Servers.Select(s => s.Host).ToArray());
        Assert.DoesNotContain("title", File.ReadAllText(file), StringComparison.OrdinalIgnoreCase);
    }

    [TestMethod]
    public void Servers_keep_their_icon()
    {
        using var folder = new TemporaryFolder();
        var list = new ServerList(folder.Path);
        var usual = new SavedServer { Host = "example.com" };
        list.Save(usual);
        Assert.DoesNotContain("icon", File.ReadAllText(Path.Combine(folder.Path, "Servers.json")));
        Assert.AreEqual("\uE968", usual.Glyph);
        list.Save(usual with { Icon = "music" });
        var saved = new ServerList(folder.Path).Servers[0];
        Assert.AreEqual(("music", "\uEC4F"), (saved.Icon, saved.Glyph));
        Assert.AreEqual("music", saved.Pasted("sftp://me@example.org")!.Icon);
        list.Save(usual with { IconColor = "teal" });
        saved = new ServerList(folder.Path).Servers[0];
        Assert.AreEqual(("teal", "ServerTeal"), (saved.IconColor, ServerColor.Of(saved).Style));
        Assert.Contains("\"iconColor\"", File.ReadAllText(Path.Combine(folder.Path, "Servers.json")));
        Assert.AreEqual("teal", saved.Pasted("sftp://me@example.org")!.IconColor);

        // From a newer version, or another app.
        list.Save(usual with { Icon = "spaceship", IconColor = "ultraviolet" });
        saved = new ServerList(folder.Path).Servers[0];
        Assert.AreEqual(("spaceship", usual.Glyph), (saved.Icon, saved.Glyph));
        Assert.AreEqual(("ultraviolet", ServerColor.All[0]), (saved.IconColor, ServerColor.Of(saved)));
    }

    [TestMethod]
    public async Task Bookmarks_of_other_apps_can_be_imported()
    {
        using var folder = new TemporaryFolder();
        var list = new ServerList(folder.Path);
        list.Save(new() { Host = "known.example.com" });
        var file = Path.Combine(folder.Path, "WinSCP.ini");
        File.WriteAllText(file, """
            [Sessions\Known]
            HostName=known.example.com
            [Sessions\clients/Bakery]
            HostName=bakery.example.com
            PortNumber=2222
            UserName=me
            Tunnel=1
            TunnelHostName=gate
            """);
        var bookmarks = await list.ReadBookmarks([file]);
        Assert.Contains("1 bookmark is already", bookmarks.Note);
        Assert.AreEqual("WinSCP · sftp://me@bakery.example.com:2222", bookmarks.Found.Single().Detail);
        list.Import(bookmarks.Found);
        var server = new ServerList(folder.Path).Servers[1];
        Assert.AreEqual(("Bakery", "me@bakery.example.com:2222"), (server.Title, server.Subtitle));
        Assert.AreEqual("gate", server.Through!.Single().Host);
        Assert.IsEmpty((await list.ReadBookmarks([file])).Found);

        File.WriteAllText(file, "nothing");
        await Assert.ThrowsExactlyAsync<StarportException>(() => list.ReadBookmarks([file]));
    }

    [TestMethod]
    public void Folders_are_pinned_to_their_server()
    {
        using var folder = new TemporaryFolder();
        var list = new ServerList(folder.Path);
        var server = new SavedServer { Host = "example.com", User = "me" };
        // There would be nothing to pin them to otherwise.
        list.Pin(server, [RemotePath.From("/srv/www"), RemotePath.From("/etc")]);
        CollectionAssert.AreEqual(new[] { server }, list.Servers.ToArray());
        var twin = server with { Id = Guid.NewGuid(), Folder = "/srv" };
        list.Pin(twin, [RemotePath.From("/srv/www/blog")]);
        list.Moved(server, RemotePath.From("/srv/www"), RemotePath.From("/srv/web"), isFolder: true);
        list.Unpin(server.Id, [RemotePath.From("/etc")]);

        var again = new ServerList(folder.Path);
        CollectionAssert.AreEqual(new[] { RemotePath.From("/srv/web") }, again.Pinned(server.Id).ToArray());
        Assert.IsTrue(again.IsPinned(twin.Id, RemotePath.From("/srv/web/blog")));
        again.Remove(server.Id);
        Assert.IsEmpty(new ServerList(folder.Path).Pinned(server.Id));
    }

    [TestMethod]
    public void Pins_do_not_follow_files_of_the_same_name()
    {
        using var folder = new TemporaryFolder();
        var list = new ServerList(folder.Path);
        var server = new SavedServer { Kind = ServerKind.S3, Host = "example.com", User = "me" };
        var (from, to) = (RemotePath.From("/bucket/photos"), RemotePath.From("/bucket/new"));
        list.Pin(server, [from]);
        list.Moved(server, from, to, isFolder: false);
        Assert.AreEqual(from, list.Pinned(server.Id).Single());
        list.Moved(server, from, to, isFolder: true);
        Assert.AreEqual(to, list.Pinned(server.Id).Single());
    }

    [TestMethod]
    public void Damaged_files_are_kept()
    {
        using var folder = new TemporaryFolder();
        File.WriteAllText(Path.Combine(folder.Path, "Servers.json"), "[{");
        Assert.IsEmpty(new ServerList(folder.Path).Servers);
        Assert.AreEqual("[{", File.ReadAllText(Path.Combine(folder.Path, "Servers (damaged).json")));
    }

    [TestMethod]
    public void Files_that_cannot_be_read_stay_until_something_is_saved()
    {
        using var folder = new TemporaryFolder();
        var path = Path.Combine(folder.Path, "Certificates.json");
        var damaged = Path.Combine(folder.Path, "Certificates (damaged).json");
        new TrustedCertificates(folder.Path).Trust("a", "example.com");
        var before = File.ReadAllText(path);
        TrustedCertificates certificates;
        using (new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.None))
            certificates = new TrustedCertificates(folder.Path);
        Assert.IsFalse(File.Exists(damaged));
        Assert.IsTrue(new TrustedCertificates(folder.Path).Contains("a", "example.com"));
        certificates.Trust("b", "example.com");
        Assert.AreEqual(before, File.ReadAllText(damaged));
        Assert.IsTrue(new TrustedCertificates(folder.Path).Contains("b", "example.com"));
    }

    [TestMethod]
    public void Servers_remember_the_way_there()
    {
        using var folder = new TemporaryFolder();
        var file = Path.Combine(folder.Path, "Servers.json");
        var list = new ServerList(folder.Path);
        var bastion = new SavedServer { Name = "Bastion", Host = "bastion.example.com" };
        list.Save(bastion);
        Assert.DoesNotContain("through", File.ReadAllText(file));
        var inner = new SavedServer
        {
            Host = "db.internal", Through = [new() { Host = "gate", User = "me" }, new() { Server = bastion.Id }],
        };
        list.Save(inner);
        var again = new ServerList(folder.Path);
        CollectionAssert.AreEqual(list.Servers.ToList(), again.Servers.ToList());
        CollectionAssert.AreEqual(new[] { "gate", "Bastion" }, again.Servers[1].Address.Route(again.Known));
        Assert.IsEmpty((inner with { Kind = ServerKind.Nfs }).Address.Jumps);
        Assert.IsFalse(inner.IsSameConnection(inner with { Through = null }));

        var choices = again.JumpChoices(new());
        CollectionAssert.Contains(choices.Titles(), "Bastion");
        Assert.AreEqual(0u, choices.Selected());
        var entered = SavedJumps.From(choices.Through((uint)choices.Titles().Length - 1, "me@gate:2222"))!;
        Assert.AreEqual(new() { Host = "gate", User = "me", Port = 2222 }, entered[0]);

        list.Remove(bastion.Id);
        Assert.Throws<StarportException>(() => inner.Address.Route(list.Known));
    }

    [TestMethod]
    public Task Some_servers_want_to_know_who_is_there() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var file = Path.Combine(folder.Path, "Servers.json");
        var ui = new TestInterface();
        var app = folder.App(ui, new MemorySecrets());
        var server = new SavedServer { Name = "Vault", Host = "192.0.2.1" };
        app.Servers.Save(server);
        Assert.DoesNotContain("requiresPresence", File.ReadAllText(file));
        var guarded = server with { RequiresPresence = true };
        ui.Presence.Enqueue(Presence.Unavailable);
        Assert.IsFalse(await app.MayChangeServer(server.Id, guarded), "nobody could connect");
        await ui.Press("OK");
        ui.Presence.Enqueue(Presence.Confirmed);
        Assert.IsTrue(await app.MayChangeServer(server.Id, guarded));
        app.Servers.Save(guarded);
        Assert.Contains("\"requiresPresence\": true", File.ReadAllText(file));
        Assert.AreEqual(guarded, new ServerList(folder.Path).Servers[0]);
        Assert.IsTrue(new SavedServer { Host = "192.0.2.1" }.Address.NeedsPresence(app.Servers.Known));

        Assert.IsTrue(await app.MayChangeServer(server.Id, guarded with { Name = "Other" }), "nothing is lost");
        ui.PresenceReasons.Clear();
        foreach (var change in new[] { null, server, guarded with { Host = "192.0.2.2" } })
        {
            ui.Presence.Enqueue(Presence.Declined);
            Assert.IsFalse(await app.MayChangeServer(server.Id, change));
        }
        ui.Presence.Enqueue(Presence.Unavailable);
        Assert.IsTrue(await app.MayChangeServer(server.Id, null), "there must be a way out");
        Assert.HasCount(4, ui.PresenceReasons);

        ui.Presence.Enqueue(Presence.Declined);
        var error = await Assert.ThrowsAsync<Exception>(() => app.Connections.Open(guarded).Contents(RemotePath.From("/")));
        Assert.IsTrue(error.IsCancellation());
        Assert.Contains("Vault", ui.PresenceReasons[^1]);
    });

    [TestMethod]
    public Task Questions_say_which_server_they_are_about() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var ui = new TestInterface();
        var app = folder.App(ui, new MemorySecrets());
        var questions = new Questions(new() { Host = "db.internal" }, app);
        var secret = questions.Secret(new SecretRequest.Password("me", "gate", 22, [], false), "Bastion", default);
        var question = await ui.Next();
        Assert.Contains("me on “Bastion”", question.Title);
        Assert.Contains("on the way to “db.internal”", question.Text);
        await ui.Press("Cancel");
        Assert.IsNull(await secret);
        var trust = questions.Trust(new TrustQuestion.UnknownHost("gate", "ssh-ed25519", "SHA256:abc", []), "Bastion", default);
        Assert.Contains("Bastion", (await ui.Next()).Title);
        await ui.Press("Cancel");
        Assert.AreEqual(TrustDecision.Reject, await trust);
        var command = questions.Trust(new TrustQuestion.Command("db.internal", "nc gate 22"), null, default);
        var run = await ui.Next();
        Assert.AreEqual("nc gate 22", run.Evidence!.Value.Text);
        Assert.IsTrue(run.IsRisky, "Enter must not run it");
        await ui.Press("Cancel");
        Assert.AreEqual(TrustDecision.Reject, await command);
    });

    [TestMethod]
    public Task Tunnels_are_kept() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var app = folder.App(new TestInterface(), new MemorySecrets());
        var bastion = new SavedServer { Name = "Bastion", Host = "192.0.2.1" };
        app.Servers.Save(bastion);
        var tunnel = Tunnels.New with { Name = "Database", Through = [new($"{bastion.Id}", "", null, "", null)] };
        Assert.Throws<StarportException>(() => app.Tunnels.Save(tunnel), "it leads nowhere");
        var forward = new TunnelForward(ForwardKind.Local, "0.0.0.0:0", "database.internal:5432", false);
        Assert.IsTrue(forward.IsOpenToOthers());
        Assert.Throws<StarportException>(() => app.Tunnels.Save(tunnel with { Forwards = [forward] }), "nobody has agreed");
        app.Tunnels.Save(tunnel with { Forwards = [forward with { Listen = "" }] });
        var report = folder.App(new TestInterface(), new MemorySecrets()).Tunnels.Reports[0];
        Assert.AreEqual(("Database", "Bastion", TunnelPhase.Stopped), (report.Title, report.Server, report.Phase));
        app.Tunnels.Remove(tunnel.Id);
        Assert.IsEmpty(app.Tunnels.Reports);
        await app.Tunnels.StopAll();
    });
}

internal sealed class TemporaryFolder : IDisposable
{
    private readonly List<SharedContext> apps = [];

    public string Path { get; } = Directory.CreateTempSubdirectory("starport-test-").FullName;

    /// <summary>One that has its files here.</summary>
    public SharedContext App(IUserInterface ui, ISecretStore secrets)
    {
        var app = new SharedContext(Path, ui, secrets);
        apps.Add(app);
        return app;
    }

    public void Dispose()
    {
        // It has files open.
        foreach (var app in apps) app.Transfers.Stop().Wait(TimeSpan.FromSeconds(5));
        Directory.Delete(Path, recursive: true);
    }
}
