import { useState, type FormEvent } from 'react';
import type { ConnectionConfig } from '../api';

interface Props {
  initialBaseUrl: string;
  authError: string | null;
  onConnect: (config: ConnectionConfig) => void;
}

export function ConnectGate({ initialBaseUrl, authError, onConnect }: Props) {
  const [baseUrl, setBaseUrl] = useState(initialBaseUrl);
  const [token, setToken] = useState('');
  const [localError, setLocalError] = useState<string | null>(null);

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    const trimmedToken = token.trim();
    if (!trimmedToken) {
      setLocalError('Paste the control token from ~/.config/dgate/control.token.');
      return;
    }
    setLocalError(null);
    onConnect({
      baseUrl: baseUrl.trim(),
      token: trimmedToken,
    });
  };

  const shownError = localError ?? authError;

  return (
    <main className="connect-shell">
      <section className="connect-card" aria-labelledby="connect-title">
        <h1 id="connect-title">Connect to Decision Gate</h1>
        <p className="connect-subtitle">
          Enter your hub URL (leave blank for this host) and the bearer token from{' '}
          <code className="mono">~/.config/dgate/control.token</code>.
        </p>

        <form onSubmit={handleSubmit} noValidate>
          <div className="field">
            <label htmlFor="dgate-url">Hub URL</label>
            <input
              id="dgate-url"
              type="url"
              value={baseUrl}
              onChange={(e) => setBaseUrl(e.target.value)}
              placeholder="Same origin (recommended over Tailscale)"
              autoComplete="url"
            />
            <span className="field-hint">Leave empty when served directly by dgate serve.</span>
          </div>

          <div className="field">
            <label htmlFor="dgate-token">
              Control token <span aria-hidden="true">*</span>
            </label>
            <input
              id="dgate-token"
              type="password"
              value={token}
              onChange={(e) => setToken(e.target.value)}
              required
              aria-required="true"
              aria-invalid={!!shownError}
              aria-describedby={shownError ? 'connect-error' : undefined}
              autoComplete="current-password"
            />
            {shownError && (
              <span id="connect-error" className="field-error" role="alert">
                {shownError}
              </span>
            )}
          </div>

          <button type="submit" className="btn btn-primary" style={{ width: '100%' }}>
            Connect to hub
          </button>
        </form>
      </section>
    </main>
  );
}
