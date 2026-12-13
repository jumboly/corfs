using System;
using System.IO;

namespace Corfs
{
    /// <summary>
    /// The native library's status codes (<c>corfs_status</c> in <c>corfs.h</c>). Their values never change;
    /// new ones may be added, so treat an unknown value as a generic error.
    /// </summary>
    public enum CorfsError
    {
        /// <summary>No such entry or archive file.</summary>
        NotFound = 1,
        /// <summary>A bad argument, such as a malformed URL.</summary>
        InvalidArgument = 2,
        /// <summary>The operating system refused (permission, ...).</summary>
        IOError = 3,
        /// <summary>Not a CORFS archive, or a damaged one.</summary>
        Corrupt = 4,
        /// <summary>A CORFS archive of a format version or with flags the library does not read.</summary>
        UnsupportedVersion = 5,
        /// <summary>A range request failed (network, HTTP status, server without Range, object changed).</summary>
        RemoteError = 6,
        /// <summary>Not available here (URLs in a build without them, zero-copy access to a file that is not memory-mapped).</summary>
        Unsupported = 7,
        /// <summary>A bug in the native library (a caught panic).</summary>
        InternalError = 8,
    }

    /// <summary>
    /// A failure of the native library that has no closer standard exception:
    /// <see cref="CorfsError.IOError"/>, <see cref="CorfsError.UnsupportedVersion"/>,
    /// <see cref="CorfsError.RemoteError"/>, <see cref="CorfsError.InternalError"/> and codes added later.
    /// </summary>
    /// <remarks>
    /// The other codes map to standard exceptions: not found to <see cref="FileNotFoundException"/> or
    /// <see cref="DirectoryNotFoundException"/> (or to <c>null</c>/<c>false</c> where a missing entry is a
    /// normal answer), invalid argument to <see cref="ArgumentException"/>, corrupt to
    /// <see cref="InvalidDataException"/>, unsupported to <see cref="NotSupportedException"/>.
    /// It derives from <see cref="IOException"/> because every such failure is one of reading.
    /// </remarks>
    public sealed class CorfsException : IOException
    {
        /// <summary>Creates the exception for a status code and the native library's message.</summary>
        public CorfsException(CorfsError error, string message) : base(message)
        {
            Error = error;
        }

        /// <summary>The native status code.</summary>
        public CorfsError Error { get; }
    }
}
