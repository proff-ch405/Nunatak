import { describe, expect, it } from "vitest";
import { bytes, percent, words } from "./format";
import { buildTree, folders } from "./views/Torrents";
import { doneBytes, summary } from "./views/Jobs";
import { detailText } from "./views/Audit";
import { fileBase64 } from "./acquire";
import { intentWords } from "./acquire";
import type { Job } from "./types";

describe("format", () => {
  it("uses decimal units", () => {
    expect(bytes(0)).toBe("0 B");
    expect(bytes(1500)).toBe("1.5 KB");
    expect(bytes(2_000_000_000_000)).toBe("2.0 TB");
    expect(bytes(null)).toBe("unknown");
  });
  it("clamps percentages", () => {
    expect(percent(5, 0)).toBe(0);
    expect(percent(150, 100)).toBe(100);
  });
  it("turns snake case into words", () => {
    expect(words("dry_run")).toBe("dry run");
  });
});

describe("folders", () => {
  it("lists every parent folder once", () => {
    const files = [
      { path: "config.json", size: 1, sha256: null },
      { path: "onnx/model.onnx", size: 1, sha256: null },
      { path: "onnx/fp16/model.onnx", size: 1, sha256: null },
    ];
    expect(folders(files)).toEqual(["onnx", "onnx/fp16"]);
  });
});

describe("job summary", () => {
  it("describes a download that fell back to HTTPS", () => {
    const job: Job = {
      id: 1,
      kind: "acquire",
      state: "running",
      torrent_id: 1,
      target: {},
      progress: { stage: "http", bytes_total: 2000, bytes_done: 1000, http: true, http_bytes: 500 },
      attempts: 0,
      error: null,
      created_at: "",
      updated_at: "",
    };
    expect(summary(job)).toBe("fetching over HTTPS · 500 B of 2.0 KB");
    expect(doneBytes(job)).toBe(500);
    const after: Job = { ...job, progress: { ...job.progress, stage: "seed", bytes_done: 2000 } };
    expect(summary(after)).toBe("seed · 2.0 KB of 2.0 KB · 500 B fetched over HTTPS");
    expect(doneBytes(after)).toBe(2000);
  });
});

describe("audit and intents", () => {
  it("shows the plain fields of a detail", () => {
    expect(detailText({ reason: "over_budget", size: 5, nested: { a: 1 }, error: null })).toBe("reason: over_budget · size: 5");
    expect(detailText(null)).toBe("");
  });
  it("names intents in words", () => {
    expect(intentWords(["pin", "follow"])).toBe("pinned, followed");
  });
});

describe("buildTree", () => {
  it("groups files into folders with sizes and counts", () => {
    const tree = buildTree([
      { path: "config.json", size: 10, sha256: null },
      { path: "onnx/model.onnx", size: 100, sha256: null },
      { path: "onnx/fp16/model.onnx", size: 50, sha256: null },
    ]);
    expect(tree.size).toBe(160);
    expect(tree.files).toBe(3);
    expect(tree.leaves.map((f) => f.path)).toEqual(["config.json"]);
    const onnx = tree.dirs.get("onnx")!;
    expect(onnx.size).toBe(150);
    expect(onnx.files).toBe(2);
    expect(onnx.dirs.get("fp16")!.leaves.length).toBe(1);
  });
});

describe("fileBase64", () => {
  it("encodes bytes, including ones above 127", async () => {
    const blob = new Blob([new Uint8Array([0, 255, 100, 58])]);
    expect(await fileBase64(blob)).toBe("AP9kOg==");
  });
});

describe("moveText", () => {
  it("says how far a move or rolling download has got", async () => {
    const { moveText } = await import("./views/Overview");
    const m = (state: string, progress: Record<string, unknown> | null) => ({ job_id: 1, state, label: "x", progress });
    expect(moveText(m("queued", null))).toBe("waiting");
    expect(moveText(m("running", { files_total: 4, files_moved: 1, rolling: true }))).toBe(
      "1 of 4 files moved to the archive",
    );
    expect(moveText(m("running", { bytes_total: 200, bytes_done: 50 }))).toMatch(/^25% of /);
  });
});

describe("startDownload", () => {
  it("says when licence terms must be accepted first", async () => {
    const { vi } = await import("vitest");
    const { startDownload } = await import("./acquire");
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ error: "terms first", needs_terms: true }), { status: 403 })),
    );
    const row = { provider: "pirateface", external_id: "x", repo_id: "org/model", subset: null } as never;
    const n = await startDownload(row, ["a.bin"]);
    expect(n.error).toBe(true);
    expect(n.terms).toEqual({ repo: "org/model", files: ["a.bin"] });
    vi.unstubAllGlobals();
  });
});
