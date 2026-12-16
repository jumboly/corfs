using System;
using System.Collections.Generic;
using System.IO;

namespace Corfs
{
    /// <summary>
    /// A CORFS archive opened for reading: a local file (memory-mapped, or with positioned reads for network file
    /// systems) or a URL (HTTP Range requests).
    /// </summary>
    /// <remarks>
    /// <para>All members may be called from any number of threads at once.</para>
    /// <para>
    /// Streams and listings opened from the archive keep working after it is disposed (the native library keeps
    /// what they need alive); dispose them separately.
    /// </para>
    /// <para>
    /// An archive opened by <see cref="OpenMapped"/> is memory-mapped: do not modify or truncate the file while it is open, including from other
    /// processes (truncation can kill the process). Replace an archive by writing a new file and switching.
    /// </para>
    /// <para>
    /// Paths inside the archive use <c>'/'</c> and no leading <c>'/'</c> (<c>"dir/file.txt"</c>); <c>""</c> is the root
    /// directory. A path that cannot exist in an archive (<c>"a//b"</c>, <c>"/a"</c>, <c>"dir/"</c>) is simply not found.
    /// </para>
    /// </remarks>
    public sealed unsafe class CorfsArchive : IDisposable
    {
        private readonly ArchiveHandle _handle;
        private readonly bool _remote;

        private CorfsArchive(ArchiveHandle handle, bool remote)
        {
            _handle = handle;
            _remote = remote;
            ulong fileCount, size;
            int caseInsensitive;
            Native.Check(Native.corfs_archive_info(handle, &fileCount, &size, &caseInsensitive));
            FileCount = fileCount == Native.Unknown ? null : checked((long)fileCount);
            Length = size == Native.Unknown ? null : checked((long)size);
            IsCaseInsensitive = caseInsensitive != 0;
        }

        /// <summary>
        /// Opens a local archive file by memory-mapping it: the fastest way on a local disk, with zero-copy access
        /// (<c>UseData</c>). On a network file system use <see cref="OpenUnmapped"/>; the library does not choose for you.
        /// </summary>
        /// <param name="path">The archive's path in the file system (any Unicode path on every OS).</param>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="InvalidDataException">The file is not a CORFS archive or is damaged.</exception>
        /// <exception cref="CorfsException">The OS refused, or the archive's format version is not supported.</exception>
        public static CorfsArchive OpenMapped(string path) => OpenPath(path, Opener.Mapped);

        /// <summary>
        /// Opens an archive file with positioned reads instead of a memory mapping. Use it for archives on network file
        /// systems (NFS, SMB, EFS, ...): there a failed read of a mapping kills the process, while a positioned read
        /// throws. On a local disk prefer <see cref="OpenMapped"/>, which is faster; the library does not choose for you.
        /// </summary>
        /// <remarks>
        /// The archive is read like one opened by <see cref="OpenUrl"/>: index blocks are cached (64 MiB) and checked on
        /// every read, <see cref="CorfsFileStream"/> reads ahead 64 KiB at a time, and zero-copy access
        /// (<c>UseData</c>) is not supported. Do not modify the file while it is open.
        /// </remarks>
        /// <param name="path">The archive's path in the file system (any Unicode path on every OS).</param>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="InvalidDataException">The file is not a CORFS archive or is damaged.</exception>
        /// <exception cref="CorfsException">The OS refused or a read failed, or the format version is not supported.</exception>
        public static CorfsArchive OpenUnmapped(string path) => OpenPath(path, Opener.Unmapped);

        /// <summary>
        /// Opens a CORFS collection: several archives read as one through a manifest file (see <c>spec/collection.md</c>),
        /// each archive memory-mapped as by <see cref="OpenMapped"/>. The result is used like any archive.
        /// </summary>
        /// <remarks>
        /// <para>
        /// A path is read from the one archive of the manifest row with the longest path covering it; the paths of rows and
        /// their ancestors are directories; a path no row covers is not there. Only the manifest is read here: each archive
        /// is opened on its first use and checked against its row, and a missing or mismatched archive makes that call
        /// throw <see cref="InvalidDataException"/> (never a "not found" answer). <see cref="FileCount"/> and
        /// <see cref="Length"/> are <c>null</c>.
        /// </para>
        /// </remarks>
        /// <param name="path">The manifest's path in the file system; archive references are relative to its directory.</param>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="InvalidDataException">The manifest is invalid.</exception>
        /// <exception cref="CorfsException">The OS refused, or the manifest's version is not supported.</exception>
        public static CorfsArchive OpenCollectionMapped(string path) => OpenPath(path, Opener.CollectionMapped);

