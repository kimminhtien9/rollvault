//! Re-verify a folder against its ASC MHL history (e.g. a NAS copy after a
//! remount, or an archive drive months later). Every recorded file is read
//! back cold and compared; the result is appended as a new `in-place`
//! generation with `verified` / `failed` actions.

use crate::ascmhl::{self, Action, CreatorInfo, FileRecord, Generation, Process, between, unescape_xml};
use crate::darwin_io::AlignedBuf;
use crate::hashing::HashAlgo;
use crate::transfer::{DEFAULT_CHUNK, cold_hash_file_tracked, describe_io};
use crate::util::{Busy, is_safe_rel};
use chrono::Local;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq)]
pub struct RecordedHash {
    pub rel: String,
    pub size: Option<u64>,
    pub algo: HashAlgo,
    pub hash: String,
}

/// File hashes recorded in one ASC MHL manifest (directory hashes ignored).
pub fn read_manifest(path: &Path) -> std::io::Result<Vec<RecordedHash>> {
    let xml = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for block in xml.split("<hash>").skip(1) {
        let Some(end) = block.find("</hash>") else { continue };
        let block = &block[..end];
        let Some(ps) = block.find("<path") else { continue };
        let Some(pe) = block[ps..].find('>') else { continue };
        let tag = &block[ps..ps + pe];
        let Some(close) = block.find("</path>") else { continue };
        let Some(rel) = block.get(ps + pe + 1..close) else { continue };
        let rel = unescape_xml(rel.trim());
        let size = between(tag, "size=\"", "\"").and_then(|s| s.parse().ok());
        for algo in HashAlgo::ALL {
            let open = format!("<{}", algo.ascmhl_name());
            let mut search = &block[close..];
            while let Some(i) = search.find(&open) {
                let rest = &search[i + open.len()..];
                // Avoid matching "<xxh3" inside "<xxh128".
                if rest.starts_with([' ', '>']) {
                    let close_tag = format!("</{}>", algo.ascmhl_name());
                    if let Some(value) = between(rest, ">", &close_tag) {
                        out.push(RecordedHash { rel: rel.clone(), size, algo, hash: value.trim().to_lowercase() });
                    }
                    break;
                }
                search = rest;
            }
        }
    }
    Ok(out)
}

