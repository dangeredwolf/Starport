namespace Starport;

// Everything in here belongs to the thread that made it, which in the app is the one of the user
// interface. Awaiting returns to it by itself.

internal static class Threading
{
    /// <summary>For calls that come from other threads.</summary>
    public static Task<T> Run<T>(this SynchronizationContext context, Func<Task<T>> action)
    {
        var result = new TaskCompletionSource<T>(TaskCreationOptions.RunContinuationsAsynchronously);
        context.Post(async _ =>
        {
            try { result.SetResult(await action()); }
            catch (OperationCanceledException) { result.SetCanceled(); }
            catch (Exception error) { result.SetException(error); }
        }, null);
        return result.Task;
    }

    public static Task Run(this SynchronizationContext context, Action action) => context.Run(() =>
    {
        action();
        return Task.FromResult(true);
    });

    public static SynchronizationContext Context =>
        SynchronizationContext.Current ?? throw new InvalidOperationException("Not on the main thread");

    /// <summary>For tasks that take care of their own failures.</summary>
    public static void Forget(this Task task) => _ = task.ContinueWith(
        static finished => _ = finished.Exception, CancellationToken.None,
        TaskContinuationOptions.OnlyOnFaulted, TaskScheduler.Default);
}

/// <summary>Things to undo when their owner goes away.</summary>
public sealed class Subscriptions : IDisposable
{
    private readonly List<Action> undo = [];

    public void Add(Action start, Action stop)
    {
        start();
        undo.Add(stop);
    }

    public void Dispose()
    {
        undo.ForEach(action => action());
        undo.Clear();
    }
}
