//! Damaged-clip detection without decoding. An interrupted recording
//! (battery pulled, card full, recorder crash) usually leaves an MP4/MOV
//! whose index (`moov`) was never written, or a file shorter than its own
//! structure says. Both are found by walking the ISO-BMFF box structure,
//! which needs only a few small reads per file.
//!
//! Detection is the point: a DIT who learns about a broken clip while the
//! card is still in the reader can keep the card, tell the camera team, and
//! let the camera (Sony bodies repair `.RSV` recordings when the card is
//! reinserted) or a repair tool work on an untouched original.

use crate::report;
use crate::scan::{self, SourceFile, ext_lower};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Containers walked box by box (ISO base media file format / QuickTime).
const BMFF_EXT: &[&str] = &["mp4", "mov", "m4v", "m4a", "3gp", "insv"];
/// The index of a long clip is a few MB; anything far larger is not read.
const MAX_MOOV: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    /// The clip file has no data at all.
    Empty,
    /// No index: the recording was interrupted; players cannot open it.
    NoIndex,
    /// The file is shorter than its structure says (cut off).
    Truncated,
    /// The file does not start like an MP4/MOV.
    NotContainer,
    /// A Sony recording-in-progress file (`.RSV`) left by an interrupted take.
    Leftover,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaIssue {
    /// Path on the card.
    pub rel: String,
    /// Path inside the roll folder (differs when renamed).
    pub dest_rel: String,
    pub kind: IssueKind,
    pub detail: String,
}

impl MediaIssue {
    fn new(f: &SourceFile, kind: IssueKind, detail: String) -> MediaIssue {
        MediaIssue { rel: f.rel.clone(), dest_rel: f.dest_rel().to_string(), kind, detail }
    }

    /// One line for logs, warnings and reports.
    pub fn line(&self) -> String {
        format!("{}: {}", scan::file_name(&self.dest_rel), self.detail)
    }
}

pub fn is_bmff(rel: &str) -> bool {
    BMFF_EXT.contains(&ext_lower(rel).as_str())
}

/// Problems visible from the file list alone (used at preflight, on the card,
/// without reading any file).
pub fn card_level_issues(files: &[SourceFile]) -> Vec<MediaIssue> {
    let mut out = Vec::new();
    for f in files {
        if ext_lower(&f.rel) == "rsv" {
            out.push(MediaIssue::new(
                f,
                IssueKind::Leftover,
                l!(
                    "unfinished Sony recording (.RSV): a take was interrupted",
                    "bản ghi Sony dở dang (.RSV): một lần quay bị ngắt giữa chừng"
                ),
            ));
        } else if f.size == 0 && report::is_clip(&f.rel) {
            out.push(MediaIssue::new(f, IssueKind::Empty, l!("empty clip (0 bytes)", "clip rỗng (0 byte)")));
        }
    }
    out
}

fn kind_detail(kind: IssueKind, fragmented: bool) -> String {
    match kind {
        IssueKind::Empty => l!("empty clip (0 bytes)", "clip rỗng (0 byte)"),
        IssueKind::NoIndex => l!(
            "no index (moov): the recording was interrupted and the clip will not play",
            "thiếu chỉ mục (moov): bản ghi bị ngắt, clip sẽ không phát được"
        ),
        IssueKind::Truncated if fragmented => l!(
            "the end of the clip is cut off; it plays up to the cut",
            "phần cuối clip bị cắt; clip chỉ phát được đến đoạn bị cắt"
        ),
        IssueKind::Truncated => l!(
            "the file is shorter than its structure says: data is missing",
            "file ngắn hơn cấu trúc của nó: bị thiếu dữ liệu"
        ),
        IssueKind::NotContainer => l!("not a valid MP4/MOV file", "không phải file MP4/MOV hợp lệ"),
        IssueKind::Leftover => l!("unfinished recording", "bản ghi dở dang"),
    }
}

fn read_at(f: &mut File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(buf)
}

fn plausible_type(t: &[u8]) -> bool {
    t.iter().all(|b| b.is_ascii_alphanumeric() || *b == b' ' || *b == b'-' || *b == b'_' || *b == 0xA9)
}

