import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { App } from "./App";

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}

/** A fake daemon: answers by method and path. */
function daemon(routes: Record<string, (init?: RequestInit) => Response>) {
  const calls: { method: string; url: string; init?: RequestInit }[] = [];
  const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    calls.push({ method, url, ...(init ? { init } : {}) });
    const path = url.split("?")[0] ?? url;
    const handler = routes[`${method} ${path}`];
    return handler ? handler(init) : json({ error: "not found" }, 404);
  });
  vi.stubGlobal("fetch", fetchMock);
  return calls;
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  window.location.hash = "";
});

describe("App", () => {
  it("asks for the setup code on first start and sends it with the new password", async () => {
    const calls = daemon({
      "GET /api/v1/auth/status": () => json({ setup_required: true, authenticated: false, csrf_token: null }),
      "POST /api/v1/auth/setup": () => json({ csrf_token: "c1" }),
      "GET /api/v1/storage": () => json({ configured: false, volumes: [] }),
      "GET /api/v1/engine": () => json({ state: "disabled", version: null, libtorrent: null, listening: [], restarts: 0, last_error: null }),
      "GET /api/v1/vpn": () => json({ configured: false }),
      "GET /api/v1/providers": () => json([]),
    });
    render(<App />);
    fireEvent.change(await screen.findByLabelText("Setup code"), { target: { value: "ABCD-EFGH" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "correct horse battery" } });
    fireEvent.change(screen.getByLabelText("Password again"), { target: { value: "correct horse battery" } });
    fireEvent.click(screen.getByRole("button", { name: "Set password" }));

    expect(await screen.findByText(/No volumes are configured/)).toBeInTheDocument();
    expect(screen.getByText(/No VPN is configured/)).toBeInTheDocument();
    const setup = calls.find((c) => c.method === "POST");
    expect(JSON.parse(String(setup?.init?.body))).toEqual({ setup_code: "ABCD-EFGH", password: "correct horse battery" });
  });

  it("refuses mismatched passwords without calling the daemon", async () => {
    const calls = daemon({
      "GET /api/v1/auth/status": () => json({ setup_required: true, authenticated: false, csrf_token: null }),
    });
    render(<App />);
    fireEvent.change(await screen.findByLabelText("Password"), { target: { value: "one password here" } });
    fireEvent.change(screen.getByLabelText("Password again"), { target: { value: "another password" } });
    fireEvent.change(screen.getByLabelText("Setup code"), { target: { value: "X" } });
    fireEvent.click(screen.getByRole("button", { name: "Set password" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("do not match");
    expect(calls.filter((c) => c.method === "POST")).toHaveLength(0);
  });

  it("queues a download from the catalog with the CSRF token", async () => {
    window.location.hash = "#/catalog";
    const calls = daemon({
      "GET /api/v1/auth/status": () => json({ setup_required: false, authenticated: true, csrf_token: "tok" }),
      "GET /api/v1/catalog": () =>
        json({
          total: 1,
          limit: 50,
          offset: 0,
          items: [
            {
              snapshot_id: 3,
              intents: [],
              provider: "openface",
              external_id: "org/model@abc",
              repo_type: "model",
              repo_id: "org/model",
              revision: "abc",
              subset: null,
              license: "mit",
              tier: 0,
              health: "endangered",
              seeders: 2,
              size_bytes: 5_000_000_000,
              file_count: 3,
              ready: true,
              held: false,
              security_status: "safe",
            },
          ],
        }),
      "POST /api/v1/acquire": () => json({ id: 7 }, 201),
    });
    render(<App />);
    expect(await screen.findByText("org/model")).toBeInTheDocument();
    expect(screen.getByText("5.0 GB")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Download" }));
    expect(await screen.findByText(/Queued org\/model as job 7/)).toBeInTheDocument();

    const post = calls.find((c) => c.method === "POST");
    expect((post?.init?.headers as Record<string, string>)["X-CSRF-Token"]).toBe("tok");
    expect(JSON.parse(String(post?.init?.body))).toEqual({ provider: "openface", external_id: "org/model@abc" });
  });

  it("shows the daemon's error message", async () => {
    window.location.hash = "#/catalog";
    daemon({
      "GET /api/v1/auth/status": () => json({ setup_required: false, authenticated: true, csrf_token: "tok" }),
      "GET /api/v1/catalog": () => json({ error: "cannot read catalog" }, 500),
    });
    render(<App />);
    await waitFor(() => expect(screen.getByText("cannot read catalog")).toBeInTheDocument());
  });

  it("says plainly when the daemon does not answer", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => {
        throw new TypeError("Failed to fetch");
      }),
    );
    render(<App />);
    expect(await screen.findByText(/The daemon did not answer/)).toBeInTheDocument();
    expect(screen.queryByText(/Failed to fetch/)).not.toBeInTheDocument();
  });

  it("pins a snapshot from its page and browses its folders", async () => {
    window.location.hash = "#/snapshot/3";
    let pinned = false;
    const snapshot = () =>
      json({
        id: 3,
        repo_type: "model",
        repo_id: "org/model",
        revision: "abc",
        license: "mit",
        first_seen_at: "2026-12-01T00:00:00Z",
        file_count: 2,
        total_size: 30,
        files_held: 0,
        pinned,
        manual: false,
        follow: null,
        listings: [],
        held: [],
        other_revisions: [],
      });
    const calls = daemon({
      "GET /api/v1/auth/status": () => json({ setup_required: false, authenticated: true, csrf_token: "tok" }),
      "GET /api/v1/snapshots/3": snapshot,
      "PUT /api/v1/snapshots/3/pin": () => {
        pinned = true;
        return snapshot();
      },
      "GET /api/v1/snapshots/3/tree": () =>
        json({
          path: "",
          total: 2,
          offset: 0,
          entries: [
            { name: "onnx", path: "onnx", dir: true, size: 28, files: 1, files_held: 0, sha256: null },
            { name: "config.json", path: "config.json", dir: false, size: 2, files: 1, files_held: 0, sha256: "a".repeat(64) },
          ],
        }),
    });
    render(<App />);
    expect(await screen.findByText("org/model")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Pin" }));
    expect(await screen.findByRole("button", { name: "Unpin" })).toBeInTheDocument();
    expect(calls.some((c) => c.method === "PUT" && c.url === "/api/v1/snapshots/3/pin")).toBe(true);

    fireEvent.click(await screen.findByRole("button", { name: "onnx/" }));
    await waitFor(() => expect(calls.some((c) => c.url.includes("/tree?path=onnx"))).toBe(true));
  });
});