        /// <summary>
        /// As <see cref="OpenCollectionMapped"/>, each archive read with positioned reads as by <see cref="OpenUnmapped"/>
        /// (one index-block cache for all of them).
        /// </summary>
        /// <param name="path">The manifest's path in the file system; archive references are relative to its directory.</param>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="InvalidDataException">The manifest is invalid.</exception>
        /// <exception cref="CorfsException">The OS refused, or the manifest's version is not supported.</exception>
        public static CorfsArchive OpenCollectionUnmapped(string path) => OpenPath(path, Opener.CollectionUnmapped);

        private enum Opener
        {
            Mapped,
            Unmapped,
            CollectionMapped,
            CollectionUnmapped,
        }

        private static CorfsArchive OpenPath(string path, Opener opener)
        {
            byte[] utf8 = Native.ToUtf8(path, nameof(path));
            Native.EnsureAbi();
            ArchiveHandle handle;
            int status;
            fixed (byte* p = utf8)
            {
                var len = (UIntPtr)utf8.Length;
                switch (opener)
                {
                    case Opener.Unmapped:
                        status = Native.corfs_archive_open_unmapped(p, len, out handle);
                        break;
                    case Opener.CollectionMapped:
                        status = Native.corfs_collection_open_mapped(p, len, out handle);
                        break;
                    case Opener.CollectionUnmapped:
                        status = Native.corfs_collection_open_unmapped(p, len, out handle);
                        break;
                    default:
                        status = Native.corfs_archive_open_mapped(p, len, out handle);
                        break;
                }
            }
            if (status == Native.NotFound)
            {
                // Read before anything else: the message is per thread and replaced by the next call.
                string message = Native.LastError();
                handle.Dispose();
                throw new FileNotFoundException(message, path);
            }
            // Not memory-mapped, every stream read is a native read: buffer as for a URL.
            bool unmapped = opener == Opener.Unmapped || opener == Opener.CollectionUnmapped;
            return FromHandle(handle, status, remote: unmapped);
        }

        /// <summary>
        /// Opens an archive over HTTP(S) Range requests. One request (sometimes two) is made here; each later lookup
        /// fetches at most one index block (cached), and reading a file makes one request per 64 KiB read through a
        /// <see cref="CorfsFileStream"/>.
        /// </summary>
        /// <param name="url">An <c>http://</c> or <c>https://</c> URL of the archive.</param>
        /// <exception cref="NotSupportedException">The native library was built without URL support.</exception>
        /// <exception cref="ArgumentException">The URL is malformed.</exception>
        /// <exception cref="CorfsException">The request failed (<see cref="CorfsError.RemoteError"/>).</exception>
        /// <exception cref="InvalidDataException">The object is not a CORFS archive or is damaged.</exception>
        public static CorfsArchive OpenUrl(string url)
        {
            byte[] utf8 = Native.ToUtf8(url, nameof(url));
            Native.EnsureAbi();
            ArchiveHandle handle;
            int status;
            fixed (byte* p = utf8)
            {
                status = Native.corfs_archive_open_url(p, (UIntPtr)utf8.Length, out handle);
            }
            return FromHandle(handle, status, remote: true);
        }

        /// <summary>
        /// Opens a CORFS collection whose manifest is at <paramref name="url"/> (one request), each archive read over HTTP(S)
        /// Range requests at the URL its reference resolves to (the manifest's query string is kept). See
        /// <see cref="OpenCollectionMapped"/> for how a collection reads.
        /// </summary>
        /// <param name="url">An <c>http://</c> or <c>https://</c> URL of the manifest.</param>
        /// <exception cref="NotSupportedException">The native library was built without URL support.</exception>
        /// <exception cref="ArgumentException">The URL is malformed.</exception>
        /// <exception cref="CorfsException">The request failed (<see cref="CorfsError.RemoteError"/>).</exception>
        /// <exception cref="InvalidDataException">The manifest is invalid.</exception>
        public static CorfsArchive OpenCollectionUrl(string url)
        {
            byte[] utf8 = Native.ToUtf8(url, nameof(url));
            Native.EnsureAbi();
            ArchiveHandle handle;
            int status;
            fixed (byte* p = utf8)
            {
                status = Native.corfs_collection_open_url(p, (UIntPtr)utf8.Length, out handle);
            }
            return FromHandle(handle, status, remote: true);
        }