/// Largest chunk offset listed in the sample tables of a `moov` payload.
fn max_chunk_offset(moov: &[u8]) -> Option<u64> {
    fn walk(data: &[u8], depth: usize, best: &mut Option<u64>) {
        let mut off = 0usize;
        while off + 8 <= data.len() {
            let size32 = u32::from_be_bytes(data[off..off + 4].try_into().unwrap()) as usize;
            let typ = &data[off + 4..off + 8];
            let (hdr, size) = match size32 {
                0 => (8, data.len() - off),
                1 if off + 16 <= data.len() => (16, u64::from_be_bytes(data[off + 8..off + 16].try_into().unwrap()) as usize),
                n => (8, n),
            };
            if size < hdr || size > data.len() - off {
                return;
            }
            let body = &data[off + hdr..off + size];
            match typ {
                b"trak" | b"mdia" | b"minf" | b"stbl" if depth < 6 => walk(body, depth + 1, best),
                b"stco" | b"co64" if body.len() >= 8 => {
                    let n = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
                    let w = if typ == b"co64" { 8 } else { 4 };
                    let entries = &body[8..];
                    for i in 0..n.min(entries.len() / w) {
                        let e = &entries[i * w..i * w + w];
                        let v = if w == 8 { u64::from_be_bytes(e.try_into().unwrap()) } else { u32::from_be_bytes(e.try_into().unwrap()) as u64 };
                        *best = Some(best.map_or(v, |b: u64| b.max(v)));
                    }
                }
                _ => {}
            }
            off += size;
        }
    }
    let mut best = None;
    walk(moov, 0, &mut best);
    best
}

/// Walk the top-level boxes of an MP4/MOV. `None` means it looks intact.
pub fn check_bmff(path: &Path) -> io::Result<Option<(IssueKind, String)>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(Some((IssueKind::Empty, kind_detail(IssueKind::Empty, false))));
    }
    let mut off = 0u64;
    let mut moov: Option<(u64, u64)> = None;
    let mut fragmented = false;
    let mut cut = false;
    let mut boxes = 0u32;
    while off < len {
        if len - off < 8 {
            cut = true;
            break;
        }
        let mut h = [0u8; 8];
        read_at(&mut f, off, &mut h)?;
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let typ = [h[4], h[5], h[6], h[7]];
        if !plausible_type(&typ) {
            if off == 0 {
                return Ok(Some((IssueKind::NotContainer, kind_detail(IssueKind::NotContainer, false))));
            }
            // Garbage after the last box: an interrupted write. Harmless if
            // the index was written before it.
            cut = moov.is_none();
            break;
        }
        let (hdr, size) = match size32 {
            0 => (8u64, len - off),
            1 => {
                if len - off < 16 {
                    cut = true;
                    break;
                }
                let mut l = [0u8; 8];
                read_at(&mut f, off + 8, &mut l)?;
                (16u64, u64::from_be_bytes(l))
            }
            n => (8u64, n as u64),
        };
        if size < hdr {
            if off == 0 {
                return Ok(Some((IssueKind::NotContainer, kind_detail(IssueKind::NotContainer, false))));
            }
            cut = moov.is_none();
            break;
        }
        match &typ {
            b"moov" => moov = Some((off + hdr, size - hdr)),
            b"moof" => fragmented = true,
            _ => {}
        }
        if size > len - off {
            cut = true;
            if &typ == b"moov" {
                moov = None;
            }
            break;
        }
        off += size;
        boxes += 1;
        if boxes > 1_000_000 {
            break;
        }
    }
    let Some((start, msize)) = moov else {
        return Ok(Some((IssueKind::NoIndex, kind_detail(IssueKind::NoIndex, false))));
    };
    if cut {
        return Ok(Some((IssueKind::Truncated, kind_detail(IssueKind::Truncated, fragmented))));
    }
    if msize <= MAX_MOOV {
        let mut data = vec![0u8; msize as usize];
        read_at(&mut f, start, &mut data)?;
        if let Some(max) = max_chunk_offset(&data)
            && max >= len
        {
            return Ok(Some((IssueKind::Truncated, kind_detail(IssueKind::Truncated, false))));
        }
    }
    Ok(None)
}

