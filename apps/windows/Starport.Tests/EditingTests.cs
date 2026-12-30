namespace Starport.Tests;

[TestClass]
public sealed class EditingTests
{
    /// <summary>Opens a file like a double click does. Returns what the other app gets to see.</summary>
    private static async Task<string> Edit(TestApp app, string name)
    {
        var before = app.Launched.Count;
        app.Select(name);
        await app.Files.Open();
        await TestServer.Eventually($"“{name}” is opened", () =>
        {
            if (app.Interface.Current is { } question) Assert.Fail($"{question.Title}\n{question.Text}");
            return app.Launched.Count > before;
        });
        return app.Launched[before].File;
    }

    /// <summary>Like most apps, by putting a new file in its place.</summary>
    private static void Save(string file, string text)
    {
        var temporary = file + ".tmp";
        File.WriteAllText(temporary, text);
        File.Move(temporary, file, overwrite: true);
    }

    private static Task Arrives(TestApp app, string name, string text) => TestServer.Eventually(
        $"“{name}” contains “{text}”", () =>
        {
            try { return app.Server.Read(name) == text; }
            catch (IOException) { return false; }
        });

    private static Task Settles(TestApp app) =>
        TestServer.Eventually("everything is on the server", () => app.Context.Edits.Unsent.Count == 0);

