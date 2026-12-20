using System;

namespace Corfs
{
    /// <summary>What an entry of an archive is.</summary>
    public enum CorfsEntryKind
    {
        /// <summary>A file.</summary>
        File = 1,
        /// <summary>A directory.</summary>
        Directory = 2,
    }

    /// <summary>Which entries <see cref="CorfsArchive.EnumerateEntries(string, CorfsListKinds)"/> returns.</summary>
    [Flags]
    public enum CorfsListKinds
    {
        /// <summary>Files only (reads only the files' part of the index).</summary>
        Files = 1,
        /// <summary>Subdirectories only (reads only the directories' part of the index).</summary>
        Directories = 2,
        /// <summary>Files first, then subdirectories.</summary>
        All = Files | Directories,
    }

    /// <summary>A file or directory of an archive: a snapshot of its name, kind and length.</summary>
    public sealed class CorfsEntry
    {
        internal CorfsEntry(string fullName, string name, CorfsEntryKind kind, long length)
        {
            FullName = fullName;
            Name = name;
            Kind = kind;
            Length = length;
        }

        /// <summary>
        /// The path inside the archive (<c>"dir/file.txt"</c>; <c>""</c> for the root). From a listing, the
        /// directory as passed plus the name as stored; from <see cref="CorfsArchive.GetEntry"/>, the path as passed
        /// (in a case-insensitive archive it may differ in case from the stored path, which is in lower case).
        /// </summary>
        public string FullName { get; }

        /// <summary>The last component of <see cref="FullName"/>.</summary>
        public string Name { get; }

        /// <summary>File or directory.</summary>
        public CorfsEntryKind Kind { get; }

        /// <summary>The file's length in bytes; 0 for a directory.</summary>
        public long Length { get; }

        /// <inheritdoc />
        public override string ToString() => FullName;
    }
}
