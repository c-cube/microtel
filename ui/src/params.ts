export const PRESETS: [string, number][] = [
  ["15m", 900_000],
  ["1h", 3_600_000],
  ["3h", 10_800_000],
  ["6h", 21_600_000],
  ["1d", 86_400_000],
  ["3d", 259_200_000],
  ["7d", 604_800_000],
];

export const REFRESH: [string, number][] = [
  ["off", 0],
  ["10s", 10_000],
  ["30s", 30_000],
  ["1m", 60_000],
  ["5m", 300_000],
  ["30m", 1_800_000],
];

export const DEFAULT_RANGE_MS = 3_600_000;

// the newest bucket stays visible with a small right pad
export const TO_PAD_MS = 60_000;

export const presetOf = (fromMs: number, toMs: number) =>
  PRESETS.find(([, ms]) => {
    const w = toMs - fromMs;
    return Math.abs(w - TO_PAD_MS - ms) < 2000 || Math.abs(w - ms) < 2000;
  })?.[0];

// Window for a refresh tick: a preset range that still ends near now slides
// forward with the clock; anything else (custom or historical) stays put.
export function slidWindow(fromMs: number, toMs: number, refreshMs: number): { from: number; to: number } | null {
  const name = presetOf(fromMs, toMs);
  if (!name || toMs < Date.now() - 2 * refreshMs - TO_PAD_MS) return null;
  const ms = PRESETS.find(([n]) => n === name)![1];
  return { from: Date.now() - ms, to: Date.now() + TO_PAD_MS };
}

// finite number from a URL param, else the fallback
export const numParam = (raw: unknown, fallback: number): number => {
  const n = typeof raw === "string" && raw !== "" ? Number(raw) : NaN;
  return Number.isFinite(n) ? n : fallback;
};

export function svcsList(raw: unknown): string[] {
  return stringList(raw);
}

export function stringList(raw: unknown): string[] {
  if (typeof raw !== "string" || !raw) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (Array.isArray(parsed) && parsed.every((v) => typeof v === "string")) return parsed;
  } catch {
    // Older URLs used comma-separated lists.
  }
  return raw.split(",").filter(Boolean);
}

export function jsonStringList(raw: unknown, fallback: string[] = []): string[] {
  if (typeof raw !== "string") return fallback;
  try {
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) && parsed.every((v) => typeof v === "string") ? parsed : fallback;
  } catch {
    return fallback;
  }
}
