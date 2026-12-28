//! End-of-day report: every roll of one project and shoot date on a single
//! page for production and post: what was shot, on which drives it lives,
//! and what still needs attention (damaged clips, partial offloads, cards
//! that never reached safe-to-eject).

use crate::ascmhl::escape_xml as esc;
use crate::catalog::CatalogRoll;
use crate::report::{self, ReportBranding};
use crate::selection::is_main_clip;
use crate::util::human_bytes;
use chrono::{DateTime, Local};
use std::collections::BTreeMap;

pub struct DayReportInput<'a> {
    pub project: &'a str,
    pub shoot_date: &'a str,
    /// Oldest first.
    pub rolls: Vec<&'a CatalogRoll>,
    pub branding: &'a ReportBranding,
    pub tool: &'a str,
    pub generated: DateTime<Local>,
}

pub fn file_name(project: &str, shoot_date: &str) -> String {
    format!("{}_{}_DayReport", crate::preset::sanitize_component(shoot_date), crate::preset::sanitize_component(project))
}

fn hm(t: Option<DateTime<chrono::Utc>>) -> String {
    t.map(|t| t.with_timezone(&Local).format("%H:%M").to_string()).unwrap_or_else(|| "—".into())
}

fn uniq(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for x in values {
        if !x.trim().is_empty() && !v.contains(&x) {
            v.push(x);
        }
    }
    v
}

