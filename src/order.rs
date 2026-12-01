//! In what order one disk's files are read. A spinning disk pays a seek for
//! every jump, so a large set of its files is read where each lies on the
//! platter — asked of the filesystem (`FIEMAP`) on Linux, where that read
//! 10,000 files in 31.7 s against 60.6 s by path on a 5,400 rpm disk — and by
//! path elsewhere, neighbours in a directory being near neighbours on the
//! platter. Windows' retrieval pointers lost to the path in a measurement
//! whose cache was not truly cold; until it is repeated, Windows reads by
//! path. A small set, or a disk that does not seek, is read as it was given.
//!
//! ```no_run
//! use std::path::PathBuf;
//! use surefoot::order::{Order, arrange};
//!
//! let mut files: Vec<PathBuf> = vec!["/mnt/disk/b".into(), "/mnt/disk/a".into()];
//! let medium = surefoot::probe::medium_of(std::path::Path::new("/mnt/disk"));
//! let order = Order::of(medium, files.len(), 0);
//! arrange(order, &mut files, |p: &PathBuf| p.clone());
//! ```

use std::path::Path;

use crate::Medium;

/// Below both, sorting costs more than it saves: the set is read in moments.
const SMALL_FILES: usize = 2_000;
const SMALL_BYTES: u64 = 64 << 20;

/// How a set of one disk's files is put in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// As given.
    Given,
    /// By path: neighbours in a directory are often neighbours on the disk.
    Path,
    /// By where each file's first byte is on the device; by path where the
    /// filesystem will not say.
    Physical,
}

impl Order {
    /// What `files` files, `bytes` in all, on `medium` are read in.
    pub fn of(medium: Medium, files: usize, bytes: u64) -> Order {
        match medium {
            Medium::Spinning if files >= SMALL_FILES || bytes >= SMALL_BYTES => {
                if cfg!(target_os = "linux") {
                    Order::Physical
                } else {
                    Order::Path
                }
            }
            _ => Order::Given,
        }
    }

    /// An order by its name — `given`, `path`, `physical` — for one forced
    /// while measuring.
    pub fn named(name: &str) -> Option<Order> {
        match name {
            "given" => Some(Order::Given),
            "path" => Some(Order::Path),
            "physical" => Some(Order::Physical),
            _ => None,
        }
    }
}

/// Put `items` in `order`, `path` saying which file each is.
pub fn arrange<T, P: AsRef<Path>>(order: Order, items: &mut [T], path: impl Fn(&T) -> P) {
    match order {
        Order::Given => {}
        Order::Path => items.sort_by(|a, b| path(a).as_ref().cmp(path(b).as_ref())),
        // The unplaced last, by path; ties by path too.
        Order::Physical => items.sort_by_cached_key(|item| {
            let p = path(item);
            (place(p.as_ref()), p.as_ref().to_path_buf())
        }),
    }
}

/// Where a file lies: its device, how sure that is (0 its first extent,
/// 1 only its inode, 2 nothing), and the number.
type Place = (u64, u8, u64);

fn place(path: &Path) -> Place {
    sys::place(path).unwrap_or((u64::MAX, 2, 0))
}

#[cfg(target_os = "linux")]
mod sys {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    /// `_IOWR('f', 11, struct fiemap)`.
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;

    /// `struct fiemap` with room for one `struct fiemap_extent`.
    #[repr(C)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        /// logical, physical, length, two reserved, then flags and three reserved.
        extent: [u64; 7],
    }

    pub(super) fn place(path: &Path) -> Option<super::Place> {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        let mut map = Fiemap {
            start: 0,
            length: u64::MAX,
            flags: 0,
            mapped: 0,
            count: 1,
            reserved: 0,
            extent: [0; 7],
        };
        // SAFETY: the buffer holds the header and the one extent asked for.
        let ok = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &mut map) } == 0;
        if ok && map.mapped > 0 && map.extent[1] > 0 {
            return Some((meta.dev(), 0, map.extent[1]));
        }
        Some((meta.dev(), 1, meta.ino()))
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    pub(super) fn place(_path: &std::path::Path) -> Option<super::Place> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn only_a_large_set_on_a_spinning_disk_is_put_in_place() {
        assert_eq!(Order::of(Medium::Spinning, 10, 100), Order::Given);
        let large = if cfg!(target_os = "linux") {
            Order::Physical
        } else {
            Order::Path
        };
        assert_eq!(Order::of(Medium::Spinning, 1, 100 << 20), large);
        assert_eq!(Order::of(Medium::Spinning, 3000, 3000), large);
        assert_eq!(Order::of(Medium::Solid, 3000, 100 << 20), Order::Given);
        assert_eq!(Order::named("physical"), Some(Order::Physical));
        assert_eq!(Order::named("sideways"), None);
    }

    #[test]
    fn files_are_placed_and_the_unplaceable_go_last_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths: Vec<PathBuf> = Vec::new();
        for name in ["b", "a", "c"] {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![b'x'; 8192]).unwrap();
            paths.push(path);
        }
        paths.push("/nowhere/z".into());
        paths.push("/nowhere/y".into());
        // Where the temporary directory is — `/tmp`, `/var/folders`, a home —
        // decides how its files sort beside `/nowhere`: compared by path, not
        // by a list written here.
        let mut sorted = paths.clone();
        sorted.sort();
        let mut by_path = paths.clone();
        arrange(Order::Path, &mut by_path, |p: &PathBuf| p.clone());
        assert_eq!(by_path, sorted);

        let mut list: Vec<usize> = (0..paths.len()).collect();
        arrange(Order::Physical, &mut list, |&i| paths[i].as_path());
        let placed: Vec<&PathBuf> = list.iter().map(|&i| &paths[i]).collect();
        if cfg!(target_os = "linux") {
            // Every real file before the two that cannot be placed, and those by path.
            assert_eq!(&list[3..], &[4, 3]);
            let mut real = list[..3].to_vec();
            real.sort();
            assert_eq!(real, [0, 1, 2]);
        } else {
            // Nothing placed off Linux: all by path.
            assert_eq!(placed, sorted.iter().collect::<Vec<_>>());
        }
    }
}
