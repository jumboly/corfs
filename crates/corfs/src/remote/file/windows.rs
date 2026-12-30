use std::cell::OnceCell;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::Mutex;

/// Handles opened besides the first one.
const EXTRA: usize = 3;

/// A few handles to one file, so that a few threads can read it at the same time:
/// Windows runs the reads of one synchronous file object one after another, and
/// `File::try_clone` shares the file object.
///
/// The extra handles are opened when a read first finds the others in use. A single
/// thread thus never opens one, which matters where opening is slow (SMB).
pub(super) struct Handles {
    first: File,
    first_in_use: Mutex<()>,
    /// Locked while in use. Unset until first needed; `None` if it could not be
    /// opened, which is not tried again.
    extra: [Mutex<OnceCell<Option<File>>>; EXTRA],
}

impl Handles {
    pub(super) fn new(first: File) -> Handles {
        Handles {
            first,
            first_in_use: Mutex::new(()),
            extra: Default::default(),
        }
    }

    /// Runs `read` with a handle no other thread is using, or waits for the first one.
    /// `path` is the one the first handle was opened from.
    pub(super) fn with_idle<R>(&self, path: &Path, read: impl FnOnce(&File) -> R) -> R {
        if let Ok(_in_use) = self.first_in_use.try_lock() {
            return read(&self.first);
        }
        for slot in &self.extra {
            if let Ok(slot) = slot.try_lock() {
                if let Some(file) = slot.get_or_init(|| self.open_again(path)) {
                    return read(file);
                }
            }
        }
        // Poisoning is harmless: the lock guards no data.
        let _in_use = self.first_in_use.lock();
        read(&self.first)
    }

    /// Opens `path` again, unless it no longer leads to the file of the first handle
    /// (replaced, renamed, a link pointed elsewhere). The first handle is still open,
    /// so the system cannot have given that file's ID to another file. Any failure
    /// only means fewer handles, not a failed read.
    fn open_again(&self, path: &Path) -> Option<File> {
        let file = File::open(path).ok()?;
        (file_id(&file)? == file_id(&self.first)?).then_some(file)
    }
}

/// `FILE_ID_INFO`: volume serial number, then the 128-bit file ID. `None` where the
/// file system has no usable ID (it fails, or says so with all zeros or all ones).
///
/// Only this query will do. Over SMB, when the file was replaced on the server while
/// the first handle is open, a new handle reads the new file, but
/// `GetFileInformationByHandle` reports the first file's index for it, and
/// `ReOpenFile` on the first handle opens the new file (both seen on Windows 11).
fn file_id(file: &File) -> Option<[u64; 3]> {
    const FILE_ID_INFO: i32 = 18;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut [u64; 3],
            size: u32,
        ) -> i32;
    }
    let mut info = [0u64; 3];
    let size = size_of_val(&info) as u32;
    // SAFETY: the handle is open for as long as `file` is borrowed, and `info` has the
    // size (passed along) and alignment of the structure the function fills.
    let ok = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FILE_ID_INFO, &mut info, size)
    };
    let [_, id @ ..] = info;
    (ok != 0 && id != [0; 2] && id != [u64::MAX; 2]).then_some(info)
}

/// `seek_read` may return fewer bytes than asked (std has no `read_exact` counterpart
/// on Windows), so loop until full. It also moves the handle's cursor, which nothing
/// here relies on.
pub(super) fn seek_read_exact(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = std::mem::take(&mut buf).get_mut(n..).unwrap_or_default();
                offset = offset.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::FileSource;
    use super::EXTRA;
    use crate::remote::RangeSource;
    use std::fs;
    use std::path::Path;

    const LEN: usize = 64 << 10;

    /// Bytes that tell the offset and which file (`salt`) they come from.
    fn content(salt: u8) -> Vec<u8> {
        (0..LEN).map(|i| (i % 251) as u8 ^ salt).collect()
    }

    fn opened(source: &FileSource) -> Vec<Option<bool>> {
        let state = |slot: &std::sync::Mutex<std::cell::OnceCell<Option<fs::File>>>| {
            slot.lock().unwrap().get().map(Option::is_some)
        };
        source.file.extra.iter().map(state).collect()
    }

    /// Makes every extra handle open (or fail to), as if as many reads overlapped.
    fn open_all(source: &FileSource, path: &Path) {
        for slot in &source.file.extra {
            slot.lock()
                .unwrap()
                .get_or_init(|| source.file.open_again(path));
        }
    }

    fn read_from_many_threads(source: &FileSource, want: &[u8]) {
        std::thread::scope(|s| {
            for t in 0..8 {
                s.spawn(move || {
                    for i in 0..500 {
                        let (at, len) = ((t * 7919 + i * 4099) % (LEN - 4096), 1 + i * 8);
                        let got = source.read_range(at as u64, len as u64).unwrap();
                        assert!(got == want[at..at + len], "{at}+{len}");
                    }
                });
            }
        });
    }

    #[test]
    fn overlapping_reads_use_other_handles_of_the_same_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        fs::write(&path, content(0)).unwrap();
        let source = FileSource::open(&path).unwrap();

        source.read_range(0, 10).unwrap();
        source.read_range(10, 10).unwrap();
        assert_eq!(
            opened(&source),
            [None; EXTRA],
            "one reader needs one handle"
        );

        // The first handle is in use, then the first extra one as well.
        let busy = source.file.first_in_use.lock().unwrap();
        assert_eq!(source.read_range(5, 9).unwrap(), content(0)[5..14]);
        assert_eq!(opened(&source)[..2], [Some(true), None]);
        let busy_too = source.file.extra[0].lock().unwrap();
        assert_eq!(source.read_range(6, 9).unwrap(), content(0)[6..15]);
        drop((busy, busy_too));
        assert_eq!(opened(&source)[..2], [Some(true), Some(true)]);

        read_from_many_threads(&source, &content(0));
    }

    #[test]
    fn a_file_put_in_its_place_is_never_read() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, new) = (tmp.path().join("a"), tmp.path().join("new"));
        for opened_before in [false, true] {
            fs::write(&path, content(0)).unwrap();
            fs::write(&new, content(0xff)).unwrap();
            let source = FileSource::open(&path).unwrap();
            if opened_before {
                source.file.extra[0]
                    .lock()
                    .unwrap()
                    .get_or_init(|| source.file.open_again(&path));
            }
            // The extra handles share as the first one does, so replacing still works.
            fs::rename(&new, &path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), content(0xff));

            open_all(&source, &path);
            let mut want = [Some(false); EXTRA];
            want[0] = Some(opened_before);
            assert_eq!(opened(&source), want);
            read_from_many_threads(&source, &content(0));
        }
    }

    #[test]
    fn a_file_that_cannot_be_opened_again_is_read_through_the_first_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        fs::write(&path, content(0)).unwrap();
        let source = FileSource::open(&path).unwrap();
        fs::rename(&path, tmp.path().join("elsewhere")).unwrap();
        open_all(&source, &path);
        assert_eq!(opened(&source), [Some(false); EXTRA]);
        read_from_many_threads(&source, &content(0));
    }
}