    [TestMethod]
    public Task Saving_uploads() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("index.html", "one"), ("other.txt", ""));
        var file = await Edit(app, "index.html");
        Assert.AreEqual("index.html", Path.GetFileName(file));
        Assert.AreEqual("Test Server", Path.GetFileName(Path.GetDirectoryName(file)));
        Assert.AreEqual("one", File.ReadAllText(file));
        Assert.IsEmpty(app.Context.Edits.Noteworthy);
        Assert.IsEmpty(app.Context.Transfers.Transfers);

        Save(file, "two");
        await Arrives(app, "index.html", "two");
        await Settles(app);

        // Some write into it, and keep it open. Windows only mentions that once it is on the disk.
        using (var stream = new FileStream(file, FileMode.Append, FileAccess.Write, FileShare.Read))
        {
            stream.Write(" three"u8);
            stream.Flush(flushToDisk: true);
            await Arrives(app, "index.html", "two three");
        }
        await Settles(app);

        Assert.IsNull(app.Interface.Current);
        Assert.IsEmpty(app.Notices);
        Assert.HasCount(1, app.Context.Edits.Noteworthy);
        Assert.StartsWith("To “files” on “Test Server” at ", Activity.Of(app.Context.Edits.Edits[0]).Detail);
        CollectionAssert.AreEqual(
            new[] { "index.html", "other.txt" }, Directory.GetFiles(app.Server.Files).Select(Path.GetFileName).ToArray());
        await TestServer.Eventually("the new size is shown", () => app.Row("index.html").Size == 9);
    });

    [TestMethod]
    public Task Saving_without_changes_uploads_nothing() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "same"));
        var file = await Edit(app, "a.txt");
        var edit = app.Context.Edits.Edits[0];
        Save(file, "same");
        await TestServer.Eventually("it is noticed", () => edit.State is EditState.Checking);
        await Settles(app);
        Assert.IsNull(edit.Uploaded);
    });

    [TestMethod]
    public Task The_last_of_many_saves_wins() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "0"));
        var file = await Edit(app, "a.txt");
        for (var number = 1; number <= 60; number++)
        {
            for (var attempt = 0; ; attempt++)
            {
                try { Save(file, number.ToString()); break; }
                // Being read at this very moment, which apps have to live with on Windows.
                catch (Exception error) when (attempt < 20 && error is IOException or UnauthorizedAccessException)
                {
                    await Task.Delay(5);
                }
            }
            await Task.Delay(number % 3 == 0 ? 130 : 15);
        }
        await Arrives(app, "a.txt", "60");
        await Settles(app);
        Assert.AreEqual("60", app.Server.Read("a.txt"));
        Assert.IsNull(app.Interface.Current);
    });

    [TestMethod]
    public Task Several_files_at_once() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "a"), ("b.txt", "b"), ("folder/c.txt", "c"));
        app.Select("a.txt", "b.txt", "folder");
        await app.Files.Open();
        await TestServer.Eventually("both are opened", () => app.Launched.Count == 2);
        foreach (var (file, _) in app.Launched) Save(file, Path.GetFileName(file) + "!");
        await Arrives(app, "a.txt", "a.txt!");
        await Arrives(app, "b.txt", "b.txt!");
    });

    [TestMethod]
    public Task Opening_again_shows_what_the_server_has() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Server.Add("a.txt", "from elsewhere");
        Assert.AreEqual(file, await Edit(app, "a.txt"));
        Assert.AreEqual("from elsewhere", File.ReadAllText(file));
        Save(file, "mine");
        await Arrives(app, "a.txt", "mine");
        Assert.IsNull(app.Interface.Current);
        Assert.HasCount(1, app.Context.Edits.Edits);
    });

    [TestMethod]
    public Task Renaming_is_followed() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("folder/a.txt", "one"));
        await app.Open("folder");
        var file = await Edit(app, "a.txt");
        await app.Open();
        app.Files.Rename(app.Row("folder"), "renamed");
        await app.Shows("renamed");
        Save(file, "two");
        await Arrives(app, "renamed/a.txt", "two");
        Assert.IsNull(app.Interface.Current);
    });

    /// <summary>Some apps let nobody else near a file while they have it open.</summary>
    [TestMethod]
    public Task Locked_files_are_uploaded_later() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var edit = app.Context.Edits.Edits[0];
        using (var stream = new FileStream(file, FileMode.Open, FileAccess.ReadWrite, FileShare.None))
        {
            stream.SetLength(0);
            stream.Write("two"u8);
            stream.Flush();
            await TestServer.Eventually("it has to wait", () => edit.State is EditState.Waiting);
            Assert.AreEqual("Another app is using the file.", edit.Describe().Detail);
            Assert.IsEmpty(app.Notices);
        }
        await Arrives(app, "a.txt", "two");
        await Settles(app);
        Assert.IsEmpty(app.Notices);
    });

    [TestMethod]
    public Task Names_that_Windows_cannot_have() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        var item = Make.Item("con: 1?.txt", StarportCore.EntryKind.File, 1);
        var copy = WorkingCopy.Of(StarportCore.RemotePath.From("/con: 1?.txt"), item, new() { Name = "../a/b:c", Host = "x" });
        Assert.AreEqual(3, copy.File.Split('\\').Length);
        Assert.StartsWith(@"files\", copy.File);
        Assert.AreEqual(-1, copy.File.IndexOfAny([':', '?', '/']));
        Assert.StartsWith(@"C:\x\", Path.GetFullPath(Path.Combine(@"C:\x", copy.File)));
    });

    [TestMethod]
    public Task Servers_named_like_internal_paths_work() => MainThread.Run(async () =>
    {
        using var server = await TestServer.Start();
        var names = new[] { "incoming", "outgoing", "edit.json", "discarded" };
        for (var i = 0; i < names.Length; i++) server.Add($"file{i}.txt", "one");
        using var app = new TestApp(server);
        for (var i = 0; i < names.Length; i++)
        {
            var title = names[i];
            var fileName = $"file{i}.txt";
            var named = new SavedServer { Name = title, Host = "test" };
            app.Browser.Open(named);
            await app.Ready();
            var file = await Edit(app, fileName);
            Assert.AreEqual(title, Path.GetFileName(Path.GetDirectoryName(file)));
            Save(file, title);
            await Arrives(app, fileName, title);
            await Settles(app);
            if (title == "discarded")
            {
                File.Delete(Path.Combine(app.Server.Files, fileName));
                Save(file, "unsaved");
                Assert.AreEqual($"“{fileName}” was deleted on the server", (await app.Interface.Next()).Title);
                await app.Interface.Press("Discard mine");
                await TestServer.Eventually("it is discarded", () => app.Trashed.Count == 1);
                Assert.AreEqual("unsaved", File.ReadAllText(app.Trashed.Single()));
            }
            app.Context.Connections.Close(app.Browser.Connection!);
        }
    });

    [TestMethod]
    public Task Discarding_changes_preserves_sibling_files() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var sibling = Path.Combine(Path.GetDirectoryName(file)!, "notes.txt");
        File.WriteAllText(sibling, "saved beside it");
        File.Delete(Path.Combine(app.Server.Files, "a.txt"));
        Save(file, "two");
        Assert.AreEqual("“a.txt” was deleted on the server", (await app.Interface.Next()).Title);
        await app.Interface.Press("Discard mine");
        await TestServer.Eventually("it is gone", () => app.Context.Edits.Edits.Count == 0);
        var trashedFolder = app.Trashed.Single();
        Assert.AreEqual("saved beside it", File.ReadAllText(Path.Combine(trashedFolder, "notes.txt")));
        Assert.AreEqual("two", File.ReadAllText(Path.Combine(trashedFolder, "a.txt")));
    });

    [TestMethod]
    public void Legitimate_files_are_not_mistaken_for_backups()
    {
        using var folder = new TemporaryFolder();
        var item = Make.Item("report.txt", StarportCore.EntryKind.File, 1);
        var copy = WorkingCopy.Of(StarportCore.RemotePath.From("/report.txt"), item, new() { Name = "Srv", Host = "x" });
        var file = Path.Combine(folder.Path, copy.File);
        var place = Path.GetDirectoryName(file)!;
        Directory.CreateDirectory(place);
        File.WriteAllText(file, "original");
        Assert.IsFalse(copy.HasCompany(folder.Path));

        foreach (var noise in new[]
        {
            ".report.txt.swp", "report.txt~", "report.txt.bak", "report.txt.tmp",
            "#report.txt#", ".#report.txt", ".~lock.report.txt#", "~$port.txt", "~WRL0001.tmp", "Thumbs.db",
        })
            File.WriteAllText(Path.Combine(place, noise), "");
        Assert.IsFalse(copy.HasCompany(folder.Path));

        foreach (var legitimate in new[] { "final-report.txt", ".env" })
        {
            var extra = Path.Combine(place, legitimate);
            File.WriteAllText(extra, "keep");
            Assert.IsTrue(copy.HasCompany(folder.Path), legitimate);
            File.Delete(extra);
        }

        Directory.CreateDirectory(Path.Combine(place, "assets"));
        Assert.IsTrue(copy.HasCompany(folder.Path));
    }

    [TestMethod]
    public Task Use_theirs_can_be_stopped_and_cancelled_by_disconnect() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var edit = app.Context.Edits.Edits[0];
        app.Server.Add("a.txt", "theirs");
        Save(file, "mine");
        await app.Interface.Press("Decide later");
        Assert.IsInstanceOfType<EditState.Conflict>(edit.State);

        // Stopping cancels UseTheirs and restores the conflict state.
        var task = edit.UseTheirs();
        edit.Stop();
        var cancelled = false;
        try { await task; }
        catch (Exception error) when (error.IsCancellation()) { cancelled = true; }
        Assert.IsTrue(cancelled);
        Assert.IsInstanceOfType<EditState.Conflict>(edit.State);
        Assert.AreEqual("mine", File.ReadAllText(file));

        // Disconnecting cancels an in-flight UseTheirs download too.
        var disconnected = false;
        void DisconnectOnOpening()
        {
            if (disconnected || edit.State is not EditState.Opening { Job: not null }) return;
            Assert.AreEqual(ActivityVerb.Stop, Activity.Of(edit).Actions.Single().Verb);
            disconnected = true;
            app.Context.Connections.Close(app.Browser.Connection!);
        }
        app.Context.Edits.Changed += DisconnectOnOpening;
        try
        {
            task = edit.UseTheirs();
            cancelled = false;
            try { await task; }
            catch (Exception error) when (error.IsCancellation()) { cancelled = true; }
        }
        finally { app.Context.Edits.Changed -= DisconnectOnOpening; }
        Assert.IsTrue(disconnected);
        Assert.IsTrue(cancelled);
        Assert.IsInstanceOfType<EditState.Conflict>(edit.State);
        Assert.AreEqual("mine", File.ReadAllText(file));
    });

    [TestMethod]
    [DataRow("Keep both")]
    [DataRow("Replace theirs")]
    [DataRow("Use theirs")]
    public Task Changes_by_others_are_not_overwritten(string answer) => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Server.Add("a.txt", "theirs");
        Save(file, "mine");
        Assert.AreEqual("“a.txt” was changed on the server", (await app.Interface.Next()).Title);
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
        CollectionAssert.AreEqual(new[] { "“a.txt” was changed on the server" }, app.Notices);
        Assert.HasCount(1, app.Context.Edits.Unsent);

        await app.Interface.Press(answer);
        await Settles(app);
        switch (answer)
        {
            case "Keep both":
                Assert.AreEqual("theirs", app.Server.Read("a.txt"));
                Assert.AreEqual("mine", app.Server.Read("a 2.txt"));
                // From now on this is about the copy.
                Save(file, "more");
                await Arrives(app, "a 2.txt", "more");
                Assert.AreEqual("theirs", app.Server.Read("a.txt"));
                break;
            case "Replace theirs":
                Assert.AreEqual("mine", app.Server.Read("a.txt"));
                Save(file, "more");
                await Arrives(app, "a.txt", "more");
                break;
            default:
                Assert.AreEqual("theirs", app.Server.Read("a.txt"));
                Assert.AreEqual("theirs", File.ReadAllText(file));
                Assert.AreEqual("mine", File.ReadAllText(app.Trashed.Single()));
                Save(file, "more");
                await Arrives(app, "a.txt", "more");
                break;
        }
        await Settles(app);
        Assert.IsNull(app.Interface.Current);
    });

    [TestMethod]
    public Task Deciding_can_wait() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Server.Add("a.txt", "theirs");
        Save(file, "mine");
        await app.Interface.Press("Decide later");
        var edit = app.Context.Edits.Edits[0];
        Assert.AreEqual("Resolve…", Activity.Of(edit).Actions.Single().Label);

        // Saving more does not change what there is to decide.
        Save(file, "mine again");
        await Task.Delay(500);
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
        Assert.IsNull(app.Interface.Current);

        Activity.Of(edit).Actions[0].Run();
        await app.Interface.Press("Replace theirs");
        await Arrives(app, "a.txt", "mine again");
    });

    /// <summary>Even when the user has just agreed to replace an earlier version.</summary>
    [TestMethod]
    public Task Replacing_applies_to_what_was_there_when_asked() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Server.Add("a.txt", "theirs");
        Save(file, "mine");
        await app.Interface.Next();
        app.Server.Add("a.txt", "even newer");
        await app.Interface.Press("Replace theirs");
        Assert.Contains("was changed on the server", (await app.Interface.Next()).Title);
        Assert.AreEqual("even newer", app.Server.Read("a.txt"));
        await app.Interface.Press("Decide later");
    });

    [TestMethod]
    public Task Deleted_files_can_be_saved_again() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"), ("b.txt", "one"));
        var file = await Edit(app, "a.txt");
        var other = await Edit(app, "b.txt");
        foreach (var name in new[] { "a.txt", "b.txt" }) File.Delete(Path.Combine(app.Server.Files, name));
        Save(file, "two");
        Assert.AreEqual("“a.txt” was deleted on the server", (await app.Interface.Next()).Title);
        await app.Interface.Press("Save again");
        await Arrives(app, "a.txt", "two");

        Save(other, "two");
        Assert.AreEqual("“b.txt” was deleted on the server", (await app.Interface.Next()).Title);
        await app.Interface.Press("Discard mine");
        await TestServer.Eventually("it is gone", () => app.Context.Edits.Edits.Count == 1);
        Assert.IsFalse(app.Server.Exists("b.txt"));
        Assert.AreEqual("two", File.ReadAllText(app.Trashed.Single()));
        Assert.AreEqual("a.txt", app.Context.Edits.Edits[0].Name);
        await Settles(app);
    });

    [TestMethod]
    public Task What_cannot_be_saved_is_kept() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var target = Path.Combine(app.Server.Files, "a.txt");
        File.SetAttributes(target, FileAttributes.ReadOnly);
        try
        {
            Save(file, "two");
            var question = await app.Interface.Next();
            Assert.AreEqual("“a.txt” couldn't be saved to the server", question.Title);
            Assert.StartsWith("Permission denied", question.Text);
            Assert.HasCount(1, app.Context.Edits.Unsent);
            app.Interface.SaveTarget = app.Server.At("copy.txt");
            await app.Interface.Press("Save a copy…");
            await TestServer.Eventually("it is saved elsewhere", () => File.Exists(app.Interface.SaveTarget));
        }
        finally { File.SetAttributes(target, FileAttributes.Normal); }
        app.Context.Edits.Edits[0].TryAgain();
        await Arrives(app, "a.txt", "two");
        await Settles(app);
    });

    [TestMethod]
    public Task Changes_wait_for_the_server() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Server.Stop();
        Save(file, "two");
        var edit = app.Context.Edits.Edits[0];
        await TestServer.Eventually("it fails", () => edit.State is EditState.Waiting, 30);
        CollectionAssert.AreEqual(new[] { "“a.txt” is not on the server yet" }, app.Notices);
        Assert.HasCount(1, app.Context.Edits.Unsent);
        Assert.IsNull(app.Interface.Current);

        await app.Server.Start();
        await Arrives(app, "a.txt", "two");
        await Settles(app);
        // Trying again did not mean telling again.
        Assert.HasCount(1, app.Notices);
    });

    [TestMethod]
    public Task Disconnecting_does_not_get_in_the_way() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        app.Context.Connections.Close(app.Browser.Connection!);
        Save(file, "two");
        await Arrives(app, "a.txt", "two");
    });

    [TestMethod]
    public Task Changes_survive_quitting() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"), ("b.txt", "one"));
        var file = await Edit(app, "a.txt");
        await Edit(app, "b.txt");
        app.Server.Stop();
        Save(file, "two");
        await TestServer.Eventually("it is noticed", () => app.Context.Edits.Unsent.Count > 0);
        await app.Relaunch(app.Server.Start);
        Assert.HasCount(2, app.Context.Edits.Edits);
        await Arrives(app, "a.txt", "two");
        await Settles(app);
        // The app that has it open is still there, and saves again.
        Save(file, "three");
        await Arrives(app, "a.txt", "three");
        Assert.AreEqual("one", app.Server.Read("b.txt"));
        Assert.IsNull(app.Interface.Current);
    });

    /// <summary>Also if they were saved while Starport was not running.</summary>
    [TestMethod]
    public Task Changes_by_others_are_noticed_after_quitting() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        await app.Relaunch(() =>
        {
            Save(file, "mine");
            app.Server.Add("a.txt", "theirs");
            return Task.CompletedTask;
        });
        Assert.Contains("was changed on the server", (await app.Interface.Next()).Title);
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
        await app.Interface.Press("Decide later");
    });

    [TestMethod]
    public Task Locked_copies_keep_their_record_and_are_still_watched() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var edit = app.Context.Edits.Edits.Single();
        using (File.Open(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
            await app.Context.Edits.Remove(edit);
        Assert.AreSame(edit, app.Context.Edits.Edits.Single());
        Assert.AreEqual(edit.Copy.Id, WorkingCopy.Load(edit.Folder).Id);
        Save(file, "later");
        await Arrives(app, "a.txt", "later");
    });

    [TestMethod]
    public Task Missing_records_do_not_cost_the_user_their_work() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var file = await Edit(app, "a.txt");
        var folder = app.Context.Edits.Edits.Single().Folder;
        await app.Relaunch(() =>
        {
            File.Delete(Path.Combine(folder, "edit.json"));
            Save(file, "mine");
            return Task.CompletedTask;
        });
        Assert.AreEqual("mine", File.ReadAllText(file));
    });

    [TestMethod]
    public Task Old_copies_are_cleaned_up() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"), ("b.txt", "one"), ("c.txt", "one"));
        List<string> files = [];
        foreach (var name in new[] { "a.txt", "b.txt", "c.txt" }) files.Add(await Edit(app, name));
        var editFolders = app.Context.Edits.Edits.Select(edit => edit.Folder).ToList();
        await app.Relaunch(() =>
        {
            foreach (var folder in editFolders)
            {
                var copy = WorkingCopy.Load(folder);
                (copy with { Used = DateTimeOffset.Now - EditCenter.ShelfLife - TimeSpan.FromMinutes(1) }).Save(folder);
            }
            // One has changes, and next to another there is something that is not ours.
            Save(files[1], "two");
            File.WriteAllText(Path.Combine(Path.GetDirectoryName(files[2])!, "final-c.txt"), "notes");
            return Task.CompletedTask;
        });
        await TestServer.Eventually("they are gone", () => app.Context.Edits.Edits is [{ Name: "b.txt" }]);
        CollectionAssert.AreEqual(new[] { false, true, false }, files.Select(File.Exists).ToArray());
        Assert.IsTrue(File.Exists(Path.Combine(app.Trashed.Single(), "final-c.txt")));
        await Arrives(app, "b.txt", "two");
    });

    [TestMethod]
    public void Quitting_warns_about_unsent_changes()
    {
        Assert.IsNull(QuitWarning.For(0, []));
        var one = QuitWarning.For(0, ["a.txt"])!;
        Assert.AreEqual("Exit before your changes are on the server?", one.Title);
        Assert.Contains("You changed “a.txt”", one.Text);
        var both = QuitWarning.For(2, ["a.txt", "b.txt"])!;
        Assert.AreEqual("Exit while files are being transferred?", both.Title);
        Assert.Contains("2 transfers", both.Text);
        Assert.Contains("2 files", both.Text);
    }

    [TestMethod]
    public void Archives_and_programs_are_downloaded()
    {
        foreach (var name in new[]
            { "a.zip", "a.tar.gz", "a.EXE", "a.msi", "a.lnk", "a.url", "a.iso", "a.jar", "a.scr", "a.rdp", "a.appinstaller" })
            Assert.IsFalse(Editors.Opens(name), name);
        foreach (var name in new[] { "a.html", "a.png", "a.docx", "a.sh", "a.ps1", "a.js", "a.bat", "Makefile", ".env", "a.unheard" })
            Assert.IsTrue(Editors.Opens(name), name);
    }

    [TestMethod]
    public Task Scripts_are_not_run() => MainThread.Run(() =>
    {
        using var folder = new TemporaryFolder();
        var preferences = new Preferences(folder.Path);
        var editor = Editors.Find("a.txt", true, preferences)!;
        var editors = Editors.All("a.txt");
        CollectionAssert.Contains(editors.ToList(), editor);
        foreach (var name in new[] { "a.bat", "a.cmd", "a.ps1", "a.vbs", "a.js", "a.hta", "a.reg", "a.py", "a.sh", "a.ts", "a.conf", "a.html" })
            CollectionAssert.Contains(editors.ToList(), Editors.Find(name, true, preferences), name);
        // Something else goes by the name of a script.
        foreach (var name in new[] { "a.bat", "a.vbs", "a.reg" }) Assert.IsNull(Editors.Find(name, false, preferences), name);
        return Task.CompletedTask;
    });

    [TestMethod]
    public Task Apps_can_be_chosen() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        var preferences = app.Context.Preferences;
        var opener = new Opener(Path.Combine(Environment.SystemDirectory, "charmap.exe"));
        app.Select("a.txt");
        await app.Files.Open(opener);
        await TestServer.Eventually("it is opened", () => app.Launched.Count == 1);
        Assert.AreEqual(opener, app.Launched[0].Opener);
        Assert.IsNull(Editors.Chosen("b.txt", preferences));

        Editors.Choose(opener, app.Files.FilesToOpen, preferences);
        Assert.AreEqual(opener, Editors.Find("b.TXT", true, new(app.Context.Folder)));
        Assert.IsNull(Editors.Chosen("b.html", preferences));
        Editors.Choose(null, app.Files.FilesToOpen, preferences);
        Assert.IsNull(Editors.Chosen("b.txt", preferences));
    });

    [TestMethod]
    public void Apps_are_recognized_after_an_update()
    {
        const string before = @"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.1.0.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe";
        Assert.AreEqual(Opener.IdFor(before), Opener.IdFor(before.Replace("11.1.0.0", "12.0.0.0")));
        Assert.AreEqual(@"C:\a_b\c.exe", Opener.IdFor(@"C:\a_b\c.exe"));
    }
}
