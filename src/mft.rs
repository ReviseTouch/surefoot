//! An NTFS volume read from its master file table instead of directory by
//! directory. Every file and directory is a record in `$MFT`: a name and its
//! parent's record number, the times, the size. Read end to end in large
//! sequential reads and joined into paths, a volume is seconds where a walk of
//! a full system drive is minutes, and the rows are the ones a walk gives —
//! `$STANDARD_INFORMATION` is where Windows' own directory listing takes its
//! times from.
//!
//! Read in two passes, so only directories are held: the first keeps every
//! directory's name and parent (and the pieces of any record spread over
//! several), the second reads again and hands each row over as it comes.
//!
//! Opening a volume needs an administrator. [`open`] says so with
//! [`io::ErrorKind::PermissionDenied`], and the caller walks instead:
//!
//! ```no_run
//! # #[cfg(windows)] {
//! use std::ops::ControlFlow;
//! use surefoot::mft::{self, Choice, Record, Seen, Visitor};
//!
//! struct Print;
//! impl Visitor for Print {
//!     fn judge(&mut self, seen: &Seen<'_>) -> Choice {
//!         if seen.hidden { Choice::Prune } else { Choice::Take }
//!     }
//!     fn emit(&mut self, record: Record<'_>) -> ControlFlow<()> {
//!         println!("{}", record.path);
//!         ControlFlow::Continue(())
//!     }
//! }
//!
//! match mft::open("C:/") {
//!     Ok(volume) => { mft::read(&volume, "C:/", &mut Print).unwrap(); }
//!     Err(_) => { /* not an administrator, or not NTFS: walk */ }
//! }
//! # }
//! ```
//!
//! Written against [`ReadAt`] and nothing of Windows, so it runs — and is
//! tested — anywhere, over a volume image in memory or in a file.

use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::ntfs::{self, ROOT, fixup, u16_at, u32_at, u64_at};

/// A volume, read at offsets. Offsets and lengths are sector multiples: a raw
/// volume handle refuses anything else.
pub trait ReadAt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}

/// Records below this are the filesystem's own (`$MFT`, `$Bitmap`, …); no
/// directory listing shows them.
const RESERVED: u64 = 24;
/// How much is read at a time.
const CHUNK: usize = 1 << 20;

const ATTR_STANDARD: u32 = 0x10;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const NAMESPACE_DOS: u8 = 2;
const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const TAG_SYMLINK: u32 = 0xA000_000C;

/// What the boot sector says about where things are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub cluster: u64,
    pub record: usize,
    pub mft_at: u64,
}

pub(crate) fn geometry(volume: &impl ReadAt) -> io::Result<Geometry> {
    let mut boot = vec![0u8; 4096];
    volume.read_at(&mut boot, 0)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(io::Error::other("not an NTFS volume"));
    }
    let sector = u16::from_le_bytes([boot[0x0B], boot[0x0C]]) as u64;
    let per_cluster = boot[0x0D] as u64;
    let cluster = sector * per_cluster;
    let mft_lcn = u64::from_le_bytes(boot[0x30..0x38].try_into().unwrap());
    let per_record = boot[0x40] as i8;
    let record = if per_record < 0 {
        1usize << (-per_record as u32)
    } else {
        per_record as usize * cluster as usize
    };
    if cluster == 0 || record < 256 || !record.is_power_of_two() {
        return Err(io::Error::other("an NTFS boot sector that makes no sense"));
    }
    Ok(Geometry {
        cluster,
        record,
        mft_at: mft_lcn * cluster,
    })
}

/// One record, read: what a file's row needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Parsed {
    pub in_use: bool,
    pub dir: bool,
    /// The record this one extends, for a file whose attributes did not fit.
    pub base: u64,
    /// `(parent record, name)`, one per hard link; DOS short names left out.
    pub names: Vec<(u64, String)>,
    pub size: Option<u64>,
    /// `(modified, created, accessed)` as unix seconds.
    pub times: Option<(i64, i64, i64)>,
    pub attrs: u32,
    /// A symbolic link or a junction: a walk shows it and does not go in.
    pub link: bool,
    /// The record holds a `$DATA` beyond its first extent, or none at all yet.
    pub data_seen: bool,
}

impl Parsed {
    fn absorb(&mut self, ext: &Parsed) {
        for n in &ext.names {
            if !self.names.contains(n) {
                self.names.push(n.clone());
            }
        }
        if self.size.is_none() {
            self.size = ext.size;
        }
        if self.times.is_none() {
            self.times = ext.times;
        }
        self.link |= ext.link;
    }
}

fn unix(filetime: i64) -> i64 {
    // 100 ns ticks since 1601 to seconds since 1970.
    (filetime - 116_444_736_000_000_000).div_euclid(10_000_000)
}