        private static CorfsArchive FromHandle(ArchiveHandle handle, int status, bool remote)
        {
            if (status != Native.Ok)
            {
                Exception e = Native.ToException(status);
                handle.Dispose();
                throw e;
            }
            try
            {
                return new CorfsArchive(handle, remote);
            }
            catch
            {
                handle.Dispose();
                throw;
            }
        }

        /// <summary>The number of files in the archive (directories not counted); <c>null</c> for a collection.</summary>
        public long? FileCount { get; }

        /// <summary>The archive's size in bytes; <c>null</c> for a collection.</summary>
        public long? Length { get; }

        /// <summary>Whether paths are looked up ignoring ASCII case (they are stored in lower case; the original spelling is not kept).</summary>
        public bool IsCaseInsensitive { get; }

        /// <summary>
        /// Returns what is at <paramref name="path"/>, or <c>null</c> if nothing is there (as
        /// <c>ZipArchive.GetEntry</c> does: a missing entry is a normal answer, not an error).
        /// </summary>
        public CorfsEntry? GetEntry(string path)
        {
            byte[] utf8 = Native.ToUtf8(path, nameof(path));
            ThrowIfDisposed();
            int kind;
            ulong size;
            int status;
            fixed (byte* p = utf8)
            {
                status = Native.corfs_stat(_handle, p, (UIntPtr)utf8.Length, &kind, &size);
            }
            if (status == Native.NotFound)
            {
                return null;
            }
            Native.Check(status);
            return new CorfsEntry(path, path.Substring(path.LastIndexOf('/') + 1), (CorfsEntryKind)kind, checked((long)size));
        }

        /// <summary>Whether a file or a directory is at <paramref name="path"/>.</summary>
        public bool Exists(string path) => GetEntry(path) != null;

        /// <summary>Opens the file at <paramref name="path"/> for reading.</summary>
        /// <returns>A read-only, seekable stream that starts at position 0. Dispose it when done.</returns>
        /// <exception cref="FileNotFoundException">No file is there (also when it is a directory; <see cref="GetEntry"/> tells which).
        /// Thrown rather than returning <c>null</c>, as <c>File.OpenRead</c> does, because the caller asked for a stream.</exception>
        public CorfsFileStream OpenRead(string path)
        {
            FileHandle file = OpenFile(path);
            try
            {
                return new CorfsFileStream(file, _remote);
            }
            catch
            {
                file.Dispose();
                throw;
            }
        }

        /// <summary>Reads the whole file at <paramref name="path"/> into a new array.</summary>
        /// <exception cref="FileNotFoundException">No file is there (also when it is a directory).</exception>
        /// <exception cref="IOException">The file is 2 GiB or larger (use <see cref="OpenRead"/>).</exception>
        public byte[] ReadAllBytes(string path)
        {
            using (FileHandle file = OpenFile(path))
            {
                ulong size;
                Native.Check(Native.corfs_file_size(file, &size));
                if (size > int.MaxValue)
                {
                    throw new IOException($"'{path}' is {size} bytes, too large for one array.");
                }
                var bytes = new byte[(int)size];
                if (bytes.Length > 0)
                {
                    UIntPtr n;
                    fixed (byte* p = bytes)
                    {
                        Native.Check(Native.corfs_file_read_at(file, 0, p, (UIntPtr)bytes.Length, &n));
                    }
                }
                return bytes;
            }
        }

        private FileHandle OpenFile(string path)
        {
            byte[] utf8 = Native.ToUtf8(path, nameof(path));
            ThrowIfDisposed();
            FileHandle file;
            int status;
            fixed (byte* p = utf8)
            {
                status = Native.corfs_file_open(_handle, p, (UIntPtr)utf8.Length, out file);
            }
            if (status == Native.NotFound)
            {
                file.Dispose();
                throw new FileNotFoundException($"No file '{path}' in the archive.", path);
            }
            if (status != Native.Ok)
            {
                Exception e = Native.ToException(status);
                file.Dispose();
                throw e;
            }
            return file;
        }

        /// <summary>
        /// Lists the immediate children of <paramref name="directory"/>: its files, then its subdirectories, each group
        /// in the archive's key order (by name bytes; in a case-insensitive archive the names are stored in lower case).
        /// </summary>
        /// <remarks>
        /// The listing is lazy: memory stays bounded for directories of any size, and each enumeration opens its own
        /// native iterator, released when the enumerator is disposed (also when a <c>foreach</c> stops early).
        /// A missing directory is reported when enumeration starts, not by this call.
        /// An enumerator is used by one thread at a time; separate enumerations may run on different threads.
        /// </remarks>
        /// <param name="directory">The directory's path; <c>""</c> (the default) for the root.</param>
        /// <param name="kinds">Files, subdirectories or both.</param>
        /// <exception cref="DirectoryNotFoundException">(On enumeration) <paramref name="directory"/> is not a directory.</exception>
        public IEnumerable<CorfsEntry> EnumerateEntries(string directory = "", CorfsListKinds kinds = CorfsListKinds.All) =>
            Enumerate(directory, kinds, null, 0);

