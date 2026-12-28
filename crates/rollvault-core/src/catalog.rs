//! Offload catalog: every roll RollVault copied, with its files, hashes and
//! destinations, one JSON file per job in `<data>/catalog/`. It outlives the
//! crash journals (history auto-clean removes those), so "only new files",
//! duplicate detection, clip search and the day report keep working for the
//! whole production. App data only: nothing here touches footage.

use crate::hashing::HashAlgo;
use crate::integrity::MediaIssue;
use crate::job::JobPhase;
use crate::journal::is_valid_id;
use crate::preset::RollMeta;
use crate::scan::{SourceFile, file_name};
use crate::util::write_atomic;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CATALOG_DIR: &str = "catalog";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogFile {
    /// Path on the card.
    pub rel: String,
    /// Path inside the roll folder when it differs from `rel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest: Option<String>,
    pub size: u64,
    /// Modification time on the card, Unix seconds.
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl CatalogFile {
    pub fn dest_rel(&self) -> &str {
        self.dest.as_deref().unwrap_or(&self.rel)
    }
    pub fn name(&self) -> &str {
        file_name(self.dest_rel())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogDest {
    pub volume_name: String,
    pub root: String,
    pub roll_dir: String,
    pub primary: bool,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRoll {
    pub job_id: String,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: JobPhase,
    pub meta: RollMeta,
    pub source_label: String,
    #[serde(default)]
    pub card_vendor: Option<String>,
    pub fingerprint: String,
    pub algo: HashAlgo,
    /// The card reached safe-to-eject: every file here was verified on the
    /// required number of drives.
    pub safe: bool,
    #[serde(default)]
    pub safe_at: Option<DateTime<Utc>>,
    pub min_copies: usize,
    pub dests: Vec<CatalogDest>,
    pub files: Vec<CatalogFile>,
    #[serde(default)]
    pub excluded_files: usize,
    #[serde(default)]
    pub excluded_bytes: u64,
    #[serde(default)]
    pub media_issues: Vec<MediaIssue>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub report_path: Option<String>,
    /// Report folder on every complete destination (for the day report).
    #[serde(default)]
    pub report_dirs: Vec<String>,
}

impl CatalogRoll {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
    pub fn has_copy(&self) -> bool {
        self.dests.iter().any(|d| d.complete)
    }
}

/// Match key for "the same card file": name, size and modification second.
type Key = (String, u64, i64);

fn key_of(name: &str, size: u64, mtime: i64) -> Key {
    (name.to_lowercase(), size, mtime)
}

fn file_key(f: &SourceFile) -> Key {
    key_of(file_name(&f.rel), f.size, f.mtime_secs())
}

#[derive(Default)]
pub struct Catalog {
    rolls: Vec<CatalogRoll>,
    by_key: HashMap<Key, Vec<(usize, usize)>>,
    by_hash: HashMap<(HashAlgo, String), Vec<(usize, usize)>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HitCopy {
    pub volume_name: String,
    pub roll_dir: String,
    /// Full path of the file on that destination.
    pub path: String,
    pub complete: bool,
    /// The destination answered just now (drive connected).
    pub online: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipHit {
    pub name: String,
    pub rel: String,
    pub dest_rel: String,
    pub size: u64,
    pub mtime: i64,
    pub hash: Option<String>,
    pub job_id: String,
    pub meta: RollMeta,
    pub created_at: DateTime<Utc>,
    pub safe: bool,
    pub copies: Vec<HitCopy>,
}

/// A roll that already holds files of the card being prepared.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Overlap {
    pub job_id: String,
    pub camera_id: String,
    pub roll_id: String,
    pub created_at: DateTime<Utc>,
    pub clips: usize,
}

pub fn catalog_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(CATALOG_DIR)
}

impl Catalog {
    pub fn load(data_dir: &Path) -> Catalog {
        let mut rolls = Vec::new();
        if let Ok(rd) = fs::read_dir(catalog_dir(data_dir)) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "json")
                    && let Ok(data) = fs::read(&p)
                    && let Ok(r) = serde_json::from_slice::<CatalogRoll>(&data)
                {
                    rolls.push(r);
                }
            }
        }
        let mut c = Catalog { rolls, ..Default::default() };
        c.reindex();
        c
    }

    fn reindex(&mut self) {
        self.rolls.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        self.by_key.clear();
        self.by_hash.clear();
        for (ri, r) in self.rolls.iter().enumerate() {
            for (fi, f) in r.files.iter().enumerate() {
                self.by_key.entry(key_of(file_name(&f.rel), f.size, f.mtime)).or_default().push((ri, fi));
                if let Some(h) = &f.hash {
                    self.by_hash.entry((r.algo, h.clone())).or_default().push((ri, fi));
                }
            }
        }
    }

    pub fn rolls(&self) -> &[CatalogRoll] {
        &self.rolls
    }

    /// Save (or replace) a roll on disk and in memory.
    pub fn upsert(&mut self, data_dir: &Path, roll: CatalogRoll) -> std::io::Result<()> {
        if !is_valid_id(&roll.job_id) {
            return Err(std::io::Error::other("invalid job id"));
        }
        let dir = catalog_dir(data_dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", roll.job_id));
        let data = serde_json::to_vec(&roll).map_err(std::io::Error::other)?;
        write_atomic(&path, &data, true)?;
        self.rolls.retain(|r| r.job_id != roll.job_id);
        self.rolls.push(roll);
        self.reindex();
        Ok(())
    }

    pub fn remove(&mut self, data_dir: &Path, job_id: &str) {
        if is_valid_id(job_id) {
            let _ = fs::remove_file(catalog_dir(data_dir).join(format!("{job_id}.json")));
        }
        let before = self.rolls.len();
        self.rolls.retain(|r| r.job_id != job_id);
        if self.rolls.len() != before {
            self.reindex();
        }
    }

    /// The file was copied in an earlier roll that reached safe-to-eject.
    pub fn safely_offloaded(&self, f: &SourceFile) -> bool {
        self.by_key
            .get(&file_key(f))
            .is_some_and(|hits| hits.iter().any(|&(ri, _)| self.rolls[ri].safe))
    }

    /// Earlier rolls (with at least one complete copy) that already hold
    /// some of these clips, newest first. `skip_job` is the job itself.
    pub fn overlaps(&self, files: &[SourceFile], is_clip: impl Fn(&str) -> bool, skip_job: Option<&str>) -> Vec<Overlap> {
        let mut per_roll: HashMap<usize, usize> = HashMap::new();
        for f in files.iter().filter(|f| is_clip(&f.rel)) {
            if let Some(hits) = self.by_key.get(&file_key(f)) {
                let mut rolls: Vec<usize> = hits
                    .iter()
                    .map(|&(ri, _)| ri)
                    .filter(|&ri| self.rolls[ri].has_copy() && Some(self.rolls[ri].job_id.as_str()) != skip_job)
                    .collect();
                rolls.dedup();
                for ri in rolls {
                    *per_roll.entry(ri).or_default() += 1;
                }
            }
        }
        let mut out: Vec<Overlap> = per_roll
            .into_iter()
            .map(|(ri, clips)| {
                let r = &self.rolls[ri];
                Overlap {
                    job_id: r.job_id.clone(),
                    camera_id: r.meta.camera_id.clone(),
                    roll_id: r.meta.roll_id.clone(),
                    created_at: r.created_at,
                    clips,
                }
            })
            .collect();
        out.sort_by_key(|o| std::cmp::Reverse(o.created_at));
        out
    }

    /// Files of other rolls with this exact content.
    pub fn same_content(&self, algo: HashAlgo, hash: &str, skip_job: &str) -> Vec<(&CatalogRoll, &CatalogFile)> {
        self.by_hash
            .get(&(algo, hash.to_string()))
            .map(|hits| {
                hits.iter()
                    .filter(|&&(ri, _)| self.rolls[ri].job_id != skip_job && self.rolls[ri].has_copy())
                    .map(|&(ri, fi)| (&self.rolls[ri], &self.rolls[ri].files[fi]))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Case-insensitive search: every word must appear in the file name, card
    /// path, roll, camera, project, shoot day or date. Newest rolls first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<ClipHit> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        if terms.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for r in &self.rolls {
            let roll_text =
                format!("{} {} {} {} {}", r.meta.roll_id, r.meta.camera_id, r.meta.project_name, r.meta.shoot_day, r.meta.shoot_date)
                    .to_lowercase();
            for f in &r.files {
                let text = format!("{} {} {}", f.dest_rel(), f.rel, roll_text).to_lowercase();
                if !terms.iter().all(|t| text.contains(t.as_str())) {
                    continue;
                }
                out.push(ClipHit {
                    name: f.name().to_string(),
                    rel: f.rel.clone(),
                    dest_rel: f.dest_rel().to_string(),
                    size: f.size,
                    mtime: f.mtime,
                    hash: f.hash.clone(),
                    job_id: r.job_id.clone(),
                    meta: r.meta.clone(),
                    created_at: r.created_at,
                    safe: r.safe,
                    copies: r
                        .dests
                        .iter()
                        .map(|d| HitCopy {
                            volume_name: d.volume_name.clone(),
                            roll_dir: d.roll_dir.clone(),
                            path: Path::new(&d.roll_dir).join(f.dest_rel()).display().to_string(),
                            complete: d.complete,
                            online: false,
                        })
                        .collect(),
                });
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    /// Rolls of one project and shoot date, oldest first (day report).
    pub fn rolls_for_day(&self, project: &str, shoot_date: &str) -> Vec<&CatalogRoll> {
        let mut v: Vec<&CatalogRoll> = self
            .rolls
            .iter()
            .filter(|r| r.meta.project_name == project && r.meta.shoot_date == shoot_date)
            .collect();
        v.sort_by_key(|r| r.created_at);
        v
    }

    /// Distinct (project, shoot date) pairs, newest first.
    pub fn days(&self) -> Vec<(String, String, usize)> {
        let mut map: HashMap<(String, String), usize> = HashMap::new();
        for r in &self.rolls {
            *map.entry((r.meta.project_name.clone(), r.meta.shoot_date.clone())).or_default() += 1;
        }
        let mut v: Vec<(String, String, usize)> = map.into_iter().map(|((p, d), n)| (p, d, n)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn meta(roll: &str) -> RollMeta {
        RollMeta {
            shoot_date: "20261120".into(),
            project_name: "TVC".into(),
            media_category: "01_FOOTAGE".into(),
            shoot_day: "Day02".into(),
            camera_id: "CAM_A".into(),
            roll_id: roll.into(),
            dit_name: "x".into(),
        }
    }

    fn roll(id: &str, roll_id: &str, safe: bool, files: Vec<CatalogFile>) -> CatalogRoll {
        CatalogRoll {
            job_id: id.into(),
            created_at: Utc::now(),
            finished_at: None,
            status: JobPhase::Completed,
            meta: meta(roll_id),
            source_label: "Untitled".into(),
            card_vendor: Some("Sony".into()),
            fingerprint: "fp".into(),
            algo: HashAlgo::Xxh64,
            safe,
            safe_at: None,
            min_copies: 2,
            dests: vec![CatalogDest { volume_name: "SSD".into(), root: "/Volumes/SSD".into(), roll_dir: "/Volumes/SSD/A001".into(), primary: true, complete: true }],
            files,
            excluded_files: 0,
            excluded_bytes: 0,
            media_issues: vec![],
            errors: vec![],
            report_path: None,
            report_dirs: vec![],
        }
    }

    fn cf(rel: &str, size: u64, mtime: i64, hash: &str) -> CatalogFile {
        CatalogFile { rel: rel.into(), dest: None, size, mtime, hash: Some(hash.into()) }
    }

    fn sf(rel: &str, size: u64, mtime: u64) -> SourceFile {
        let t = UNIX_EPOCH + Duration::from_secs(mtime);
        SourceFile { rel: rel.into(), size, mtime: t, atime: t, dest: None }
    }

    #[test]
    fn persists_and_answers_queries() {
        let d = tempfile::tempdir().unwrap();
        let mut c = Catalog::load(d.path());
        c.upsert(d.path(), roll("job-1", "A001", true, vec![cf("PRIVATE/M4ROOT/CLIP/C0001.MP4", 100, 1000, "aa"), cf("PRIVATE/M4ROOT/CLIP/C0001M01.XML", 5, 1000, "bb")]))
            .unwrap();
        c.upsert(d.path(), roll("job-2", "A002", false, vec![cf("PRIVATE/M4ROOT/CLIP/C0002.MP4", 200, 2000, "cc")])).unwrap();
        let c = Catalog::load(d.path());
        assert_eq!(c.rolls().len(), 2);

        // Same name, size and second → offloaded (only in a safe roll).
        assert!(c.safely_offloaded(&sf("PRIVATE/M4ROOT/CLIP/C0001.MP4", 100, 1000)));
        assert!(!c.safely_offloaded(&sf("PRIVATE/M4ROOT/CLIP/C0001.MP4", 101, 1000)));
        assert!(!c.safely_offloaded(&sf("PRIVATE/M4ROOT/CLIP/C0002.MP4", 200, 2000)), "roll 2 never became safe");

        let ov = c.overlaps(&[sf("X/C0001.MP4", 100, 1000), sf("X/C0002.MP4", 200, 2000), sf("X/C0003.MP4", 1, 1)], |r| r.ends_with(".MP4"), None);
        assert_eq!(ov.len(), 2);
        assert!(ov.iter().all(|o| o.clips == 1));

        assert_eq!(c.same_content(HashAlgo::Xxh64, "aa", "job-9").len(), 1);
        assert!(c.same_content(HashAlgo::Xxh64, "aa", "job-1").is_empty());
        assert!(c.same_content(HashAlgo::Md5, "aa", "job-9").is_empty());

        let hits = c.search("c0001 a001", 50);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].copies[0].path, "/Volumes/SSD/A001/PRIVATE/M4ROOT/CLIP/C0001.MP4");
        assert!(c.search("c0001 a002", 50).is_empty());
        assert_eq!(c.rolls_for_day("TVC", "20261120").len(), 2);
        assert_eq!(c.days(), vec![("TVC".into(), "20261120".into(), 2)]);
    }

    #[test]
    fn remove_deletes_the_file() {
        let d = tempfile::tempdir().unwrap();
        let mut c = Catalog::load(d.path());
        c.upsert(d.path(), roll("job-1", "A001", true, vec![])).unwrap();
        c.remove(d.path(), "job-1");
        assert!(Catalog::load(d.path()).rolls().is_empty());
        assert!(c.upsert(d.path(), roll("../evil", "A001", true, vec![])).is_err());
    }
}
