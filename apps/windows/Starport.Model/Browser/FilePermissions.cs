using StarportCore;

namespace Starport;

/// <summary>What there is to allow on servers that know the permissions of Unix, in the usual order.</summary>
public static class FilePermissions
{
    public static IReadOnlyList<string> Classes { get; } = [Say("Owner"), Say("Group"), Say("Others")];
    public static IReadOnlyList<string> Rights { get; } = [Say("Read"), Say("Write"), Say("Execute")];
    public static IReadOnlyList<string> Special { get; } = [Say("Set user ID"), Say("Set group ID"), Say("Sticky")];

    public static uint Bit(int row, int column) => 0x100u >> (3 * row + column);
    public static uint SpecialBit(int index) => 0x800u >> index;

    /// <summary>
    /// <c>null</c> if some files have it and others do not. Unless that is changed, it stays that way.
    /// </summary>
    public static bool? IsOn(this ModeEdit edit, uint permission) =>
        (edit.Mixed & permission) != 0 ? null : (edit.On & permission) != 0;

    /// <summary>After a click on its box. What was mixed is on for all files then.</summary>
    public static ModeEdit Toggling(this ModeEdit edit, uint permission) =>
        Functions.ChangeMode(edit, permission, edit.IsOn(permission) != true);

    /// <summary>Like <c>755</c>. Empty as long as that is not the same for all files.</summary>
    public static string Octal(this ModeEdit edit) => Functions.ModeText(edit) ?? "";

    /// <summary>What it becomes when the user types a number, or <c>null</c> if that is not one, or not yet.</summary>
    public static ModeEdit? Typing(this ModeEdit edit, string text) =>
        text == edit.Octal() ? edit : Functions.ParseMode(text);
}
