import { api, errorText } from "./api";
import type { CatalogRow, Job } from "./types";

export type Notice = { text: string; error: boolean };

export function rowLabel(r: CatalogRow): string {
  return r.subset ? `${r.repo_id} (${r.subset})` : r.repo_id;
}

/** Starts a download of one catalog listing and says what happened. */
export async function startDownload(r: CatalogRow): Promise<Notice> {
  const label = rowLabel(r);
  try {
    const job = await api<Job>("/acquire", { method: "POST", body: { provider: r.provider, external_id: r.external_id } });
    return { text: `Queued ${label} as job ${job.id}. Follow it under Jobs.`, error: false };
  } catch (err) {
    return { text: `${label}: ${errorText(err)}`, error: true };
  }
}

/** "pin", "follow", "manual" as words for people. */
export function intentWords(intents: string[]): string {
  const names: Record<string, string> = { pin: "pinned", follow: "followed", manual: "added by hand" };
  return intents.map((i) => names[i] ?? i).join(", ");
}
