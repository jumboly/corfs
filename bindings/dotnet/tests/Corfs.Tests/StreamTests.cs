using System;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using Xunit;

namespace Corfs.Tests
{
    public class StreamTests : IDisposable
    {
        private readonly CorfsArchive _archive = CorfsArchive.OpenMapped(TestArchives.Main);

        public void Dispose() => _archive.Dispose();

        [Fact]
        public void Capabilities()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            Assert.True(s.CanRead);
            Assert.True(s.CanSeek);
            Assert.False(s.CanWrite);
            Assert.Equal(1000, s.Length);
            Assert.Equal(0, s.Position);
            Assert.Throws<NotSupportedException>(() => s.Write(new byte[1], 0, 1));
            Assert.Throws<NotSupportedException>(() => s.WriteByte(1));
            Assert.Throws<NotSupportedException>(() => s.SetLength(0));
            s.Flush();
        }

        [Fact]
        public void ReadWholeFileInOneCall()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            var buf = new byte[4096]; // larger than the file
            Assert.Equal(1000, s.Read(buf, 0, buf.Length));
            Assert.Equal(TestArchives.CTxt, buf.Take(1000).ToArray());
            Assert.Equal(1000, s.Position);
            Assert.Equal(0, s.Read(buf, 0, buf.Length)); // at the end
            Assert.Equal(-1, s.ReadByte());
        }

        [Fact]
        public void ReadBoundaries()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            var buf = new byte[10];
            Assert.Equal(0, s.Read(buf, 0, 0));
            Assert.Equal(0, s.Read(new byte[0], 0, 0));
            Assert.Equal(0, s.Position);
            Assert.Equal(4, s.Read(buf, 3, 4));
            Assert.Equal(TestArchives.CTxt.Take(4), buf.Skip(3).Take(4));
            Assert.Equal(TestArchives.CTxt[4], s.ReadByte());
            Assert.Throws<ArgumentOutOfRangeException>(() => s.Read(buf, 8, 3));
            Assert.Throws<ArgumentOutOfRangeException>(() => s.Read(buf, -1, 1));
            Assert.Throws<ArgumentNullException>(() => s.Read(null!, 0, 1));
            s.Position = 995;
            Assert.Equal(5, s.Read(buf, 0, 10)); // short only at the end
            Assert.Equal(TestArchives.CTxt.Skip(995), buf.Take(5));
        }

        [Fact]
        public void Seek()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            Assert.Equal(100, s.Seek(100, SeekOrigin.Begin));
            Assert.Equal(TestArchives.CTxt[100], s.ReadByte());
            Assert.Equal(111, s.Seek(10, SeekOrigin.Current));
            Assert.Equal(TestArchives.CTxt[111], s.ReadByte());
            Assert.Equal(102, s.Seek(-10, SeekOrigin.Current));
            Assert.Equal(990, s.Seek(-10, SeekOrigin.End));
            Assert.Equal(TestArchives.CTxt[990], s.ReadByte());
            // Past the end is allowed and reads nothing; before the start is not.
            Assert.Equal(2000, s.Seek(1000, SeekOrigin.End));
            Assert.Equal(0, s.Read(new byte[10], 0, 10));
            Assert.Equal(-1, s.ReadByte());
            Assert.Throws<IOException>(() => s.Seek(-1, SeekOrigin.Begin));
            Assert.Throws<IOException>(() => s.Seek(-1001, SeekOrigin.End));
            Assert.Equal(2000, s.Position); // unchanged by the failed seeks
            Assert.Throws<ArgumentException>(() => s.Seek(0, (SeekOrigin)7));
            Assert.Throws<ArgumentOutOfRangeException>(() => s.Position = -1);
            Assert.Throws<ArgumentOutOfRangeException>(() => s.Seek(long.MaxValue, SeekOrigin.End));
        }

        [Fact]
        public void ReadAt()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            var buf = new byte[20];
            Assert.Equal(20, s.ReadAt(500, buf, 0, 20));
            Assert.Equal(TestArchives.CTxt.Skip(500).Take(20), buf);
            Assert.Equal(0, s.Position);
            Assert.Equal(3, s.ReadAt(997, buf, 0, 20));
            Assert.Equal(0, s.ReadAt(1000, buf, 0, 20));
            Assert.Equal(0, s.ReadAt(long.MaxValue, buf, 0, 20));
            Assert.Throws<ArgumentOutOfRangeException>(() => s.ReadAt(-1, buf, 0, 1));
        }

        [Fact]
        public void CopyTo()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            s.Position = 1;
            var ms = new MemoryStream();
            s.CopyTo(ms, 7);
            Assert.Equal(TestArchives.CTxt.Skip(1), ms.ToArray());
        }

        [Fact]
        public async Task ReadAsyncAndCopyToAsync()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            var buf = new byte[600];
            Assert.Equal(600, await s.ReadAsync(buf, 0, 600));
            Assert.Equal(TestArchives.CTxt.Take(600), buf);
            Assert.Equal(400, await s.ReadAsync(buf, 0, 600));
            Assert.Equal(0, await s.ReadAsync(buf, 0, 600));
            s.Position = 0;
            var ms = new MemoryStream();
            await s.CopyToAsync(ms);
            Assert.Equal(TestArchives.CTxt, ms.ToArray());
        }

        [Fact]
        public void EmptyFile()
        {
            using var s = _archive.OpenRead("empty.bin");
            Assert.Equal(0, s.Length);
            Assert.Equal(0, s.Read(new byte[8], 0, 8));
            Assert.Equal(-1, s.ReadByte());
#if CORFS_SPAN_API
            Assert.Equal(0, s.UseData(0, (data, _) => data.Length));
#endif
        }

        [Fact]
        public void UseAfterDisposeThrowsObjectDisposed()
        {
            var s = _archive.OpenRead("a.txt");
            s.Dispose();
            s.Dispose();
            Assert.False(s.CanRead);
            Assert.False(s.CanSeek);
            Assert.Throws<ObjectDisposedException>(() => s.Read(new byte[1], 0, 1));
            Assert.Throws<ObjectDisposedException>(() => s.ReadByte());
            Assert.Throws<ObjectDisposedException>(() => s.ReadAt(0, new byte[1], 0, 1));
            Assert.Throws<ObjectDisposedException>(() => s.Length);
            Assert.Throws<ObjectDisposedException>(() => s.Position);
            Assert.Throws<ObjectDisposedException>(() => s.Seek(0, SeekOrigin.Begin));
        }

        [Fact]
        public void ConcurrentReadsFromManyThreads()
        {
            using var shared = _archive.OpenRead("dir/sub/c.txt");
            Parallel.For(0, 64, new ParallelOptions { MaxDegreeOfParallelism = 8 }, i =>
            {
                // Separate streams over the same archive.
                using (var s = _archive.OpenRead("dir/sub/c.txt"))
                {
                    var buf = new byte[1000];
                    Assert.Equal(1000, s.Read(buf, 0, 1000));
                    Assert.Equal(TestArchives.CTxt, buf);
                }
                // One stream, positionless reads.
                var part = new byte[100];
                int at = (i * 37) % 900;
                Assert.Equal(100, shared.ReadAt(at, part, 0, 100));
                Assert.Equal(TestArchives.CTxt.Skip(at).Take(100), part);
                string name = $"big/f{i * 31:D4}.txt";
                Assert.Equal((i * 31).ToString(), System.Text.Encoding.UTF8.GetString(_archive.ReadAllBytes(name)));
            });
        }

