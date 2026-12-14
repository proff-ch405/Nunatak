import { useState, type FormEvent } from "react";
import { api, errorText } from "./api";

/** First-time setup (with the code from the daemon's log) or login. */
export function Login({ setup, onDone }: { setup: boolean; onDone: (csrf: string) => void }) {
  const [code, setCode] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (setup && password !== confirm) {
      setError("The two passwords do not match.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const body = setup ? { setup_code: code, password } : { password };
      const answer = await api<{ csrf_token: string }>(setup ? "/auth/setup" : "/auth/login", { method: "POST", body });
      onDone(answer.csrf_token);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="card narrow" aria-labelledby="login-heading">
      <h2 id="login-heading">{setup ? "Set the admin password" : "Log in"}</h2>
      {setup && (
        <p className="muted">
          Enter the setup code from the daemon's log and choose a password of at least 12 characters.
        </p>
      )}
      <form onSubmit={submit} className="stack">
        {setup && (
          <label>
            Setup code
            <input value={code} onChange={(e) => setCode(e.target.value)} autoComplete="one-time-code" required />
          </label>
        )}
        <label>
          Password
          <input
            type="password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            autoComplete={setup ? "new-password" : "current-password"}
            required
          />
        </label>
        {setup && (
          <label>
            Password again
            <input type="password" value={confirm} onChange={(e) => setConfirm(e.target.value)} autoComplete="new-password" required />
          </label>
        )}
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        <button type="submit" disabled={busy}>
          {setup ? "Set password" : "Log in"}
        </button>
      </form>
    </section>
  );
}
