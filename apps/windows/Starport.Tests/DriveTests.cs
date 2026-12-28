using System.Text;
using StarportCore;

namespace Starport.Tests;

/// <summary>Servers in File Explorer. They are really there for a moment, and get letters.</summary>
// Remounting must get the same letter. Another test can claim it between mounts.
[TestClass, DoNotParallelize]
public sealed class DriveTests
{
    /// <summary>Waits until nothing is mounted any more, whatever happens. The files of the server are deleted after this.</summary>
    private static Task WithApp((string Name, string Contents)[] files, Func<TestApp, Task> test, bool needsDriver = true) =>
        MainThread.Run(async () =>
        {
            if (needsDriver && !Driver.IsInstalled) Assert.Inconclusive($"This needs WinFsp. See {Driver.Site}");
            var server = await TestServer.Start();
            foreach (var (name, contents) in files) server.Add(name, contents);
            using var app = new TestApp(server);
            try { await test(app); }
            finally { await (app.Context.Drives.Stop() ?? Task.CompletedTask); }
        });

    private static async Task<string> Mounted(TestApp app)
    {
        await TestServer.Eventually("it is mounted", () =>
        {
            if (app.Context.Drives.Drives is [{ State: DriveState.Failed failed }]) throw failed.Error;
            return app.Context.Drives.Drives is [{ Place: not null }];
        });
        return app.Context.Drives.Drives[0].Place!;
    }

    private static void Prefer(TestApp app, bool mounts) =>
        app.Context.Preferences.Change(new SettingChange.Drives(mounts ? DriveMode.Mount : DriveMode.OnRequest));

    private static void Disconnect(TestApp app) => app.Context.Connections.Close(app.Context.Connections.All[0]);

    /// <summary>As if Starport had been closed before it could upload this.</summary>
    private static void Leave(TestApp app, string text, RemotePath path, int slot = 0, SavedServer? server = null, string id = "00000000000000aa")
    {
        var storage = app.Context.Drives.Storages(server ?? app.Saved)[slot];
        Directory.CreateDirectory(storage);
        File.WriteAllText(Path.Combine(storage, $"{id}.data"), text);
        File.WriteAllText(
            Path.Combine(storage, $"{id}.json"),
            $$"""{"path":[{{string.Join(',', path.Bytes)}}],"base":null,"mode":null}""");
    }

    private static Task Arrives(TestApp app, string name, string text) => TestServer.Eventually($"“{name}” arrives", () =>
    {
        try { return app.Server.Exists(name) && app.Server.Read(name) == text; }
        catch (IOException) { return false; }
    });

    [TestMethod]
    public Task Servers_are_drives_while_connected() => WithApp([("folder/a.txt", "a")], async app =>
    {
        app.Context.Drives.Start();
        await app.Open();
        var place = await Mounted(app);
        var drive = app.Context.Drives.Drives[0];
        var here = drive.PlaceOf(app.Browser.Files.Folder!)!;
        Assert.StartsWith(place, here);
        Assert.AreEqual("a", await Task.Run(() => File.ReadAllText(Path.Combine(here, "folder", "a.txt"))));
        Assert.IsTrue(app.Context.Drives.IsInUse);

        // What apps do there shows up in Starport, too.
        await Task.Run(() => File.WriteAllText(Path.Combine(here, "b.txt"), "b"));
        await Arrives(app, "b.txt", "b");
        await app.Shows("folder", "b.txt");
        await TestServer.Eventually("everything is uploaded", () => app.Context.Drives.Statuses.Count == 0);

        await app.Context.Drives.Show(drive.Connection, app.Files.Folder, [app.Files.Folder!.Child(app.Row("b.txt").RawName)]);
        var (folder, files) = app.Revealed.Single();
        Assert.AreEqual(here, folder);
        Assert.AreEqual(Path.Combine(here, "b.txt"), files.Single());

        Disconnect(app);
        await TestServer.Eventually("it is gone", () => app.Context.Drives.Drives.Count == 0 && !Directory.Exists(place));
        Assert.IsFalse(app.Context.Drives.IsInUse);
        Assert.IsEmpty(app.Notices);

        // It is the same drive the next time.
        await app.Open();
        Assert.AreEqual(place, await Mounted(app));
    });

