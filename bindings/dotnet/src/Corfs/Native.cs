using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace Corfs
{
    // Each handle's ReleaseHandle calls its own *_close. The C ABI lets file and directory
    // handles outlive the archive handle, so finalization order does not matter.
    // Passing these SafeHandles (not IntPtr) to the P/Invokes makes the marshaller hold a
    // reference for the call, so a Dispose on another thread cannot free a handle in use.

    internal sealed class ArchiveHandle : SafeHandleZeroOrMinusOneIsInvalid
    {
        public ArchiveHandle() : base(true) { }

        protected override bool ReleaseHandle()
        {
            Native.corfs_archive_close(handle);
            return true;
        }
    }

    internal sealed class FileHandle : SafeHandleZeroOrMinusOneIsInvalid
    {
        public FileHandle() : base(true) { }

        protected override bool ReleaseHandle()
        {
            Native.corfs_file_close(handle);
            return true;
        }
    }

    internal sealed class DirHandle : SafeHandleZeroOrMinusOneIsInvalid
    {
        public DirHandle() : base(true) { }

        protected override bool ReleaseHandle()
        {
            Native.corfs_dir_close(handle);
            return true;
        }
    }

    // DllImport rather than LibraryImport: it is the only choice on netstandard2.0, and one
    // declaration for both targets keeps conditional compilation out of the interop layer.
    internal static unsafe class Native
    {
        private const string Lib = "corfs_c";
        private const uint AbiVersion = 1;

        internal const int Ok = 0;
        internal const int NotFound = 1;
        internal const int KindNone = 0;
        internal const ulong Unknown = ulong.MaxValue;

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern uint corfs_abi_version();

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern byte* corfs_last_error();

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_archive_open_mapped(byte* path, UIntPtr pathLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_archive_open_unmapped(byte* path, UIntPtr pathLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_archive_open_url(byte* url, UIntPtr urlLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_collection_open_mapped(byte* path, UIntPtr pathLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_collection_open_unmapped(byte* path, UIntPtr pathLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_collection_open_url(byte* url, UIntPtr urlLen, out ArchiveHandle archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern void corfs_archive_close(IntPtr archive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_archive_info(ArchiveHandle archive, ulong* fileCount, ulong* archiveSize, int* caseInsensitive);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_stat(ArchiveHandle archive, byte* path, UIntPtr pathLen, int* kind, ulong* size);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_file_open(ArchiveHandle archive, byte* path, UIntPtr pathLen, out FileHandle file);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern void corfs_file_close(IntPtr file);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_file_size(FileHandle file, ulong* size);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_file_read_at(FileHandle file, ulong offset, byte* buf, UIntPtr bufLen, UIntPtr* nRead);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_file_data(FileHandle file, byte** data, UIntPtr* len);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_dir_open(ArchiveHandle archive, byte* dir, UIntPtr dirLen, int kinds,
            byte* after, UIntPtr afterLen, int afterKind, out DirHandle iter);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern int corfs_dir_next(DirHandle iter, int* kind, byte** name, UIntPtr* nameLen, ulong* size);

        [DllImport(Lib, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
        internal static extern void corfs_dir_close(IntPtr iter);

        // Throwing on a lone surrogate instead of writing U+FFFD: a silently replaced
        // character would look up a different path. EncoderFallbackException is an
        // ArgumentException.
        private static readonly UTF8Encoding Utf8 = new UTF8Encoding(false, true);

        private static int s_abiChecked;

        /// <summary>Checks once that the loaded library speaks the ABI this wrapper was written for.</summary>
        internal static void EnsureAbi()
        {
            if (Volatile.Read(ref s_abiChecked) != 0)
            {
                return;
            }
            uint loaded = corfs_abi_version();
            if (loaded != AbiVersion)
            {
                throw new InvalidOperationException(
                    $"The native library {Lib} has ABI version {loaded}, but this wrapper needs version {AbiVersion}. " +
                    "Use the native library that matches this package.");
            }
            Volatile.Write(ref s_abiChecked, 1);
        }

        internal static byte[] ToUtf8(string text, string paramName)
        {
            if (text is null)
            {
                throw new ArgumentNullException(paramName);
            }
            return Utf8.GetBytes(text);
        }

        internal static string FromUtf8(byte* data, int length) =>
            length == 0 ? string.Empty : Encoding.UTF8.GetString(data, length);

        /// <summary>
        /// The thread's last error text. Must be read right after the failed call on the
        /// same thread, before any other corfs_* call (the text is per thread and replaced
        /// by the next call).
        /// </summary>
        internal static string LastError()
        {
            byte* p = corfs_last_error();
            int n = 0;
            while (p[n] != 0)
            {
                n++;
            }
            return FromUtf8(p, n);
        }

        /// <summary>
        /// Turns a status other than OK into an exception. CORFS_NOT_FOUND is not handled
        /// here: what it means depends on the call, so callers check it first.
        /// </summary>
        internal static void Check(int status)
        {
            if (status != Ok)
            {
                throw ToException(status);
            }
        }

        internal static Exception ToException(int status)
        {
            string message = LastError();
            if (message.Length == 0)
            {
                message = $"CORFS error {status}.";
            }
            switch (status)
            {
                case NotFound:
                    return new FileNotFoundException(message);
                case 2: // CORFS_INVALID_ARGUMENT
                    return new ArgumentException(message);
                case 4: // CORFS_CORRUPT
                    return new InvalidDataException(message);
                case 7: // CORFS_UNSUPPORTED
                    return new NotSupportedException(message);
                default:
                    return new CorfsException((CorfsError)status, message);
            }
        }
    }
}
