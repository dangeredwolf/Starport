using StarportCore;

namespace Starport.Tests;

/// <summary>What the settings change about everything else. The settings themselves are tested in the core.</summary>
[TestClass]
public sealed class SettingsTests
{
    [TestMethod]
    public Task What_is_done_leaves_the_list() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        app.Context.Preferences.Change(new SettingChange.ClearTransfers(ClearRule.WhenDone));
        app.Files.Upload([app.Local("new.txt", "mine")]);
        await app.TransfersEnd();
        Assert.HasCount(1, app.Context.Transfers.Transfers);
        await TestServer.Eventually("it is gone", () => app.Context.Transfers.Transfers.Count == 0, 10);
    });

    [TestMethod]
    public Task Nobody_is_asked_what_they_have_said_before() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "theirs"));
        var finished = 0;
        app.Context.Transfers.Finished += _ => finished++;
        var files = new[] { app.Local("a.txt", "mine") };
        app.Context.Preferences.Change(new SettingChange.Conflicts(ConflictRule.Skip));
        app.Files.Upload(files);
        await app.TransfersEnd();
        Assert.AreEqual("theirs", app.Server.Read("a.txt"));
        app.Context.Preferences.Change(new SettingChange.Conflicts(ConflictRule.Replace));
        app.Files.Upload(files);
        await app.TransfersEnd();
        Assert.AreEqual("mine", app.Server.Read("a.txt"));
        Assert.IsNull(app.Interface.Current);
        Assert.AreEqual(2, finished);
    });

    [TestMethod]
    public Task Double_clicks_can_download() => MainThread.Run(async () =>
    {
        using var app = await TestApp.With(("a.txt", "one"));
        using var target = new TemporaryFolder();
        app.Select("a.txt");
        await app.Files.Activate();
        await TestServer.Eventually("it is opened", () => app.Launched.Count == 1);

        app.Context.Preferences.Change(new SettingChange.DoubleClick(ClickAction.Download));
        app.Context.Preferences.Change(new SettingChange.DownloadFolder(target.Path));
        await app.Files.Activate();
        await app.TransfersEnd();
        Assert.AreEqual("one", File.ReadAllText(Path.Combine(target.Path, "a.txt")));
        Assert.HasCount(1, app.Launched);

        app.Context.Preferences.Change(new SettingChange.DownloadFolder(Path.Combine(target.Path, "gone")));
        Assert.AreEqual(KnownFolders.Downloads, app.Context.Preferences.Downloads);
    });

    [TestMethod]
    public Task Text_opens_in_the_preferred_editor() => MainThread.Run(() =>
    {
        using var folder = new TemporaryFolder();
        var preferences = new Preferences(folder.Path);
        var usual = Editors.Find("a.txt", true, preferences);
        var program = Path.Combine(Environment.SystemDirectory, "charmap.exe");
        preferences.Change(new SettingChange.TextEditor(program));
        foreach (var name in new[] { "a.txt", "a.conf", "a.sh", "a.html", "Makefile" })
            Assert.AreEqual(new Opener(program), Editors.Find(name, true, preferences), name);
        // Not everything is text.
        Assert.AreNotEqual(new Opener(program), Editors.Find("a.png", false, preferences));
        // It may be gone by now.
        preferences.Change(new SettingChange.TextEditor(@"C:\gone.exe"));
        Assert.AreEqual(usual, Editors.Find("a.txt", true, preferences));
        return Task.CompletedTask;
    });
}