    [TestMethod]
    public Task Drives_are_what_the_user_makes_of_them() => WithApp([("folder/a.txt", "a")], async app =>
    {
        app.Context.Drives.Start();
        await app.Open();
        var place = await Mounted(app);
        var drive = app.Context.Drives.Drives[0];
        // With no start folder the drive starts at the server root, above the login folder.
        Assert.AreEqual(place, drive.PlaceOf(RemotePath.From("/")));
        string Label() => new DriveInfo(place).VolumeLabel;
        Assert.AreEqual("Test Server", await Task.Run(Label));

        var server = app.Saved with { Name = "Renamed" };
        app.Context.Servers.Save(server);
        await drive.Renew();
        Assert.AreEqual(place, drive.Place);
        Assert.AreEqual("Renamed", await Task.Run(Label));

        var above = app.Server.PathOf();
        server = server with { Folder = app.Server.PathOf("folder").Text };
        app.Context.Servers.Save(server);
        await drive.Renew();
        Assert.AreEqual(place, drive.PlaceOf(app.Server.PathOf("folder")));
        Assert.IsTrue(await Task.Run(() => File.Exists(Path.Combine(place, "a.txt"))));
        // Windows cannot get there, so it should not end up elsewhere.
        await Assert.ThrowsExactlyAsync<IOException>(() => app.Context.Drives.Show(drive.Connection, above));
        Assert.IsEmpty(app.Revealed);
    });

    [TestMethod]
    public Task Changes_in_Starport_are_noticed_there() => WithApp([("a.txt", "a")], async app =>
    {
        app.Context.Drives.Start();
        await app.Open();
        await Mounted(app);
        var here = app.Context.Drives.Drives[0].PlaceOf(app.Files.Folder!)!;
        // Like Explorer, which has seen the folder before.
        Assert.HasCount(1, await Task.Run(() => Directory.GetFiles(here)));
        var seen = new System.Collections.Concurrent.ConcurrentBag<string?>();
        using var watcher = await Task.Run(() =>
        {
            var watcher = new FileSystemWatcher(here);
            watcher.Created += (_, change) => seen.Add(change.Name);
            watcher.EnableRaisingEvents = true;
            return watcher;
        });
        app.Files.Upload([app.Local("new.txt", "new")], app.Files.Folder, app.Files.Connection);
        await app.TransfersEnd();
        await TestServer.Eventually("it is noticed", () => seen.Contains("new.txt"));
        Assert.AreEqual("new", await Task.Run(() => File.ReadAllText(Path.Combine(here, "new.txt"))));
    });

    [TestMethod]
    public Task They_open_there_if_wanted() => WithApp([("folder/a.txt", "a")], async app =>
    {
        app.Context.Preferences.Change(new SettingChange.Drives(DriveMode.MountAndOpen));
        app.Context.Drives.Start();
        await app.Open();
        await TestServer.Eventually("it is shown", () => app.Revealed.Count == 1);
        Assert.StartsWith(app.Context.Drives.Drives[0].Place!, app.Revealed[0].Folder);

        // Whole folders can be opened in an app, too.
        List<string> opened = [];
        app.Context.Drives.Launch = (folder, _) => { lock (opened) opened.Add(folder); };
        await app.Context.Drives.Open(app.Context.Connections.All[0], [app.Server.PathOf("folder")], new Opener("editor.exe"));
        Assert.IsTrue(File.Exists(Path.Combine(opened.Single(), "a.txt")));
    });

    [TestMethod]
    public Task Not_everybody_wants_that() => WithApp([], async app =>
    {
        Prefer(app, false);
        app.Context.Drives.Start();
        await app.Open();
        await Task.Delay(300);
        Assert.IsEmpty(app.Context.Drives.Drives);
        Prefer(app, true);
        var place = await Mounted(app);
        Prefer(app, false);
        await TestServer.Eventually("it is gone", () => !Directory.Exists(place));
        // Other settings make no difference.
        app.Context.Preferences.Change(new SettingChange.ShowHiddenFiles(true));
        await Task.Delay(300);
        Assert.IsNull(app.Context.Drives.Drives[0].Place);
        Prefer(app, true);
        place = await Mounted(app);

        // Quitting waits for this.
        await app.Context.Drives.Stop()!;
        Assert.IsFalse(Directory.Exists(place));
        Assert.IsNull(app.Context.Drives.Stop());
    });