        /// <summary>
        /// Lists the immediate children of <paramref name="directory"/> that come after an entry returned by an earlier
        /// listing of the same directory (which need not still be known to exist), to resume it.
        /// </summary>
        /// <param name="directory">The directory's path; <c>""</c> for the root.</param>
        /// <param name="kinds">Files, subdirectories or both.</param>
        /// <param name="afterKind">The kind of the entry to resume after.</param>
        /// <param name="afterName">The <see cref="CorfsEntry.Name"/> of the entry to resume after.</param>
        /// <exception cref="DirectoryNotFoundException">(On enumeration) <paramref name="directory"/> is not a directory.</exception>
        /// <exception cref="ArgumentException">(On enumeration) <paramref name="afterName"/> is empty.</exception>
        public IEnumerable<CorfsEntry> EnumerateEntries(string directory, CorfsListKinds kinds, CorfsEntryKind afterKind, string afterName)
        {
            if (afterKind != CorfsEntryKind.File && afterKind != CorfsEntryKind.Directory)
            {
                throw new ArgumentOutOfRangeException(nameof(afterKind));
            }
            return Enumerate(directory, kinds, Native.ToUtf8(afterName, nameof(afterName)), (int)afterKind);
        }

        // Arguments are checked here, eagerly; the iterator below runs only on MoveNext.
        private IEnumerable<CorfsEntry> Enumerate(string directory, CorfsListKinds kinds, byte[]? after, int afterKind)
        {
            byte[] dir = Native.ToUtf8(directory, nameof(directory));
            if (kinds != CorfsListKinds.Files && kinds != CorfsListKinds.Directories && kinds != CorfsListKinds.All)
            {
                throw new ArgumentOutOfRangeException(nameof(kinds));
            }
            ThrowIfDisposed();
            return Iterate(directory, dir, kinds, after, afterKind);
        }

        private IEnumerable<CorfsEntry> Iterate(string directory, byte[] dir, CorfsListKinds kinds, byte[]? after, int afterKind)
        {
            using (DirHandle iter = OpenDir(directory, dir, kinds, after, afterKind))
            {
                string prefix = directory.Length == 0 ? string.Empty : directory + "/";
                CorfsEntry? entry;
                while ((entry = Next(iter, prefix)) != null)
                {
                    yield return entry;
                }
            }
        }

        private DirHandle OpenDir(string directory, byte[] dir, CorfsListKinds kinds, byte[]? after, int afterKind)
        {
            ThrowIfDisposed();
            DirHandle iter;
            int status;
            fixed (byte* d = dir)
            fixed (byte* a = after)
            {
                status = Native.corfs_dir_open(_handle, d, (UIntPtr)dir.Length, (int)kinds,
                    a, (UIntPtr)(after?.Length ?? 0), afterKind, out iter);
            }
            if (status == Native.NotFound)
            {
                iter.Dispose();
                throw new DirectoryNotFoundException($"No directory '{directory}' in the archive.");
            }
            if (status != Native.Ok)
            {
                Exception e = Native.ToException(status);
                iter.Dispose();
                throw e;
            }
            return iter;
        }

        private static CorfsEntry? Next(DirHandle iter, string prefix)
        {
            int kind;
            byte* name;
            UIntPtr nameLen;
            ulong size;
            Native.Check(Native.corfs_dir_next(iter, &kind, &name, &nameLen, &size));
            if (kind == Native.KindNone)
            {
                return null;
            }
            // The name is valid only until the next corfs_dir_next, so it is copied now.
            string n = Native.FromUtf8(name, checked((int)(ulong)nameLen));
            return new CorfsEntry(prefix + n, n, (CorfsEntryKind)kind, checked((long)size));
        }

        private void ThrowIfDisposed()
        {
            if (_handle.IsClosed)
            {
                throw new ObjectDisposedException(nameof(CorfsArchive));
            }
        }

        /// <summary>
        /// Releases the archive handle. Streams and listings already opened from it keep working. A call running on
        /// another thread at the same time is safe: it holds a reference to the handle, so the native close is
        /// deferred until that call returns.
        /// </summary>
        public void Dispose() => _handle.Dispose();
    }
}
