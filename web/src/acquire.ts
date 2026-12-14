import { api, errorText } from "./api";
import type { CatalogRow, Job } from "./types";

export type Notice = { text: string; error: boolean };

export function rowLabel(r: CatalogRow): string {
  return r.subset ? `${r.repo_id} (${r.subset})` : r.repo_id;
}

/** Starts a download of one catalog listing, or of the chosen files in it, and says what happened. */
export async function startDownload(r: CatalogRow, files: string[] = []): Promise<Notice> {
  const label = rowLabel(r);
  try {
    const body = { provider: r.provider, external_id: r.external_id, ...(files.length > 0 ? { files } : {}) };
    const job = await api<Job>("/acquire", { method: "POST", body });
    return { text: `Queued ${label} as job ${job.id}. Follow it under Jobs.`, error: false };
  } catch (err) {
    return { text: `${label}: ${errorText(err)}`, error: true };
  }
}

/** A repository as `/find` read it. */
export interface RepoLookup {
  repo_type: string | null;
  repo_id: string;
  revision: string | null;
}

/** Downloads a Hugging Face repository over HTTPS and seeds it as a new torrent. */
export async function addFromHuggingFace(r: RepoLookup): Promise<Notice> {
  try {
    const job = await api<Job>("/snapshots", {
      method: "POST",
      body: { repo_type: r.repo_type ?? "model", repo_id: r.repo_id, revision: r.revision },
    });
    return { text: `Queued ${r.repo_id} from Hugging Face as job ${job.id}. Follow it under Jobs.`, error: false };
  } catch (err) {
    return { text: `${r.repo_id}: ${errorText(err)}`, error: true };
  }
}

/** "pin", "follow", "manual" as words for people. */
export function intentWords(intents: string[]): string {
  const names: Record<string, string> = { pin: "pinned", follow: "followed", manual: "added by hand" };
  return intents.map((i) => names[i] ?? i).join(", ");
}