    [TestMethod]
    public Task Disconnecting_while_it_is_being_mounted() => WithApp([], async app =>
    {
        app.Context.Drives.Start();
        await app.Open();
        await TestServer.Eventually("it has begun", () => app.Context.Drives.Drives.Count > 0);
        var drive = app.Context.Drives.Drives[0];
        Disconnect(app);
        await TestServer.Eventually("it is gone", () => app.Context.Drives.Drives.Count == 0);
        Assert.IsTrue(drive.IsDisconnected);
        Assert.IsNull(drive.Place);
    });

    [TestMethod]
    public Task Uploads_go_on_the_next_time() => WithApp([], async app =>
    {
        Leave(app, "work", app.Server.PathOf("a.txt"));
        // Nobody has to open the server for that.
        app.Context.Drives.Start();
        await Arrives(app, "a.txt", "work");
        await TestServer.Eventually("nothing is left", () => app.Context.Drives.Statuses.Count == 0);
        Assert.IsEmpty(app.Context.Drives.Unsent);
    });

    [TestMethod]
    public Task Uploads_go_on_wherever_they_were_left() => WithApp([], async app =>
    {
        Prefer(app, false);
        // Earlier instances left pending work across multiple slots, including a stuck one in slot 0.
        Leave(app, "stuck", RemotePath.From("/nowhere/stuck.txt"), slot: 0, id: "00000000000000a1");
        Leave(app, "work one", app.Server.PathOf("a.txt"), slot: 1, id: "00000000000000a2");
        Leave(app, "work two", app.Server.PathOf("b.txt"), slot: 2, id: "00000000000000a3");
        app.Context.Drives.Start();
        await Arrives(app, "a.txt", "work one");
        await Arrives(app, "b.txt", "work two");
        await TestServer.Eventually("the stuck file is reported", () =>
            app.Context.Drives.Unsent.SequenceEqual(["stuck.txt"])
            && app.Context.Drives.Drives.Single().Report.Files is [{ IsStuck: true }]);
        Assert.IsTrue(app.Context.Drives.Drives.All(drive => drive.Place is null));

        // Stuck files in secondary slots are also visible and can be discarded in the same session.
        await app.Context.Drives.Stop()!;
        Leave(app, "stuck two", RemotePath.From("/nowhere/stuck2.txt"), slot: 1, id: "00000000000000a4");
        await app.Relaunch(() => Task.CompletedTask);
        Prefer(app, false);
        app.Context.Drives.Start();
        await TestServer.Eventually("both stuck slots are reported", () =>
            app.Context.Drives.Unsent.Order().SequenceEqual(["stuck.txt", "stuck2.txt"])
            && app.Context.Drives.Drives.Single().Stuck.Count == 2);
        var drive = app.Context.Drives.Drives.Single();
        await drive.Discard(drive.Stuck.Single(file => file.Path.DisplayName == "stuck2.txt"));
        Assert.IsTrue(app.Context.Drives.Unsent.SequenceEqual(["stuck.txt"]));
        await drive.Discard(drive.Stuck.Single());
        Assert.IsEmpty(app.Context.Drives.Unsent);
    }, needsDriver: false);

    [TestMethod]
    public Task Uploads_go_on_after_a_quick_reconnect() => WithApp([], async app =>
    {
        Prefer(app, false);
        Leave(app, "work", RemotePath.From("/nowhere/b.txt"));
        app.Context.Drives.Start();
        await app.Open();
        bool IsStuck() => app.Context.Drives.Drives.Any(drive => !drive.IsDisconnected && drive.Stuck.Count == 1);
        await TestServer.Eventually("it is refused", IsStuck);
        for (var i = 0; i < 3; i++)
        {
            Disconnect(app);
            await app.Open();
            await TestServer.Eventually("it is known again", IsStuck);
        }
    }, needsDriver: false);