#if CORFS_SPAN_API
        [Fact]
        public void SpanOverloads()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            Span<byte> buf = stackalloc byte[300];
            Assert.Equal(300, s.Read(buf));
            Assert.True(buf.SequenceEqual(TestArchives.CTxt.AsSpan(0, 300)));
            Assert.Equal(0, s.Read(Span<byte>.Empty));
            Assert.Equal(300, s.ReadAt(700, buf));
            Assert.True(buf.SequenceEqual(TestArchives.CTxt.AsSpan(700, 300)));
            Assert.Equal(300, s.Position);
            s.ReadExactly(buf.Slice(0, 10));
            Assert.True(buf.Slice(0, 10).SequenceEqual(TestArchives.CTxt.AsSpan(300, 10)));
        }

        [Fact]
        public async Task MemoryReadAsync()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            Memory<byte> buf = new byte[1500];
            Assert.Equal(1000, await s.ReadAsync(buf));
            Assert.True(buf.Span.Slice(0, 1000).SequenceEqual(TestArchives.CTxt));
        }

        [Fact]
        public void ZeroCopyData()
        {
            using var s = _archive.OpenRead("dir/sub/c.txt");
            bool same = s.UseData(TestArchives.CTxt, static (data, expected) => data.SequenceEqual(expected));
            Assert.True(same);
            Assert.Equal(0, s.Position); // independent of the position
            using var j = _archive.OpenRead("日本語/ファイル.txt");
            Assert.Equal("こんにちは", j.UseData(0, static (data, _) => System.Text.Encoding.UTF8.GetString(data)));
            Assert.Throws<ArgumentNullException>(() => s.UseData<int, int>(0, null!));
            s.Dispose();
            Assert.Throws<ObjectDisposedException>(() => s.UseData(0, static (data, _) => data.Length));
        }

        [Fact]
        public void ZeroCopyDataSurvivesDisposeDuringTheCall()
        {
            CorfsFileStream s;
            using (var a = CorfsArchive.OpenMapped(TestArchives.Main))
            {
                s = a.OpenRead("dir/sub/c.txt");
            }
            // The stream's file handle is now the last thing keeping the mapping alive.
            int sum = s.UseData(s, static (data, stream) =>
            {
                // The handle is held for the call, so the mapping stays readable.
                stream.Dispose();
                int total = 0;
                foreach (byte b in data)
                {
                    total += b;
                }
                return total;
            });
            Assert.Equal(TestArchives.CTxt.Sum(b => b), sum);
            Assert.False(s.CanRead);
        }
#endif
    }
}
