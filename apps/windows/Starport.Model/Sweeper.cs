namespace Starport;

/// <summary>Knows when things that are done should leave a list by themselves, which is up to the user.</summary>
internal sealed class Sweeper
{
    private readonly Preferences preferences;
    private readonly Action sweep;
    private CancellationTokenSource? next;

    /// <param name="sweep">Called when it may be time, and when the user has changed their mind.</param>
    public Sweeper(Preferences preferences, Action sweep)
    {
        (this.preferences, this.sweep) = (preferences, sweep);
        preferences.Changed += sweep;
    }

    /// <summary>Those that have been there for long enough. Comes back for the others.</summary>
    public List<T> Sweep<T>(IEnumerable<T> done, Func<T, DateTimeOffset?> since)
    {
        next?.Cancel();
        next = null;
        if (preferences.ClearDelay is not { } delay) return [];
        var now = DateTimeOffset.Now;
        List<T> old = [];
        DateTimeOffset? soonest = null;
        foreach (var thing in done)
        {
            if (since(thing) is not { } start) continue;
            var end = start + delay;
            if (end <= now) old.Add(thing);
            else if (soonest is null || end < soonest) soonest = end;
        }
        if (soonest is { } time)
        {
            next = new();
            Wait(time - now, next.Token).Forget();
        }
        return old;
    }

    private async Task Wait(TimeSpan time, CancellationToken cancellation)
    {
        await Task.Delay(time, cancellation);
        if (!cancellation.IsCancellationRequested) sweep();
    }
}