/// Latest known hash per file across all generations of the history.
pub fn recorded_hashes(root: &Path) -> Result<BTreeMap<String, RecordedHash>, String> {
    let dir = root.join(ascmhl::ASCMHL_DIR);
    let chain = ascmhl::read_chain(&dir).map_err(|e| e.to_string())?;
    if chain.is_empty() {
        return Err(l!("{} has no ASC MHL history", "{} không có lịch sử ASC MHL", root.display()));
    }
    let mut map = BTreeMap::new();
    let mut ordered = chain.clone();
    ordered.sort_by_key(|e| e.sequence);
    for e in ordered {
        let p = dir.join(&e.path);
        let actual = crate::hashing::c4_of_file(&p).map_err(|err| l!("Cannot read {}: {}", "Không đọc được {}: {}", e.path, err))?;
        if actual != e.c4 {
            return Err(l!("Manifest {} was modified (C4 does not match the chain)", "Manifest {} đã bị sửa (C4 không khớp chain)", e.path));
        }
        for h in read_manifest(&p).map_err(|err| err.to_string())? {
            // The history comes from a drive: never follow it out of the roll.
            if !is_safe_rel(&h.rel) {
                return Err(l!("Manifest {} has an invalid path: {}", "Manifest {} có đường dẫn không hợp lệ: {}", e.path, h.rel));
            }
            map.insert(h.rel.clone(), h);
        }
    }
    Ok(map)
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VerifyOutcome {
    pub root: String,
    pub files_checked: usize,
    pub verified: usize,
    pub failed: Vec<String>,
    pub missing: Vec<String>,
    pub unrecorded: Vec<String>,
    pub manifest: Option<String>,
    pub cancelled: bool,
}

impl VerifyOutcome {
    pub fn ok(&self) -> bool {
        !self.cancelled && self.failed.is_empty() && self.missing.is_empty()
    }
}

#[derive(Default)]
pub struct VerifyProgress {
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub current: std::sync::Mutex<String>,
}

/// Re-hash every recorded file, append a generation, report differences.
pub fn verify_folder(
    root: &Path,
    tool_version: &str,
    author: &str,
    cancel: &AtomicBool,
    progress: &VerifyProgress,
) -> Result<VerifyOutcome, String> {
    verify_folder_tracked(root, tool_version, author, cancel, progress, &Busy::default())
}

/// [`verify_folder`] that marks every blocking call in `busy`, so a
/// supervisor can give up on a hung drive.
pub(crate) fn verify_folder_tracked(
    root: &Path,
    tool_version: &str,
    author: &str,
    cancel: &AtomicBool,
    progress: &VerifyProgress,
    busy: &Busy,
) -> Result<VerifyOutcome, String> {
    let recorded = {
        let _g = busy.enter();
        recorded_hashes(root)?
    };
    let mut out = VerifyOutcome { root: root.display().to_string(), ..Default::default() };
    let total: u64 = recorded.values().filter_map(|r| r.size).sum();
    progress.bytes_total.store(total, Ordering::Relaxed);

    let mut records: Vec<FileRecord> = Vec::new();
    let mut algo_used: Option<HashAlgo> = None;
    let mut buf = AlignedBuf::new(DEFAULT_CHUNK);
    for (rel, rec) in &recorded {
        if cancel.load(Ordering::Relaxed) {
            out.cancelled = true;
            return Ok(out);
        }
        if let Ok(mut c) = progress.current.lock() {
            c.clone_from(rel);
        }
        let path = root.join(rel);
        let md = {
            let _g = busy.enter();
            std::fs::symlink_metadata(&path)
        };
        let md = match md {
            Ok(m) if m.is_file() => m,
            // A symlink or folder in place of the file is not the footage.
            _ => {
                out.missing.push(rel.clone());
                continue;
            }
        };
        out.files_checked += 1;
        match cold_hash_file_tracked(&path, rec.algo, &mut buf, Some(&progress.bytes_done), cancel, Some(busy)) {
            Ok((h, size)) => {
                let good = h == rec.hash && rec.size.is_none_or(|s| s == size);
                if good {
                    out.verified += 1;
                } else {
                    out.failed.push(format!("{rel}: {} ≠ {}", h, rec.hash));
                }
                if algo_used.is_none_or(|a| a == rec.algo) {
                    algo_used = Some(rec.algo);
                    records.push(FileRecord {
                        rel: rel.clone(),
                        size,
                        mtime: md.modified().unwrap_or(UNIX_EPOCH),
                        hash: h,
                        action: if good { Action::Verified } else { Action::Failed },
                        hash_date: Local::now(),
                    });
                }
            }
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    out.cancelled = true;
                    return Ok(out);
                }
                out.failed.push(l!("{}: unreadable ({})", "{}: không đọc được ({})", rel, describe_io(&e)));
            }
        }
        progress.files_done.fetch_add(1, Ordering::Relaxed);
    }

    // Completeness: files on disk that the history does not know about.
    let known: BTreeSet<&String> = recorded.keys().collect();
    let mut dirs: Vec<(String, SystemTime)> = Vec::new();
    let mut walk = walkdir::WalkDir::new(root).min_depth(1).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(n == ascmhl::ASCMHL_DIR && e.depth() == 1)
    });
    loop {
        if cancel.load(Ordering::Relaxed) {
            out.cancelled = true;
            return Ok(out);
        }
        let _g = busy.enter();
        let Some(e) = walk.next() else { break };
        let Ok(e) = e else { continue };
        let Ok(rel) = e.path().strip_prefix(root) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if ascmhl::is_ignored(&rel) {
            continue;
        }
        if e.file_type().is_dir() {
            dirs.push((rel, e.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH)));
        } else if e.file_type().is_file() && !known.contains(&rel) {
            out.unrecorded.push(rel);
        }
    }

    if let Some(algo) = algo_used {
        let creator = CreatorInfo {
            hostname: ascmhl::hostname(),
            tool_name: crate::job::TOOL_NAME.into(),
            tool_version: tool_version.into(),
            author_name: Some(author.to_string()).filter(|a| !a.is_empty()),
            author_role: Some("DIT".into()),
            location: None,
            comment: Some(format!(
                "Re-verify: {} verified, {} failed, {} missing",
                out.verified,
                out.failed.len(),
                out.missing.len()
            )),
        };
        let ignore = ascmhl::default_ignore_patterns();
        let generation = Generation {
            root,
            algo,
            process: Process::InPlace,
            creator: &creator,
            files: &records,
            dirs: &dirs,
            ignore: &ignore,
            created: Local::now(),
        };
        let written = {
            let _g = busy.enter();
            ascmhl::write_generation(&generation)
        };
        match written {
            Ok(p) => out.manifest = Some(p.display().to_string()),
            Err(e) => out.failed.push(l!("Cannot write the new generation: {}", "Không ghi được generation mới: {}", describe_io(&e))),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ascmhl::ChainEntry;

    fn manifest(rel: &str) -> String {
        format!("<hashlist><hashes><hash><path size=\"5\">{rel}</path><xxh64 action=\"original\">26C7827D889F6DA3</xxh64></hash></hashes></hashlist>")
    }

    /// A roll folder whose chain (with a valid C4) points at this manifest.
    fn roll_with(xml: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(ascmhl::ASCMHL_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001_x.mhl"), xml).unwrap();
        let entry = ChainEntry { sequence: 1, path: "0001_x.mhl".into(), c4: crate::hashing::c4_of_bytes(xml.as_bytes()) };
        std::fs::write(dir.join(ascmhl::CHAIN_FILE), ascmhl::render_chain(&[entry])).unwrap();
        d
    }

    #[test]
    fn reads_recorded_hashes() {
        let d = roll_with(&manifest("CLIP/A &amp; B.MP4"));
        let r = recorded_hashes(d.path()).unwrap();
        let h = &r["CLIP/A & B.MP4"];
        assert_eq!((h.size, h.algo, h.hash.as_str()), (Some(5), HashAlgo::Xxh64, "26c7827d889f6da3"));
    }

    #[test]
    fn manifest_paths_cannot_leave_the_roll() {
        for bad in ["../outside.mp4", "/etc/hosts", "A/../../x"] {
            let d = roll_with(&manifest(bad));
            assert!(recorded_hashes(d.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_manifests_do_not_panic() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.mhl");
        for xml in [
            "<hash></path><path size=\"1\">x</hash>",
            "<hash><path>a</path><xxh64 </xxh64>></hash>",
            "<hash><path>a</path><xxh64 </hash>",
            "<hash><path</hash>",
            "<hash>",
        ] {
            std::fs::write(&p, xml).unwrap();
            assert!(read_manifest(&p).unwrap().iter().all(|h| h.hash.is_empty()), "{xml}");
        }
    }

    #[test]
    fn symlink_in_place_of_a_clip_is_missing() {
        let d = roll_with(&manifest("C0001.MP4"));
        let real = d.path().join("elsewhere.bin");
        std::fs::write(&real, b"hello").unwrap();
        std::os::unix::fs::symlink(&real, d.path().join("C0001.MP4")).unwrap();
        let out = verify_folder(d.path(), "test", "", &AtomicBool::new(false), &VerifyProgress::default()).unwrap();
        assert_eq!(out.missing, vec!["C0001.MP4".to_string()]);
        assert!(!out.ok());
    }
}
