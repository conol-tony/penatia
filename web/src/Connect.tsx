import { type FormEvent, useState } from "react";
import { ApiError, api } from "./api";

interface Props {
  /** Why the screen is showing again, if a stored token stopped working. */
  reason: string | null;
  onConnected: (token: string) => void;
}

export function Connect({ reason, onConnected }: Props) {
  const [token, setToken] = useState("");
  const [checking, setChecking] = useState(false);
  const [problem, setProblem] = useState<string | null>(reason);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const candidate = token.trim();
    if (!candidate) return setProblem("Paste the owner token first.");
    setChecking(true);
    setProblem(null);
    try {
      await api.devices(candidate);
      onConnected(candidate);
    } catch (error) {
      setProblem(
        error instanceof ApiError && error.status === 401
          ? "That token was not accepted. Check it against PENATIA_OWNER_TOKEN in .env."
          : error instanceof ApiError && error.status === 0
            ? "The gateway cannot be reached. Is the stack running?"
            : "The gateway answered with an error. Try again in a moment.",
      );
    } finally {
      setChecking(false);
    }
  };

  return (
    <main className="connect">
      <form className="panel connect-card" onSubmit={submit} noValidate>
        <h1>Penatia</h1>
        <p className="quiet">
          This gateway needs a token before it shows anything. Paste the owner token from the <code>.env</code> file
          next to <code>compose.yaml</code>.
        </p>
        <label htmlFor="token">Owner token</label>
        <input
          id="token"
          type="password"
          autoComplete="off"
          spellCheck={false}
          autoFocus
          value={token}
          onChange={(event) => setToken(event.target.value)}
          aria-invalid={problem !== null}
          aria-describedby={problem ? "token-problem" : "token-note"}
        />
        {problem && (
          <p className="notice notice-problem" id="token-problem" role="alert">
            {problem}
          </p>
        )}
        <button type="submit" className="button button-primary" disabled={checking}>
          {checking ? "Checking token" : "Connect to gateway"}
        </button>
        <p className="quiet small" id="token-note">
          The token stays in this browser's local storage and is sent only to this gateway. Use "Sign out" in the
          Gateway menu to remove it.
        </p>
      </form>
    </main>
  );
}
