import { useEffect, useState } from "react";
import { CalendarCheck, FileText, FolderOpen, Loader, RotateCcw, Search, ShieldCheck, Trash, X } from "lucide-react";
import type { ClipHit, HistoryEntry, ReportDay } from "../types";
import { isActive } from "../types";
import { bytes, dateTime, ymdLabel } from "../lib/format";
import { useI18n } from "../i18n";
import { Button, Drawer, IconButton, Modal, Pill, Switch } from "./ui";

function ClipSearch(props: { onSearch: (q: string) => Promise<ClipHit[]>; onReveal: (path: string) => void }) {
  const { t } = useI18n();
  const [q, setQ] = useState("");
  const [hits, setHits] = useState<ClipHit[] | null>(null);
  const [busy, setBusy] = useState(false);
  const { onSearch } = props;
  useEffect(() => {
    const query = q.trim();
    if (!query) {
      setHits(null);
      return;
    }
    let alive = true;
    setBusy(true);
    const h = window.setTimeout(() => {
      onSearch(query)
        .then((r) => alive && setHits(r))
        .catch(() => alive && setHits([]))
        .finally(() => alive && setBusy(false));
    }, 300);
    return () => {
      alive = false;
      window.clearTimeout(h);
    };
  }, [q, onSearch]);
  return (
    <div className="mb-4">
      <div className="relative">
        <Search size={14} className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint" aria-hidden="true" />
        <input
          aria-label={t.searchPlaceholder}
          className="field num !pl-8"
          placeholder={t.searchPlaceholder}
          value={q}
          spellCheck={false}
          onChange={(e) => setQ(e.target.value)}
        />
        {q && (
          <span className="absolute top-1/2 right-1 -translate-y-1/2">
            <IconButton label={t.close} onClick={() => setQ("")}>
              <X size={13} aria-hidden="true" />
            </IconButton>
          </span>
        )}
      </div>
      {q.trim() && (
        <div aria-live="polite" className="mt-2">
          {busy && hits === null ? (
            <Loader size={14} className="animate-spin text-muted" aria-hidden="true" />
          ) : hits && hits.length === 0 ? (
            <p className="text-[12px] text-muted">{t.searchNone}</p>
          ) : (
            hits && (
              <>
                <p className="mb-1 text-[11.5px] text-faint">{t.searchHits(hits.length)}</p>
                <ul className="max-h-72 space-y-1 overflow-y-auto pr-1">
                  {hits.map((h) => (
                    <li key={`${h.job_id}/${h.rel}`} className="rounded-[var(--radius-control)] border border-line bg-raised px-2.5 py-1.5">
                      <div className="flex items-baseline gap-2">
                        <span className="num truncate font-semibold" title={h.dest_rel}>
                          {h.name}
                        </span>
                        <span className="num shrink-0 text-[11.5px] text-muted">
                          {h.meta.camera_id} / {h.meta.roll_id}
                        </span>
                        <span className="flex-1" />
                        <span className="num shrink-0 text-[11.5px] text-faint">{bytes(h.size)}</span>
                      </div>
                      <div className="text-[11.5px] text-faint">
                        {h.meta.project_name} · {h.meta.shoot_day} · {ymdLabel(h.meta.shoot_date)}
                        {h.rel !== h.dest_rel ? ` · ${h.rel.split("/").pop()}` : ""}
                      </div>
                      <div className="mt-1 flex flex-wrap gap-1">
                        {h.copies.map((c) =>
                          c.online ? (
                            <button
                              type="button"
                              key={c.roll_dir}
                              title={c.path}
                              onClick={() => props.onReveal(c.path)}
                              className="inline-flex h-5 cursor-pointer items-center gap-1 rounded-full border border-good/40 bg-good-soft px-2 text-[11px] font-semibold text-good-ink hover:border-good"
                            >
                              <FolderOpen size={11} aria-hidden="true" /> {c.volume_name}
                            </button>
                          ) : (
                            <Pill key={c.roll_dir} tone={c.complete ? "neutral" : "bad"} title={`${c.path}\n${t.offline}`}>
                              {c.volume_name}
                            </Pill>
                          ),
                        )}
                      </div>
                    </li>
                  ))}
                </ul>
              </>
            )
          )}
        </div>
      )}
    </div>
  );
}

