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
}