/// A record already through [`fixup`]. None for one that is not a record.
pub(crate) fn parse(rec: &[u8]) -> Option<Parsed> {
    if rec.get(0..4)? != b"FILE" {
        return None;
    }
    let flags = u16_at(rec, 22)?;
    let mut p = Parsed {
        in_use: flags & 1 != 0,
        dir: flags & 2 != 0,
        base: u64_at(rec, 32)? & 0x0000_FFFF_FFFF_FFFF,
        ..Parsed::default()
    };
    let used = (u32_at(rec, 24)? as usize).min(rec.len());
    let mut at = u16_at(rec, 20)? as usize;
    let mut dos: Vec<(u64, String)> = Vec::new();
    while at + 16 <= used {
        let kind = u32_at(rec, at)?;
        if kind == ATTR_END {
            break;
        }
        let len = u32_at(rec, at + 4)? as usize;
        if len < 16 || at + len > used {
            break;
        }
        let attr = &rec[at..at + len];
        let resident = attr[8] == 0;
        let named = attr[9] != 0;
        let value = if resident {
            let vlen = u32_at(attr, 16)? as usize;
            let voff = u16_at(attr, 20)? as usize;
            attr.get(voff..voff + vlen)
        } else {
            None
        };
        match kind {
            ATTR_STANDARD => {
                if let Some(v) = value.filter(|v| v.len() >= 36) {
                    p.times = Some((
                        unix(u64_at(v, 8)? as i64),
                        unix(u64_at(v, 0)? as i64),
                        unix(u64_at(v, 24)? as i64),
                    ));
                    p.attrs = u32_at(v, 32)?;
                }
            }
            ATTR_FILE_NAME => {
                if let Some(v) = value.filter(|v| v.len() >= 66) {
                    let parent = u64_at(v, 0)? & 0x0000_FFFF_FFFF_FFFF;
                    let n = v[64] as usize;
                    let ns = v[65];
                    if let Some(raw) = v.get(66..66 + n * 2) {
                        let units: Vec<u16> = raw
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|c| u16::from_le_bytes(*c))
                            .collect();
                        let name = String::from_utf16_lossy(&units);
                        if ns == NAMESPACE_DOS {
                            dos.push((parent, name));
                        } else if !p.names.contains(&(parent, name.clone())) {
                            p.names.push((parent, name));
                        }
                    }
                }
            }
            ATTR_DATA if !named => {
                p.data_seen = true;
                if resident {
                    p.size = Some(u32_at(attr, 16)? as u64);
                } else if u64_at(attr, 16)? == 0 {
                    // Only the first extent carries the sizes.
                    p.size = Some(u64_at(attr, 48)?);
                }
            }
            ATTR_REPARSE => {
                let tag = value.and_then(|v| u32_at(v, 0));
                p.link = matches!(tag, Some(TAG_SYMLINK | TAG_MOUNT_POINT));
            }
            _ => {}
        }
        at += len;
    }
    // A name only DOS knows is still a name: never seen, but not worth losing.
    if p.names.is_empty() {
        p.names = dos;
    }
    Some(p)
}

/// The `$MFT`'s own extents, `(byte offset, bytes)`, and its length: from
/// its record — the first one — and, when it is in so many pieces that the
/// record holds an attribute list, from the records that list names. A large
/// system disk's MFT is like that; read from the first record alone, it was
/// refused and walked.
fn mft_extents(volume: &impl ReadAt, g: &Geometry) -> io::Result<(Vec<(u64, u64)>, u64)> {
    let mut first = vec![0u8; g.record.max(4096)];
    volume.read_at(&mut first, g.mft_at)?;
    let mut zero = first[..g.record].to_vec();
    let mut record = |n: u64, known: &[ntfs::Run]| read_record(volume, g, n, known);
    let runs = ntfs::mft_runs(&mut zero, &mut record)
        .ok_or_else(|| io::Error::other("the MFT's own places could not be followed"))?;
    // `mft_runs` has put the update sequence back.
    let size = mft_size(&zero).ok_or_else(|| io::Error::other("the MFT has no data"))?;
    let extents = runs
        .into_iter()
        .map(|(_, lcn, n)| (lcn * g.cluster, n * g.cluster))
        .collect();
    Ok((extents, size))
}

/// The MFT's length, from its first `$DATA` piece, which says it.
fn mft_size(zero: &[u8]) -> Option<u64> {
    ntfs::attributes(zero)?.into_iter().find_map(|a| {
        let first = u32_at(a, 0)? == ATTR_DATA && a[8] != 0 && a[9] == 0 && u64_at(a, 16)? == 0;
        first.then(|| u64_at(a, 48)).flatten()
    })
}

