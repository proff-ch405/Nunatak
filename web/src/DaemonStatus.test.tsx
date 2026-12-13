import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { DaemonStatus } from "./DaemonStatus";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("DaemonStatus", () => {
  it("shows the version reported by /healthz", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ status: "ok", version: "1.2.3" }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);

    render(<DaemonStatus />);

    expect(await screen.findByText("version 1.2.3")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Running");
    expect(fetchMock).toHaveBeenCalledWith("/healthz", expect.anything());
  });

  it("reports the daemon as not reachable when the request fails", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("network error")));

    render(<DaemonStatus />);

    expect(await screen.findByText("Not reachable")).toBeInTheDocument();
  });
});
