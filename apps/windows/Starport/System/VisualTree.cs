using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Media;

namespace Starport;

/// <summary>Finds parts of controls that they do not give access to.</summary>
internal static class VisualTree
{
    /// <summary>The first of its kind inside of something, going by the name as well if there is one.</summary>
    public static T? Find<T>(DependencyObject parent, string? name = null) where T : FrameworkElement
    {
        for (var i = 0; i < VisualTreeHelper.GetChildrenCount(parent); i++)
        {
            var child = VisualTreeHelper.GetChild(parent, i);
            if (child is T found && (name is null || found.Name == name)) return found;
            if (Find<T>(child, name) is { } deeper) return deeper;
        }
        return null;
    }
}
