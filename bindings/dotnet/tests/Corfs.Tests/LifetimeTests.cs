using System;
using System.Collections.Generic;
using System.Runtime.CompilerServices;
using Xunit;

namespace Corfs.Tests
{
    public class LifetimeTests
    {
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static void Leak(bool readAfterArchiveGone)
        {
            // Nothing here is disposed: the finalizers must release the native handles,
            // in whatever order the GC runs them.
            var a = CorfsArchive.OpenMapped(TestArchives.Main);
            CorfsFileStream s = a.OpenRead("dir/sub/c.txt");
            IEnumerator<CorfsEntry> it = a.EnumerateEntries("big").GetEnumerator();
            it.MoveNext();
            if (readAfterArchiveGone)
            {
                a.Dispose();
                Assert.Equal(1000, s.Read(new byte[2000], 0, 2000));
            }
        }

        [Fact]
        public void FinalizersReleaseForgottenHandles()
        {
            for (int round = 0; round < 3; round++)
            {
                for (int i = 0; i < 50; i++)
                {
                    Leak(i % 2 == 0);
                }
                GC.Collect();
                GC.WaitForPendingFinalizers();
                GC.Collect();
            }
            // Still alive and working after the native closes ran on the finalizer thread.
            using var a = CorfsArchive.OpenMapped(TestArchives.Main);
            Assert.Equal(5, a.ReadAllBytes("a.txt").Length);
        }
    }
}
