//! Copy plan: which card files are copied (file filter) and what they are
//! called on the destinations (rename template, flat folder layout). The plan
//! is built once at preflight and journaled with the job, so a resumed job
//! copies exactly the same files under exactly the same names.
//!
//! Files are handled per *clip group*: a clip and its sidecars (Sony
//! `C0001.MP4` + `C0001M01.XML` + `THMBNL/C0001T01.JPG`, GoPro `.LRV/.THM`,
//! DJI `.SRT`, BRAW `.sidecar`) are filtered and renamed together, so a
//! filter never splits a clip from its metadata and a renamed clip keeps
//! sidecar names the report (and NLEs) can still pair with it.

use crate::preset::{self, RollMeta};
use crate::report;
use crate::scan::{SourceDir, SourceFile, SourceScan, ext_lower};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// Still-image extensions (camera JPEG/HEIF and RAW stills).
pub const PHOTO_EXT: &[&str] = &[
    "jpg", "jpeg", "heic", "heif", "hif", "arw", "srf", "sr2", "cr2", "cr3", "crw", "nef", "nrw", "raf", "rw2", "orf",
    "dng", "pef", "srw", "x3f", "gpr", "tif", "tiff", "png",
];

/// Cinema / structured formats whose file names are part of the recording
/// (spanned clips, reel names used by conform, MXF OP-Atom, card databases).
/// Renaming or flattening is refused for these cards.
const NAMING_BLOCKED_EXT: &[&str] = &["mxf", "r3d", "rdc", "rmd", "ari", "arx", "braw", "crm", "mts", "m2ts"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaFilter {
    /// Everything on the card.
    #[default]
    All,
    /// Video and audio clips with their sidecars, plus card metadata; no stills.
    Video,
    /// Still photos (and their sidecars) only.
    Photo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFilter {
    /// Leave out proxy files (Sony `SUB/…S03.MP4`, DJI `.LRF`, GoPro `.LRV`).
    #[serde(default)]
    pub skip_proxies: bool,
    #[serde(default)]
    pub media: MediaFilter,
    /// Only files not already offloaded (with a safe-to-eject result) in an
    /// earlier roll: for cards that were not formatted between offloads.
    #[serde(default)]
    pub only_new: bool,
    /// Inclusive range of local recording dates, `YYYYMMDD` (empty = open).
    /// A clip's date is its file modification time, which cameras set when
    /// the recording ends.
    #[serde(default)]
    pub date_from: String,
    #[serde(default)]
    pub date_to: String,
}

impl FileFilter {
    pub fn is_active(&self) -> bool {
        self.skip_proxies
            || self.media != MediaFilter::All
            || self.only_new
            || !self.date_from.trim().is_empty()
            || !self.date_to.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderLayout {
    /// Keep the card's folder structure inside the roll folder.
    #[default]
    Keep,
    /// Put every copied file directly in the roll folder.
    Flat,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingRule {
    #[serde(default)]
    pub layout: FolderLayout,
    /// New name for each clip group, without extension, e.g. `{roll}_{orig}`.
    /// Empty keeps the camera file names.
    #[serde(default)]
    pub template: String,
}

impl NamingRule {
    pub fn renames(&self) -> bool {
        !self.template.trim().is_empty()
    }
    pub fn is_active(&self) -> bool {
        self.layout == FolderLayout::Flat || self.renames()
    }
}

pub const NAME_TOKENS: &[&str] = &["orig", "clip", "seq", "time", "roll", "camera", "date", "day", "project"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSummary {
    pub proxies: usize,
    pub media: usize,
    pub dates: usize,
    pub already: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePreview {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// Files to copy, with `dest` set where the destination path differs.
    pub files: Vec<SourceFile>,
    /// Folders to create on each destination (destination-relative).
    pub dirs: Vec<SourceDir>,
    pub excluded: Vec<SourceFile>,
    pub summary: FilterSummary,
    pub renamed: usize,
    pub preview: Vec<RenamePreview>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// File classification
// ---------------------------------------------------------------------------

/// (folder, file name) of a `/`-separated relative path.
fn split_rel(rel: &str) -> (&str, &str) {
    match rel.rfind('/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => ("", rel),
    }
}

/// (stem, extension including the dot) of a file name.
fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn is_video_thumbnail(rel: &str) -> bool {
    let up = format!("/{}", rel.to_ascii_uppercase());
    up.contains("/THMBNL/") || up.contains("/THUMBNAIL/") || up.contains("/THUMBNAILS/")
}

pub fn is_proxy_file(rel: &str) -> bool {
    let e = ext_lower(rel);
    report::is_proxy(rel) || e == "lrf" || e == "lrv"
}

pub fn is_photo(rel: &str) -> bool {
    PHOTO_EXT.contains(&ext_lower(rel).as_str()) && !is_video_thumbnail(rel)
}

/// A video or audio clip that is not a proxy.
pub fn is_main_clip(rel: &str) -> bool {
    report::is_clip(rel) && !is_proxy_file(rel)
}

/// A file that starts its own clip group.
fn is_main(rel: &str) -> bool {
    is_main_clip(rel) || is_photo(rel)
}

/// Why naming cannot be changed for this card, if it cannot.
fn naming_blocked(files: &[SourceFile]) -> Option<String> {
    for f in files {
        let e = ext_lower(&f.rel);
        if NAMING_BLOCKED_EXT.contains(&e.as_str()) {
            return Some(e.to_ascii_uppercase());
        }
        let up = f.rel.to_ascii_uppercase();
        if up.starts_with("PRIVATE/AVCHD/") || up.starts_with("BDMV/") || up.starts_with("AVCHD/") {
            return Some("AVCHD".into());
        }
        if up.starts_with("CONTENTS/VIDEO/") || up.starts_with("CONTENTS/AUDIO/") {
            return Some("P2".into());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Clip groups
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Group {
    /// Folder of the group's main files (lower-case key part).
    pub dir: String,
    /// Stem shared by the main files, as written on the card.
    pub stem: String,
    /// The file that represents the group (first video/audio clip, else first photo).
    pub primary: usize,
    /// Every file of the group, main files and sidecars.
    pub members: Vec<usize>,
    pub is_video: bool,
}

/// Case-insensitive (ASCII) prefix strip that also refuses to split a run of
/// digits: `C0001M01` has prefix `C0001`, `C00012` does not.
fn sidecar_suffix<'a>(stem: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.len() < 3 || stem.len() < prefix.len() || !stem.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = stem.split_at(prefix.len());
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    if tail.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(tail)
}

/// Group card files into clips with their sidecars. Returns the groups and,
/// per file, the group it belongs to.
pub fn build_groups(files: &[SourceFile]) -> (Vec<Group>, Vec<Option<usize>>) {
    let mut groups: Vec<Group> = Vec::new();
    let mut of: Vec<Option<usize>> = vec![None; files.len()];
    let mut by_key: HashMap<(String, String), usize> = HashMap::new();
    let mut by_stem: HashMap<String, Vec<usize>> = HashMap::new();

    for (i, f) in files.iter().enumerate() {
        if !is_main(&f.rel) {
            continue;
        }
        let (dir, name) = split_rel(&f.rel);
        let (stem, _) = split_name(name);
        let key = (dir.to_ascii_lowercase(), stem.to_ascii_lowercase());
        let clip = report::is_clip(&f.rel);
        let g = match by_key.get(&key) {
            Some(&g) => g,
            None => {
                groups.push(Group { dir: key.0.clone(), stem: stem.to_string(), primary: i, members: Vec::new(), is_video: false });
                let g = groups.len() - 1;
                by_key.insert(key.clone(), g);
                by_stem.entry(key.1.clone()).or_default().push(g);
                g
            }
        };
        let grp = &mut groups[g];
        if clip && !grp.is_video {
            grp.is_video = true;
            grp.primary = i;
        }
        grp.members.push(i);
        of[i] = Some(g);
    }

    for (i, f) in files.iter().enumerate() {
        if of[i].is_some() {
            continue;
        }
        let (dir, name) = split_rel(&f.rel);
        let (stem, _) = split_name(name);
        let dir_l = dir.to_ascii_lowercase();
        let mut found: Option<usize> = None;
        // Longest matching clip stem in the same folder first, then a clip
        // stem that is unique on the whole card (Sony THMBNL/ and SUB/).
        let cuts: Vec<usize> = (3..=stem.len()).rev().filter(|&n| stem.is_char_boundary(n)).collect();
        for &n in &cuts {
            let cand = stem[..n].to_ascii_lowercase();
            if let Some(&g) = by_key.get(&(dir_l.clone(), cand.clone()))
                && sidecar_suffix(stem, &groups[g].stem).is_some()
            {
                found = Some(g);
                break;
            }
        }
        if found.is_none() {
            for &n in &cuts {
                let cand = stem[..n].to_ascii_lowercase();
                if let Some(list) = by_stem.get(&cand)
                    && list.len() == 1
                    && sidecar_suffix(stem, &groups[list[0]].stem).is_some()
                {
                    found = Some(list[0]);
                    break;
                }
            }
        }
        if let Some(g) = found {
            groups[g].members.push(i);
            of[i] = Some(g);
        }
    }
    (groups, of)
}

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

fn local_ymd(f: &SourceFile) -> String {
    DateTime::<Local>::from(f.mtime).format("%Y%m%d").to_string()
}

fn check_date(label: &str, v: &str) -> Result<(), String> {
    if v.trim().is_empty() {
        return Ok(());
    }
    preset::validate_date(v.trim()).map_err(|e| format!("{label}: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reason {
    Proxy,
    Media,
    Date,
    Already,
}

// ---------------------------------------------------------------------------
// Naming
// ---------------------------------------------------------------------------

/// Trailing run of digits of a camera clip name (`C0001` → `0001`).
fn clip_number(stem: &str) -> &str {
    let end = stem.trim_end_matches(|c: char| !c.is_ascii_digit()).len();
    let start = stem[..end].trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if start == end { stem } else { &stem[start..end] }
}

struct NameCtx<'a> {
    meta: &'a RollMeta,
    orig: &'a str,
    seq: usize,
    time: String,
}

fn render_name(template: &str, c: &NameCtx<'_>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template.trim();
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| l!("Missing '}}' in the file name template", "Thiếu dấu '}}' trong mẫu tên file"))?;
        let token = &after[..end];
        let (name, width) = match token.split_once(':') {
            Some((n, w)) => (n, w.parse::<usize>().ok()),
            None => (token, None),
        };
        let value = match name {
            "orig" => c.orig.to_string(),
            "clip" => clip_number(c.orig).to_string(),
            "seq" => {
                let w = width.unwrap_or(3).clamp(1, 6);
                format!("{:0w$}", c.seq)
            }
            "time" => c.time.clone(),
            "roll" => c.meta.roll_id.trim().to_string(),
            "camera" => c.meta.camera_id.trim().to_string(),
            "date" => c.meta.shoot_date.trim().to_string(),
            "day" => c.meta.shoot_day.trim().to_string(),
            "project" => c.meta.project_name.trim().to_string(),
            _ => {
                return Err(l!(
                    "Unknown variable {{{}}} in the file name template. Use: {}",
                    "Biến không hợp lệ {{{}}} trong mẫu tên file. Dùng: {}",
                    token,
                    NAME_TOKENS.join(", ")
                ));
            }
        };
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let clean = preset::sanitize_component(&out);
    if clean.is_empty() || clean.chars().all(|c| c == '_') {
        return Err(l!("The file name template produces an empty name", "Mẫu tên file tạo ra tên rỗng"));
    }
    Ok(clean)
}

pub fn validate_template(template: &str) -> Result<(), String> {
    let t = template.trim();
    if t.is_empty() {
        return Ok(());
    }
    if !["{orig}", "{clip}", "{seq"].iter().any(|k| t.contains(k)) {
        return Err(l!(
            "The file name template must contain {{orig}}, {{clip}} or {{seq}}, otherwise every clip gets the same name",
            "Mẫu tên file phải có {{orig}}, {{clip}} hoặc {{seq}}, nếu không mọi clip sẽ trùng tên"
        ));
    }
    let meta = RollMeta {
        shoot_date: "20260101".into(),
        project_name: "P".into(),
        media_category: "C".into(),
        shoot_day: "D".into(),
        camera_id: "CAM".into(),
        roll_id: "A001".into(),
        dit_name: String::new(),
    };
    render_name(t, &NameCtx { meta: &meta, orig: "C0001", seq: 1, time: "120000".into() }).map(|_| ())
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

/// Build the copy plan for a scanned card. `already` tells whether a card
/// file was already offloaded safely in an earlier roll (`only_new`).
pub fn plan(
    scan: &SourceScan,
    filter: &FileFilter,
    naming: &NamingRule,
    meta: &RollMeta,
    already: &dyn Fn(&SourceFile) -> bool,
) -> Result<Plan, String> {
    check_date(&l!("From date", "Từ ngày"), &filter.date_from)?;
    check_date(&l!("To date", "Đến ngày"), &filter.date_to)?;
    let (from, to) = (filter.date_from.trim(), filter.date_to.trim());
    if !from.is_empty() && !to.is_empty() && from > to {
        return Err(l!("The date range is reversed (from is after to)", "Khoảng ngày bị ngược (từ ngày sau đến ngày)"));
    }
    validate_template(&naming.template)?;

    let files = &scan.files;
    let (groups, of) = build_groups(files);
    let mut warnings = Vec::new();

    // --- filter -------------------------------------------------------------
    let mut reason: Vec<Option<Reason>> = vec![None; files.len()];
    let date_out = |f: &SourceFile| {
        if from.is_empty() && to.is_empty() {
            return false;
        }
        let d = local_ymd(f);
        (!from.is_empty() && d.as_str() < from) || (!to.is_empty() && d.as_str() > to)
    };
    for (i, f) in files.iter().enumerate() {
        // The primary file decides for its whole group.
        let (rep, is_video, grouped) = match of[i] {
            Some(g) => (&files[groups[g].primary], groups[g].is_video, true),
            None => (f, false, false),
        };
        let r = if filter.skip_proxies && is_proxy_file(&f.rel) {
            Some(Reason::Proxy)
        } else if match filter.media {
            MediaFilter::All => false,
            MediaFilter::Video => grouped && !is_video,
            MediaFilter::Photo => !grouped || is_video,
        } {
            Some(Reason::Media)
        } else if date_out(rep) {
            Some(Reason::Date)
        } else if filter.only_new && already(rep) {
            Some(Reason::Already)
        } else {
            None
        };
        reason[i] = r;
    }
    let mut summary = FilterSummary::default();
    for r in reason.iter().flatten() {
        match r {
            Reason::Proxy => summary.proxies += 1,
            Reason::Media => summary.media += 1,
            Reason::Date => summary.dates += 1,
            Reason::Already => summary.already += 1,
        }
    }

    // --- naming -------------------------------------------------------------
    let mut new_names: Vec<Option<String>> = vec![None; files.len()];
    if naming.is_active() {
        if let Some(fmt) = naming_blocked(files) {
            return Err(l!(
                "Renaming and flat folders are not available for this card ({}): its file names and folders are part of the recording. Keep camera names and the card structure for this roll.",
                "Thẻ này ({}) không hỗ trợ đổi tên hay làm phẳng thư mục: tên file và cấu trúc thư mục là một phần của bản ghi. Hãy giữ tên gốc và cấu trúc thẻ cho roll này.",
                fmt
            ));
        }
        if files.iter().any(|f| f.rel.to_ascii_uppercase().ends_with("MEDIAPRO.XML")) {
            warnings.push(l!(
                "Renamed or flattened Sony clips are no longer recognised as a card by Catalyst Browse or an NLE's card browser. The MP4 and XML files themselves work normally.",
                "Clip Sony sau khi đổi tên hoặc làm phẳng sẽ không còn được Catalyst Browse hay trình duyệt thẻ của NLE nhận là thẻ. Bản thân file MP4 và XML vẫn dùng bình thường."
            ));
        }
        if naming.renames() {
            // Recording order: primary file time, then card path.
            let mut order: Vec<usize> =
                (0..groups.len()).filter(|&g| groups[g].members.iter().any(|&m| reason[m].is_none())).collect();
            order.sort_by(|&a, &b| {
                let (fa, fb) = (&files[groups[a].primary], &files[groups[b].primary]);
                fa.mtime.cmp(&fb.mtime).then_with(|| fa.rel.cmp(&fb.rel))
            });
            for (n, &g) in order.iter().enumerate() {
                let grp = &groups[g];
                let p = &files[grp.primary];
                let ctx = NameCtx {
                    meta,
                    orig: &grp.stem,
                    seq: n + 1,
                    time: DateTime::<Local>::from(p.mtime).format("%H%M%S").to_string(),
                };
                let new_stem = render_name(&naming.template, &ctx)?;
                for &m in &grp.members {
                    let (_, name) = split_rel(&files[m].rel);
                    let (stem, ext) = split_name(name);
                    let suffix = sidecar_suffix(stem, &grp.stem).unwrap_or("");
                    new_names[m] = Some(format!("{new_stem}{suffix}{ext}"));
                }
            }
        }
    }

    // --- assemble -----------------------------------------------------------
    let mut out = Vec::new();
    let mut excluded = Vec::new();
    let mut renamed = 0usize;
    let mut preview = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if reason[i].is_some() {
            excluded.push(f.clone());
            continue;
        }
        let (dir, name) = split_rel(&f.rel);
        let new_name = new_names[i].as_deref().unwrap_or(name);
        let dest = match naming.layout {
            FolderLayout::Flat => new_name.to_string(),
            FolderLayout::Keep if dir.is_empty() => new_name.to_string(),
            FolderLayout::Keep => format!("{dir}/{new_name}"),
        };
        if new_name.len() > 250 {
            return Err(l!("New file name is too long: {}", "Tên file mới quá dài: {}", new_name));
        }
        let mut nf = f.clone();
        if dest != f.rel {
            if new_name != name {
                renamed += 1;
                if preview.len() < 8 && is_main(&f.rel) {
                    preview.push(RenamePreview { from: f.rel.clone(), to: dest.clone() });
                }
            }
            nf.dest = Some(dest);
        } else {
            nf.dest = None;
        }
        out.push(nf);
    }

    // Two files must never land on the same (case-insensitive) path.
    let mut seen: HashMap<String, &str> = HashMap::new();
    let mut clashes = Vec::new();
    for f in &out {
        if let Some(prev) = seen.insert(f.dest_rel().to_lowercase(), &f.rel)
            && clashes.len() < 3
        {
            clashes.push(format!("{prev} + {} → {}", f.rel, f.dest_rel()));
        }
    }
    if !clashes.is_empty() {
        return Err(l!(
            "Two card files would get the same name on the destination: {}. Add {{seq}} or {{orig}} to the name template, or keep the card folders.",
            "Hai file trên thẻ sẽ trùng tên ở ổ đích: {}. Thêm {{seq}} hoặc {{orig}} vào mẫu tên, hoặc giữ cấu trúc thư mục thẻ.",
            clashes.join("; ")
        ));
    }

    // Folders: the card's own tree when everything is copied as is,
    // otherwise only the folders the copied files need.
    let dirs = if naming.layout == FolderLayout::Flat {
        Vec::new()
    } else if excluded.is_empty() {
        scan.dirs.clone()
    } else {
        let mut needed: BTreeSet<String> = BTreeSet::new();
        for f in &out {
            let mut p = f.dest_rel();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                needed.insert(p.to_string());
            }
        }
        scan.dirs.iter().filter(|d| needed.contains(&d.rel)).cloned().collect()
    };

    Ok(Plan { files: out, dirs, excluded, summary, renamed, preview, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn file(rel: &str, t: u64) -> SourceFile {
        SourceFile { rel: rel.into(), size: 10, mtime: at(t), atime: at(t), dest: None }
    }

    fn meta() -> RollMeta {
        RollMeta {
            shoot_date: "20261025".into(),
            project_name: "TVC".into(),
            media_category: "01_FOOTAGE".into(),
            shoot_day: "Day01".into(),
            camera_id: "CAM_A".into(),
            roll_id: "A001".into(),
            dit_name: "x".into(),
        }
    }

    fn scan(files: Vec<SourceFile>, dirs: &[&str]) -> SourceScan {
        SourceScan {
            root: "/card".into(),
            total_bytes: files.iter().map(|f| f.size).sum(),
            files,
            dirs: dirs.iter().map(|d| SourceDir { rel: d.to_string(), mtime: at(0) }).collect(),
            fingerprint: "fp".into(),
            skipped_junk: vec![],
            warnings: vec![],
            excluded: vec![],
        }
    }

    // A day-two Sony card: clips 1-2 from 18 Nov, clip 3 from 20 Nov.
    const D18: u64 = 1_795_500_000; // 2026-11-18 (UTC)
    const D20: u64 = D18 + 2 * 86_400;

    fn sony() -> SourceScan {
        scan(
            vec![
                file("DCIM/100MSDCF/DSC00001.ARW", D18 + 50),
                file("DCIM/100MSDCF/DSC00001.JPG", D18 + 50),
                file("PRIVATE/M4ROOT/CLIP/C0001.MP4", D18 + 100),
                file("PRIVATE/M4ROOT/CLIP/C0001M01.XML", D18 + 100),
                file("PRIVATE/M4ROOT/CLIP/C0002.MP4", D18 + 200),
                file("PRIVATE/M4ROOT/CLIP/C0002M01.XML", D18 + 200),
                file("PRIVATE/M4ROOT/CLIP/C0003.MP4", D20),
                file("PRIVATE/M4ROOT/CLIP/C0003M01.XML", D20),
                file("PRIVATE/M4ROOT/MEDIAPRO.XML", D20),
                file("PRIVATE/M4ROOT/SUB/C0001S03.MP4", D18 + 100),
                file("PRIVATE/M4ROOT/THMBNL/C0001T01.JPG", D18 + 100),
            ],
            &["DCIM", "DCIM/100MSDCF", "PRIVATE", "PRIVATE/M4ROOT", "PRIVATE/M4ROOT/CLIP", "PRIVATE/M4ROOT/SUB", "PRIVATE/M4ROOT/THMBNL", "PRIVATE/M4ROOT/GENERAL"],
        )
    }

    fn rels(p: &Plan) -> Vec<&str> {
        p.files.iter().map(|f| f.dest_rel()).collect()
    }

    fn never(_: &SourceFile) -> bool {
        false
    }

    #[test]
    fn groups_pair_sidecars_thumbnails_and_proxies() {
        let s = sony();
        let (groups, of) = build_groups(&s.files);
        let g = of[2].unwrap(); // C0001.MP4
        let members: Vec<&str> = groups[g].members.iter().map(|&m| s.files[m].rel.as_str()).collect();
        assert!(members.contains(&"PRIVATE/M4ROOT/CLIP/C0001M01.XML"));
        assert!(members.contains(&"PRIVATE/M4ROOT/SUB/C0001S03.MP4"));
        assert!(members.contains(&"PRIVATE/M4ROOT/THMBNL/C0001T01.JPG"));
        assert!(groups[g].is_video);
        // RAW + JPEG of one still are a single photo group.
        assert_eq!(of[0], of[1]);
        assert!(!groups[of[0].unwrap()].is_video);
        // Card metadata belongs to no clip.
        assert_eq!(of[8], None);
        // C00012 is not a sidecar of C0001.
        assert_eq!(sidecar_suffix("C00012", "C0001"), None);
        assert_eq!(sidecar_suffix("C0001M01", "c0001"), Some("M01"));
    }

    #[test]
    fn no_filter_no_naming_is_identity() {
        let s = sony();
        let p = plan(&s, &FileFilter::default(), &NamingRule::default(), &meta(), &never).unwrap();
        assert_eq!(p.files, s.files);
        assert!(p.excluded.is_empty());
        assert_eq!(p.dirs.len(), s.dirs.len(), "empty card folders are kept on a full copy");
    }

    #[test]
    fn skip_proxies_and_split_photos_from_video() {
        let s = sony();
        let f = FileFilter { skip_proxies: true, media: MediaFilter::Video, ..Default::default() };
        let p = plan(&s, &f, &NamingRule::default(), &meta(), &never).unwrap();
        assert!(!rels(&p).iter().any(|r| r.contains("SUB/") || r.starts_with("DCIM/")));
        assert!(rels(&p).contains(&"PRIVATE/M4ROOT/THMBNL/C0001T01.JPG"), "video thumbnails are not photos");
        assert!(rels(&p).contains(&"PRIVATE/M4ROOT/MEDIAPRO.XML"));
        assert_eq!(p.summary.proxies, 1);
        assert_eq!(p.summary.media, 2);
        assert!(!p.dirs.iter().any(|d| d.rel == "PRIVATE/M4ROOT/GENERAL" || d.rel.starts_with("DCIM")));

        let photos = plan(&s, &FileFilter { media: MediaFilter::Photo, ..Default::default() }, &NamingRule::default(), &meta(), &never).unwrap();
        assert_eq!(rels(&photos), vec!["DCIM/100MSDCF/DSC00001.ARW", "DCIM/100MSDCF/DSC00001.JPG"]);
    }

    #[test]
    fn date_range_keeps_sidecars_with_their_clip() {
        let s = sony();
        let day = DateTime::<Local>::from(at(D20)).format("%Y%m%d").to_string();
        let f = FileFilter { date_from: day.clone(), date_to: day, ..Default::default() };
        let p = plan(&s, &f, &NamingRule::default(), &meta(), &never).unwrap();
        assert_eq!(rels(&p), vec!["PRIVATE/M4ROOT/CLIP/C0003.MP4", "PRIVATE/M4ROOT/CLIP/C0003M01.XML", "PRIVATE/M4ROOT/MEDIAPRO.XML"]);
        let bad = FileFilter { date_from: "20261120".into(), date_to: "20261101".into(), ..Default::default() };
        assert!(plan(&s, &bad, &NamingRule::default(), &meta(), &never).is_err());
    }

    #[test]
    fn only_new_skips_whole_groups_already_offloaded() {
        let s = sony();
        let done = |f: &SourceFile| f.rel.contains("C0001") || f.rel.contains("C0002");
        let f = FileFilter { only_new: true, ..Default::default() };
        let p = plan(&s, &f, &NamingRule::default(), &meta(), &done).unwrap();
        assert!(!rels(&p).iter().any(|r| r.contains("C0001") || r.contains("C0002")));
        assert!(rels(&p).contains(&"PRIVATE/M4ROOT/CLIP/C0003M01.XML"));
        assert_eq!(p.summary.already, 6, "C0001 (clip, XML, proxy, thumbnail) and C0002 (clip, XML)");
    }

    #[test]
    fn rename_keeps_sidecar_suffixes_and_structure() {
        let s = sony();
        let n = NamingRule { layout: FolderLayout::Keep, template: "{roll}_{orig}".into() };
        let p = plan(&s, &FileFilter::default(), &n, &meta(), &never).unwrap();
        let r = rels(&p);
        assert!(r.contains(&"PRIVATE/M4ROOT/CLIP/A001_C0001.MP4"));
        assert!(r.contains(&"PRIVATE/M4ROOT/CLIP/A001_C0001M01.XML"));
        assert!(r.contains(&"PRIVATE/M4ROOT/SUB/A001_C0001S03.MP4"));
        assert!(r.contains(&"PRIVATE/M4ROOT/THMBNL/A001_C0001T01.JPG"));
        assert!(r.contains(&"DCIM/100MSDCF/A001_DSC00001.ARW"));
        assert!(r.contains(&"PRIVATE/M4ROOT/MEDIAPRO.XML"), "card metadata keeps its name");
        assert!(!p.warnings.is_empty(), "Sony card-structure warning");
        assert_eq!(p.files.iter().find(|f| f.dest_rel().ends_with("A001_C0001.MP4")).unwrap().rel, "PRIVATE/M4ROOT/CLIP/C0001.MP4");
    }

    #[test]
    fn sequence_follows_recording_order_and_flat_layout() {
        let s = sony();
        let n = NamingRule { layout: FolderLayout::Flat, template: "{camera}_{roll}_{seq}".into() };
        let f = FileFilter { media: MediaFilter::Video, skip_proxies: true, ..Default::default() };
        let p = plan(&s, &f, &n, &meta(), &never).unwrap();
        let r = rels(&p);
        assert!(r.contains(&"CAM_A_A001_001.MP4"));
        assert!(r.contains(&"CAM_A_A001_001M01.XML"));
        assert!(r.contains(&"CAM_A_A001_001T01.JPG"));
        assert!(r.contains(&"CAM_A_A001_003.MP4"));
        assert!(r.contains(&"MEDIAPRO.XML"));
        assert!(p.dirs.is_empty());
    }

    #[test]
    fn flat_layout_detects_name_clashes() {
        let s = scan(vec![file("DCIM/100MEDIA/DJI_0001.MP4", 10), file("DCIM/101MEDIA/DJI_0001.MP4", 20)], &[]);
        let n = NamingRule { layout: FolderLayout::Flat, template: String::new() };
        let e = plan(&s, &FileFilter::default(), &n, &meta(), &never).unwrap_err();
        assert!(e.contains("DJI_0001"), "{e}");
        let n = NamingRule { layout: FolderLayout::Flat, template: "{roll}_{seq}_{orig}".into() };
        let p = plan(&s, &FileFilter::default(), &n, &meta(), &never).unwrap();
        assert_eq!(rels(&p), vec!["A001_001_DJI_0001.MP4", "A001_002_DJI_0001.MP4"]);
    }

    #[test]
    fn cinema_cards_refuse_naming_changes() {
        let s = scan(vec![file("XDROOT/Clip/A001C001.MXF", 1)], &[]);
        let n = NamingRule { layout: FolderLayout::Keep, template: "{roll}_{orig}".into() };
        assert!(plan(&s, &FileFilter::default(), &n, &meta(), &never).is_err());
        let r3d = scan(vec![file("A001_C001.RDC/A001_C001_001.R3D", 1)], &[]);
        assert!(plan(&r3d, &FileFilter::default(), &NamingRule { layout: FolderLayout::Flat, template: String::new() }, &meta(), &never).is_err());
        // Filtering alone is fine on any card.
        assert!(plan(&s, &FileFilter { skip_proxies: true, ..Default::default() }, &NamingRule::default(), &meta(), &never).is_ok());
    }

    #[test]
    fn template_validation() {
        assert!(validate_template("").is_ok());
        assert!(validate_template("{roll}_{orig}").is_ok());
        assert!(validate_template("{roll}_{seq:4}").is_ok());
        assert!(validate_template("{roll}_{camera}").is_err(), "no unique part");
        assert!(validate_template("{roll}_{nope}_{orig}").is_err());
        assert!(validate_template("{roll_{orig}").is_err());
        assert_eq!(clip_number("C0001"), "0001");
        assert_eq!(clip_number("GX010023"), "010023");
        assert_eq!(clip_number("A001C002_2611"), "2611");
        assert_eq!(clip_number("CLIP"), "CLIP");
    }
}
