using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text;

namespace Corfs.Tests
{
    /// <summary>
    /// The test archives, packed once per test run by the CORFS CLI built with cargo.
    /// Packed at test time rather than checked in: the format is not frozen yet, and
    /// packing with the real writer keeps the fixtures in step with it.
    /// </summary>
    internal static class TestArchives
    {
        /// <summary>Files in big/: more than one internal batch of the native listing (1024).</summary>
        public const int Big = 2500;

        /// <summary>
        /// <code>
        /// a.txt "hello" · empty.bin "" · dir/b.txt "bee" · dir/sub/c.txt (1000 bytes)
        /// 日本語/ファイル.txt "こんにちは" · emptydir/ · big/f0000.txt .. (Big files)
        /// </code>
        /// </summary>
        public static string Main => Lazy.Value.Main;

        /// <summary>An archive with nothing in it.</summary>
        public static string Empty => Lazy.Value.Empty;

        /// <summary>A file that is not an archive.</summary>
        public static string Corrupt => Lazy.Value.Corrupt;

        /// <summary>The main archive under a directory with a non-ASCII name.</summary>
        public static string Japanese => Lazy.Value.Japanese;

        public static string Root => Lazy.Value.Root;

        /// <summary>
        /// A collection manifest of rows that do not overlap: rows <c>big</c> and <c>dir</c> name
        /// <c>part.corfs</c>, which holds those two directories of the main tree (and nothing else, as an
        /// archive of a collection must), and row <c>extra</c> names an archive holding <c>extra/x.txt</c> "xx".
        /// </summary>
        public static string Collection => Lazy.Value.Collection;

        public static readonly byte[] CTxt = Enumerable.Range(0, 1000).Select(i => (byte)(i % 251)).ToArray();

        private static readonly Lazy<Paths> Lazy = new Lazy<Paths>(Build);

        private sealed class Paths
        {
            public string Root = "", Main = "", Empty = "", Corrupt = "", Japanese = "", Collection = "";
        }

        private static Paths Build()
        {
            string root = Path.Combine(Path.GetTempPath(), "corfs-dotnet-tests-" + Guid.NewGuid().ToString("N"));
            AppDomain.CurrentDomain.ProcessExit += (_, _) =>
            {
                // Best effort: on Windows a still-mapped archive cannot be deleted.
                try { Directory.Delete(root, true); } catch (IOException) { } catch (UnauthorizedAccessException) { }
            };
            string src = Path.Combine(root, "src");
            void W(string path, byte[] data)
            {
                string p = Path.Combine(src, path);
                Directory.CreateDirectory(Path.GetDirectoryName(p)!);
                File.WriteAllBytes(p, data);
            }
            W("a.txt", Encoding.UTF8.GetBytes("hello"));
            W("empty.bin", new byte[0]);
            W("dir/b.txt", Encoding.UTF8.GetBytes("bee"));
            W("dir/sub/c.txt", CTxt);
            W("日本語/ファイル.txt", Encoding.UTF8.GetBytes("こんにちは"));
            Directory.CreateDirectory(Path.Combine(src, "emptydir"));
            for (int i = 0; i < Big; i++)
            {
                W($"big/f{i:D4}.txt", Encoding.UTF8.GetBytes(i.ToString()));
            }
            var paths = new Paths { Root = root, Main = Path.Combine(root, "t.corfs") };
            Pack(src, paths.Main);

            string emptySrc = Path.Combine(root, "empty-src");
            Directory.CreateDirectory(emptySrc);
            paths.Empty = Path.Combine(root, "empty.corfs");
            Pack(emptySrc, paths.Empty);

            paths.Corrupt = Path.Combine(root, "corrupt.corfs");
            File.WriteAllBytes(paths.Corrupt, Enumerable.Range(0, 4096).Select(i => (byte)(i * 7)).ToArray());

            string jaDir = Path.Combine(root, "アーカイブ");
            Directory.CreateDirectory(jaDir);
            paths.Japanese = Path.Combine(jaDir, "地図.corfs");
            File.Copy(paths.Main, paths.Japanese);

            string partSrc = Path.Combine(root, "part-src");
            foreach (string dir in new[] { "dir", "big" })
            {
                CopyTree(Path.Combine(src, dir), Path.Combine(partSrc, dir));
            }
            string part = Path.Combine(root, "part.corfs");
            Pack(partSrc, part);

            string extraSrc = Path.Combine(root, "extra-src");
            Directory.CreateDirectory(Path.Combine(extraSrc, "extra"));
            File.WriteAllBytes(Path.Combine(extraSrc, "extra", "x.txt"), Encoding.UTF8.GetBytes("xx"));
            Pack(extraSrc, Path.Combine(root, "extra.corfs"));
            paths.Collection = Path.Combine(root, "c.corfs.json");
            File.WriteAllText(paths.Collection,
                "{\"format\": \"corfs-collection\", \"version\": 1, \"case_insensitive\": false, \"rows\": ["
                + Row("big", part) + ", " + Row("dir", part) + ", " + Row("extra", Path.Combine(root, "extra.corfs")) + "]}");
            return paths;
        }

        private static void CopyTree(string from, string to)
        {
            Directory.CreateDirectory(to);
            foreach (string f in Directory.GetFiles(from))
            {
                File.Copy(f, Path.Combine(to, Path.GetFileName(f)));
            }
            foreach (string d in Directory.GetDirectories(from))
            {
                CopyTree(d, Path.Combine(to, Path.GetFileName(d)));
            }
        }

        /// <summary>A manifest row for the archive at <paramref name="archive"/>, pinned by its header.</summary>
        private static string Row(string path, string archive)
        {
            // The whole file: the test archives are small.
            byte[] h = File.ReadAllBytes(archive);
            // spec/format.md §3: archive_length at 16, the root extent at 32 (its CRC at 48). Little-endian.
            ulong size = BitConverter.ToUInt64(h, 16);
            uint crc = BitConverter.ToUInt32(h, 48);
            return $"{{\"path\": \"{path}\", \"archive\": \"{Path.GetFileName(archive)}\", \"size\": {size}, \"root_crc32c\": {crc}}}";
        }

        private static void Pack(string src, string dst)
        {
            string cli = typeof(TestArchives).Assembly.GetCustomAttributes<AssemblyMetadataAttribute>()
                .Single(a => a.Key == "CorfsCli").Value!;
            var psi = new ProcessStartInfo(cli, $"pack \"{src}\" \"{dst}\"")
            {
                UseShellExecute = false,
                RedirectStandardError = true,
            };
            using (Process p = Process.Start(psi)!)
            {
                string stderr = p.StandardError.ReadToEnd();
                p.WaitForExit();
                if (p.ExitCode != 0)
                {
                    throw new InvalidOperationException($"corfs pack failed ({p.ExitCode}): {stderr}");
                }
            }
        }
    }
}
