namespace Starport;

/// <summary>Shows on the button in the taskbar how far along transfers are.</summary>
internal sealed class TaskbarProgress(nint window)
{
    private const int none = 0, normal = 2, failed = 4;
    private static readonly ITaskbarList3? taskbar = Interop.CreateTaskbarList();
    private int state;

    public void Show(ActivitySummary summary)
    {
        var wanted = summary.Active == 0 ? none : summary.HasProblems ? failed : normal;
        if (wanted != none) taskbar?.SetProgressValue(window, (ulong)(summary.Progress * 1000), 1000);
        if (wanted != state) taskbar?.SetProgressState(window, wanted);
        state = wanted;
    }
}