function DayReportModal(props: {
  loadDays: () => Promise<ReportDay[]>;
  defaultProject: string;
  defaultDate: string;
  onBuild: (project: string, date: string, pdf: boolean) => Promise<void>;
  onClose: () => void;
}) {
  const { t } = useI18n();
  const [days, setDays] = useState<ReportDay[] | null>(null);
  const [pick, setPick] = useState("");
  const [pdf, setPdf] = useState(true);
  const [busy, setBusy] = useState(false);
  const { loadDays, defaultProject, defaultDate } = props;
  useEffect(() => {
    loadDays()
      .then((d) => {
        setDays(d);
        const preferred = d.find((x) => x.project === defaultProject && x.shoot_date === defaultDate) ?? d[0];
        if (preferred) setPick(`${preferred.shoot_date}|${preferred.project}`);
      })
      .catch(() => setDays([]));
  }, [loadDays, defaultProject, defaultDate]);
  const [date, ...rest] = pick.split("|");
  const project = rest.join("|");
  return (
    <Modal
      title={t.dayReportTitle}
      onClose={props.onClose}
      actions={
        <>
          <Button onClick={props.onClose}>{t.cancel}</Button>
          <Button
            variant="primary"
            disabled={!pick || busy}
            onClick={() => {
              setBusy(true);
              props.onBuild(project, date, pdf).finally(() => setBusy(false));
            }}
          >
            {busy ? <Loader size={14} className="animate-spin" aria-hidden="true" /> : <CalendarCheck size={14} aria-hidden="true" />} {t.dayReportBuild}
          </Button>
        </>
      }
    >
      <p className="mb-3 text-[12.5px] text-muted">{t.dayReportHint}</p>
      {days === null ? (
        <Loader size={14} className="animate-spin text-muted" aria-hidden="true" />
      ) : days.length === 0 ? (
        <p className="text-muted">{t.dayReportNone}</p>
      ) : (
        <div className="space-y-3">
          <label className="block">
            <span className="mb-1 block text-[12px] font-medium text-muted">{t.dayReportPick}</span>
            <select className="field" value={pick} onChange={(e) => setPick(e.target.value)}>
              {days.map((d) => (
                <option key={`${d.shoot_date}|${d.project}`} value={`${d.shoot_date}|${d.project}`}>
                  {ymdLabel(d.shoot_date)} · {d.project} · {t.dayReportRolls(d.rolls)}
                </option>
              ))}
            </select>
          </label>
          <Switch checked={pdf} onChange={setPdf} label={t.dayReportPdf} hint={t.pdfHint} />
        </div>
      )}
    </Modal>
  );
}