/// Record `n` of the MFT, found by the runs known so far: read by whole
/// clusters, which is what a raw volume handle accepts.
fn read_record(volume: &impl ReadAt, g: &Geometry, n: u64, known: &[ntfs::Run]) -> Option<Vec<u8>> {
    let at = n * g.record as u64;
    let (first, last) = (at / g.cluster, (at + g.record as u64 - 1) / g.cluster);
    let c = g.cluster as usize;
    let mut buf = vec![0u8; (last - first + 1) as usize * c];
    for (k, vcn) in (first..=last).enumerate() {
        let &(v, lcn, _) = known
            .iter()
            .find(|&&(v, _, len)| v <= vcn && vcn < v + len)?;
        volume
            .read_at(&mut buf[k * c..(k + 1) * c], (lcn + vcn - v) * g.cluster)
            .ok()?;
    }
    let within = (at - first * g.cluster) as usize;
    Some(buf[within..within + g.record].to_vec())
}

/// Every record of the volume, in order, handed to `each` as
/// `(record number, parsed)`. Torn and unused records are left out.
fn each_record(
    volume: &impl ReadAt,
    g: &Geometry,
    mut each: impl FnMut(u64, Parsed) -> bool,
) -> io::Result<()> {
    let (extents, size) = mft_extents(volume, g)?;
    let total = size / g.record as u64;
    let mut number = 0u64;
    let mut carry: Vec<u8> = Vec::with_capacity(CHUNK + g.record);
    let mut buf = vec![0u8; CHUNK];
    for (start, len) in extents {
        let mut done = 0u64;
        while done < len && number < total {
            let n = ((len - done) as usize).min(CHUNK);
            volume.read_at(&mut buf[..n], start + done)?;
            done += n as u64;
            carry.extend_from_slice(&buf[..n]);
            let whole = carry.len() / g.record * g.record;
            for rec in carry[..whole].chunks_exact_mut(g.record) {
                if number >= total {
                    break;
                }
                let at = number;
                number += 1;
                if !fixup(rec) {
                    continue;
                }
                if let Some(p) = parse(rec).filter(|p| p.in_use)
                    && !each(at, p)
                {
                    return Ok(());
                }
            }
            carry.drain(..whole);
        }
    }
    // The extents ran out before the records did: `$MFT`'s run list spills into
    // an extension record this does not follow. A read that stops here is
    // partial, and a partial read vouched for sweeps every row it missed — so it
    // fails, and the caller walks instead.
    if number < total {
        return Err(io::Error::other(format!(
            "the MFT's extents end at record {number} of {total}"
        )));
    }
    Ok(())
}

/// What a visitor is shown before a row is placed: enough to decide, not yet
/// the times or the size.
#[derive(Debug, Clone, Copy)]
pub struct Seen<'a> {
    /// The full path: the root as given, then `/` and each name.
    pub path: &'a str,
    pub name: &'a str,
    pub is_dir: bool,
    /// Windows' hidden attribute. A leading dot is the visitor's to judge.
    pub hidden: bool,
}

/// What becomes of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Emitted; a directory is also entered.
    Take,
    /// Not emitted, but a directory is still entered: something below it may
    /// be wanted.
    Pass,
    /// Neither emitted nor entered.
    Prune,
}

/// Times as unix seconds, from `$STANDARD_INFORMATION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Times {
    pub modified: i64,
    pub created: i64,
    pub accessed: i64,
}

/// A row, as it is handed over.
#[derive(Debug, Clone, Copy)]
pub struct Record<'a> {
    pub path: &'a str,
    pub name: &'a str,
    pub is_dir: bool,
    /// The unnamed data stream's length; zero for a directory.
    pub size: u64,
    /// None when the record carried no standard information.
    pub times: Option<Times>,
    pub hidden: bool,
    /// A symbolic link or a junction: listed, as a walk lists one, and not
    /// entered. `is_dir` is false for it.
    pub link: bool,
}

