using System;
using System.IO;
using System.Linq;
using System.Text;
using Xunit;

namespace Corfs.Tests
{
    public class RemoteTests : IDisposable
    {
        private readonly RangeServer _server = new RangeServer(File.ReadAllBytes(TestArchives.Main));

        public void Dispose() => _server.Dispose();

        [Fact]
        public void OpenListAndRead()
        {
            using var a = CorfsArchive.OpenUrl(_server.Url);
            Assert.Equal(5 + TestArchives.Big, a.FileCount);
            Assert.Equal(new FileInfo(TestArchives.Main).Length, a.Length);
            Assert.Equal(1000, a.GetEntry("dir/sub/c.txt")!.Length);
            Assert.Null(a.GetEntry("nope"));
            Assert.Equal("hello", Encoding.UTF8.GetString(a.ReadAllBytes("a.txt")));
            Assert.Equal("こんにちは", Encoding.UTF8.GetString(a.ReadAllBytes("日本語/ファイル.txt")));
            Assert.Empty(a.ReadAllBytes("empty.bin"));
            Assert.Equal(TestArchives.Big, a.EnumerateEntries("big").Count());
            Assert.Throws<FileNotFoundException>(() => a.OpenRead("nope"));
        }

        [Fact]
        public void StreamBuffersSmallReads()
        {
            using var a = CorfsArchive.OpenUrl(_server.Url);
            using var s = a.OpenRead("dir/sub/c.txt");
            int before = _server.Requests;
            var got = new byte[1000];
            for (int i = 0; i < 1000; i++)
            {
                got[i] = (byte)s.ReadByte();
            }
            Assert.Equal(-1, s.ReadByte());
            Assert.Equal(TestArchives.CTxt, got);
            // One request for the whole file, not one per byte.
            Assert.Equal(1, _server.Requests - before);

            s.Seek(-10, SeekOrigin.End);
            var tail = new byte[10];
            Assert.Equal(10, s.Read(tail, 0, 10));
            Assert.Equal(TestArchives.CTxt.Skip(990), tail);
            Assert.Equal(1, _server.Requests - before); // still in the buffer

            // ReadAt does not buffer: one request each.
            Assert.Equal(5, s.ReadAt(3, tail, 0, 5));
            Assert.Equal(TestArchives.CTxt.Skip(3).Take(5), tail.Take(5));
            Assert.Equal(2, _server.Requests - before);
        }

#if CORFS_SPAN_API
        [Fact]
        public void ZeroCopyIsNotSupportedRemotely()
        {
            using var a = CorfsArchive.OpenUrl(_server.Url);
            using var s = a.OpenRead("a.txt");
            Assert.Throws<NotSupportedException>(() => s.UseData(0, static (data, _) => data.Length));
        }
#endif

        [Fact]
        public void Errors()
        {
            Assert.Throws<ArgumentException>(() => CorfsArchive.OpenUrl("not a url"));
            var e = Assert.Throws<CorfsException>(() => CorfsArchive.OpenUrl(_server.Url.Replace("t.corfs", "missing")));
            Assert.Equal(CorfsError.RemoteError, e.Error);
            Assert.Contains("404", e.Message);
        }
    }
}
