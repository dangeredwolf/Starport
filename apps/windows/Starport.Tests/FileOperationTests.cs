using System.Runtime.InteropServices;
using System.Text;
using StarportCore;

namespace Starport.Tests;

[TestClass]
public sealed class FileOperationTests
{
    [TestMethod]
    public Task Dropped_files_are_uploaded() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("folder/x", "a.txt");
        var file = app.Local("new.txt", "hello");
        app.Local("site/css/main.css", "body{}");
        app.Files.Upload([file, Path.Combine(app.Server.At("local"), "site")]);
        await app.TransfersEnd();
        await app.Shows("folder", "site", "a.txt", "new.txt");
        Assert.AreEqual("hello", app.Server.Read("new.txt"));
        Assert.AreEqual("body{}", app.Server.Read("site/css/main.css"));

        app.Files.Upload([file], app.Server.PathOf("folder"));
        await app.TransfersEnd();
        Assert.AreEqual("hello", app.Server.Read("folder/new.txt"));
        Assert.IsTrue(app.Context.Transfers.Transfers.All(transfer => transfer.Problems.Count == 0));
        Assert.AreEqual(
            "Uploaded “new.txt” to “folder”", Activity.Of(app.Context.Transfers.Transfers[0], app.Context).Title);
    });

    [TestMethod]
    public Task Uploads_go_to_the_captured_connection() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("one.txt");
        var destination = app.Browser.Connection!;
        var folder = app.Browser.Folder!;

        // Navigate the tab to a different server before starting the upload.
        var secondServer = new SavedServer { Name = "Other", Host = "127.0.0.1", Port = 1 };
        app.Browser.Open(secondServer);
        Assert.AreNotEqual(destination, app.Browser.Connection);

        var file = app.Local("private.txt", "secret");
        app.Files.Upload([file], folder, destination);
        await app.TransfersEnd();
        Assert.AreEqual("secret", app.Server.Read("private.txt"));

        // Uploads targeting a closed connection are ignored.
        var countBefore = app.Context.Transfers.Transfers.Count;
        app.Context.Connections.Close(destination);
        app.Files.Upload([file], folder, destination);
        Assert.HasCount(countBefore, app.Context.Transfers.Transfers);
    });

    [TestMethod]
    public void Dragged_files_with_colliding_local_names_stay_separate()
    {
        FileItem Item(string name, EntryKind kind = EntryKind.File) =>
            Make.Item(name, kind, 1);

        var items = new[]
        {
            Item("README"), Item("readme"),
            Item("a:b.txt"), Item("a?b.txt"),
            Item("caf\u00e9"), Item("cafe\u0301"),
            Item("reports", EntryKind.File), Item("reports", EntryKind.Directory),
        };
        var allocated = DragOut.Allocate(items, @"C:\staging");
        var names = allocated.Select(entry => Path.GetFileName(entry.Local)).ToArray();
        CollectionAssert.AreEqual(
            new[] { "README", "readme 2", "a_b.txt", "a_b 2.txt", "caf\u00e9", "cafe\u0301 2", "reports", "reports 2" },
            names);
        Assert.HasCount(names.Length, names.ToHashSet(StringComparer.OrdinalIgnoreCase));
    }

    [TestMethod]
    public void Downloads_with_colliding_local_names_stay_separate()
    {
        using var folder = new TemporaryFolder();
        RemoteName Name(string name, bool isFolder = false) => new(Encoding.UTF8.GetBytes(name), isFolder);
        var names = Functions.LocalNames(folder.Path, [Name("README"), Name("readme"), Name("a:b"), Name("a?b"), Name("a", true)]);
        CollectionAssert.AreEqual(new[] { "README", "readme 2", "a_b", "a_b 2", "a" }, names.ToArray());
    }

    [TestMethod]
    public void Only_newer_installers_are_run()
    {
        var file = typeof(SharedContext).Assembly.Location;
        var version = typeof(SharedContext).Assembly.GetName().Version!;
        Assert.IsTrue(Installers.IsNewer(file, new(version.Major - 1, 9, 9)));
        Assert.IsFalse(Installers.IsNewer(file, version));
        Assert.IsFalse(Installers.IsNewer(file, new(version.Major, version.Minor, version.Build + 1)));
        Assert.IsFalse(Installers.IsNewer(file + ".missing", new(0, 0, 0)));
    }

    [TestMethod]
    public Task Same_named_folders_on_other_servers_accept_drops() => MainThread.Run(async () =>
    {
        using var folder = new TemporaryFolder();
        var app = folder.App(new TestInterface(), new MemorySecrets());
        var first = app.Connections.Open(new SavedServer { Host = "one.example.com" });
        var second = app.Connections.Open(new SavedServer { Host = "two.example.com" });
        var siteFolder = Make.Item("site", EntryKind.Directory, null);
        var siteFile = Make.Item("site", EntryKind.File, 5);

        var draggedFolder = new DraggedFiles(first, RemotePath.From("/a"), [siteFolder]);
        Assert.IsTrue(draggedFolder.Contains(first, RemotePath.From("/a/site")));
        Assert.IsTrue(draggedFolder.Contains(first, RemotePath.From("/a/site/sub")));
        Assert.IsFalse(draggedFolder.Contains(first, RemotePath.From("/b/site")));
        Assert.IsFalse(draggedFolder.Contains(second, RemotePath.From("/a/site")));
        Assert.IsTrue(draggedFolder.CanMove(first, RemotePath.From("/b/site")));

        var draggedFile = new DraggedFiles(first, RemotePath.From("/a"), [siteFile]);
        Assert.IsFalse(draggedFile.Contains(first, RemotePath.From("/a/site")));
        await Task.CompletedTask;
    });

    [TestMethod]
    public Task Active_transfers_stay_visible_beyond_history_limit() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        var connection = app.Browser.Connection!;
        // An older active transfer (simulated via an item that stays running on a dead server) plus 5 finished ones.
        var dead = app.Context.Connections.Open(new SavedServer { Name = "Dead", Host = "192.0.2.1" });
        var running = app.Context.Transfers.Delete(
            [(RemotePath.From("/slow"), Make.Item("slow", EntryKind.File, 1))],
            dead);
        Assert.IsTrue(running.IsActive);

        var file = app.Local("small.txt", "hi");
        for (var i = 0; i < 5; i++)
        {
            var done = app.Context.Transfers.Upload([file], app.Server.PathOf(), connection);
            await TestServer.Eventually("transfer finishes", () => !done.IsActive);
            File.Delete(Path.Combine(app.Server.Files, "small.txt"));
        }

        var visible = Activity.Visible(app.Context.Transfers.Transfers, finishedLimit: 3);
        Assert.HasCount(4, visible);
        CollectionAssert.Contains(visible.ToList(), running);
        app.Context.Connections.Close(dead);
    });

    [TestMethod]
    public Task Existing_files_are_never_replaced_without_asking() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"), ("b.txt", "theirs"), ("c.txt", "theirs"));
        string[] files = [.. new[] { "a.txt", "b.txt", "c.txt" }.Select(name => app.Local(name, "mine"))];

        app.Files.Upload(files[..1]);
        Assert.AreEqual("“a.txt” already exists in “files”", (await app.Interface.Next()).Title);
        await app.Interface.Press("Cancel");
        await app.TransfersEnd();
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));

        app.Files.Upload(files[..1]);
        await app.Interface.Press("Keep both");
        await app.TransfersEnd();
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
        Assert.AreEqual("mine", app.Server.Read("a 2.txt"));

        // What was skipped is not called done.
        app.Files.Upload([files[0], app.Local("d.txt", "mine")]);
        await app.Interface.Press("Skip");
        await app.TransfersEnd();
        var partial = Activity.Of(app.Context.Transfers.Transfers[0], app.Context);
        Assert.AreEqual("Uploaded “d.txt” to “files”", partial.Title);
        Assert.EndsWith(" – 1 skipped", partial.Detail);

        app.Files.Upload(files);
        await app.Interface.Press("Skip", option: true);
        await app.TransfersEnd();
        Assert.AreEqual("Skipped 3 items", Activity.Of(app.Context.Transfers.Transfers[0], app.Context).Title);
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));

        // One answer for everything.
        app.Files.Upload(files);
        await app.Interface.Press("Replace", option: true);
        await app.TransfersEnd();
        Assert.IsNull(app.Interface.Current);
        foreach (var name in new[] { "a.txt", "b.txt", "c.txt" }) Assert.AreEqual("mine", app.Server.Read(name));
    });

    [TestMethod]
    public Task Dragging_within_the_server_moves() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("folder/inner/x", ""), ("a.txt", "1"), ("b.txt", "2"));
        app.Select("a.txt", "b.txt");
        var drag = app.Files.Drag()!;
        var connection = app.Browser.Connection;
        // They are there already.
        Assert.IsFalse(drag.CanMove(connection, app.Server.PathOf()));
        Assert.IsTrue(drag.CanMove(connection, app.Server.PathOf("folder")));
        app.Files.Move(drag, app.Server.PathOf("folder"));
        await app.Shows("folder");
        Assert.AreEqual("1", app.Server.Read("folder/a.txt"));
        Assert.IsEmpty(app.Context.Transfers.Transfers);

        // A folder does not fit into itself.
        app.Select("folder");
        Assert.IsFalse(app.Files.Drag()!.CanMove(connection, app.Server.PathOf("folder/inner")));
    });

    [TestMethod]
    public Task Dragging_to_another_server_copies() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(
            ("here/a.txt", "1"), ("here/site/b.txt", "2"), ("there/x", ""));
        var (here, there) = (app.Server.PathOf("here"), app.Server.PathOf("there"));
        var source = app.Browser.Connection!;
        // As far as the app is concerned, this is another server.
        var target = app.Context.Connections.Open(app.Saved with { Id = Guid.NewGuid(), Name = "Other" });
        Assert.AreNotEqual(source, target);
        List<(Connection, RemotePath)> changed = [];
        app.Context.Connections.FolderChanged += (connection, folder) => changed.Add((connection, folder));

        var items = await source.Contents(here);
        app.Context.Transfers.Copy(
            items.Select(item => (here.Child(item.RawName), item)), source, there, target);
        await app.TransfersEnd();
        Assert.AreEqual("2", app.Server.Read("there/site/b.txt"));
        Assert.AreEqual("1", app.Server.Read("here/a.txt"));
        Assert.AreEqual(
            "Copied 2 items to “there”", Activity.Of(app.Context.Transfers.Transfers[0], app.Context).Title);

        app.Server.Add("here/c.txt", "3");
        app.Context.Transfers.Copy(
            [(here.Child("c.txt"u8.ToArray()), Make.Item("c.txt", EntryKind.File, 1))], source, there, target,
            isMove: true);
        await app.TransfersEnd();
        Assert.AreEqual("3", app.Server.Read("there/c.txt"));
        Assert.IsFalse(app.Server.Exists("here/c.txt"));
        Assert.AreEqual(
            "Moved “c.txt” to “there”", Activity.Of(app.Context.Transfers.Transfers[0], app.Context).Title);
        Assert.IsTrue(changed.Contains((source, here)));
    });

    [TestMethod]
    public Task Moving_never_replaces() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("folder/a.txt", "old"), ("a.txt", "new"));
        app.Select("a.txt");
        app.Files.Move(app.Files.Drag()!, app.Server.PathOf("folder"));
        Assert.Contains("already exists", (await app.Interface.Next()).Text);
        await app.Interface.Press("OK");
        Assert.AreEqual("old", app.Server.Read("folder/a.txt"));
        Assert.AreEqual("new", app.Server.Read("a.txt"));
    });

    /// <summary>What another app gets when it asks for the files.</summary>
    private static unsafe string[] Receive(FileDataObject data)
    {
        var format = new DataFormat { Format = 15, Aspect = 1, Index = -1, Medium = 1 };
        Assert.AreEqual(0, data.QueryGetData(&format));
        DataMedium medium;
        var result = data.GetData(&format, &medium);
        if (result < 0) return [];
        try
        {
            var start = (byte*)NativeMethods.GlobalLock(medium.Handle);
            var text = (char*)(start + *(int*)start);
            List<string> paths = [];
            while (*text != 0)
            {
                paths.Add(new(text));
                text += paths[^1].Length + 1;
            }
            return [.. paths];
        }
        finally { NativeMethods.ReleaseStgMedium(&medium); }
    }

    [TestMethod]
    public Task Files_are_downloaded_once_they_are_dropped() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "hello"), ("site/css/main.css", "body{}"));
        app.Select("a.txt", "site");
        var drag = new DragOut(app.Files.Drag()!, app.Context);
        using var data = new FileDataObject(drag, () => false);

        // While they are being dragged, others just want to know what they are called.
        var promised = Receive(data);
        CollectionAssert.AreEquivalent(new[] { "a.txt", "site" }, promised.Select(Path.GetFileName).ToArray());
        Assert.IsEmpty(app.Context.Transfers.Transfers);

        data.StartOperation(0);
        var received = await Task.Run(() => Receive(data));
        CollectionAssert.AreEquivalent(promised, received);
        var file = received.Single(path => path.EndsWith("a.txt"));
        Assert.AreEqual("hello", File.ReadAllText(file));
        Assert.AreEqual("body{}", File.ReadAllText(Path.Combine(received.Single(p => p.EndsWith("site")), "css", "main.css")));
        // Dragged together, shown together. And asking twice does not download twice.
        CollectionAssert.AreEquivalent(received, await Task.Run(() => Receive(data)));
        Assert.HasCount(1, app.Context.Transfers.Transfers);

        Assert.AreEqual(0, data.EndOperation(0, 0, 1));
        Assert.IsFalse(data.IsInOperation);
        Assert.IsFalse(File.Exists(file));
    });

    [TestMethod]
    public Task Drops_that_fail_say_so() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("gone.txt");
        app.Select("gone.txt");
        var drag = new DragOut(app.Files.Drag()!, app.Context);
        using var data = new FileDataObject(drag, () => true);
        File.Delete(Path.Combine(app.Server.Files, "gone.txt"));
        Assert.IsEmpty(await Task.Run(() => Receive(data)));
        Assert.AreEqual(
            "Couldn't download “gone.txt”", Activity.Of(app.Context.Transfers.Transfers[0], app.Context).Title);
    });

    /// <summary>Windows puts the picture next to the pointer in there, and wants it back.</summary>
    [TestMethod]
    public unsafe void Drags_keep_what_Windows_adds()
    {
        using var data = new FileDataObject(null!, () => false);
        var format = new DataFormat { Format = 0xC123, Aspect = 1, Index = -1, Medium = 1 };
        Assert.IsLessThan(0, data.QueryGetData(&format));
        for (var value = 1; value <= 2; value++)
        {
            var medium = new DataMedium { Medium = 1, Handle = NativeMethods.GlobalAlloc(2, 4) };
            *(int*)NativeMethods.GlobalLock(medium.Handle) = value;
            _ = NativeMethods.GlobalUnlock(medium.Handle);
            Assert.AreEqual(0, data.SetData(&format, &medium, 1));
        }
        DataMedium copy;
        Assert.AreEqual(0, data.GetData(&format, &copy));
        Assert.AreEqual(2, *(int*)NativeMethods.GlobalLock(copy.Handle));
        NativeMethods.ReleaseStgMedium(&copy);
        nint formats;
        Assert.AreEqual(0, data.EnumFormatEtc(1, &formats));
        Marshal.Release(formats);
    }

    [TestMethod]
    public Task Downloads_go_where_they_are_told() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "hello"), ("gone.txt", ""), ("folder/b.txt", "b"));
        var target = app.Server.At("downloads");
        Directory.CreateDirectory(target);
        File.WriteAllText(Path.Combine(target, "a.txt"), "mine");

        app.Select("a.txt");
        app.Files.Download(target);
        await app.Interface.Press("Keep both");
        await app.TransfersEnd();
        Assert.AreEqual("mine", File.ReadAllText(Path.Combine(target, "a.txt")));
        Assert.AreEqual("hello", File.ReadAllText(Path.Combine(target, "a 2.txt")));
        // Windows treats it like a download from the web.
        Assert.Contains("ZoneId=3", File.ReadAllText(Path.Combine(target, "a 2.txt:Zone.Identifier")));

        // What goes wrong is said, and can be tried again.
        app.Select("gone.txt", "folder");
        File.Delete(Path.Combine(app.Server.Files, "gone.txt"));
        app.Files.Download(target);
        await app.TransfersEnd();
        var transfer = app.Context.Transfers.Transfers[0];
        Assert.HasCount(1, transfer.Problems);
        var activity = Activity.Of(transfer, app.Context);
        Assert.AreEqual("Downloaded 2 items, with problems", activity.Title);
        CollectionAssert.AreEqual(
            new[] { ActivityVerb.ShowProblems, ActivityVerb.TryAgain, ActivityVerb.ShowInFolder },
            activity.Actions.Select(action => action.Verb).ToArray());
        app.Server.Add("gone.txt", "back");
        activity.Actions[1].Run();
        await app.TransfersEnd();
        Assert.IsEmpty(transfer.Problems);
        Assert.AreEqual("back", File.ReadAllText(Path.Combine(target, "gone.txt")));
    });

    [TestMethod]
    public Task Deleting_asks_first() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("folder/inner/x", "a.txt", "b.txt");
        app.Select("folder", "a.txt");
        var deleting = app.Files.Delete();
        Assert.AreEqual("Delete 2 items from “Test Server”?", (await app.Interface.Next()).Title);
        await app.Interface.Press("Cancel");
        await deleting;
        Assert.IsTrue(app.Server.Exists("folder/inner/x"));

        deleting = app.Files.Delete();
        await app.Interface.Press("Delete");
        await deleting;
        await app.TransfersEnd();
        await app.Shows("b.txt");
        Assert.IsFalse(app.Server.Exists("folder"));
    });

    [TestMethod]
    public Task New_folders_are_ready_to_be_named() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("new Folder/x");
        FileItem? editing = null;
        app.Files.Revealed += (item, rename) => editing = rename ? item : editing;
        app.Files.NewFolder();
        await TestServer.Eventually("its name can be edited", () => editing is not null);
        Assert.AreEqual("New folder (2)", editing!.Name);
        CollectionAssert.AreEqual(new[] { "New folder (2)" }, app.Selected);
        Assert.IsTrue(app.Files.Rename(editing, "Photos"));
        await app.Shows("new Folder", "Photos");
        Assert.IsTrue(app.Server.Exists("Photos"));
        await TestServer.Eventually("it is selected", () => app.Selected is ["Photos"]);
    });

    [TestMethod]
    public Task New_folder_continues_past_one_thousand() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        var existing = Enumerable.Range(2, 999).Select(n => $"New folder ({n})").Prepend("New folder")
            .Select(name => Make.Item(name, EntryKind.Directory, null))
            .ToList();
        await app.Files.Show(existing, app.Browser.Folder!, app.Browser.Connection!, null);
        app.Files.NewFolder();
        await TestServer.Eventually("folder 1001 is created", () => app.Server.Exists("New folder (1001)"));
    });

    [TestMethod]
    public void Symbolic_link_names_are_single_components_but_targets_can_be_paths()
    {
        foreach (var name in new[] { "", ".", "..", "a/b" })
            Assert.IsFalse(FileList.IsValidSymlink(name, "file"));
        Assert.IsFalse(FileList.IsValidSymlink("link", ""));
        Assert.IsTrue(FileList.IsValidSymlink("link", "../folder/file"));
        Assert.IsTrue(FileList.IsValidSymlink("link", "/folder/file"));
    }

    [TestMethod]
    public void New_vaults_need_a_name_and_the_same_password_twice()
    {
        foreach (var name in new[] { "", ".", "..", "a/b" })
            Assert.IsFalse(FileList.IsValidVault(name, "password", "password"));
        Assert.IsFalse(FileList.IsValidVault("Vault", "passwor", "passwor"));
        Assert.IsFalse(FileList.IsValidVault("Vault", "password", "Password"));
        Assert.IsTrue(FileList.IsValidVault("Vault", "password", "password"));
    }

    [TestMethod]
    public Task Vaults_open_and_lock() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        var vault = app.Browser.Folder!.Child("Vault"u8.ToArray());
        app.Files.NewVault("Vault", "password", remember: false);
        await TestServer.Eventually("the vault appears", () => app.Rows.Contains("Vault"));
        Assert.IsTrue(app.Server.Exists("Vault/vault.cryptomator"));
        app.Browser.Open(vault.Child("decrypted.cryptomator"u8.ToArray()));
        await app.Ready();
        Assert.AreEqual(vault, app.Files.OpenVault);
        Assert.IsFalse(app.Files.CanCreateVault);
        app.Browser.LockVault();
        await app.Ready();
        Assert.AreEqual(vault, app.Browser.Folder);
        Assert.IsNull(app.Files.OpenVault);
    });

    [TestMethod]
    public Task Show_original_of_symbolic_link() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("nested/real.txt", "hello"), ("same.txt", "same"));
        var home = app.Browser.Folder!;
        app.Files.NewSymlink("to-nested", "nested/real.txt");
        await TestServer.Eventually("to-nested appears", () => app.Rows.Contains("to-nested"));
        app.Files.NewSymlink("to-same", "same.txt");
        await TestServer.Eventually("to-same appears", () => app.Rows.Contains("to-same"));
        // Windows OpenSSH needs the target to exist when creating the link.
        app.Server.Add("nested/missing.txt");
        app.Files.NewSymlink("broken", "nested/missing.txt");
        await TestServer.Eventually("broken appears", () => app.Rows.Contains("broken"));

        var session = app.Browser.Connection!.Session;
        Assert.AreEqual(app.Server.PathOf("same.txt"),
            await session.Resolve(app.Server.PathOf("to-same"), CancellationToken.None));
        Assert.AreEqual(app.Server.PathOf("nested/real.txt"),
            await session.Resolve(app.Server.PathOf("to-nested"), CancellationToken.None));

        app.Select("same.txt");
        Assert.IsFalse(app.Files.CanShowOriginal);
        app.Select("to-same");
        Assert.IsTrue(app.Files.CanShowOriginal);
        app.Files.ShowOriginal();
        await TestServer.Eventually("selects the original in the same folder", () => app.Selected is ["same.txt"]);
        Assert.AreEqual(home, app.Browser.Folder);

        app.Select("to-nested");
        app.Files.ShowOriginal();
        await TestServer.Eventually("opens the target folder and selects the original",
            () => app.Browser.Folder == app.Server.PathOf("nested") && app.Selected is ["real.txt"]);

        app.Browser.GoBack();
        await app.Ready();
        File.Delete(Path.Combine(app.Server.Files, "nested", "missing.txt"));
        app.Select("broken");
        app.Files.ShowOriginal();
        Assert.Contains("Couldn't show the original of “broken”", (await app.Interface.Next()).Title);
        await app.Interface.Press("OK");
    });

    [TestMethod]
    public Task Renaming() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "a"), ("b.txt", "b"));
        app.Files.Rename(app.Row("a.txt"), "b.txt");
        Assert.Contains("already exists", (await app.Interface.Next()).Text);
        await app.Interface.Press("OK");
        CollectionAssert.AreEqual(new[] { "a.txt", "b.txt" }, app.Rows);

        Assert.IsFalse(app.Files.Rename(app.Row("a.txt"), "bad/name"));
        Assert.Contains("cannot be empty", (await app.Interface.Next()).Text);
        await app.Interface.Press("OK");
        Assert.IsFalse(app.Files.Rename(app.Row("a.txt"), "a.txt"));

        Assert.IsTrue(app.Files.Rename(app.Row("a.txt"), "c.txt"));
        await app.Shows("b.txt", "c.txt");
        Assert.AreEqual("a", app.Server.Read("c.txt"));
    });

    [TestMethod]
    public Task Properties_have_permissions() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt", "b.txt");
        List<(string What, bool HasPermissions)> shown = [];
        app.Interface.Properties = properties =>
        {
            shown.Add((properties.What, properties.Permissions is not null));
            return Task.FromResult<ModeEdit?>(null);
        };
        app.Select("a.txt");
        app.Files.ShowProperties();
        await TestServer.Eventually("they are shown", () => shown is [("“a.txt”", true)]);
        app.Select("a.txt", "b.txt");
        app.Files.ShowProperties();
        await TestServer.Eventually("they are shown", () => shown is [_, ("2 items", true)]);
        await TestServer.Eventually("nothing goes on", () => !app.Files.IsWorking);
        Assert.IsNull(app.Interface.Current);
    });

    [TestMethod]
    public Task Hashes_are_calculated() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt", "b.txt");
        app.Select("a.txt");
        await app.Files.CalculateHashes(HashAlgorithm.Md5);
        var (title, hashes) = app.Interface.Hashes.Single();
        Assert.AreEqual("MD5 of “a.txt”", title);
        Assert.AreEqual(32, hashes.Text.Length);

        app.Select("a.txt", "b.txt");
        await app.Files.CalculateHashes(HashAlgorithm.Sha256);
        (title, hashes) = app.Interface.Hashes.Last();
        Assert.AreEqual("SHA-256 of 2 items", title);
        Assert.HasCount(2, hashes.Text.Split('\n', StringSplitOptions.RemoveEmptyEntries));
    });

    [TestMethod]
    public Task Properties_add_up_what_is_in_folders() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "12345"), ("folder/b", new string('b', 2000)), ("folder/inner/c", "c"));
        FileProperties? shown = null;
        var isSeen = new TaskCompletionSource<ModeEdit?>();
        app.Interface.Properties = properties =>
        {
            shown = properties;
            return isSeen.Task;
        };
        async Task<FileProperties> Of(params string[] names)
        {
            shown = null;
            app.Select(names);
            app.Files.ShowProperties();
            await TestServer.Eventually("all is added up", () => shown is { Contents.IsRunning: false });
            return shown!;
        }

        var file = await Of("a.txt");
        Assert.AreEqual("5 bytes", file.Size);
        Assert.IsNull(file.Contains);
        Assert.IsNull(file.Note);

        var folder = await Of("folder");
        Assert.AreEqual(2001ul, folder.Contents.Bytes);
        Assert.MatchesRegex(@"^1[.,]95 KB \(2\D?001 bytes\)$", folder.Size!);
        Assert.AreEqual("2 files, 1 folder", folder.Contains);

        var both = await Of("a.txt", "folder");
        Assert.AreEqual(2006ul, both.Contents.Bytes);
        Assert.AreEqual("3 files, 2 folders", both.Contains);
        Assert.IsNull(both.Kind);
        isSeen.SetResult(null);
    });

    [TestMethod]
    public void Boxes_and_number_of_permissions_agree()
    {
        var (read, execute) = (FilePermissions.Bit(0, 0), FilePermissions.Bit(2, 2));
        Assert.AreEqual(Convert.ToUInt32("400", 8), read);
        Assert.AreEqual(1u, execute);
        Assert.AreEqual(Convert.ToUInt32("1000", 8), FilePermissions.SpecialBit(2));

        // A file with 600 and one with 601.
        var edit = new ModeEdit(Convert.ToUInt32("600", 8), execute);
        Assert.IsTrue(edit.IsOn(read));
        Assert.IsNull(edit.IsOn(execute));
        Assert.AreEqual("", edit.Octal());
        Assert.AreEqual(edit, edit.Typing(""), "They may stay different");
        Assert.IsNull(edit.Typing("6"));
        Assert.IsNull(edit.Typing("9999"));
        Assert.AreEqual(new ModeEdit(Convert.ToUInt32("2750", 8), 0), edit.Typing("2750"));

        var same = edit.Toggling(execute);
        Assert.AreEqual("601", same.Octal());
        Assert.IsNull(same.Typing(""));
        Assert.AreEqual("600", same.Toggling(execute).Octal());

        Assert.IsTrue(ServerKind.Sftp.HasPermissions() && ServerKind.FtpTls.HasPermissions() && ServerKind.Nfs.HasPermissions());
        Assert.IsFalse(ServerKind.S3.HasPermissions() || ServerKind.Smb.HasPermissions() || ServerKind.Webdav.HasPermissions());
    }

    [TestMethod]
    public void Progress_in_words()
    {
        string Text(Totals totals, ulong? speed = null) => Functions.OverallProgress([totals], speed).Text();
        Assert.AreEqual("Preparing…", Text(new(0, 0, 0, 0, false)));
        Assert.AreEqual("12 files so far…", Text(new(12, 0, 5, 0, false)));
        Assert.MatchesRegex(@"^5 of 12\+ files – 5 bytes – 1[.,]00 KB/s$", Text(new(12, 5, 12, 5, false), 1_024));
        var half = new Totals(2, 1, 200_000_000, 100_000_000, true);
        Assert.AreEqual(0.5, half.Progress().Fraction());
        Assert.MatchesRegex(@"^1 of 2 files – 95[.,]4 MB of 191 MB – 977 KB/s – 2 min left$", Text(half, 1_000_000));
        Assert.AreEqual("1 file, 5 bytes", new Totals(1, 1, 5, 5, true).Amount());
    }

    [TestMethod]
    public void Icons_come_from_Windows()
    {
        FileItem Item(string name, EntryKind kind) => Make.Item(name, kind, 1);
        foreach (var size in new[] { 16, 24, 32 })
            foreach (var item in new[]
                { Item("a.txt", EntryKind.File), Item("a", EntryKind.File), Item("a", EntryKind.Directory), Item("b.png", EntryKind.Symlink) })
            {
                var icon = Icons.For(item, size)!;
                Assert.IsTrue(icon.Pixels.Any(value => value != 0));
                Assert.HasCount(icon.Size * icon.Size * 4, icon.Pixels);
            }
        Assert.AreEqual("File folder", FileKinds.Describe(Item("a", EntryKind.Directory)));
        Assert.AreNotEqual("", FileKinds.Describe(Item("a.unheard", EntryKind.File)));
    }
}