/// Where the rows go and which ones are wanted.
pub trait Visitor {
    /// Called once for each directory and file below the root, before any
    /// row of it is emitted. A file's [`Choice::Pass`] is a [`Choice::Prune`].
    fn judge(&mut self, seen: &Seen<'_>) -> Choice;

    /// One row. The root comes first; after it, a directory comes before
    /// nothing in particular — rows arrive in record order.
    fn emit(&mut self, record: Record<'_>) -> ControlFlow<()>;

    /// Asked now and then during the first pass, which emits nothing: true
    /// ends the read there.
    fn stopping(&self) -> bool {
        false
    }
}

/// What the read did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Rows emitted, the root among them.
    pub entries: u64,
    pub dirs: u64,
    /// Rows the visitor did not take.
    pub excluded: u64,
    /// The visitor stopped the read before its end.
    pub stopped: bool,
}

/// A directory, as the first pass keeps it.
struct Dir {
    parent: u64,
    name: String,
    hidden: bool,
}

/// Where a directory stands once the visitor has judged it.
#[derive(Clone)]
enum Place {
    Pruned,
    /// Not shown itself; what is below it is judged.
    Through(Arc<str>),
    Shown(Arc<str>),
}

fn times_of(t: Option<(i64, i64, i64)>) -> Option<Times> {
    t.map(|(modified, created, accessed)| Times {
        modified,
        created,
        accessed,
    })
}

/// Read the whole volume as a walk of `root` — its root directory, `C:/` —
/// would list it.
///
/// Fails before any row when the volume is not NTFS, and after some when the
/// table cannot be read to its end: a partial read is not passed off as a
/// whole one, so a caller that treats the rows as complete walks instead.
pub fn read(volume: &impl ReadAt, root: &str, visitor: &mut impl Visitor) -> io::Result<Counts> {
    let g = geometry(volume)?;

    // Pass one: directories, and the pieces of records spread over several.
    let mut dirs: HashMap<u64, Dir> = HashMap::new();
    let mut root_times = None;
    let mut ext: HashMap<u64, Parsed> = HashMap::new();
    let mut spread: Vec<(u64, Parsed)> = Vec::new();
    let mut counts = Counts::default();
    each_record(volume, &g, |n, p| {
        if n % 65_536 == 0 && visitor.stopping() {
            counts.stopped = true;
            return false;
        }
        if p.base != 0 {
            ext.entry(p.base).or_default().absorb(&p);
        } else if n == ROOT {
            root_times = p.times;
        } else if p.dir && !p.link && n >= RESERVED {
            spread.push((n, p));
        }
        true
    })?;
    if counts.stopped {
        return Ok(counts);
    }
    for (n, mut p) in spread {
        if let Some(e) = ext.get(&n) {
            p.absorb(e);
        }
        if let Some((parent, name)) = p.names.first() {
            dirs.insert(
                n,
                Dir {
                    parent: *parent,
                    name: name.clone(),
                    hidden: p.attrs & FILE_ATTRIBUTE_HIDDEN != 0,
                },
            );
        }
    }

    let mut places: HashMap<u64, Place> = HashMap::new();
    places.insert(ROOT, Place::Shown(Arc::from(root)));

    let root_name = root.trim_end_matches(['/', '\\']);
    let first = Record {
        path: root,
        name: root_name,
        is_dir: true,
        size: 0,
        times: times_of(root_times),
        hidden: false,
        link: false,
    };
    counts.entries += 1;
    counts.dirs += 1;
    if visitor.emit(first).is_break() {
        counts.stopped = true;
        return Ok(counts);
    }

    // Pass two: every row, as it comes.
    each_record(volume, &g, |n, mut p| {
        if p.base != 0 || n < RESERVED {
            return true;
        }
        if let Some(e) = ext.get(&n) {
            p.absorb(e);
        }
        let is_dir = p.dir && !p.link;
        let hidden = p.attrs & FILE_ATTRIBUTE_HIDDEN != 0;
        let mut row: Option<(Arc<str>, String)> = None;
        for (parent, name) in &p.names {
            let (Some(Place::Shown(at)) | Some(Place::Through(at))) =
                place_of(*parent, &dirs, &mut places, visitor, &mut counts)
            else {
                continue;
            };
            if is_dir {
                // A directory's own row comes from where it was placed, once.
                if let Some(Place::Shown(path)) =
                    place_of(n, &dirs, &mut places, visitor, &mut counts)
                {
                    row = Some((path, name.clone()));
                }
                break;
            }
            let path = join(&at, name);
            let seen = Seen {
                path: &path,
                name,
                is_dir: false,
                hidden,
            };
            if visitor.judge(&seen) != Choice::Take {
                counts.excluded += 1;
                continue;
            }
            counts.entries += 1;
            if visitor
                .emit(Record {
                    path: &path,
                    name,
                    is_dir: false,
                    size: p.size.unwrap_or(0),
                    times: times_of(p.times),
                    hidden,
                    link: p.link,
                })
                .is_break()
            {
                counts.stopped = true;
                return false;
            }
        }
        if let Some((path, name)) = row {
            counts.entries += 1;
            counts.dirs += 1;
            if visitor
                .emit(Record {
                    path: &path,
                    name: &name,
                    is_dir: true,
                    size: 0,
                    times: times_of(p.times),
                    hidden,
                    link: false,
                })
                .is_break()
            {
                counts.stopped = true;
                return false;
            }
        }
        true
    })?;
    Ok(counts)
}

/// Where directory `want` stands: up to the first directory already placed,
/// then back down, judging each on the way. None for one with no way up.
fn place_of(
    want: u64,
    dirs: &HashMap<u64, Dir>,
    places: &mut HashMap<u64, Place>,
    visitor: &mut impl Visitor,
    counts: &mut Counts,
) -> Option<Place> {
    let mut chain = Vec::new();
    let mut at = want;
    while !places.contains_key(&at) {
        if chain.len() > 4096 || chain.contains(&at) {
            return None;
        }
        chain.push(at);
        at = dirs.get(&at)?.parent;
    }
    for n in chain.into_iter().rev() {
        let d = &dirs[&n];
        let place = match places[&d.parent].clone() {
            Place::Pruned => Place::Pruned,
            Place::Through(parent) | Place::Shown(parent) => {
                let path: Arc<str> = Arc::from(join(&parent, &d.name));
                let choice = visitor.judge(&Seen {
                    path: &path,
                    name: &d.name,
                    is_dir: true,
                    hidden: d.hidden,
                });
                if choice != Choice::Take {
                    counts.excluded += 1;
                }
                match choice {
                    Choice::Take => Place::Shown(path),
                    Choice::Pass => Place::Through(path),
                    Choice::Prune => Place::Pruned,
                }
            }
        };
        places.insert(n, place);
    }
    places.get(&want).cloned()
}

fn join(parent: &str, name: &str) -> String {
    if parent.ends_with(['/', '\\']) {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// The volume behind a root that is a whole drive, `C:/` or `C:\`, opened for
/// reading. Refused with [`io::ErrorKind::PermissionDenied`] for a process that
/// is not an administrator, and with [`io::ErrorKind::InvalidInput`] for a root
/// that is not a drive. Whether the volume is NTFS is [`read`]'s to find.
#[cfg(windows)]
pub fn open(root: &str) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let b = root.as_bytes();
    if !(root.len() == 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not the root of a drive",
        ));
    }
    // FILE_SHARE_READ | FILE_SHARE_WRITE: the volume is in use.
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2)
        .open(format!(r"\\.\{}:", &root[..1]))
}

