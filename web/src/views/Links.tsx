import { useState } from "react";
import { api, errorText } from "../api";
import { when } from "../format";
import type { TokenInfo } from "../types";
import { useLoad } from "../useLoad";

export function Links() {
  const tokens = useLoad((s) => api<TokenInfo[]>("/downloads/tokens", { signal: s }));
  const [error, setError] = useState<string | null>(null);

  const revoke = async (id: number) => {
    setError(null);
    try {
      await api(`/downloads/tokens/${id}`, { method: "DELETE" });
      tokens.reload();
    } catch (err) {
      setError(errorText(err));
    }
  };

  return (
    <section className="card wide" aria-labelledby="links-heading">
      <h2 id="links-heading">Download links</h2>
      <p className="muted">
        Create a link from a torrent under Torrents. Links work without a login until they expire, so revoke any you no longer
        need.
      </p>
      {tokens.error && <p className="error">{tokens.error}</p>}
      {error && <p className="error">{error}</p>}
      <div className="table-scroll">
        <table>
          <thead>
            <tr>
              <th>For</th>
              <th>Folder</th>
              <th>Created</th>
              <th>Expires</th>
              <th>
                <span className="visually-hidden">Action</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {tokens.data?.map((t) => (
              <tr key={t.id}>
                <td className="repo">{t.label ?? `torrent ${t.torrent_id}`}</td>
                <td>{t.prefix || "all files"}</td>
                <td>{when(t.created_at)}</td>
                <td>{t.revoked_at ? `revoked ${when(t.revoked_at)}` : t.active ? when(t.expires_at) : `expired ${when(t.expires_at)}`}</td>
                <td>
                  {t.active && (
                    <button type="button" className="small-button quiet" onClick={() => void revoke(t.id)}>
                      Revoke
                    </button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
      </table>
      </div>
      {tokens.data?.length === 0 && <p className="muted">No links yet.</p>}
    </section>
  );
}
