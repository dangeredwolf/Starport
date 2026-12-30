namespace Starport;

public static class RecycleBin
{
    /// <summary>Moves a file or folder there without asking, unless that would delete it for good.</summary>
    public static unsafe void Add(string path)
    {
        const uint delete = 3;
        // What the bin has no room for would be gone for good, so Windows asks about that whatever the others say.
        const ushort allowUndo = 0x40, noQuestions = 0x10 | 0x400 | 0x4, warnIfGone = 0x4000;
        // Ends with two zeros, as it could be a list.
        fixed (char* from = Path.GetFullPath(path) + "\0")
        {
            var operation = new NativeMethods.FileOperation
            {
                Function = delete, From = from, Flags = allowUndo | noQuestions | warnIfGone,
            };
            var result = NativeMethods.SHFileOperationW(&operation);
            if (result != 0 || operation.WasAborted != 0)
                throw new IOException(Say($"“{Path.GetFileName(path)}” couldn't be moved to the Recycle Bin ({result})."));
        }
    }
}
