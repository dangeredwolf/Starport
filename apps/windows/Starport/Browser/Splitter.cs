using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;

namespace Starport;

/// <summary>A line between two things that can be dragged to give one of them more space.</summary>
public sealed partial class Splitter : Grid
{
    private double start;

    internal event Action? Started;
    /// <summary>How far it is from where it was at the start.</summary>
    internal event Action<double>? Moved;
    internal event Action? Ended;

    public Splitter()
    {
        Background = new SolidColorBrush(Microsoft.UI.Colors.Transparent);
        ProtectedCursor = InputSystemCursor.Create(InputSystemCursorShape.SizeWestEast);
        PointerPressed += (_, pointer) =>
        {
            if (!pointer.GetCurrentPoint(this).Properties.IsLeftButtonPressed || !CapturePointer(pointer.Pointer)) return;
            start = Position(pointer);
            pointer.Handled = true;
            Started?.Invoke();
        };
        PointerMoved += (_, pointer) =>
        {
            if (PointerCaptures?.Count > 0) Moved?.Invoke(Position(pointer) - start);
        };
        PointerReleased += (_, pointer) => ReleasePointerCapture(pointer.Pointer);
        PointerCaptureLost += (_, _) => Ended?.Invoke();
    }

    // It moves itself, so its own coordinates would not do.
    private static double Position(PointerRoutedEventArgs pointer) => pointer.GetCurrentPoint(null).Position.X;
}
