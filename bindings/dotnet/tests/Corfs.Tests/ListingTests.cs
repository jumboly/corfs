using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using Xunit;

namespace Corfs.Tests
{
    public class ListingTests : IDisposable
    {
        private readonly CorfsArchive _archive = CorfsArchive.OpenMapped(TestArchives.Main);

        public void Dispose() => _archive.Dispose();

        private static string[] Names(IEnumerable<CorfsEntry> entries) => entries.Select(e => e.Name).ToArray();

        [Fact]
        public void RootListsFilesThenDirectories()
        {
            CorfsEntry[] all = _archive.EnumerateEntries().ToArray();
            Assert.Equal(new[] { "a.txt", "empty.bin", "big", "dir", "emptydir", "日本語" }, Names(all));
            Assert.Equal(new[] { 5L, 0, 0, 0, 0, 0 }, all.Select(e => e.Length));
            Assert.Equal(CorfsEntryKind.File, all[0].Kind);
            Assert.Equal(CorfsEntryKind.Directory, all[2].Kind);
            Assert.Equal("a.txt", all[0].FullName);
        }

        [Fact]
        public void Kinds()
        {
            Assert.Equal(new[] { "a.txt", "empty.bin" }, Names(_archive.EnumerateEntries("", CorfsListKinds.Files)));
            Assert.Equal(new[] { "big", "dir", "emptydir", "日本語" }, Names(_archive.EnumerateEntries("", CorfsListKinds.Directories)));
            CorfsEntry[] dir = _archive.EnumerateEntries("dir").ToArray();
            Assert.Equal(new[] { "dir/b.txt", "dir/sub" }, dir.Select(e => e.FullName));
            Assert.Equal(3, dir[0].Length);
            Assert.Equal("日本語/ファイル.txt", _archive.EnumerateEntries("日本語").Single().FullName);
            Assert.Empty(_archive.EnumerateEntries("emptydir"));
        }

        [Fact]
        public void MissingDirectoryThrowsOnEnumeration()
        {
            IEnumerable<CorfsEntry> missing = _archive.EnumerateEntries("nope"); // lazy: no error yet
            Assert.Throws<DirectoryNotFoundException>(() => missing.First());
            Assert.Throws<DirectoryNotFoundException>(() => _archive.EnumerateEntries("a.txt").ToList());
            Assert.Throws<DirectoryNotFoundException>(() => _archive.EnumerateEntries("dir/").ToList());
        }

        [Fact]
        public void BigDirectoryCrossesNativeBatches()
        {
            CorfsEntry[] big = _archive.EnumerateEntries("big").ToArray();
            Assert.Equal(TestArchives.Big, big.Length);
            Assert.Equal(Enumerable.Range(0, TestArchives.Big).Select(i => $"f{i:D4}.txt"), Names(big));
            Assert.Equal("big/f1024.txt", big[1024].FullName);
            Assert.Equal(4, big[1024].Length);
        }

        [Fact]
        public void ResumeAfterAnEntry()
        {
            Assert.Equal(new[] { "dir", "emptydir", "日本語" },
                Names(_archive.EnumerateEntries("", CorfsListKinds.All, CorfsEntryKind.Directory, "big")));
            // After the last file comes the first directory.
            Assert.Equal(new[] { "big", "dir", "emptydir", "日本語" },
                Names(_archive.EnumerateEntries("", CorfsListKinds.All, CorfsEntryKind.File, "empty.bin")));
            // The entry need not exist.
            Assert.Equal(new[] { "empty.bin" },
                Names(_archive.EnumerateEntries("", CorfsListKinds.Files, CorfsEntryKind.File, "b")));
            // But its name must not be empty (checked when enumeration starts).
            Assert.Throws<ArgumentException>(
                () => _archive.EnumerateEntries("", CorfsListKinds.All, CorfsEntryKind.File, "").ToList());
            // Paging through a big directory across a batch boundary.
            var paged = new List<string>();
            CorfsEntry? last = null;
            while (true)
            {
                IEnumerable<CorfsEntry> page = last == null
                    ? _archive.EnumerateEntries("big")
                    : _archive.EnumerateEntries("big", CorfsListKinds.All, last.Kind, last.Name);
                CorfsEntry[] got = page.Take(700).ToArray();
                if (got.Length == 0)
                {
                    break;
                }
                paged.AddRange(Names(got));
                last = got[got.Length - 1];
            }
            Assert.Equal(Enumerable.Range(0, TestArchives.Big).Select(i => $"f{i:D4}.txt"), paged);
        }

        [Fact]
        public void StoppingEarlyAndReEnumerating()
        {
            IEnumerable<CorfsEntry> big = _archive.EnumerateEntries("big");
            for (int i = 0; i < 200; i++)
            {
                // foreach + break disposes the enumerator, which closes the native iterator.
                foreach (CorfsEntry e in big)
                {
                    Assert.Equal("f0000.txt", e.Name);
                    break;
                }
            }
            Assert.Equal(TestArchives.Big, big.Count());
            Assert.Equal(TestArchives.Big, big.Count()); // each enumeration starts over
        }
    }
}
