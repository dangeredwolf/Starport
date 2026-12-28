using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace Starport;

/// <summary>A window can only show one dialog at a time. The others wait here.</summary>
internal sealed class DialogQueue(Func<Task<XamlRoot>> root)
{
    private readonly CancellationTokenSource closed = new();
    private Task last = Task.CompletedTask;
    private ContentDialog? current;

    public Task<Answer> Ask(Question question, CancellationToken cancellation)
    {
        var answer = Show(show => QuestionDialog.Show(question, show, cancellation), Answer.Cancelled, cancellation);
        if (!answer.IsCompleted && current is SyncDialog sync) sync.PauseForQuestion();
        return answer;
    }

    public async Task<T> Show<T>(Func<Dialog, Task<T>> show, T cancelled, CancellationToken cancellation)
    {
        var before = last;
        var done = new TaskCompletionSource();
        last = done.Task;
        try
        {
            await before;
            var place = await root();
            if (cancellation.IsCancellationRequested || closed.IsCancellationRequested) return cancelled;
            return await show(async dialog =>
            {
                dialog.XamlRoot = place;
                if (IsRightToLeft) dialog.FlowDirection = FlowDirection.RightToLeft;
                dialog.Opened += MakeRoom;
                current = dialog;
                try { return await dialog.ShowAsync(); }
                finally
                {
                    dialog.Opened -= MakeRoom;
                    current = null;
                }
            });
        }
        finally { done.SetResult(); }
    }

    /// <summary>The frame around what has the keyboard is cut off at the edges of the content otherwise.</summary>
    private static void MakeRoom(ContentDialog dialog, ContentDialogOpenedEventArgs args)
    {
        const double room = 8;
        if (VisualTree.Find<ScrollViewer>(dialog, "ContentScrollViewer") is not { } content) return;
        content.Margin = new(-room, 0, -room, 0);
        content.Padding = new(room, 0, room, 0);
    }

    public delegate Task<ContentDialogResult> Dialog(ContentDialog dialog);

    /// <summary>Nobody is there to answer any more.</summary>
    public void Close()
    {
        closed.Cancel();
        current?.Hide();
    }
}
