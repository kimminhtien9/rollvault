import type { Algo, FileFilter, Kind, NamingRule, Tier, VolumeInfo } from "../types";
import { todayYmd } from "./format";
import type { ThemePref } from "./theme";

export const DEFAULT_ROLL_TEMPLATE = "{date}_{project}/{category}/{day}/{camera}/{roll}";
export const DEFAULT_REPORT_TEMPLATE = "{date}_{project}/03_DIT_REPORTS";

export interface Project {
  id: string;
  projectName: string;
  shootDate: string;
  shootDay: string;
  mediaCategory: string;
  /** camera id -> next roll id */
  cameras: Record<string, string>;
  lastCamera: string;
  /** preset last applied to this project (display only) */
  presetId: string | null;
}

/** A named offload setup a team can share as a .json file. */
export interface Preset {
  id: string;
  name: string;
  rollTemplate: string;
  reportTemplate: string;
  algo: Algo;
  minCopies: number;
  sourceVerify: boolean;
  generateReport: boolean;
  reportPdf: boolean;
  /** dates are never stored: they belong to one card, not to a setup */
  filter: FileFilter;
  naming: NamingRule;
  /** destination path -> tier */
  destTiers: Record<string, Tier>;
}

export const PRESET_FILE_KIND = "rollvault-presets";

export interface Settings {
  version: 1;
  language: "en" | "vi";
  theme: ThemePref;
  /** days to keep completed jobs in the history; 0 = forever */
  historyKeepDays: number;
  ditName: string;
  company: string;
  logoDataUri: string | null;
  location: string;
  sounds: boolean;
  notifications: boolean;
  rollTemplate: string;
  reportTemplate: string;
  algo: Algo;
  minCopies: number;
  sourceVerify: boolean;
  generateReport: boolean;
  reportPdf: boolean;
  projects: Project[];
  activeProjectId: string | null;
  /** volume uuid (or mount point) -> kind chosen by the user */
  kindOverrides: Record<string, Kind>;
  /** destination path -> tier the user last used */
  destTiers: Record<string, Tier>;
  customDestinations: string[];
  filter: FileFilter;
  naming: NamingRule;
  presets: Preset[];
  /** team update manifest URL (empty = no update check) */
  updateUrl: string;
}

export function defaultFilter(): FileFilter {
  return { skip_proxies: false, media: "all", only_new: false, date_from: "", date_to: "" };
}

export function defaultNaming(): NamingRule {
  return { layout: "keep", template: "" };
}

export const NAME_TOKENS = ["roll", "camera", "orig", "clip", "seq", "time", "date", "day", "project"];

export function filterActive(f: FileFilter): boolean {
  return f.skip_proxies || f.media !== "all" || f.only_new || !!f.date_from || !!f.date_to;
}

export function namingActive(n: NamingRule): boolean {
  return n.layout === "flat" || n.template.trim() !== "";
}

function normalizeFilter(raw: unknown): FileFilter {
  const d = defaultFilter();
  if (!raw || typeof raw !== "object") return d;
  const r = raw as Partial<FileFilter>;
  return {
    skip_proxies: r.skip_proxies === true,
    media: r.media === "video" || r.media === "photo" ? r.media : "all",
    only_new: r.only_new === true,
    date_from: typeof r.date_from === "string" && /^\d{8}$/.test(r.date_from) ? r.date_from : "",
    date_to: typeof r.date_to === "string" && /^\d{8}$/.test(r.date_to) ? r.date_to : "",
  };
}

function normalizeNaming(raw: unknown): NamingRule {
  if (!raw || typeof raw !== "object") return defaultNaming();
  const r = raw as Partial<NamingRule>;
  return { layout: r.layout === "flat" ? "flat" : "keep", template: typeof r.template === "string" ? r.template : "" };
}

/** Accept a preset from settings or from a shared file; drop anything malformed. */
export function normalizePreset(raw: unknown): Preset | null {
  if (!raw || typeof raw !== "object") return null;
  const r = raw as Partial<Preset>;
  if (typeof r.name !== "string" || !r.name.trim()) return null;
  const d = defaultSettings();
  const tiers: Record<string, Tier> = {};
  for (const [k, v] of Object.entries(r.destTiers ?? {})) if (v === "primary" || v === "cascade") tiers[k] = v;
  return {
    id: typeof r.id === "string" && r.id ? r.id : uid(),
    name: r.name.trim().slice(0, 80),
    rollTemplate: typeof r.rollTemplate === "string" && r.rollTemplate.trim() ? r.rollTemplate : d.rollTemplate,
    reportTemplate: typeof r.reportTemplate === "string" && r.reportTemplate.trim() ? r.reportTemplate : d.reportTemplate,
    algo: ALGOS.some((a) => a.id === r.algo) ? (r.algo as Algo) : d.algo,
    minCopies: [1, 2, 3].includes(r.minCopies as number) ? (r.minCopies as number) : d.minCopies,
    sourceVerify: r.sourceVerify === true,
    generateReport: r.generateReport !== false,
    reportPdf: r.reportPdf !== false,
    filter: { ...normalizeFilter(r.filter), date_from: "", date_to: "" },
    naming: normalizeNaming(r.naming),
    destTiers: tiers,
  };
}

