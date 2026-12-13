using System;
using System.IO;

namespace Corfs
{
#if NET8_0_OR_GREATER
    /// <summary>
    /// Receives a file's bytes in place for <see cref="CorfsFileStream.UseData{TState, TResult}"/>.
    /// </summary>
    /// <param name="data">The file's bytes, valid only during the call.</param>
    /// <param name="state">The state passed to <see cref="CorfsFileStream.UseData{TState, TResult}"/>.</param>
    public delegate TResult CorfsDataFunc<in TState, out TResult>(ReadOnlySpan<byte> data, TState state);
#endif

    /// <summary>A read-only, seekable stream over one file of a <see cref="CorfsArchive"/>.</summary>
    /// <remarks>
    /// <para>
    /// The stream keeps its own position, so it is not thread-safe, but any number of streams over the same archive
    /// (or file) may be read on different threads at once. <see cref="ReadAt(long, byte[], int, int)"/> does not use
    /// the position and may be called from several threads at once.
    /// </para>
    /// <para>
    /// <see cref="Read(byte[], int, int)"/> always returns as many bytes as asked for, or as remain before the end.
    /// Over a URL, each native read is one HTTP request, so the stream reads ahead 64 KiB at a time to keep small
    /// reads (a <c>BinaryReader</c>, a parser) from turning into one request each; reads of 64 KiB or more go
    /// directly into the caller's buffer. Over a local archive the native read is a memory copy and nothing is buffered.
    /// </para>
    /// <para>
    /// <c>ReadAsync</c> is <see cref="Stream"/>'s default: the synchronous read runs on a thread-pool thread. The native
    /// library has no asynchronous API, so a dedicated one could not do better than that, and for a local archive
    /// the read is a memory copy anyway.
    /// </para>
    /// </remarks>
    public sealed unsafe class CorfsFileStream : Stream
    {
        // One HTTP request per refill; big enough that a sequential read is a few requests
        // per megabyte, small enough that a random small read does not fetch much extra.
        private const int RemoteBufferSize = 64 * 1024;

        private readonly FileHandle _file;
        private readonly long _length;
        private long _position;

        // Read-ahead for files that are not memory-mapped only (null for mapped ones). The file never changes,
        // so the buffered bytes stay valid whatever the position does.
        private byte[]? _buffer;
        private long _bufferStart;
        private int _bufferCount;

        internal CorfsFileStream(FileHandle file, bool remote)
        {
            ulong size;
            Native.Check(Native.corfs_file_size(file, &size));
            _file = file;
            _length = checked((long)size);
            if (remote)
            {
                _buffer = new byte[RemoteBufferSize];
            }
        }

        /// <inheritdoc />
        public override bool CanRead => !_file.IsClosed;

        /// <inheritdoc />
        public override bool CanSeek => !_file.IsClosed;

        /// <inheritdoc />
        public override bool CanWrite => false;

        /// <inheritdoc />
        public override long Length
        {
            get
            {
                ThrowIfDisposed();
                return _length;
            }
        }

        /// <inheritdoc />
        public override long Position
        {
            get
            {
                ThrowIfDisposed();
                return _position;
            }
            set
            {
                if (value < 0)
                {
                    throw new ArgumentOutOfRangeException(nameof(value));
                }
                ThrowIfDisposed();
                _position = value;
            }
        }

        /// <inheritdoc />
        public override int Read(byte[] buffer, int offset, int count)
        {
            CheckBuffer(buffer, offset, count);
            fixed (byte* p = buffer)
            {
                return ReadCore(p + offset, count);
            }
        }

        /// <inheritdoc />
        public override int ReadByte()
        {
            byte b;
            return ReadCore(&b, 1) == 1 ? b : -1;
        }

        /// <summary>
        /// Reads from <paramref name="position"/> in the file, independent of <see cref="Position"/> (which is left
        /// unchanged) and without buffering. Safe to call from several threads at once.
        /// </summary>
        /// <returns>The number of bytes read: <paramref name="count"/>, or fewer only at the end of the file (0 past it).</returns>
        public int ReadAt(long position, byte[] buffer, int offset, int count)
        {
            if (position < 0)
            {
                throw new ArgumentOutOfRangeException(nameof(position));
            }
            CheckBuffer(buffer, offset, count);
            ThrowIfDisposed();
            fixed (byte* p = buffer)
            {
                return ReadAtCore(position, p + offset, count);
            }
        }

#if NET8_0_OR_GREATER
        /// <inheritdoc />
        public override int Read(Span<byte> buffer)
        {
            fixed (byte* p = buffer)
            {
                return ReadCore(p, buffer.Length);
            }
        }

        /// <summary>
        /// Reads from <paramref name="position"/> in the file into <paramref name="buffer"/>, independent of
        /// <see cref="Position"/> and without buffering. Safe to call from several threads at once.
        /// </summary>
        /// <returns>The number of bytes read: the buffer's length, or fewer only at the end of the file (0 past it).</returns>
        public int ReadAt(long position, Span<byte> buffer)
        {
            ArgumentOutOfRangeException.ThrowIfNegative(position);
            ThrowIfDisposed();
            fixed (byte* p = buffer)
            {
                return ReadAtCore(position, p, buffer.Length);
            }
        }

