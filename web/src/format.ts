const UNITS = ["B", "KB", "MB", "GB", "TB", "PB"];

/** Decimal units, as disks are sold: 1 GB is 10^9 bytes. */
export function bytes(n: number | null | undefined): string {
  if (n === null || n === undefined) return "unknown";
  let value = n;
  let unit = 0;
  while (value >= 1000 && unit < UNITS.length - 1) {
    value /= 1000;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : 1;
  return `${value.toFixed(digits)} ${UNITS[unit]}`;
}

export function rate(n: number): string {
  return `${bytes(n)}/s`;
}

export function when(iso: string | null | undefined): string {
  if (!iso) return "never";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** "dry_run" → "dry run". */
export function words(s: string | null | undefined): string {
  return (s ?? "").replaceAll("_", " ");
}

export function percent(part: number, whole: number): number {
  if (whole <= 0) return 0;
  return Math.min(100, Math.max(0, (part / whole) * 100));
}