export function presetFromSettings(s: Settings, name: string): Preset {
  return {
    id: uid(),
    name: name.trim().slice(0, 80),
    rollTemplate: s.rollTemplate,
    reportTemplate: s.reportTemplate,
    algo: s.algo,
    minCopies: s.minCopies,
    sourceVerify: s.sourceVerify,
    generateReport: s.generateReport,
    reportPdf: s.reportPdf,
    filter: { ...s.filter, date_from: "", date_to: "" },
    naming: { ...s.naming },
    destTiers: { ...s.destTiers },
  };
}

/** Settings patch that applies a preset (the card's date range is cleared). */
export function applyPreset(p: Preset): Partial<Settings> {
  return {
    rollTemplate: p.rollTemplate,
    reportTemplate: p.reportTemplate,
    algo: p.algo,
    minCopies: p.minCopies,
    sourceVerify: p.sourceVerify,
    generateReport: p.generateReport,
    reportPdf: p.reportPdf,
    filter: { ...p.filter, date_from: "", date_to: "" },
    naming: { ...p.naming },
    destTiers: { ...p.destTiers },
  };
}

export const HISTORY_KEEP_DAYS = [0, 30, 90, 180, 365];

function uid(): string {
  return Math.random().toString(36).slice(2, 10) + Date.now().toString(36);
}

export function newProject(name = "New project"): Project {
  return {
    id: uid(),
    projectName: name,
    shootDate: todayYmd(),
    shootDay: "Day01",
    mediaCategory: "01_FOOTAGE",
    cameras: {},
    lastCamera: "CAM_A",
    presetId: null,
  };
}

export function defaultSettings(): Settings {
  const p = newProject("TVC_BrandX");
  return {
    version: 1,
    language: "en",
    theme: "system",
    historyKeepDays: 0,
    ditName: "",
    company: "",
    logoDataUri: null,
    location: "",
    sounds: true,
    notifications: true,
    rollTemplate: DEFAULT_ROLL_TEMPLATE,
    reportTemplate: DEFAULT_REPORT_TEMPLATE,
    algo: "xxh64",
    minCopies: 2,
    sourceVerify: false,
    generateReport: true,
    reportPdf: true,
    projects: [p],
    activeProjectId: p.id,
    kindOverrides: {},
    destTiers: {},
    customDestinations: [],
    filter: defaultFilter(),
    naming: defaultNaming(),
    presets: [],
    updateUrl: "",
  };
}

export function normalizeSettings(raw: unknown): Settings {
  const d = defaultSettings();
  if (!raw || typeof raw !== "object") return d;
  const r = raw as Partial<Settings>;
  const merged: Settings = { ...d, ...r, version: 1 };
  if (!Array.isArray(merged.projects) || merged.projects.length === 0) {
    merged.projects = d.projects;
    merged.activeProjectId = d.activeProjectId;
  }
  merged.projects = merged.projects.map((p) => ({ ...newProject(), ...p, cameras: { ...(p.cameras ?? {}) } }));
  if (!merged.projects.some((p) => p.id === merged.activeProjectId)) merged.activeProjectId = merged.projects[0].id;
  merged.kindOverrides = { ...(r.kindOverrides ?? {}) };
  merged.destTiers = { ...(r.destTiers ?? {}) };
  merged.customDestinations = Array.isArray(r.customDestinations) ? r.customDestinations : [];
  if (![1, 2, 3].includes(merged.minCopies)) merged.minCopies = 2;
  if (merged.language !== "vi") merged.language = "en";
  if (!["system", "light", "dark"].includes(merged.theme)) merged.theme = "system";
  if (!HISTORY_KEEP_DAYS.includes(merged.historyKeepDays)) merged.historyKeepDays = 0;
  merged.filter = normalizeFilter(r.filter);
  merged.naming = normalizeNaming(r.naming);
  merged.presets = Array.isArray(r.presets) ? r.presets.map(normalizePreset).filter((p): p is Preset => !!p) : [];
  merged.updateUrl = typeof r.updateUrl === "string" ? r.updateUrl : "";
  return merged;
}

/** "CAM_B_FX3" -> "B001", "DRONE" -> "D001". */
export function guessFirstRoll(camera: string): string {
  const m = camera.match(/CAM[_\- ]?([A-Za-z])/i);
  const letter = (m ? m[1] : camera.replace(/[^A-Za-z]/g, "")[0] ?? "A").toUpperCase();
  return `${letter}001`;
}

export function volumeKey(v: VolumeInfo): string {
  return v.volume_uuid ?? v.mount_point;
}

export const ALGOS: { id: Algo; label: string; hint: string }[] = [
  { id: "xxh64", label: "xxHash64", hint: "Most widely supported; ASC MHL + MHL v1.1" },
  { id: "xxh128", label: "XXH128", hint: "ASC MHL default; ASC MHL only" },
  { id: "xxh3", label: "XXH3-64", hint: "Fastest on Apple Silicon; ASC MHL only" },
  { id: "md5", label: "MD5", hint: "When a client requires MD5; slower" },
];

export const KIND_LABEL: Record<Kind, string> = {
  ssd: "SSD",
  hdd: "HDD",
  network: "NAS",
  unknown: "Unknown",
};