pub fn render(input: &DayReportInput<'_>) -> String {
    let rolls = &input.rolls;
    let clips: usize = rolls.iter().map(|r| r.files.iter().filter(|f| is_main_clip(&f.rel)).count()).sum();
    let files: usize = rolls.iter().map(|r| r.files.len()).sum();
    let bytes: u64 = rolls.iter().map(|r| r.total_bytes()).sum();
    let damaged: usize = rolls.iter().map(|r| r.media_issues.len()).sum();
    let partial = rolls.iter().filter(|r| r.excluded_files > 0).count();
    let unsafe_rolls = rolls.iter().filter(|r| !r.safe).count();
    let cameras = uniq(rolls.iter().map(|r| r.meta.camera_id.clone()));
    let days = uniq(rolls.iter().map(|r| r.meta.shoot_day.clone()));
    let dits = uniq(rolls.iter().map(|r| r.meta.dit_name.clone()));
    let all_ok = damaged == 0 && unsafe_rolls == 0 && rolls.iter().all(|r| r.errors.is_empty());
    let date = report::format_date(input.shoot_date);

    let mut h = String::with_capacity(32 * 1024);
    report::push_page_head(&mut h, &format!("{} · {} · Day Report", input.project, date), CSS);
    report::push_page_header(
        &mut h,
        input.branding,
        &format!("Day Report · {}", input.project),
        &format!("{} · {}{}", days.join(", "), date, if dits.is_empty() { String::new() } else { format!(" · DIT {}", dits.join(", ")) }),
        if all_ok { "ok" } else { "warn" },
        if all_ok { "ALL CARDS VERIFIED" } else { "ATTENTION REQUIRED" },
    );

    let first = rolls.iter().map(|r| r.created_at).min();
    let last = rolls.iter().filter_map(|r| r.finished_at).max();
    let cells = [
        ("Rolls", rolls.len().to_string()),
        ("Cameras", cameras.len().to_string()),
        ("Clips", clips.to_string()),
        ("Files", files.to_string()),
        ("Total size", human_bytes(bytes)),
        ("Damaged clips", damaged.to_string()),
        ("Partial rolls", partial.to_string()),
        ("Not safe", unsafe_rolls.to_string()),
        ("First card", hm(first)),
        ("Last finished", hm(last)),
    ];
    h.push_str("<section class=\"grid\">");
    for (k, v) in cells {
        let alert = matches!(k, "Damaged clips" | "Not safe") && v != "0";
        h.push_str(&format!(
            "<div class=\"cell\"><div class=\"label\">{}</div><div class=\"value{}\">{}</div></div>",
            esc(k),
            if alert { " bad" } else { "" },
            esc(&v)
        ));
    }
    h.push_str("</section>");

    // Attention first: this is what production reads.
    let mut attention: Vec<String> = Vec::new();
    for r in rolls {
        let who = format!("{} / {}", r.meta.camera_id, r.meta.roll_id);
        for i in &r.media_issues {
            attention.push(format!("<b>{}</b> · damaged clip {}: {}", esc(&who), esc(&i.dest_rel), esc(&i.detail)));
        }
        if !r.safe {
            attention.push(format!(
                "<b>{}</b> · never reached {} verified copies ({:?}). Keep the card.",
                esc(&who),
                r.min_copies,
                r.status
            ));
        }
        if r.excluded_files > 0 {
            attention.push(format!(
                "<b>{}</b> · partial offload: {} file(s), {} left on the card by the file filter",
                esc(&who),
                r.excluded_files,
                human_bytes(r.excluded_bytes)
            ));
        }
        for e in r.errors.iter().take(3) {
            attention.push(format!("<b>{}</b> · {}", esc(&who), esc(e)));
        }
    }
    if !attention.is_empty() {
        h.push_str("<section class=\"issues\"><h2>Needs attention</h2><ul>");
        for a in &attention {
            h.push_str(&format!("<li>{a}</li>"));
        }
        h.push_str("</ul></section>");
    }

    // Rolls per camera.
    let mut by_cam: BTreeMap<&str, Vec<&CatalogRoll>> = BTreeMap::new();
    for r in rolls {
        by_cam.entry(r.meta.camera_id.as_str()).or_default().push(r);
    }
    h.push_str("<section><h2>Rolls</h2><table><thead><tr><th>Camera</th><th>Roll</th><th>Card</th><th>Time</th><th>Clips</th><th>Size</th><th>Copies</th><th>Status</th></tr></thead><tbody>");
    for (cam, list) in &by_cam {
        for r in list {
            let copies: Vec<String> = r
                .dests
                .iter()
                .map(|d| format!("<span class=\"{}\">{} {}</span>", if d.complete { "good" } else { "bad" }, if d.complete { "✓" } else { "✗" }, esc(&d.volume_name)))
                .collect();
            let mut status = if r.safe { "<span class=\"good\">Verified</span>".to_string() } else { "<span class=\"bad\">Not safe</span>".to_string() };
            if !r.media_issues.is_empty() {
                status.push_str(&format!(" · <span class=\"bad\">{} damaged</span>", r.media_issues.len()));
            }
            if r.excluded_files > 0 {
                status.push_str(&format!(" · <span class=\"warn\">partial ({} not copied)</span>", r.excluded_files));
            }
            h.push_str(&format!(
                "<tr><td>{}</td><td><b>{}</b></td><td>{}{}</td><td class=\"num\">{}–{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td>{}</td><td>{}</td></tr>",
                esc(cam),
                esc(&r.meta.roll_id),
                esc(&r.source_label),
                r.card_vendor.as_ref().map(|v| format!(" · {}", esc(v))).unwrap_or_default(),
                hm(Some(r.created_at)),
                hm(r.finished_at),
                r.files.iter().filter(|f| is_main_clip(&f.rel)).count(),
                human_bytes(r.total_bytes()),
                copies.join("<br>"),
                status
            ));
        }
    }
    h.push_str("</tbody></table></section>");

    // Drives: where today's footage lives.
    let mut drives: BTreeMap<String, (usize, u64, usize)> = BTreeMap::new();
    for r in rolls {
        for d in &r.dests {
            let e = drives.entry(d.volume_name.clone()).or_default();
            if d.complete {
                e.0 += 1;
                e.1 += r.total_bytes();
            } else {
                e.2 += 1;
            }
        }
    }
    h.push_str("<section><h2>Drives</h2><table><thead><tr><th>Drive</th><th>Complete rolls</th><th>Footage</th><th>Incomplete</th></tr></thead><tbody>");
    for (name, (ok, b, bad)) in &drives {
        h.push_str(&format!(
            "<tr><td><b>{}</b></td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num {}\">{}</td></tr>",
            esc(name),
            ok,
            human_bytes(*b),
            if *bad > 0 { "bad" } else { "" },
            bad
        ));
    }
    h.push_str("</tbody></table></section>");

    h.push_str(&format!(
        "<footer>Generated {} by {} · Every copy verified by read-back from its destination · Per-roll camera reports and ASC MHL are in each roll's report folder</footer>",
        esc(&input.generated.format("%Y-%m-%d %H:%M:%S %:z").to_string()),
        esc(input.tool)
    ));
    h.push_str("</div></body></html>");
    h
}