        /// <summary>
        /// Calls <paramref name="func"/> with the whole file's bytes in place, without copying (an archive opened by <see cref="CorfsArchive.OpenMapped"/> only).
        /// </summary>
        /// <remarks>
        /// The bytes live in the archive's memory mapping, which stays valid only while the native file handle is
        /// open. A span cannot be stored (it is a <c>ref struct</c>), so handing it to a callback bounds its use to the
        /// call, during which the handle is held: a <see cref="Stream.Dispose()"/> on another thread is deferred until
        /// the call returns. A returned <c>ReadOnlySpan</c> or <c>Memory</c> could outlive the handle and read
        /// unmapped memory, which is why there is none.
        /// </remarks>
        /// <exception cref="NotSupportedException">The archive is not memory-mapped (opened by URL or unmapped), or the file is 2 GiB or larger.</exception>
        public TResult UseData<TState, TResult>(TState state, CorfsDataFunc<TState, TResult> func)
        {
            ArgumentNullException.ThrowIfNull(func);
            ThrowIfDisposed();
            bool added = false;
            try
            {
                _file.DangerousAddRef(ref added);
                byte* data;
                UIntPtr len;
                Native.Check(Native.corfs_file_data(_file, &data, &len));
                if ((ulong)len > int.MaxValue)
                {
                    throw new NotSupportedException($"The file is {(ulong)len} bytes, too large for one span.");
                }
                var span = (ulong)len == 0 ? ReadOnlySpan<byte>.Empty : new ReadOnlySpan<byte>(data, (int)len);
                return func(span, state);
            }
            finally
            {
                if (added)
                {
                    _file.DangerousRelease();
                }
            }
        }
#endif

        private int ReadCore(byte* dst, int count)
        {
            ThrowIfDisposed();
            int total = 0;
            while (count > 0 && _position < _length)
            {
                int n;
                if (_buffer is null)
                {
                    n = ReadAtCore(_position, dst, count);
                }
                else if (_position >= _bufferStart && _position < _bufferStart + _bufferCount)
                {
                    n = (int)Math.Min(count, _bufferStart + _bufferCount - _position);
                    fixed (byte* b = _buffer)
                    {
                        Buffer.MemoryCopy(b + (_position - _bufferStart), dst, count, n);
                    }
                }
                else if (count >= _buffer.Length)
                {
                    // Buffering would add a copy and no saved request.
                    n = ReadAtCore(_position, dst, count);
                }
                else
                {
                    fixed (byte* b = _buffer)
                    {
                        _bufferCount = 0; // stays consistent if the read throws
                        _bufferCount = ReadAtCore(_position, b, _buffer.Length);
                    }
                    _bufferStart = _position;
                    continue;
                }
                if (n == 0)
                {
                    break; // cannot happen before the end; guards against looping forever
                }
                _position += n;
                dst += n;
                count -= n;
                total += n;
            }
            return total;
        }

        private int ReadAtCore(long position, byte* dst, int count)
        {
            if (count == 0)
            {
                return 0;
            }
            UIntPtr n;
            Native.Check(Native.corfs_file_read_at(_file, (ulong)position, dst, (UIntPtr)count, &n));
            return (int)n;
        }

        /// <inheritdoc />
        public override long Seek(long offset, SeekOrigin origin)
        {
            ThrowIfDisposed();
            long basePosition;
            switch (origin)
            {
                case SeekOrigin.Begin:
                    basePosition = 0;
                    break;
                case SeekOrigin.Current:
                    basePosition = _position;
                    break;
                case SeekOrigin.End:
                    basePosition = _length;
                    break;
                default:
                    throw new ArgumentException("Invalid seek origin.", nameof(origin));
            }
            long target = unchecked(basePosition + offset);
            if (offset > 0 && target < basePosition)
            {
                throw new ArgumentOutOfRangeException(nameof(offset));
            }
            // As FileStream: before the start is an error, past the end is allowed (reads return 0).
            if (target < 0)
            {
                throw new IOException("An attempt was made to move the position before the beginning of the stream.");
            }
            _position = target;
            return target;
        }

        /// <summary>Does nothing: the stream is read-only.</summary>
        public override void Flush() { }

        /// <summary>Not supported: the stream is read-only.</summary>
        public override void SetLength(long value) => throw new NotSupportedException("The stream is read-only.");

        /// <summary>Not supported: the stream is read-only.</summary>
        public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException("The stream is read-only.");

        /// <inheritdoc />
        protected override void Dispose(bool disposing)
        {
            if (disposing)
            {
                _file.Dispose();
                _buffer = null;
            }
            base.Dispose(disposing);
        }

        private static void CheckBuffer(byte[] buffer, int offset, int count)
        {
            if (buffer is null)
            {
                throw new ArgumentNullException(nameof(buffer));
            }
            if (offset < 0 || count < 0 || count > buffer.Length - offset)
            {
                throw new ArgumentOutOfRangeException(offset < 0 ? nameof(offset) : nameof(count));
            }
        }

        private void ThrowIfDisposed()
        {
            if (_file.IsClosed)
            {
                throw new ObjectDisposedException(nameof(CorfsFileStream));
            }
        }
    }
}