impl ReadAt for std::fs::File {
    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = self.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }

    /// An image, or a block device for whoever may read it.
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, offset)
    }
}

impl ReadAt for [u8] {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let at = usize::try_from(offset).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let src = self
            .get(at..at.saturating_add(buf.len()))
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

impl ReadAt for Vec<u8> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.as_slice().read_at(buf, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: usize = 1024;
    const CLUSTER: u64 = 4096;
    /// `fixup` strides: NTFS protects every 512 bytes, whatever the sector size.
    const STRIDE: usize = 512;

    fn ft(unix: i64) -> u64 {
        (unix * 10_000_000 + 116_444_736_000_000_000) as u64
    }

    /// An attribute, resident unless `runs` is given.
    fn attr(kind: u32, name: &str, value: &[u8]) -> Vec<u8> {
        let name16: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let voff = (24 + name16.len()).div_ceil(8) * 8;
        let len = (voff + value.len()).div_ceil(8) * 8;
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[9] = (name16.len() / 2) as u8;
        a[10..12].copy_from_slice(&24u16.to_le_bytes());
        a[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[20..22].copy_from_slice(&(voff as u16).to_le_bytes());
        a[24..24 + name16.len()].copy_from_slice(&name16);
        a[voff..voff + value.len()].copy_from_slice(value);
        a
    }

    fn nonresident_data(size: u64, runs: &[u8]) -> Vec<u8> {
        let len = (64 + runs.len()).div_ceil(8) * 8;
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[8] = 1;
        a[32..34].copy_from_slice(&64u16.to_le_bytes());
        a[40..48].copy_from_slice(&size.to_le_bytes());
        a[48..56].copy_from_slice(&size.to_le_bytes());
        a[64..64 + runs.len()].copy_from_slice(runs);
        a
    }

    fn standard(mtime: i64, attrs: u32) -> Vec<u8> {
        let mut v = vec![0u8; 48];
        v[0..8].copy_from_slice(&ft(mtime - 100).to_le_bytes());
        v[8..16].copy_from_slice(&ft(mtime).to_le_bytes());
        v[24..32].copy_from_slice(&ft(mtime + 5).to_le_bytes());
        v[32..36].copy_from_slice(&attrs.to_le_bytes());
        attr(ATTR_STANDARD, "", &v)
    }

    fn file_name(parent: u64, name: &str, ns: u8) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut v = vec![0u8; 66 + units.len()];
        v[0..8].copy_from_slice(&(parent | (1 << 48)).to_le_bytes());
        v[64] = (units.len() / 2) as u8;
        v[65] = ns;
        v[66..].copy_from_slice(&units);
        attr(ATTR_FILE_NAME, "", &v)
    }

    /// A record with its update sequence applied, as on disk.
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; RECORD];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&48u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // check value + 2 strides
        r[20..22].copy_from_slice(&56u16.to_le_bytes());
        r[22..24].copy_from_slice(&flags.to_le_bytes());
        r[32..40].copy_from_slice(&base.to_le_bytes());
        let mut at = 56;
        for a in attrs {
            r[at..at + a.len()].copy_from_slice(a);
            at += a.len();
        }
        r[at..at + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        at += 8;
        r[24..28].copy_from_slice(&(at as u32).to_le_bytes());
        // The check value goes over the last two bytes of each stride.
        let check = [0x2A, 0x00];
        r[48..50].copy_from_slice(&check);
        for i in 1..3 {
            let end = i * STRIDE - 2;
            let kept = [r[end], r[end + 1]];
            r[48 + i * 2..50 + i * 2].copy_from_slice(&kept);
            r[end..end + 2].copy_from_slice(&check);
        }
        r
    }