    [TestMethod]
    public Task Sftp_connections_with_different_identities_keep_their_own_drafts() => WithApp([], async app =>
    {
        Prefer(app, false);
        var omittedPort = app.Saved;
        var explicitPort22 = app.Saved with { Id = Guid.NewGuid(), Port = 22 };
        var explicitKey = app.Saved with { Id = Guid.NewGuid(), SshKey = app.Server.At("key") };
        var otherKey = app.Saved with { Id = Guid.NewGuid(), SshKey = app.Server.At("other") };
        var upperAlias = app.Saved with { Id = Guid.NewGuid(), Host = "TEST" };

        // Storage identity matches Address::identity for SFTP and non-SFTP schemes.
        Assert.IsFalse(omittedPort.IsSameConnection(explicitPort22));
        Assert.AreNotEqual(app.Context.Drives.Storages(omittedPort)[0], app.Context.Drives.Storages(explicitPort22)[0]);
        Assert.AreNotEqual(app.Context.Drives.Storages(omittedPort)[0], app.Context.Drives.Storages(explicitKey)[0]);
        Assert.AreNotEqual(app.Context.Drives.Storages(explicitKey)[0], app.Context.Drives.Storages(otherKey)[0]);
        Assert.AreNotEqual(app.Context.Drives.Storages(omittedPort)[0], app.Context.Drives.Storages(upperAlias)[0]);

        var ftpDefault = new SavedServer { Kind = ServerKind.FtpTls, Host = "Example.COM", User = "me" };
        var ftpExplicit = new SavedServer { Kind = ServerKind.FtpTls, Host = "example.com", Port = 21, User = "me", SshKey = "ignored" };
        Assert.IsTrue(ftpDefault.IsSameConnection(ftpExplicit));
        Assert.AreEqual(app.Context.Drives.Storages(ftpDefault)[0], app.Context.Drives.Storages(ftpExplicit)[0]);

        // Drafts left for explicit port 22 or a chosen SSH key must not be claimed by the omitted-port connection.
        Leave(app, "wrong port", app.Server.PathOf("from-port-22.txt"), server: explicitPort22);
        Leave(app, "wrong key", app.Server.PathOf("from-key.txt"), server: explicitKey);
        app.Context.Drives.Start();
        await app.Open();
        await Task.Delay(500);
        Assert.IsEmpty(app.Context.Drives.Drives);
        Assert.IsEmpty(app.Context.Drives.Unsent);
        Assert.IsFalse(app.Server.Exists("from-port-22.txt"));
        Assert.IsFalse(app.Server.Exists("from-key.txt"));

        // Likewise, connecting with the explicit SSH key must not claim drafts left for the omitted-key connection.
        Leave(app, "mine", app.Server.PathOf("from-omitted.txt"), server: omittedPort);
        app.Browser.Open(explicitKey);
        await app.Ready();
        await Arrives(app, "from-key.txt", "wrong key");
        await Task.Delay(500);
        Assert.IsFalse(app.Server.Exists("from-omitted.txt"));
        Assert.IsFalse(app.Server.Exists("from-port-22.txt"));
    }, needsDriver: false);

    [TestMethod]
    public Task The_user_decides_what_the_server_does_not_want() => WithApp([("a.txt", "a")], async app =>
    {
        Prefer(app, false);
        Leave(app, "work", RemotePath.From("/nowhere/b.txt"));
        app.Context.Drives.Start();
        await app.Open();
        await TestServer.Eventually("it is refused", () => app.Notices.Count == 1);
        Assert.AreEqual("b.txt", app.Context.Drives.Unsent.Single());
        Assert.IsTrue(ActivitySummary.Of(app.Context).HasProblems);
        // Windows refuses notifications with longer ones.
        var stuck = app.Context.Drives.Statuses.OfType<DriveStatus.Stuck>().Single();
        var longest = stuck with { File = stuck.File with { Id = ulong.MaxValue } };
        Assert.IsLessThanOrEqualTo(64, longest.Id.Length);
        var activity = Activity.All(app.Context, 10).Single();
        Assert.AreEqual("“b.txt” couldn't be saved to the server", activity.Title);
        Assert.IsTrue(activity.IsProblem);

        activity.Actions.Single().Run();
        await app.Interface.Press("Try again");
        await TestServer.Eventually("it is refused again", () => app.Notices.Count == 2);

        app.Interface.SaveTarget = app.Local("copy.txt", "old");
        Activity.All(app.Context, 10).Single().Actions.Single().Run();
        await app.Interface.Press("Save a copy…");
        await TestServer.Eventually("it is saved", () => File.ReadAllText(app.Interface.SaveTarget) == "work");
        Assert.HasCount(1, Directory.GetFiles(Path.GetDirectoryName(app.Interface.SaveTarget)!));

        Activity.All(app.Context, 10).Single().Actions.Single().Run();
        await app.Interface.Press("Discard mine");
        await TestServer.Eventually("it is gone", () => app.Context.Drives.Statuses.Count == 0);
        Assert.AreEqual("work", File.ReadAllText(app.Trashed.Single()));
        Assert.AreEqual("b.txt", Path.GetFileName(app.Trashed.Single()));
        Assert.IsNull(app.Interface.Current);
    }, needsDriver: false);

