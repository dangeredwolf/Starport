using StarportCore;

namespace Starport.Tests;

/// <summary>What the core does with the queue has tests there. This is about what the app makes of it.</summary>
[TestClass]
public sealed class QueueTests
{
    [TestMethod]
    public Task Transfers_go_on_after_a_restart() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        app.Files.Upload([app.Local("a.txt", "mine"), app.Local("b.txt", "mine")]);
        // It cannot be over, as it waits for an answer.
        await app.Interface.Next();
        await app.Relaunch(() => Task.CompletedTask);

        var transfer = await app.Restored();
        Assert.AreEqual(2, transfer.Count);
        Assert.AreEqual("Test Server", transfer.ServerTitle);
        // Nobody has opened the server, and it does not look as if somebody had.
        Assert.IsNull(transfer.Connection);
        await app.Interface.Press("Replace");
        await app.TransfersEnd();
        Assert.IsEmpty(transfer.Problems);
        Assert.AreEqual("mine", app.Server.Read("a.txt"));
        Assert.AreEqual("mine", app.Server.Read("b.txt"));
        Assert.IsEmpty(app.Context.Connections.All);
    });

    [TestMethod]
    public Task Paused_transfers_wait_for_the_user() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        app.Files.Upload([app.Local("a.txt", "mine")]);
        await app.Interface.Next();
        var transfer = app.Context.Transfers.Transfers[0];
        Press(app, transfer, ActivityVerb.Pause);
        await TestServer.Eventually("it is paused", () => transfer.Phase == TransferPhase.Paused);
        Assert.IsNull(app.Interface.Current);
        app.Context.Transfers.ClearFinished();
        await app.Relaunch(() => Task.CompletedTask);

        transfer = await app.Restored();
        await Task.Delay(300);
        Assert.AreEqual(TransferPhase.Paused, transfer.Phase);
        Assert.IsFalse(transfer.IsActive);
        var activity = Activity.Of(transfer, app.Context);
        Assert.StartsWith("Paused", activity.Detail);
        CollectionAssert.AreEqual(
            new[] { ActivityVerb.Resume, ActivityVerb.Stop }, activity.Actions.Select(action => action.Verb).ToArray());
        Press(app, transfer, ActivityVerb.Resume);
        await app.Interface.Press("Keep both");
        await app.TransfersEnd();
        Assert.AreEqual("mine", app.Server.Read("a 2.txt"));
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
    });

    [TestMethod]
    public Task Cancelled_transfers_stay_cancelled() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        app.Files.Upload([app.Local("a.txt", "mine")]);
        await app.Interface.Next();
        Press(app, app.Context.Transfers.Transfers[0], ActivityVerb.Stop);
        await app.TransfersEnd();
        await app.Relaunch(() => Task.CompletedTask);
        await app.Context.Transfers.Loaded();
        await Task.Delay(300);
        Assert.IsFalse(app.Context.Transfers.Active.Any());
        Assert.IsNull(app.Interface.Current);
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
    });

    [TestMethod]
    public Task Disconnecting_makes_transfers_wait() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        app.Files.Upload([app.Local("a.txt", "mine")]);
        await app.Interface.Next();
        var transfer = app.Context.Transfers.Transfers[0];
        app.Context.Connections.Close(app.Browser.Connection!);
        await TestServer.Eventually("it waits", () => transfer.Phase == TransferPhase.WaitingForConnection);
        Assert.IsNull(app.Interface.Current);
        app.Context.Connections.Open(app.Saved);
        await app.Open();
        await app.Interface.Press("Replace");
        await app.TransfersEnd();
        Assert.AreEqual("mine", app.Server.Read("a.txt"));
    });

    [TestMethod]
    public Task Transfers_say_what_is_in_them() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With("x");
        for (var number = 0; number < 30; number++) app.Local($"site/{number}.txt", "text");
        app.Files.Upload([Path.Combine(app.Server.At("local"), "site")]);
        await app.TransfersEnd();
        var transfer = app.Context.Transfers.Transfers[0];
        Assert.AreEqual("To “files” on “Test Server”", Activity.Route(transfer));
        var parts = await TransferParts.Of(transfer, 20);
        Assert.IsLessThanOrEqualTo(20, parts.Parts.Count);
        Assert.AreEqual(30UL, (ulong)parts.Parts.Count + parts.Others);

        app.Files.Upload([app.Local("one.txt", "1"), app.Local("two.txt", "2")]);
        await app.TransfersEnd();
        parts = await TransferParts.Of(app.Context.Transfers.Transfers[0], 20);
        CollectionAssert.AreEqual(new[] { "one.txt", "two.txt" }, parts.Parts.Select(part => part.Name).ToArray());
        Assert.IsTrue(parts.Parts.All(part => part is { Detail: "Done", Stop: null }));
    });

    /// <summary>As the user would, with what the list offers.</summary>
    private static void Press(TestApp app, Transfer transfer, ActivityVerb verb) =>
        Activity.Of(transfer, app.Context).Actions.Single(action => action.Verb == verb).Run();
}