/// Check one copied file (read from `path`, reported as `f`).
pub fn check_file(path: &Path, f: &SourceFile) -> io::Result<Option<MediaIssue>> {
    if !is_bmff(&f.rel) {
        if f.size == 0 && report::is_clip(&f.rel) {
            return Ok(Some(MediaIssue::new(f, IssueKind::Empty, kind_detail(IssueKind::Empty, false))));
        }
        return Ok(None);
    }
    Ok(check_bmff(path)?.map(|(kind, detail)| MediaIssue::new(f, kind, detail)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        v
    }

    fn stco(offsets: &[u32]) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for o in offsets {
            b.extend_from_slice(&o.to_be_bytes());
        }
        bx(b"stco", &b)
    }

    fn moov(offsets: &[u32]) -> Vec<u8> {
        let stbl = bx(b"stbl", &stco(offsets));
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &minf);
        let trak = bx(b"trak", &mdia);
        bx(b"moov", &[bx(b"mvhd", &[0; 100]), trak].concat())
    }

    fn ftyp() -> Vec<u8> {
        bx(b"ftyp", b"isom\0\0\0\0isomavc1")
    }

    fn write(dir: &Path, name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }

    fn kind(p: &Path) -> Option<IssueKind> {
        check_bmff(p).unwrap().map(|(k, _)| k)
    }

    #[test]
    fn intact_files_pass() {
        let d = tempfile::tempdir().unwrap();
        // moov at the end (camera style): mdat at 32, chunks inside it.
        let head = [ftyp(), bx(b"mdat", &[7u8; 1000])].concat();
        let ok = [head.clone(), moov(&[40, 500])].concat();
        assert_eq!(kind(&write(d.path(), "end.mp4", &ok)), None);
        // moov first (fast start), mdat to end of file with size 0.
        let mv = moov(&[400]);
        let mut fast = [ftyp(), mv].concat();
        fast.extend_from_slice(&0u32.to_be_bytes());
        fast.extend_from_slice(b"mdat");
        fast.extend_from_slice(&[1u8; 600]);
        assert_eq!(kind(&write(d.path(), "fast.mov", &fast)), None);
    }

    #[test]
    fn interrupted_recording_has_no_index() {
        let d = tempfile::tempdir().unwrap();
        // Recorder pre-sized mdat but died before writing moov.
        let mut data = ftyp();
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(b"mdat");
        data.extend_from_slice(&[3u8; 5000]);
        assert_eq!(kind(&write(d.path(), "C0012.MP4", &data)), Some(IssueKind::NoIndex));
        // mdat declared bigger than what was written, no moov.
        let mut cut = ftyp();
        cut.extend_from_slice(&100_000u32.to_be_bytes());
        cut.extend_from_slice(b"mdat");
        cut.extend_from_slice(&[3u8; 5000]);
        assert_eq!(kind(&write(d.path(), "cut.mp4", &cut)), Some(IssueKind::NoIndex));
    }

    #[test]
    fn truncated_copies_and_bad_offsets() {
        let d = tempfile::tempdir().unwrap();
        let full = [ftyp(), moov(&[400, 900]), bx(b"mdat", &[5u8; 1000])].concat();
        let cut = &full[..full.len() - 300];
        assert_eq!(kind(&write(d.path(), "t.mp4", cut)), Some(IssueKind::Truncated));
        // Index pointing past the end of the file.
        let bad = [ftyp(), bx(b"mdat", &[5u8; 100]), moov(&[50, 99_999])].concat();
        assert_eq!(kind(&write(d.path(), "o.mp4", &bad)), Some(IssueKind::Truncated));
    }

    #[test]
    fn absurd_box_sizes_do_not_overflow() {
        let d = tempfile::tempdir().unwrap();
        // A 64-bit child box size close to u64::MAX inside moov.
        let mut evil = 1u32.to_be_bytes().to_vec();
        evil.extend_from_slice(b"trak");
        evil.extend_from_slice(&(u64::MAX - 4).to_be_bytes());
        let body = [bx(b"mvhd", &[0; 100]), evil].concat();
        let data = [ftyp(), bx(b"mdat", &[5u8; 100]), bx(b"moov", &body)].concat();
        assert_eq!(kind(&write(d.path(), "x.mp4", &data)), None);
    }

    #[test]
    fn junk_and_empty_files() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(kind(&write(d.path(), "e.mp4", b"")), Some(IssueKind::Empty));
        assert_eq!(kind(&write(d.path(), "j.mp4", &[0xFFu8; 64])), Some(IssueKind::NotContainer));
    }

    #[test]
    fn card_level_rsv_and_empty_clips() {
        let f = |rel: &str, size: u64| SourceFile { rel: rel.into(), size, mtime: UNIX_EPOCH, atime: UNIX_EPOCH, dest: None };
        let issues = card_level_issues(&[
            f("PRIVATE/M4ROOT/CLIP/C0007.RSV", 9_000),
            f("PRIVATE/M4ROOT/CLIP/C0008.MP4", 0),
            f("PRIVATE/M4ROOT/STATUS.BIN", 0),
            f("PRIVATE/M4ROOT/CLIP/C0009.MP4", 10),
        ]);
        let kinds: Vec<IssueKind> = issues.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, vec![IssueKind::Leftover, IssueKind::Empty]);
    }
}
