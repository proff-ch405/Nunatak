import { useState } from "react";
import { type Notice, type TermsNeeded, acceptTermsAndDownload } from "./acquire";
import { api } from "./api";
import { useLoad } from "./useLoad";

interface Account {
  enabled: boolean;
  key: boolean;
  seeding_tracker: boolean;
}

interface License {
  id: string;
  name: string;
  label: string;
}

/**
 * Asks the admin to read a licence's terms on Pirate Face and accept them. Nunatak never accepts
 * terms on its own: nothing is sent until the box is ticked and the button pressed.
 */
export function Terms({ terms, onNotice }: { terms: TermsNeeded; onNotice: (n: Notice) => void }) {
  const account = useLoad((s) => api<Account>("/pirateface/account", { signal: s }));
  const licenses = useLoad((s) => api<License[]>("/pirateface/licenses", { signal: s }), "", undefined, []);
  const [license, setLicense] = useState("");
  const [agreed, setAgreed] = useState(false);
  const [busy, setBusy] = useState(false);
  const page = `https://pirateface.co/${terms.repo}`;

  if (account.data && !account.data.key) {
    return (
      <p className="muted small">
        Its licence requires accepting terms first. Read and accept them at{" "}
        <a href={page} target="_blank" rel="noreferrer">
          {page}
        </a>
        , or set PIRATEFACE_KEY for Nunatak so you can accept them here.
      </p>
    );
  }
  const send = async () => {
    setBusy(true);
    onNotice(await acceptTermsAndDownload(terms, license));
    setBusy(false);
  };
  return (
    <div className="terms">
      <p className="small">
        Its licence requires accepting terms first. Read them at{" "}
        <a href={page} target="_blank" rel="noreferrer">
          {page}
        </a>
        .
      </p>
      <label>
        Licence
        <select value={license} onChange={(e) => setLicense(e.target.value)}>
          <option value="">choose the licence named on that page</option>
          {(licenses.data ?? []).map((l) => (
            <option key={l.id} value={l.id}>
              {l.name || l.label || l.id}
            </option>
          ))}
        </select>
      </label>
      <label className="check">
        <input type="checkbox" checked={agreed} onChange={(e) => setAgreed(e.target.checked)} />I have read these terms and
        accept them
      </label>
      <button type="button" disabled={busy || !agreed || !license} onClick={() => void send()}>
        Accept and download
      </button>
    </div>
  );
}