export function HistoryDrawer(props: {
  entries: HistoryEntry[];
  activeIds: Set<string>;
  onClose: () => void;
  onResume: (id: string) => void;
  onReveal: (path: string) => void;
  onOpen: (path: string) => void;
  onVerify: (rollDir: string) => void;
  onDelete: (ids: string[]) => void;
  onSearch: (q: string) => Promise<ClipHit[]>;
  loadDays: () => Promise<ReportDay[]>;
  onDayReport: (project: string, date: string, pdf: boolean) => Promise<void>;
  defaultProject: string;
  defaultDate: string;
}) {
  const { t } = useI18n();
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [confirm, setConfirm] = useState<string[] | null>(null);
  const [dayReport, setDayReport] = useState(false);
  const sorted = [...props.entries].sort((a, b) => b.created_at.localeCompare(a.created_at));
  // Running jobs cannot be deleted.
  const deletable = sorted.filter((h) => !props.activeIds.has(h.job_id) && !isActive(h.status)).map((h) => h.job_id);
  const chosen = deletable.filter((id) => picked.has(id));
  const toggle = (id: string) =>
    setPicked((p) => {
      const n = new Set(p);
      if (!n.delete(id)) n.add(id);
      return n;
    });
  return (
    <Drawer title={t.historyTitle(sorted.length)} onClose={props.onClose} width={660} closeLabel={t.close}>
      <div className="mb-3 flex justify-end">
        <Button size="sm" onClick={() => setDayReport(true)}>
          <CalendarCheck size={13} aria-hidden="true" /> {t.dayReport}
        </Button>
      </div>
      <ClipSearch onSearch={props.onSearch} onReveal={props.onReveal} />
      {sorted.length === 0 ? (
        <p className="text-muted">{t.historyEmpty}</p>
      ) : (
        <p className="mb-3 text-[12px] text-faint">{t.historyHint}</p>
      )}
      {deletable.length > 0 && (
        <div className="mb-2 flex h-7 items-center gap-2">
          <label className="flex cursor-pointer items-center gap-2 text-[12px] text-muted">
            <input
              type="checkbox"
              className="accent-primary"
              checked={chosen.length === deletable.length}
              onChange={(e) => setPicked(new Set(e.target.checked ? deletable : []))}
            />
            {t.historySelectAll}
          </label>
          <span className="flex-1" />
          {chosen.length > 0 && (
            <Button size="sm" variant="danger" onClick={() => setConfirm(chosen)}>
              <Trash size={13} aria-hidden="true" /> {t.historyDeleteSelected(chosen.length)}
            </Button>
          )}
        </div>
      )}
      <ul className="space-y-2">
        {sorted.map((h) => {
          const running = isActive(h.status);
          const status = running ? t.historyStatus.running : t.historyStatus[h.status as keyof typeof t.historyStatus] ?? h.status;
          const tone = running ? "info" : h.status === "completed" ? "good" : h.status === "failed" ? "bad" : "warn";
          const resumable = !props.activeIds.has(h.job_id) && h.status !== "completed" && h.dests.some((d) => !d.complete);
          const done = h.dests.filter((d) => d.complete);
          return (
            <li key={h.job_id} className="rounded-[var(--radius-control)] border border-line bg-raised px-3 py-2.5">
              <div className="flex items-center gap-2">
                {deletable.includes(h.job_id) && (
                  <input
                    type="checkbox"
                    className="accent-primary"
                    aria-label={t.historySelect(h.meta.roll_id)}
                    checked={picked.has(h.job_id)}
                    onChange={() => toggle(h.job_id)}
                  />
                )}
                <span className="num text-[15px] font-bold">{h.meta.roll_id}</span>
                <span className="num text-muted">{h.meta.camera_id}</span>
                <Pill tone={tone}>{status}</Pill>
                {h.safe_to_eject && <Pill tone="good">{t.wasSafe}</Pill>}
                {h.media_issues > 0 && <Pill tone="bad">{t.damagedChip(h.media_issues)}</Pill>}
                {h.excluded_files > 0 && (
                  <Pill tone="warn" title={t.partialChip(h.excluded_files)}>
                    {t.partialPill}
                  </Pill>
                )}
                {h.renamed_files > 0 && <Pill tone="info">{t.renamedPill}</Pill>}
                <span className="flex-1" />
                <span className="num text-[12px] text-faint">{dateTime(h.created_at)}</span>
              </div>
              <div className="mt-1 text-[12px] text-muted">
                {h.meta.project_name} · {h.meta.shoot_day} · {h.source_label} · <span className="num">{h.file_count}</span> · <span className="num">{bytes(h.total_bytes)}</span>
              </div>
              <div className="mt-1.5 flex flex-wrap gap-1">
                {h.dests.map((d) =>
                  d.complete ? (
                    <button
                      type="button"
                      key={d.roll_dir}
                      title={t.reverifyCopy(d.volume_name, d.roll_dir)}
                      aria-label={t.reverifyCopy(d.volume_name, d.roll_dir)}
                      onClick={() => props.onVerify(d.roll_dir)}
                      className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-full border border-good/40 bg-good-soft px-2 text-[11.5px] font-semibold text-good-ink transition-colors hover:border-good"
                    >
                      <ShieldCheck size={12} aria-hidden="true" /> {d.tier === "primary" ? "T1" : "C"} · {d.volume_name}
                    </button>
                  ) : (
                    <Pill key={d.roll_dir} tone="bad" title={d.roll_dir}>
                      {d.tier === "primary" ? "T1" : "C"} · {d.volume_name}
                    </Pill>
                  ),
                )}
              </div>
              {h.errors.length > 0 && (
                <div className="mt-1 truncate text-[12px] text-bad-ink" title={h.errors.join("\n")}>
                  {h.errors[0]}
                </div>
              )}
              <div className="mt-2 flex gap-1.5">
                {done[0] && (
                  <Button size="sm" variant="ghost" onClick={() => props.onReveal(done[0].roll_dir)}>
                    <FolderOpen size={13} aria-hidden="true" /> {t.openFolder}
                  </Button>
                )}
                {h.report_path && (
                  <Button size="sm" variant="ghost" onClick={() => props.onOpen(h.report_path as string)}>
                    <FileText size={13} aria-hidden="true" /> {t.openReport}
                  </Button>
                )}
                {resumable && (
                  <Button size="sm" variant="primary" onClick={() => props.onResume(h.job_id)}>
                    <RotateCcw size={13} aria-hidden="true" /> {t.resume}
                  </Button>
                )}
                <span className="flex-1" />
                {deletable.includes(h.job_id) && (
                  <IconButton label={t.historyDelete} tone="danger" onClick={() => setConfirm([h.job_id])}>
                    <Trash size={14} aria-hidden="true" />
                  </IconButton>
                )}
              </div>
            </li>
          );
        })}
      </ul>
      {dayReport && (
        <DayReportModal
          loadDays={props.loadDays}
          defaultProject={props.defaultProject}
          defaultDate={props.defaultDate}
          onBuild={async (project, date, pdf) => {
            await props.onDayReport(project, date, pdf);
            setDayReport(false);
          }}
          onClose={() => setDayReport(false)}
        />
      )}
      {confirm && (
        <Modal
          tone="bad"
          title={t.historyDeleteTitle(confirm.length)}
          onClose={() => setConfirm(null)}
          actions={
            <>
              <Button onClick={() => setConfirm(null)}>{t.cancel}</Button>
              <Button
                variant="danger"
                onClick={() => {
                  props.onDelete(confirm);
                  setPicked(new Set());
                  setConfirm(null);
                }}
              >
                {t.historyDeleteConfirm}
              </Button>
            </>
          }
        >
          {t.historyDeleteBody}
        </Modal>
      )}
    </Drawer>
  );
}
