using Microsoft.UI;
using Microsoft.Windows.Storage.Pickers;

namespace Starport;

/// <summary>Lets the user choose files and folders. One that fails is as if nothing was chosen, and does not take the app with it.</summary>
internal static class Pickers
{
    public static Task<string?> Folder(WindowId window, string button) => Try(async () =>
        (await new FolderPicker(window) { CommitButtonText = button }.PickSingleFolderAsync())?.Path);

    public static async Task<IReadOnlyList<string>> Files(WindowId window, string button) => await Try(async () =>
    {
        var picker = new FileOpenPicker(window) { CommitButtonText = button, FileTypeFilter = { "*" } };
        return (await picker.PickMultipleFilesAsync()).Select(file => file.Path).ToList();
    }) ?? [];

    public static Task<string?> Program(WindowId window) => Try(async () =>
    {
        var picker = new FileOpenPicker(window)
        {
            SuggestedStartLocation = PickerLocationId.ComputerFolder, CommitButtonText = Say("Choose"), FileTypeFilter = { ".exe" },
        };
        return (await picker.PickSingleFileAsync())?.Path;
    });

    private static async Task<T?> Try<T>(Func<Task<T?>> pick) where T : class
    {
        try { return await pick(); }
        catch (Exception error)
        {
            App.Current.Record(error);
            return null;
        }
    }
}