const CSS: &str = r#"@media print,screen and (min-width:821px){.grid{grid-template-columns:repeat(5,1fr)}}
.value.bad{color:var(--bad)}.issues li{margin:4px 0}
.num{font-variant-numeric:tabular-nums;white-space:nowrap}.good{color:var(--good)}.bad{color:var(--bad);font-weight:600}.warn{color:var(--warn)}
@media screen and (max-width:820px){table{font-size:12px}}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogDest, CatalogFile};
    use crate::hashing::HashAlgo;
    use crate::integrity::{IssueKind, MediaIssue};
    use crate::job::JobPhase;
    use crate::preset::RollMeta;

    fn roll(cam: &str, roll: &str, safe: bool) -> CatalogRoll {
        CatalogRoll {
            job_id: format!("{cam}-{roll}"),
            created_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
            status: if safe { JobPhase::Completed } else { JobPhase::Failed },
            meta: RollMeta {
                shoot_date: "20261120".into(),
                project_name: "TVC <X>".into(),
                media_category: "01_FOOTAGE".into(),
                shoot_day: "Day02".into(),
                camera_id: cam.into(),
                roll_id: roll.into(),
                dit_name: "Linh".into(),
            },
            source_label: "Untitled".into(),
            card_vendor: Some("Sony".into()),
            fingerprint: "fp".into(),
            algo: HashAlgo::Xxh64,
            safe,
            safe_at: None,
            min_copies: 2,
            dests: vec![CatalogDest { volume_name: "SSD A".into(), root: "/Volumes/A".into(), roll_dir: "/Volumes/A/x".into(), primary: true, complete: safe }],
            files: vec![
                CatalogFile { rel: "PRIVATE/M4ROOT/CLIP/C0001.MP4".into(), dest: None, size: 2_000_000_000, mtime: 0, hash: None },
                CatalogFile { rel: "PRIVATE/M4ROOT/CLIP/C0001M01.XML".into(), dest: None, size: 2_000, mtime: 0, hash: None },
            ],
            excluded_files: 0,
            excluded_bytes: 0,
            media_issues: vec![],
            errors: vec![],
            report_path: None,
            report_dirs: vec![],
        }
    }

    #[test]
    fn summarises_and_flags_attention() {
        let a = roll("CAM_A", "A001", true);
        let mut b = roll("CAM_B", "B001", false);
        b.media_issues.push(MediaIssue { rel: "C0002.MP4".into(), dest_rel: "C0002.MP4".into(), kind: IssueKind::NoIndex, detail: "no index".into() });
        b.excluded_files = 3;
        let branding = ReportBranding::default();
        let html = render(&DayReportInput {
            project: "TVC <X>",
            shoot_date: "20261120",
            rolls: vec![&a, &b],
            branding: &branding,
            tool: "RollVault test",
            generated: Local::now(),
        });
        assert!(html.contains("TVC &lt;X&gt;"));
        assert!(html.contains("ATTENTION REQUIRED"));
        assert!(html.contains("damaged clip C0002.MP4"));
        assert!(html.contains("partial offload: 3 file(s)"));
        assert!(html.contains("<b>A001</b>") && html.contains("<b>B001</b>"));
        assert_eq!(file_name("TVC X", "20261120"), "20261120_TVC_X_DayReport");
        let ok = render(&DayReportInput { project: "P", shoot_date: "20261120", rolls: vec![&a], branding: &branding, tool: "t", generated: Local::now() });
        assert!(ok.contains("ALL CARDS VERIFIED"));
    }
}
