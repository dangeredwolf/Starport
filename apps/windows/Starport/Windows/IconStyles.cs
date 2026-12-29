using Microsoft.UI.Xaml;

namespace Starport;

/// <summary>What gives the icons of servers their color.</summary>
public static class IconStyles
{
    /// <param name="name">See <see cref="ServerColor.Style"/>.</param>
    public static Style? Find(string name) => name.Length == 0 ? null : (Style)Application.Current.Resources[name];

    internal static Style? Of(SavedServer server) => Find(ServerColor.Of(server).Style);
}