    [TestMethod]
    public Task What_is_left_is_not_forgotten_when_disconnecting() => WithApp([("a.txt", "a")], async app =>
    {
        Prefer(app, false);
        Leave(app, "work", RemotePath.From("/nowhere/b.txt"));
        app.Context.Drives.Start();
        await app.Open();
        await TestServer.Eventually("it is refused", () => app.Notices.Count == 1);
        Disconnect(app);
        await TestServer.Eventually("it says so", () =>
            app.Context.Drives.Statuses is [var status] && status.Describe().Title == "“b.txt” is not on “Test Server” yet");
        Assert.IsFalse(ActivitySummary.Of(app.Context).HasProblems, "nothing can be done about it now");
        app.Context.Drives.ClearFinished();
        Assert.IsEmpty(app.Context.Drives.Statuses);
    }, needsDriver: false);

    [TestMethod]
    public Task Without_the_driver_the_user_is_asked_once() => WithApp([], async app =>
    {
        var isInstalled = false;
        app.Context.Drives.HasDriver = () => isInstalled;
        app.Context.Drives.InstallDriver = () => throw new IOException("There is no internet.");
        app.Context.Drives.Start();
        await app.Open();
        var question = await app.Interface.Next();
        Assert.AreEqual("Show your servers in File Explorer?", question.Title);
        Assert.AreEqual(Driver.Site, question.Link?.Address);
        await app.Interface.Press("Not now");
        Disconnect(app);
        await app.Open();
        await Task.Delay(300);
        Assert.IsNull(app.Interface.Current);
        Assert.IsEmpty(app.Context.Drives.Drives);
        Assert.IsEmpty(app.Context.Drives.Statuses);

        // Unless it is needed for what they want.
        var showing = app.Context.Drives.Show(app.Context.Connections.All[0]);
        await app.Interface.Press("Install WinFsp");
        Assert.AreEqual("There is no internet.", (await app.Interface.Next()).Text);
        await app.Interface.Press("OK");
        await showing;
        Assert.IsEmpty(app.Revealed);

        app.Context.Drives.InstallDriver = () =>
        {
            isInstalled = true;
            return Task.CompletedTask;
        };
        showing = app.Context.Drives.Show(app.Context.Connections.All[0]);
        await app.Interface.Press("Install WinFsp");
        await showing;
        Assert.AreEqual(app.Context.Drives.Drives.Single().Place, app.Revealed.Single().Folder);
    });

    [TestMethod]
    public Task Whoever_does_not_want_the_driver_is_left_alone() => WithApp([], async app =>
    {
        app.Context.Drives.HasDriver = () => false;
        app.Context.Drives.Start();
        await app.Open();
        await app.Interface.Press("Do not show servers there");
        Assert.IsFalse(app.Context.Preferences.MountsServers);
        // Not only for now.
        Assert.IsFalse(new Preferences(app.Context.Folder).MountsServers);
    }, needsDriver: false);

    [TestMethod]
    public async Task Only_the_real_installer_is_run() =>
        await Assert.ThrowsExactlyAsync<IOException>(
            () => Driver.Check(new MemoryStream(Encoding.UTF8.GetBytes("something else"))));

    [TestMethod]
    public void Older_settings_want_drives()
    {
        using var folder = new TemporaryFolder();
        File.WriteAllText(Path.Combine(folder.Path, "Preferences.json"), """{"isCompact":true}""");
        var preferences = new Preferences(folder.Path);
        Assert.IsTrue(preferences.Values is { IsCompact: true, DriveLetters.Count: 0 });
        Assert.IsTrue(preferences.MountsServers);
        Assert.IsTrue(preferences.Settings.FoldersOnTop);
    }
}
