using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using Xunit;

namespace Corfs.Tests
{
    /// <summary>
    /// <see cref="CorfsArchive.OpenCollectionMapped"/> and <see cref="CorfsArchive.OpenCollectionUnmapped"/>: below
    /// its rows <c>dir</c> and <c>big</c> a collection reads like the main archive, below <c>extra</c> like the
    /// second archive, and what no row covers is not there.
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
            Assert.Equal("bee", Encoding.UTF8.GetString(c.ReadAllBytes("dir/b.txt")));
            Assert.Null(c.GetEntry("a.txt"));
            Assert.Equal(TestArchives.CTxt, c.ReadAllBytes("dir/sub/c.txt"));
            Assert.Equal("xx", Encoding.UTF8.GetString(c.ReadAllBytes("extra/x.txt")));
            Assert.Equal(CorfsEntryKind.Directory, c.GetEntry("extra")!.Kind);
            Assert.Null(c.GetEntry("extra/none"));
            Assert.Equal(
                m.EnumerateEntries("big").Select(e => e.FullName),
                c.EnumerateEntries("big").Select(e => e.FullName));
            Assert.Equal(
                new[] { "big", "dir", "extra" },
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

        /// <summary>
        /// <see cref="CorfsArchive.OpenCollectionUrl"/>: the manifest and its archives over HTTP, the manifest's query
        /// string carried to the archives' URLs (spec/collection.md §4).
        /// </summary>
        [Fact]
        public void OpensFromUrl()
        {
            var files = new Dictionary<string, byte[]>
            {
                ["c.corfs.json"] = File.ReadAllBytes(TestArchives.Collection),
                ["part.corfs"] = File.ReadAllBytes(Path.Combine(TestArchives.Root, "part.corfs")),
                ["extra.corfs"] = File.ReadAllBytes(Path.Combine(TestArchives.Root, "extra.corfs")),
            };
            using var server = new RangeServer(files);
            using var c = CorfsArchive.OpenCollectionUrl(server.BaseUrl + "c.corfs.json?sig=1#frag");
            Assert.Null(c.FileCount);
            Assert.Null(c.Length);
            Assert.Equal("bee", Encoding.UTF8.GetString(c.ReadAllBytes("dir/b.txt")));
            Assert.Equal(TestArchives.CTxt, c.ReadAllBytes("dir/sub/c.txt"));
            Assert.Equal("xx", Encoding.UTF8.GetString(c.ReadAllBytes("extra/x.txt")));
            Assert.Equal(CorfsEntryKind.Directory, c.GetEntry("extra")!.Kind);
            Assert.Null(c.GetEntry("extra/none"));

            // A missing archive is an error of its first use, not "no such file".
            files.Remove("extra.corfs");
            using var without = new RangeServer(files);
            using var broken = CorfsArchive.OpenCollectionUrl(without.BaseUrl + "c.corfs.json");
            Assert.Equal("bee", Encoding.UTF8.GetString(broken.ReadAllBytes("dir/b.txt")));
            Assert.Equal(CorfsEntryKind.Directory, broken.GetEntry("extra")!.Kind);
            Assert.Throws<CorfsException>(() => broken.ReadAllBytes("extra/x.txt"));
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
