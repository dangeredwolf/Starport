namespace Starport;

/// <summary>Calls several times per second while there is progress to show. Until then the computer stays awake.</summary>
internal sealed class Heartbeat(Action onBeat)
{
    [ThreadStatic] private static int running;
    private CancellationTokenSource? timer;

    public bool IsRunning
    {
        get => timer is not null;
        set
        {
            if (value == IsRunning) return;
            if (value)
            {
                timer = new();
                Beat(timer.Token).Forget();
            }
            else
            {
                timer!.Cancel();
                timer = null;
            }
            running += value ? 1 : -1;
            // Counts for the thread it is called on.
            NativeMethods.SetThreadExecutionState(running > 0 ? NativeMethods.StayAwake : NativeMethods.MayRest);
        }
    }

    private async Task Beat(CancellationToken cancellation)
    {
        while (true)
        {
            await Task.Delay(200, cancellation);
            onBeat();
        }
    }
}