    const IN_USE: u16 = 1;
    const DIR: u16 = 3;

    /// A volume: a boot sector, and an MFT in two extents so a run list and a
    /// split are both read. Records by number; missing ones are empty.
    fn volume(records: &[(u64, Vec<u8>)]) -> Vec<u8> {
        volume_listing(records, true)
    }

    /// Clusters an extent of the test MFT holds: 32 records.
    const HALF: u64 = 32 / (CLUSTER / RECORD as u64);

    /// The same volume, its run list naming the second extent or not: without
    /// it the records end before the `$MFT`'s size says they do.
    fn volume_listing(records: &[(u64, Vec<u8>)], both: bool) -> Vec<u8> {
        let mut runs = vec![0x11, HALF as u8, 16];
        if both {
            runs.extend([0x11, HALF as u8, 24]); // +24 from 16 → 40
        }
        runs.push(0);
        let zero = record(
            IN_USE,
            0,
            &[
                standard(0, 0),
                file_name(ROOT, "$MFT", 3),
                nonresident_data(64 * RECORD as u64, &runs),
            ],
        );
        image(zero, records)
    }

    /// A boot sector and an MFT of 64 records, `zero` the first: records
    /// 0..32 at cluster 16, 32..64 at cluster 40.
    fn image(mut zero: Vec<u8>, records: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let count = 64u64;
        let mut mft = vec![0u8; (count as usize) * RECORD];
        mft[..RECORD].swap_with_slice(&mut zero);
        for (n, r) in records {
            let at = *n as usize * RECORD;
            mft[at..at + RECORD].copy_from_slice(r);
        }
        let mut img = vec![0u8; 60 * CLUSTER as usize];
        img[3..11].copy_from_slice(b"NTFS    ");
        img[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        img[0x0D] = 8;
        img[0x30..0x38].copy_from_slice(&16u64.to_le_bytes());
        img[0x40] = (-10i8) as u8; // 2^10 = 1024
        let split = 32 * RECORD;
        img[16 * CLUSTER as usize..16 * CLUSTER as usize + split].copy_from_slice(&mft[..split]);
        img[40 * CLUSTER as usize..40 * CLUSTER as usize + split].copy_from_slice(&mft[split..]);
        img
    }
    fn sample() -> Vec<u8> {
        let t = 1_700_000_000;
        volume(&[
            (
                ROOT,
                record(DIR, 0, &[standard(t, 0), file_name(ROOT, ".", 3)]),
            ),
            (
                24,
                record(
                    DIR,
                    0,
                    &[
                        standard(t, 0),
                        file_name(ROOT, "Users", 1),
                        file_name(ROOT, "USERS~1", 2),
                    ],
                ),
            ),
            (
                25,
                record(DIR, 0, &[standard(t, 0), file_name(24, "hasan", 3)]),
            ),
            (
                26,
                record(
                    IN_USE,
                    0,
                    &[
                        standard(t + 1, 0),
                        file_name(25, "rapor.pdf", 3),
                        attr(ATTR_DATA, "", &[7u8; 300]),
                    ],
                ),
            ),
            // A large file, its data elsewhere; and a second name for it.
            (
                27,
                record(
                    IN_USE,
                    0,
                    &[
                        standard(t + 2, 0),
                        file_name(25, "büyük.iso", 1),
                        file_name(ROOT, "link.iso", 1),
                        nonresident_data(5_000_000_000, &[0x11, 1, 50, 0]),
                    ],
                ),
            ),
            // Deleted: not in use.
            (
                28,
                record(0, 0, &[standard(t, 0), file_name(25, "silinmiş.txt", 3)]),
            ),
            // A junction: shown, not entered.
            (
                29,
                record(
                    DIR,
                    0,
                    &[
                        standard(t, 0),
                        file_name(ROOT, "Documents and Settings", 3),
                        attr(ATTR_REPARSE, "", &TAG_MOUNT_POINT.to_le_bytes()),
                    ],
                ),
            ),
            // Excluded by the rules below, with something inside.
            (
                30,
                record(DIR, 0, &[standard(t, 0), file_name(ROOT, "Windows", 3)]),
            ),
            (
                31,
                record(
                    IN_USE,
                    0,
                    &[standard(t, 0), file_name(30, "explorer.exe", 3)],
                ),
            ),
            // Hidden.
            (
                32,
                record(
                    IN_USE,
                    0,
                    &[
                        standard(t, FILE_ATTRIBUTE_HIDDEN),
                        file_name(ROOT, "pagefile.sys", 3),
                    ],
                ),
            ),
            // A record whose name lives in an extension record.
            (
                33,
                record(IN_USE, 0, &[standard(t, 0), attr(ATTR_DATA, "", b"abc")]),
            ),
            (40, record(IN_USE, 33, &[file_name(25, "parçalı.txt", 3)])),
            // A reserved record nobody lists.
            (
                11,
                record(DIR, 0, &[standard(t, 0), file_name(ROOT, "$Extend", 3)]),
            ),
        ])
    }

    /// Takes everything but what `out` names (pruned) and `through` names
    /// (passed), and hidden files unless `hidden`.
    #[derive(Default)]
    struct Rows {
        rows: Vec<(String, bool, u64, Option<Times>)>,
        out: Vec<&'static str>,
        through: Vec<&'static str>,
        hide: bool,
        stop_at_once: bool,
        stop_after: Option<usize>,
    }

    impl Visitor for Rows {
        fn judge(&mut self, seen: &Seen<'_>) -> Choice {
            if self.out.contains(&seen.path) || (self.hide && seen.hidden) {
                Choice::Prune
            } else if self.through.contains(&seen.path) {
                Choice::Pass
            } else {
                Choice::Take
            }
        }
        fn emit(&mut self, r: Record<'_>) -> ControlFlow<()> {
            self.rows
                .push((r.path.to_owned(), r.is_dir, r.size, r.times));
            match self.stop_after {
                Some(n) if self.rows.len() >= n => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
        fn stopping(&self) -> bool {
            self.stop_at_once
        }
    }

    fn rows(img: &Vec<u8>, mut v: Rows) -> (Vec<(String, bool, u64)>, Counts) {
        let counts = read(img, "C:/", &mut v).expect("a read");
        let mut out: Vec<_> = v.rows.into_iter().map(|r| (r.0, r.1, r.2)).collect();
        out.sort();
        (out, counts)
    }

    #[test]
    fn a_volume_reads_as_a_walk_would_list_it() {
        let (got, counts) = rows(&sample(), Rows::default());
        let want: Vec<(String, bool, u64)> = vec![
            ("C:/".into(), true, 0),
            ("C:/Documents and Settings".into(), false, 0),
            ("C:/Users".into(), true, 0),
            ("C:/Users/hasan".into(), true, 0),
            ("C:/Users/hasan/büyük.iso".into(), false, 5_000_000_000),
            ("C:/Users/hasan/parçalı.txt".into(), false, 3),
            ("C:/Users/hasan/rapor.pdf".into(), false, 300),
            ("C:/Windows".into(), true, 0),
            ("C:/Windows/explorer.exe".into(), false, 0),
            ("C:/link.iso".into(), false, 5_000_000_000),
            ("C:/pagefile.sys".into(), false, 0),
        ];
        assert_eq!(got, want);
        assert_eq!(counts.entries, want.len() as u64);
        assert_eq!(counts.dirs, 4);
        assert_eq!(counts.excluded, 0);
    }

    #[test]
    fn a_pruned_directory_hides_all_below_it_and_hidden_files_can_be_left_out() {
        let v = Rows {
            out: vec!["C:/Windows"],
            hide: true,
            ..Rows::default()
        };
        let (got, counts) = rows(&sample(), v);
        let paths: Vec<&str> = got.iter().map(|r| r.0.as_str()).collect();
        assert!(
            !paths.iter().any(|p| p.starts_with("C:/Windows")),
            "{paths:?}"
        );
        assert!(!paths.contains(&"C:/pagefile.sys"));
        assert!(paths.contains(&"C:/Users/hasan/rapor.pdf"));
        assert_eq!(counts.excluded, 2);
    }

    #[test]
    fn a_passed_directory_is_not_listed_but_what_is_below_it_is() {
        let v = Rows {
            through: vec!["C:/Users"],
            ..Rows::default()
        };
        let (got, _) = rows(&sample(), v);
        let paths: Vec<&str> = got.iter().map(|r| r.0.as_str()).collect();
        assert!(!paths.contains(&"C:/Users"), "{paths:?}");
        assert!(paths.contains(&"C:/Users/hasan"));
        assert!(paths.contains(&"C:/Users/hasan/rapor.pdf"));
    }

    #[test]
    fn times_come_from_the_standard_information() {
        let mut v = Rows::default();
        read(&sample(), "C:/", &mut v).expect("a read");
        let pdf = v
            .rows
            .iter()
            .find(|r| r.0.ends_with("rapor.pdf"))
            .expect("the pdf");
        assert_eq!(
            pdf.3,
            Some(Times {
                modified: 1_700_000_001,
                created: 1_700_000_001 - 100,
                accessed: 1_700_000_001 + 5,
            })
        );
    }

    #[test]
    fn a_stop_is_heard_before_any_row() {
        let mut v = Rows {
            stop_at_once: true,
            ..Rows::default()
        };
        let counts = read(&sample(), "C:/", &mut v).expect("a read");
        assert!(counts.stopped);
        assert!(v.rows.is_empty());
    }

    #[test]
    fn a_visitor_that_breaks_gets_no_more_rows() {
        let mut v = Rows {
            stop_after: Some(3),
            ..Rows::default()
        };
        let counts = read(&sample(), "C:/", &mut v).expect("a read");
        assert!(counts.stopped);
        assert_eq!(v.rows.len(), 3);
        assert_eq!(counts.entries, 3);
    }

    #[test]
    fn a_torn_record_is_left_out() {
        let mut r = record(IN_USE, 0, &[standard(0, 0), file_name(ROOT, "x", 3)]);
        assert!(fixup(&mut r.clone()));
        r[STRIDE - 2] ^= 0xFF;
        assert!(!fixup(&mut r));
    }

    #[test]
    fn an_mft_whose_places_spill_into_another_record_is_read_whole() {
        let t = 1_700_000_000;
        // Record 0 names the first extent, and a list naming record 3 for the rest.
        let mut entry = vec![0u8; 0x20];
        entry[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        entry[4..6].copy_from_slice(&0x20u16.to_le_bytes());
        entry[0x08..0x10].copy_from_slice(&HALF.to_le_bytes());
        entry[0x10..0x18].copy_from_slice(&(3u64 | 1 << 48).to_le_bytes());
        let zero = record(
            IN_USE,
            0,
            &[
                standard(0, 0),
                attr(0x20, "", &entry),
                file_name(ROOT, "$MFT", 3),
                nonresident_data(64 * RECORD as u64, &[0x11, HALF as u8, 16, 0]),
            ],
        );
        // Record 3: the second extent, at cluster 40, from where the first ends.
        let mut rest = nonresident_data(64 * RECORD as u64, &[0x11, HALF as u8, 40, 0]);
        rest[16..24].copy_from_slice(&HALF.to_le_bytes());
        let recs = [
            (3, record(IN_USE, 0, &[rest])),
            (
                ROOT,
                record(DIR, 0, &[standard(t, 0), file_name(ROOT, ".", 3)]),
            ),
            // In the second extent: listed only if the spill was followed.
            (
                40,
                record(IN_USE, 0, &[standard(t, 0), file_name(ROOT, "late.txt", 1)]),
            ),
        ];
        let (got, _) = rows(&image(zero, &recs), Rows::default());
        let paths: Vec<&str> = got.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(paths, ["C:/", "C:/late.txt"]);
    }

    #[test]
    fn an_mft_whose_extents_end_early_is_not_read_as_whole() {
        let t = 1_700_000_000;
        let recs = [(
            ROOT,
            record(DIR, 0, &[standard(t, 0), file_name(ROOT, ".", 3)]),
        )];
        let partial = volume_listing(&recs, false);
        assert!(
            read(&partial, "C:/", &mut Rows::default()).is_err(),
            "a partial read must fail, so the caller walks"
        );
        let whole = volume_listing(&recs, true);
        assert!(read(&whole, "C:/", &mut Rows::default()).is_ok());
    }

    #[test]
    fn not_ntfs_is_refused() {
        assert!(read(&vec![0u8; 8192], "C:/", &mut Rows::default()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_image_in_a_file_reads_as_the_same_image_in_memory() {
        use std::io::Write;
        let img = sample();
        let mut file = tempfile::tempfile().expect("a file");
        file.write_all(&img).expect("written");
        let mut v = Rows::default();
        read(&file, "C:/", &mut v).expect("a read");
        let (want, _) = rows(&img, Rows::default());
        let mut got: Vec<_> = v.rows.into_iter().map(|r| (r.0, r.1, r.2)).collect();
        got.sort();
        assert_eq!(got, want);
    }
}
