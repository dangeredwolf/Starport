using System.Diagnostics;
using Microsoft.Windows.AppNotifications;
using Microsoft.Windows.AppNotifications.Builder;

namespace Starport;

/// <summary>Tells the user something while they are busy in another app.</summary>
internal sealed class Notices : IDisposable
{
    private const string argument = "about";
    private readonly SynchronizationContext context = SynchronizationContext.Current!;
    private readonly bool isAvailable;

    /// <summary>The user clicked on what was said about a file, given its identity.</summary>
    public event Action<string>? Clicked;

    public Notices()
    {
        try
        {
            if (!AppNotificationManager.IsSupported()) return;
            AppNotificationManager.Default.NotificationInvoked += Invoked;
            AppNotificationManager.Default.Register();
            isAvailable = true;
        }
        catch (Exception error)
        {
            // Not everybody has them. What they would say can be seen in the app as well.
            Trace.TraceError($"No notifications: {error}");
        }
    }

    private void Invoked(AppNotificationManager sender, AppNotificationActivatedEventArgs notification)
    {
        if (notification.Arguments.TryGetValue(argument, out var id)) context.Post(_ => Clicked?.Invoke(id), null);
    }

    /// <summary>Whether it worked. If not, there may be another way to say it.</summary>
    public bool Show(string id, string title, string text)
    {
        if (!isAvailable) return false;
        try
        {
            var notification = new AppNotificationBuilder().AddArgument(argument, id).AddText(title).AddText(text)
                .BuildNotification();
            // Replaces what was said about the same file before.
            notification.Tag = id;
            AppNotificationManager.Default.Show(notification);
            return notification.Id != 0;
        }
        catch (Exception error)
        {
            // Whatever there is to tell matters less than what the caller is in the middle of.
            Trace.TraceError($"Cannot show a notification: {error}");
            return false;
        }
    }

    public void Remove(string id)
    {
        if (isAvailable) _ = AppNotificationManager.Default.RemoveByTagAsync(id);
    }

    public void Dispose()
    {
        if (isAvailable) AppNotificationManager.Default.Unregister();
    }
}
