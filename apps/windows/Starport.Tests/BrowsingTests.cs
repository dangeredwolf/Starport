using System.Diagnostics;
using System.Text;
using StarportCore;

namespace Starport.Tests;

[TestClass]
public sealed class BrowsingTests
{
    [TestMethod]
    public Task Going_places_and_back() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt", "one/two/three.txt");
        var home = app.Browser.Folder;
        Assert.AreEqual(app.Server.PathOf(), home);
        app.Select("one");
        await app.Files.Open();
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "two" }, app.Rows);
        app.Select("two");
        await app.Files.Open();
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "three.txt" }, app.Rows);

        app.Browser.GoUp();
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "two" }, app.Selected);
        app.Browser.GoBack();
        app.Browser.GoBack();
        app.Browser.GoBack();
        await app.Ready();
        Assert.AreEqual(home, app.Browser.Folder);
        CollectionAssert.AreEqual(new[] { "one" }, app.Selected);
        Assert.IsFalse(app.Browser.CanGoBack);
        app.Browser.GoForward();
        await app.Ready();
        Assert.AreEqual("one", app.Browser.Folder!.DisplayName);
        app.Browser.GoHome();
        await app.Ready();
        Assert.AreEqual(home, app.Browser.Folder);
        Assert.IsFalse(app.Browser.CanGoForward);
    });

    [TestMethod]
    public Task Paths_can_be_typed() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("one/two/x");
        app.Browser.Open("one/two");
        await app.Ready();
        Assert.AreEqual(app.Server.PathOf("one/two"), app.Browser.Folder);
        app.Browser.Open("..");
        await app.Ready();
        Assert.AreEqual(app.Server.PathOf("one"), app.Browser.Folder);
        app.Browser.Open(app.Server.PathOf().Text + "/");
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "one" }, app.Rows);
        // The same server goes by the name it was saved under.
        app.Browser.Open($"sftp://test{app.Server.PathOf("one").Text}");
        await app.Ready();
        Assert.AreEqual(app.Saved, app.Browser.Location!.Server);
        CollectionAssert.AreEqual(new[] { "two" }, app.Rows);
        Assert.HasCount(1, app.Context.Connections.All);
    });

    [TestMethod]
    public Task First_time_UNC_address_requires_connection_details_until_server_is_known() => MainThread.Run(() =>
    {
        using var folder = new TemporaryFolder();
        var app = folder.App(new TestInterface(), new MemorySecrets());
        using var browser = new Browser(app);

        var unc = SavedServer.FromAddress(@"\\nas\files")!;
        Assert.IsTrue(unc.NeedsUser);
        Assert.IsFalse(browser.OpenAddress(unc));
        Assert.IsInstanceOfType<BrowserState.Empty>(browser.State);
        Assert.IsNull(browser.Location);

        // Once the server is known (saved), a UNC address navigates directly.
        var saved = new SavedServer { Kind = ServerKind.Smb, Host = "nas", User = "alice", Name = "NAS" };
        app.Servers.Save(saved);
        Assert.IsTrue(browser.OpenAddress(unc));
        Assert.AreEqual(saved, browser.Location!.Server);
        Assert.AreEqual(RemotePath.From("/files"), browser.Location.Folder);
        return Task.CompletedTask;
    });

    [TestMethod]
    public Task Links_to_unknown_servers_do_not_connect() => MainThread.Run(() =>
    {
        using var folder = new TemporaryFolder();
        var app = folder.App(new TestInterface(), new MemorySecrets());
        using var browser = new Browser(app);
        string[] links =
        [
            "sftp://127.0.0.1:1/", "ftp://127.0.0.1:1/", "ftps://127.0.0.1:1/", "s3://key@127.0.0.1:1/",
            "smb://user@127.0.0.1:1/", "nfs://127.0.0.1:1/", "dav://127.0.0.1:1/", "davs://127.0.0.1:1/",
        ];
        foreach (var link in links)
        {
            Assert.IsFalse(browser.OpenLink(SavedServer.FromAddress(link)!), link);
            Assert.IsInstanceOfType<BrowserState.Empty>(browser.State, link);
            Assert.IsNull(browser.Location, link);
            Assert.IsEmpty(app.Connections.All, link);
        }

        var saved = new SavedServer { Host = "127.0.0.1", Port = 1, User = "alice" };
        app.Servers.Save(saved);
        Assert.IsTrue(browser.OpenLink(SavedServer.FromAddress(links[0])!));
        Assert.AreEqual(saved, browser.Location!.Server);
        return Task.CompletedTask;
    });

    [TestMethod]
    public Task Home_relative_addresses_work_for_saved_servers() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start();
        server.Add("other/a.txt");
        server.Add("site/index.html");
        using var app = new TestApp(server);
        var saved = app.Saved with { Folder = server.PathOf("other").Text };
        app.Context.Servers.Save(saved);

        app.Browser.Open(saved);
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "a.txt" }, app.Rows);

        app.Browser.Open("sftp://test/~/site");
        await app.Ready();
        Assert.AreEqual(saved, app.Browser.Location!.Server);
        Assert.AreEqual(server.PathOf("site"), app.Browser.Folder);
        CollectionAssert.AreEqual(new[] { "index.html" }, app.Rows);
        Assert.HasCount(1, app.Context.Connections.All);
    });

    [TestMethod]
    public Task Noncanonical_paths_can_navigate_back() => MainThread.Run(async () =>
    {
        Assert.AreEqual(RemotePath.Root, RemotePath.From("/var/..").Normalized());
        Assert.AreEqual(RemotePath.From("/a/c"), RemotePath.From("/a/./b/../c/").Normalized());

        using var app = await TestApp.With("one/a.txt");
        app.Browser.Open(RemotePath.Root);
        await TestServer.Eventually("root finished loading or failed", () => !app.Browser.IsLoading);
        app.Browser.Open("sftp://test/var/..");
        await TestServer.Eventually("var/.. finished loading or failed", () => !app.Browser.IsLoading);
        app.Browser.GoBack();
        Assert.AreEqual(RemotePath.Root, app.Browser.Folder);
    });

    [TestMethod]
    public Task Stale_reloads_do_not_replace_a_newer_folder() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("one/a.txt", "two/b.txt");
        await app.Open("one");
        var connection = app.Browser.Connection!;
        var one = app.Server.PathOf("one");
        var two = app.Server.PathOf("two");

        // Large enough that sorting finishes after navigating to the newer folder.
        var large = Enumerable.Range(0, 50_000).Select(n => Make.Item($"item {n}.txt", EntryKind.File, 1)).ToList();
        var newer = new[] { Make.Item("b.txt", EntryKind.File, 1) };

        var reload = app.Files.ApplyReload(large, one, connection, default);
        await app.Files.Show(newer, two, connection, null);
        Assert.IsFalse(await reload);
        Assert.AreEqual(two, app.Files.Folder);
        CollectionAssert.AreEqual(new[] { "b.txt" }, app.Rows);
    });

    [TestMethod]
    public Task S3_objects_and_same_named_folders_stay_distinct() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var ui = new TestInterface();
        var app = folder.App(ui, new MemorySecrets());
        var connection = app.Connections.Open(new SavedServer { Kind = ServerKind.S3, Host = "s3.example.com" });
        var files = new FileList(app);

        var dir = Make.Item("reports", EntryKind.Directory, null);
        var obj = Make.Item("reports", EntryKind.File, 42);
        Assert.AreNotEqual(dir.Key, obj.Key);

        var bucket = RemotePath.From("/bucket");
        await files.Show([dir, obj], bucket, connection, null);
        files.Select([obj]);
        await files.Show([dir, obj], bucket, connection, null);
        Assert.HasCount(1, files.Selection);
        Assert.IsFalse(files.Selection[0].IsFolder);
        Assert.IsTrue(files.CanCopyLink);
        Assert.IsTrue(files.CanCalculateHashes);

        files.Select([dir]);
        await files.Show([dir, obj], bucket, connection, null);
        Assert.HasCount(1, files.Selection);
        Assert.IsTrue(files.Selection[0].IsFolder);
        Assert.IsFalse(files.CanCopyLink);
        Assert.IsFalse(files.CanCalculateHashes);
    });

    [TestMethod]
    public Task Arranging_and_searching() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("file10.txt", "file9.txt", ".hidden", "zoo/x", "apple.md");
        CollectionAssert.AreEqual(new[] { "zoo", "apple.md", "file9.txt", "file10.txt" }, app.Rows);
        app.Select("apple.md");
        var preferences = app.Context.Preferences;
        preferences.Change(new SettingChange.FoldersOnTop(false));
        await app.Shows("apple.md", "file9.txt", "file10.txt", "zoo");
        preferences.Change(new SettingChange.ShowHiddenFiles(true));
        await app.Shows(".hidden", "apple.md", "file9.txt", "file10.txt", "zoo");
        preferences.Values = preferences.Values with { SortsDescending = true };
        await app.Shows("zoo", "file10.txt", "file9.txt", "apple.md", ".hidden");
        CollectionAssert.AreEqual(new[] { "apple.md" }, app.Selected);

        app.Files.SearchText = "FILE";
        await app.Shows("file10.txt", "file9.txt");
        Assert.IsEmpty(app.Selected);
        app.Files.SearchText = "";
        Assert.HasCount(5, app.Rows);

        // The next start remembers.
        var saved = new Preferences(app.Context.Folder);
        Assert.IsTrue(saved.Values.SortsDescending);
        Assert.IsTrue(saved.Settings is { FoldersOnTop: false, ShowHiddenFiles: true });
    });

    [TestMethod]
    public Task Searching_everywhere_below() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("report.txt", "a/report.txt", "a/b/Reports/x.txt", "a/other.txt");
        var home = app.Browser.Folder!;
        Task Ends() => TestServer.Eventually("the search ends", () => app.Files.SearchStatus is { IsRunning: false });
        app.Files.SearchText = "report";
        await Ends();
        await app.Shows("Reports", "report.txt", "report.txt");
        var inner = app.Files.Rows.Single(row => row.Location!.EndsWith("/a", StringComparison.Ordinal));
        Assert.AreEqual(app.Server.PathOf("a/report.txt"), app.Files.PathOf(inner));
        Assert.AreEqual(3, app.Files.Rows.Select(row => row.Key).Distinct().Count());
        Assert.IsFalse(app.Files.CanAdd);

        // What is done happens where the file is, and not in the folder that is shown.
        app.Files.Select([inner]);
        Assert.IsTrue(app.Files.CanChange);
        Assert.IsTrue(app.Files.Rename(inner, "report 2.txt"));
        await app.Shows("Reports", "report 2.txt", "report.txt");
        Assert.IsTrue(app.Server.Exists("a/report 2.txt"));
        Assert.IsTrue(app.Server.Exists("report.txt"));

        app.Select("report 2.txt");
        app.Files.ShowInFolder();
        await app.Shows("b", "other.txt", "report 2.txt");
        await app.Ready();
        Assert.AreEqual(app.Server.PathOf("a"), app.Browser.Folder);
        Assert.AreEqual("", app.Files.SearchText);
        CollectionAssert.AreEqual(new[] { "report 2.txt" }, app.Selected);

        // Where it was in the folder that is shown, there is no need to go anywhere.
        app.Browser.Open(home);
        await app.Ready();
        app.Files.SearchText = "report";
        await Ends();
        app.Select("report.txt");
        app.Files.ShowInFolder();
        await app.Shows("a", "report.txt");
        CollectionAssert.AreEqual(new[] { "report.txt" }, app.Selected);
    });

    [TestMethod]
    public void What_is_in_a_folder_goes_with_it()
    {
        FileItem Found(string path, EntryKind kind)
        {
            var place = RemotePath.From(path);
            return FileItem.Found(new(place, new(place.Name()!, place.DisplayName, "", kind, 1, null, null, null), "srv"));
        }
        var folder = Found("/srv/log", EntryKind.Directory);
        var inside = Found("/srv/log/old/log.txt", EntryKind.File);
        var beside = Found("/srv/log2", EntryKind.File);
        CollectionAssert.AreEqual(new[] { folder, beside }, FileItem.Separate([inside, folder, beside]).ToArray());
        CollectionAssert.AreEqual(new[] { inside, beside }, FileItem.Separate([inside, beside]).ToArray());
    }

    [TestMethod]
    public Task Refreshing_keeps_the_selection() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt", "b.txt", "c.txt");
        app.Select("a.txt", "b.txt");
        app.Server.Add("aa.txt");
        File.Delete(Path.Combine(app.Server.Files, "a.txt"));
        app.Browser.Refresh();
        await app.Shows("aa.txt", "b.txt", "c.txt");
        CollectionAssert.AreEqual(new[] { "b.txt" }, app.Selected);
    });

    [TestMethod]
    public Task Links_lead_to_folders() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("real/inside.txt");
        // Anybody may make these, unlike real symbolic links.
        var link = Path.Combine(app.Server.Files, "link");
        using (var process = Process.Start(new ProcessStartInfo("cmd.exe")
        {
            ArgumentList = { "/c", "mklink", "/J", link, Path.Combine(app.Server.Files, "real") },
            CreateNoWindow = true,
        })!) await process.WaitForExitAsync();
        app.Browser.Refresh();
        await TestServer.Eventually("the link shows", () => app.Rows.Contains("link"));
        app.Select("link");
        await app.Files.Open();
        await app.Shows("inside.txt");
        Assert.AreEqual("link", app.Browser.Folder!.DisplayName);
        Directory.Delete(link);
    });

    [TestMethod]
    public Task A_folder_that_is_gone_is_explained() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        app.Browser.Open(app.Server.PathOf("nowhere"));
        await TestServer.Eventually("it fails", () =>
            app.Browser.State is BrowserState.Failed { Error: StarportException { Kind: ErrorKind.NotFound } });
        Assert.IsEmpty(app.Rows);
        app.Browser.GoBack();
        await app.Ready();
        CollectionAssert.AreEqual(new[] { "a.txt" }, app.Rows);
    });

    [TestMethod]
    public void Names_that_are_not_UTF8()
    {
        FileItem Item(byte[] name) => new(new(
            name, Encoding.UTF8.GetString(name), "", EntryKind.File, 1, null, null, null));
        var item = Item([0x63, 0xe9]);
        Assert.AreEqual("c\ufffd", item.Name);
        Assert.AreNotEqual(item.Key, Item([0x63, 0xe8]).Key);
        var path = RemotePath.From("/srv").Child(item.RawName);
        CollectionAssert.AreEqual(new byte[] { 0x2f, 0x73, 0x72, 0x76, 0x2f, 0x63, 0xe9 }, path.Bytes);
        Assert.AreEqual(path, RemotePath.From("/srv").Child([0x63, 0xe9]));
        Assert.IsTrue(path.IsInside(RemotePath.From("/srv")));
        Assert.IsFalse(RemotePath.From("/srv2").IsInside(RemotePath.From("/srv")));
        CollectionAssert.AreEqual(
            new[] { "/", "/srv", "/srv/a" }, RemotePath.From("/srv/a").Ancestry().Select(p => p.Text).ToArray());
    }

    [TestMethod]
    public void Extensions()
    {
        foreach (var (name, extension) in new[]
            { ("a.TXT", "txt"), ("a.tar.gz", "gz"), (".bashrc", ""), ("a.", ""), ("Makefile", ""), (".a.b", "b") })
            Assert.AreEqual(extension, FileItem.ExtensionOf(name), name);
    }

    /// <summary>Everything the user might wait for has to leave the main thread alone.</summary>
    [TestMethod, DoNotParallelize]
    public Task A_huge_folder_does_not_freeze_the_app() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        var (connection, folder) = (app.Browser.Connection!, app.Browser.Folder!);
        string[] kinds = ["txt", "jpg", "html"];
        var items = Enumerable.Range(0, 100_000).Select(number => new FileItem(new(
            Encoding.UTF8.GetBytes($"file {number}.{kinds[number % 3]}"), $"file {number}.{kinds[number % 3]}",
            kinds[number % 3], EntryKind.File, (ulong)number, DateTimeOffset.FromUnixTimeSeconds(number), 0x1A4,
            "rw-r--r--"))).ToList();

        // How long the main thread was busy at a stretch.
        async Task<double> LongestFreeze(Func<Task> action)
        {
            var longest = TimeSpan.Zero;
            using var stop = new CancellationTokenSource();
            var watch = Watch();
            await Task.Delay(20);
            await action();
            await Task.Delay(50);
            stop.Cancel();
            await watch;
            return longest.TotalMilliseconds;

            async Task Watch()
            {
                while (!stop.IsCancellationRequested)
                {
                    var before = Stopwatch.GetTimestamp();
                    await Task.Delay(1);
                    var took = Stopwatch.GetElapsedTime(before);
                    if (took > longest) longest = took;
                }
            }
        }

        const double limit = 200;
        Assert.IsLessThan(limit, await LongestFreeze(() => app.Files.Show(items, folder, connection, null)));
        CollectionAssert.AreEqual(new[] { "file 0.txt", "file 1.jpg" }, app.Rows[..2]);
        app.Files.Select([app.Files.Rows[50_000]]);
        Assert.IsLessThan(limit, await LongestFreeze(() => app.Files.Show(items, folder, connection, null)));
        CollectionAssert.AreEqual(new[] { "file 50000.html" }, app.Selected);
        Assert.IsLessThan(limit, await LongestFreeze(async () =>
        {
            app.Context.Preferences.Values = app.Context.Preferences.Values with { SortsDescending = true };
            await TestServer.Eventually("it is sorted", () => app.Rows[0] == "file 99999.txt");
        }));
    });
}
