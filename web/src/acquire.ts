import { ApiError, api, errorText } from "./api";
import type { CatalogRow, Job } from "./types";

/** A Pirate Face listing whose licence terms must be accepted before it can be downloaded. */
export interface TermsNeeded {
  repo: string;
  files: string[];
}

export type Notice = { text: string; error: boolean; terms?: TermsNeeded };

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
    const terms = err instanceof ApiError && err.body?.needs_terms === true ? { repo: r.repo_id, files } : undefined;
    return { text: `${label}: ${errorText(err)}`, error: true, ...(terms ? { terms } : {}) };
  }
}

/** Accepts a licence's terms on Pirate Face for the admin, then downloads the listing it releases. */
export async function acceptTermsAndDownload(t: TermsNeeded, license: string): Promise<Notice> {
  try {
    const got = await api<{ provider: string; external_id: string }>("/pirateface/accept", {
      method: "POST",
      body: { repo: t.repo, license, accepted: true },
    });
    const body = { provider: got.provider, external_id: got.external_id, ...(t.files.length > 0 ? { files: t.files } : {}) };
    const job = await api<Job>("/acquire", { method: "POST", body });
    return { text: `Terms accepted. Queued ${t.repo} as job ${job.id}.`, error: false };
  } catch (err) {
    return { text: `${t.repo}: ${errorText(err)}`, error: true };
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

/** What `POST /imports` takes: exactly one of magnet, torrent (base64) or volume and path. */
export interface ImportBody {
  magnet?: string;
  torrent?: string;
  volume?: string;
  path?: string;
  repo_type?: "model" | "dataset";
  files?: string[];
}

/** Adds something no provider lists, and says what happened. */
export async function addImport(body: ImportBody, label: string): Promise<Notice> {
  try {
    const job = await api<Job>("/imports", { method: "POST", body });
    const how =
      job.kind === "import"
        ? body.magnet
          ? "It fetches the file list first, then downloads."
          : "It is made into a torrent, then seeded where it is."
        : "Follow it under Jobs.";
    return { text: `Queued ${label} as job ${job.id}. ${how}`, error: false };
  } catch (err) {
    return { text: `${label}: ${errorText(err)}`, error: true };
  }
}

/** A file's bytes as base64, for a .torrent upload. */
export async function fileBase64(file: Blob): Promise<string> {
  const buf = new Uint8Array(await file.arrayBuffer());
  let bin = "";
  for (let i = 0; i < buf.length; i += 0x8000) {
    bin += String.fromCharCode(...buf.subarray(i, i + 0x8000));
  }
  return btoa(bin);
}

/** "pin", "follow", "manual" as words for people. */
export function intentWords(intents: string[]): string {
  const names: Record<string, string> = { pin: "pinned", follow: "followed", manual: "added by hand" };
  return intents.map((i) => names[i] ?? i).join(", ");
}
