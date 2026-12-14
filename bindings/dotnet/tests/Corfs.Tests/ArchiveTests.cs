using System;
using System.IO;
using System.Reflection;
using System.Runtime.Versioning;
using System.Text;
using Xunit;

namespace Corfs.Tests
{
    public class ArchiveTests
    {
        [Fact]
        public void RunsAgainstTheIntendedLibraryBuild()
        {
            // Corfs.Tests.NetStandard must really load the netstandard2.0 build, and
            // Corfs.Tests on .NET (Core) the net8.0 one.
            string framework = typeof(CorfsArchive).Assembly.GetCustomAttribute<TargetFrameworkAttribute>()!.FrameworkName;
#if CORFS_SPAN_API
            Assert.StartsWith(".NETCoreApp,Version=v8.0", framework);
#else
            Assert.StartsWith(".NETStandard,Version=v2.0", framework);
#endif
        }

        [Fact]
        public void OpenReportsInfo()
        {
            using (var a = CorfsArchive.OpenMapped(TestArchives.Main))
            {
                Assert.Equal(5 + TestArchives.Big, a.FileCount);
                Assert.Equal(new FileInfo(TestArchives.Main).Length, a.Length);
                Assert.False(a.IsCaseInsensitive);
            }
            using (var e = CorfsArchive.OpenMapped(TestArchives.Empty))
            {
                Assert.Equal(0, e.FileCount);
                Assert.Empty(e.EnumerateEntries());
            }
        }

        [Fact]
        public void GetEntryAndExists()
        {
            using var a = CorfsArchive.OpenMapped(TestArchives.Main);
            CorfsEntry? f = a.GetEntry("dir/sub/c.txt");
            Assert.NotNull(f);
            Assert.Equal(CorfsEntryKind.File, f!.Kind);
            Assert.Equal(1000, f.Length);
            Assert.Equal("c.txt", f.Name);
            Assert.Equal("dir/sub/c.txt", f.FullName);

            CorfsEntry? d = a.GetEntry("dir");
            Assert.Equal(CorfsEntryKind.Directory, d!.Kind);
            Assert.Equal(0, d.Length);
            Assert.Equal(CorfsEntryKind.Directory, a.GetEntry("")!.Kind);
            Assert.Equal(CorfsEntryKind.Directory, a.GetEntry("emptydir")!.Kind);

            Assert.Null(a.GetEntry("nope"));
            Assert.Null(a.GetEntry("/a.txt"));
            Assert.Null(a.GetEntry("dir/"));
            Assert.True(a.Exists("a.txt"));
            Assert.True(a.Exists("dir/sub"));
            Assert.False(a.Exists("A.TXT"));
            Assert.False(a.Exists("dir/nope.txt"));
        }

        [Fact]
        public void ReadAllBytes()
        {
            using var a = CorfsArchive.OpenMapped(TestArchives.Main);
            Assert.Equal("hello", Encoding.UTF8.GetString(a.ReadAllBytes("a.txt")));
            Assert.Equal(TestArchives.CTxt, a.ReadAllBytes("dir/sub/c.txt"));
            Assert.Empty(a.ReadAllBytes("empty.bin"));
            Assert.Throws<FileNotFoundException>(() => a.ReadAllBytes("nope"));
        }

        [Fact]
        public void OpenReadOfMissingFileOrDirectoryThrowsFileNotFound()
        {
            using var a = CorfsArchive.OpenMapped(TestArchives.Main);
            var e = Assert.Throws<FileNotFoundException>(() => a.OpenRead("dir/nope.txt"));
            Assert.Equal("dir/nope.txt", e.FileName);
            Assert.Throws<FileNotFoundException>(() => a.OpenRead("dir"));
        }

        [Fact]
        public void JapanesePaths()
        {
            using var a = CorfsArchive.OpenMapped(TestArchives.Japanese);
            Assert.Equal("こんにちは", Encoding.UTF8.GetString(a.ReadAllBytes("日本語/ファイル.txt")));
            Assert.Equal(CorfsEntryKind.Directory, a.GetEntry("日本語")!.Kind);
        }

        [Fact]
        public void MissingArchiveThrowsFileNotFound()
        {
            string path = Path.Combine(TestArchives.Root, "missing.corfs");
            var e = Assert.Throws<FileNotFoundException>(() => CorfsArchive.OpenMapped(path));
            Assert.Equal(path, e.FileName);
            Assert.NotEmpty(e.Message);
        }

        [Fact]
        public void CorruptArchiveThrowsInvalidData()
        {
            var e = Assert.Throws<InvalidDataException>(() => CorfsArchive.OpenMapped(TestArchives.Corrupt));
            Assert.NotEmpty(e.Message);
        }

        [Fact]
        public void BadArguments()
        {
            using var a = CorfsArchive.OpenMapped(TestArchives.Main);
            Assert.Throws<ArgumentNullException>(() => CorfsArchive.OpenMapped(null!));
            Assert.Throws<ArgumentNullException>(() => a.GetEntry(null!));
            Assert.Throws<ArgumentNullException>(() => a.OpenRead(null!));
            Assert.Throws<ArgumentNullException>(() => a.EnumerateEntries(null!));
            // A lone surrogate cannot be UTF-8; it must not be replaced and looked up as U+FFFD.
            Assert.ThrowsAny<ArgumentException>(() => a.GetEntry("a\uD800"));
            Assert.Throws<ArgumentOutOfRangeException>(() => a.EnumerateEntries("", (CorfsListKinds)0));
            Assert.Throws<ArgumentOutOfRangeException>(() => a.EnumerateEntries("", CorfsListKinds.All, (CorfsEntryKind)0, "x"));
        }

        [Fact]
        public void UseAfterDisposeThrowsObjectDisposed()
        {
            var a = CorfsArchive.OpenMapped(TestArchives.Main);
            a.Dispose();
            a.Dispose(); // twice is fine
            Assert.Throws<ObjectDisposedException>(() => a.GetEntry("a.txt"));
            Assert.Throws<ObjectDisposedException>(() => a.Exists("a.txt"));
            Assert.Throws<ObjectDisposedException>(() => a.OpenRead("a.txt"));
            Assert.Throws<ObjectDisposedException>(() => a.ReadAllBytes("a.txt"));
            Assert.Throws<ObjectDisposedException>(() => a.EnumerateEntries());
        }

        [Fact]
        public void StreamsAndListingsOutliveTheArchive()
        {
            CorfsFileStream s;
            System.Collections.Generic.IEnumerator<CorfsEntry> it;
            using (var a = CorfsArchive.OpenMapped(TestArchives.Main))
            {
                s = a.OpenRead("dir/sub/c.txt");
                it = a.EnumerateEntries("big").GetEnumerator();
                Assert.True(it.MoveNext());
            }
            using (s)
            using (it)
            {
                var ms = new MemoryStream();
                s.CopyTo(ms);
                Assert.Equal(TestArchives.CTxt, ms.ToArray());
                int n = 1;
                while (it.MoveNext())
                {
                    n++;
                }
                Assert.Equal(TestArchives.Big, n);
            }
        }
    }
}
