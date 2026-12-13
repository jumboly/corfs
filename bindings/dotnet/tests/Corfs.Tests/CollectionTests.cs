using System;
using System.IO;
using System.Linq;
using System.Text;
using Xunit;

namespace Corfs.Tests
{
    /// <summary>
    /// <see cref="CorfsArchive.OpenCollectionMapped"/> and <see cref="CorfsArchive.OpenCollectionUnmapped"/>: a
    /// collection reads like the main archive, plus the second archive's row.
    /// </summary>
    public class CollectionTests
    {
        private static CorfsArchive Open(bool mapped) =>
            mapped ? CorfsArchive.OpenCollectionMapped(TestArchives.Collection) : CorfsArchive.OpenCollectionUnmapped(TestArchives.Collection);

        [Theory]
        [InlineData(true)]
        [InlineData(false)]
        public void ReadsLikeOneArchive(bool mapped)
        {
            using var c = Open(mapped);
            using var m = CorfsArchive.OpenMapped(TestArchives.Main);
            Assert.Null(c.FileCount);
            Assert.Null(c.Length);
            Assert.False(c.IsCaseInsensitive);
            Assert.Equal("hello", Encoding.UTF8.GetString(c.ReadAllBytes("a.txt")));
            Assert.Equal(TestArchives.CTxt, c.ReadAllBytes("dir/sub/c.txt"));
            Assert.Equal("xx", Encoding.UTF8.GetString(c.ReadAllBytes("extra/x.txt")));
            Assert.Equal(CorfsEntryKind.Directory, c.GetEntry("extra")!.Kind);
            Assert.Null(c.GetEntry("extra/none"));
            Assert.Equal(
                m.EnumerateEntries("big").Select(e => e.FullName),
                c.EnumerateEntries("big").Select(e => e.FullName));
            Assert.Equal(
                m.EnumerateEntries("").Select(e => e.Name).Append("extra").OrderBy(n => n, StringComparer.Ordinal),
                c.EnumerateEntries("").Select(e => e.Name).OrderBy(n => n, StringComparer.Ordinal));
            using var s = c.OpenRead("extra/x.txt");
            Assert.Equal(2, s.Length);
#if CORFS_SPAN_API
            if (mapped)
            {
                Assert.Equal(2, s.UseData(0, static (data, _) => data.Length));
            }
            else
            {
                Assert.Throws<NotSupportedException>(() => s.UseData(0, static (data, _) => data.Length));
            }
#endif
        }

        [Fact]
        public void Errors()
        {
            string missing = Path.Combine(TestArchives.Root, "none.corfs.json");
            Assert.Throws<FileNotFoundException>(() => CorfsArchive.OpenCollectionMapped(missing));
            Assert.Throws<InvalidDataException>(() => CorfsArchive.OpenCollectionMapped(TestArchives.Main));
            string v2 = Path.Combine(TestArchives.Root, "v2.corfs.json");
            File.WriteAllText(v2, File.ReadAllText(TestArchives.Collection).Replace("\"version\": 1", "\"version\": 2"));
            var e = Assert.Throws<CorfsException>(() => CorfsArchive.OpenCollectionUnmapped(v2));
            Assert.Equal(CorfsError.UnsupportedVersion, e.Error);
        }
    }
}
