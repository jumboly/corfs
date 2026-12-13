using System;
using System.IO;
using System.Linq;
using System.Text;
using Xunit;

namespace Corfs.Tests
{
    /// <summary>
    /// <see cref="CorfsArchive.OpenUnmapped"/>: the same answers as a memory-mapped archive through positioned reads.
    /// </summary>
    public class UnmappedTests
    {
        [Fact]
        public void OpenListAndRead()
        {
            using var a = CorfsArchive.OpenUnmapped(TestArchives.Main);
            using var m = CorfsArchive.OpenMapped(TestArchives.Main);
            Assert.Equal(m.FileCount, a.FileCount);
            Assert.Equal(new FileInfo(TestArchives.Main).Length, a.Length);
            Assert.Equal(1000, a.GetEntry("dir/sub/c.txt")!.Length);
            Assert.Null(a.GetEntry("nope"));
            Assert.Equal("hello", Encoding.UTF8.GetString(a.ReadAllBytes("a.txt")));
            Assert.Equal(TestArchives.CTxt, a.ReadAllBytes("dir/sub/c.txt"));
            Assert.Empty(a.ReadAllBytes("empty.bin"));
            Assert.Equal(
                m.EnumerateEntries("big").Select(e => e.FullName),
                a.EnumerateEntries("big").Select(e => e.FullName));
            Assert.Throws<FileNotFoundException>(() => a.OpenRead("nope"));

            using var s = a.OpenRead("dir/sub/c.txt");
            s.Seek(-10, SeekOrigin.End);
            var tail = new byte[10];
            Assert.Equal(10, s.Read(tail, 0, 10));
            Assert.Equal(TestArchives.CTxt.Skip(990), tail);
        }

        [Fact]
        public void JapanesePath()
        {
            using var a = CorfsArchive.OpenUnmapped(TestArchives.Japanese);
            Assert.Equal("こんにちは", Encoding.UTF8.GetString(a.ReadAllBytes("日本語/ファイル.txt")));
        }

#if CORFS_SPAN_API
        [Fact]
        public void ZeroCopyIsNotSupported()
        {
            using var a = CorfsArchive.OpenUnmapped(TestArchives.Main);
            using var s = a.OpenRead("a.txt");
            Assert.Throws<NotSupportedException>(() => s.UseData(0, static (data, _) => data.Length));
        }
#endif

        [Fact]
        public void Errors()
        {
            string path = Path.Combine(TestArchives.Root, "missing.corfs");
            var e = Assert.Throws<FileNotFoundException>(() => CorfsArchive.OpenUnmapped(path));
            Assert.Equal(path, e.FileName);
            Assert.NotEmpty(e.Message);
            Assert.Throws<InvalidDataException>(() => CorfsArchive.OpenUnmapped(TestArchives.Corrupt));
            Assert.Throws<ArgumentNullException>(() => CorfsArchive.OpenUnmapped(null!));
        }
    }
}
