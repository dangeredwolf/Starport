using StarportCore;

namespace Starport.Tests;

[TestClass]
public sealed class SynchronizingTests
{
    [TestMethod]
    public Task Folders_become_the_same() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("there.txt", "theirs"), ("clash.txt", "their version"));
        var local = Path.GetDirectoryName(app.Local("here.txt", "mine"))!;
        app.Local("clash.txt", "mine");
        var session = app.Browser.Connection!.Session;
        var folder = app.Server.PathOf();
        var storage = app.Server.At("Syncs.db");
        var pair = new SyncPair(storage, new SyncSide.Here(local), new SyncSide.There(session, folder));
        var options = new SyncOptions(new SyncMode.Both(), new SyncConflicts.Leave(), [], false);

        var plan = await pair.Compare(options, new Cancellation());
        Assert.AreEqual(1UL, plan.Summary().Conflicts);
        var clash = Array.FindIndex(plan.Steps(), step => step.Name == "clash.txt");
        plan.Resolve((uint)clash, SyncEnd.First);
        var report = await plan.Apply(new Cancellation());

        Assert.IsEmpty(report.Problems);
        Assert.AreEqual(3UL, report.Copied);
        Assert.AreEqual("mine", app.Server.Read("here.txt"));
        Assert.AreEqual("mine", app.Server.Read("clash.txt"));
        Assert.AreEqual("theirs", File.ReadAllText(Path.Combine(local, "there.txt")));
        Assert.AreEqual(local, await Functions.LastSyncedFolder(storage, session, folder));
    });

    private static string[] Lines(FolderSync sync) => [.. Enumerable.Range(0, sync.LineCount).Select(line => sync.Line(line).Name)];

    [TestMethod]
    public Task Changes_are_reviewed_first() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("there.txt", "theirs"), ("clash.txt", "their version"), ("unwanted.txt", ""));
        var local = Path.GetDirectoryName(app.Local("here.txt", "mine"))!;
        app.Local("clash.txt", "mine");
        var place = SyncPlace.Of(app.Browser)!;
        var sync = new FolderSync(place, [], app.Context);
        await sync.SuggestFolder();
        Assert.IsFalse(sync.CanCompare);
        sync.Folder = local;
        await sync.Compare();

        Assert.AreEqual(SyncStage.Review, sync.Stage);
        Assert.IsFalse(app.Server.Exists("here.txt"));
        CollectionAssert.AreEqual(new[] { "clash.txt", "here.txt", "there.txt", "unwanted.txt" }, Lines(sync));
        Assert.Contains("1 file to Test Server", sync.Detail);
        Assert.Contains("2 files to this computer", sync.Detail);
        Assert.Contains("1 file was changed on both sides", sync.Detail);
        Assert.IsTrue(sync.Line(0) is { IsConflict: true, IsOn: null, Kept: null });
        sync.Keep(0, SyncEnd.Second);
        Assert.AreEqual(SyncEnd.Second, sync.Line(0).Kept);
        Assert.Contains("Replace on Test Server", sync.Line(0).Detail);
        sync.Set(3, false);
        Assert.IsFalse(sync.Line(3).IsOn!.Value);

        var running = sync.Synchronize();
        Assert.AreEqual(1, app.Context.Syncs);
        await running;
        Assert.AreEqual((SyncStage.Done, SyncOutcome.Success, "Synchronized"), (sync.Stage, sync.Outcome, sync.Title));
        Assert.AreEqual("3 files copied", sync.Detail);
        Assert.AreEqual(0, app.Context.Syncs);
        Assert.AreEqual("mine", app.Server.Read("here.txt"));
        Assert.AreEqual("mine", app.Server.Read("clash.txt"));
        Assert.AreEqual("theirs", File.ReadAllText(Path.Combine(local, "there.txt")));
        Assert.IsFalse(File.Exists(Path.Combine(local, "unwanted.txt")));
        // The list has been told.
        await TestServer.Eventually("the new file is listed", () => app.Rows.Contains("here.txt"));

        var again = new FolderSync(place, [], app.Context);
        await again.SuggestFolder();
        Assert.AreEqual(local, again.Folder);
    });

    [TestMethod]
    public Task Deleting_most_files_takes_another_look() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt", "b.txt", "c.txt");
        var local = app.Server.At("empty");
        Directory.CreateDirectory(local);
        var sync = new FolderSync(SyncPlace.Of(app.Browser)!, [], app.Context) { Folder = local };
        sync.Mode = FolderSync.Modes[3];
        await sync.Compare();
        Assert.IsNull(sync.DrasticSide);
        sync.GoBack();
        Assert.AreEqual(SyncStage.Setup, sync.Stage);

        sync.Mode = FolderSync.Modes[4];
        Assert.IsFalse(sync.CanConflict);
        await sync.Compare();
        Assert.AreEqual("Test Server", sync.DrasticSide);
        Assert.IsTrue(sync.Line(0).IsRemoval);

        // Stopping leads to a result as well.
        app.Server.Stop();
        var running = sync.Synchronize();
        await app.Context.StopSyncs();
        Assert.AreEqual(0, app.Context.Syncs);
        await running;
        Assert.AreEqual((SyncStage.Done, SyncOutcome.Stopped), (sync.Stage, sync.Outcome));
        Assert.IsTrue(app.Server.Exists("a.txt"));
    });

    [TestMethod]
    public Task Server_selection_requires_a_separate_folder() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        SyncPlace Place(string folder) => new(app.Browser.Connection!, RemotePath.From(folder));
        var sync = new FolderSync(Place("/srv/www"), [], app.Context) { Folder = app.Context.Folder };
        sync.UseServer(null);
        await sync.Compare();
        Assert.AreEqual(SyncStage.Setup, sync.Stage);
        foreach (var folder in new[] { "/srv", "/srv/www", "/srv/www/images" })
        {
            sync.UseServer(Place(folder));
            Assert.IsNotNull(sync.DestinationWarning);
            Assert.IsFalse(sync.CanCompare);
        }
        sync.UseServer(Place("/srv/www2"));
        Assert.IsTrue(sync.CanCompare);
        sync.UseLocal();
        Assert.IsNull(sync.Other);
        Assert.IsTrue(sync.CanCompare);
    });

    [TestMethod]
    public Task Sides_have_names_that_tell_them_apart() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("a.txt");
        SyncPlace Place(string folder) => new(app.Browser.Connection!, RemotePath.From(folder));
        var sync = new FolderSync(Place("/srv/www"), [Place("/srv/backup"), Place("/srv/backup/www")], app.Context);
        Assert.AreEqual(("Test Server", "this computer"), sync.Names);
        sync.UseServer(sync.Others[0]);
        Assert.AreEqual(("“www”", "“backup”"), sync.Names);
        sync.UseServer(sync.Others[1]);
        Assert.AreEqual(("“/srv/www”", "“/srv/backup/www”"), sync.Names);
        Assert.AreEqual("Mirror to “/srv/backup/www”", sync.TitleOf(FolderSync.Modes[3]));
    });
}
