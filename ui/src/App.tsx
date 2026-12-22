import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { DgateClient, type ConnectionConfig } from './api';
import { ConnectGate } from './components/ConnectGate';
import { DecisionsView } from './components/DecisionsView';
import { RadarView } from './components/RadarView';
import { RulesView } from './components/RulesView';
import type {
  ApoHalt,
  ApoPeer,
  ApoPendingApproval,
  BloomInboxTag,
  Decision,
  ResolvedTasteRule,
  RuleProposal,
  StatusResponse,
  TasteRule,
} from './types';

type TabKey = 'decisions' | 'radar' | 'rules';

const STORAGE_KEY = 'dgate.connection.v1';
const PREFS_KEY = 'dgate.ui_prefs.v1';

interface UiPrefs {
  checkpointsFolded: boolean;
  pinnedProjects: string[];
}

function loadSavedConnection(): ConnectionConfig | null {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<ConnectionConfig>;
    if (typeof parsed.token === 'string' && parsed.token.trim().length > 0) {
      return {
        baseUrl: typeof parsed.baseUrl === 'string' ? parsed.baseUrl : '',
        token: parsed.token,
      };
    }
  } catch {
    // Ignore storage read errors
  }
  return null;
}

function loadUiPrefs(): UiPrefs {
  try {
    const raw = localStorage.getItem(PREFS_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<UiPrefs>;
      return {
        checkpointsFolded:
          typeof parsed.checkpointsFolded === 'boolean' ? parsed.checkpointsFolded : true,
        pinnedProjects: Array.isArray(parsed.pinnedProjects)
          ? parsed.pinnedProjects.filter((p): p is string => typeof p === 'string')
          : [],
      };
    }
  } catch {
    // Ignore storage read errors
  }
  return { checkpointsFolded: true, pinnedProjects: [] };
}

export function App() {
  const [connection, setConnection] = useState<ConnectionConfig | null>(() => loadSavedConnection());
  const [prefs, setPrefs] = useState<UiPrefs>(() => loadUiPrefs());
  const [authError, setAuthError] = useState<string | null>(null);
  const [activeTab, setActiveTab] = useState<TabKey>('decisions');
  const [sseState, setSseState] = useState<'connecting' | 'live' | 'reconnecting' | 'error'>(
    'connecting',
  );
  const [status, setStatus] = useState<StatusResponse | null>(null);
  const [decisions, setDecisions] = useState<Decision[]>([]);
  const [apoApprovals, setApoApprovals] = useState<ApoPendingApproval[]>([]);
  const [apoInboxError, setApoInboxError] = useState<string | null>(null);
  const [bloomTags, setBloomTags] = useState<BloomInboxTag[]>([]);
  const [bloomInboxError, setBloomInboxError] = useState<string | null>(null);
  const [proposals, setProposals] = useState<RuleProposal[]>([]);
  const [peers, setPeers] = useState<ApoPeer[]>([]);
  const [activeHalts, setActiveHalts] = useState<ApoHalt[]>([]);
  const [apoRadarError, setApoRadarError] = useState<string | null>(null);
  const [tasteRules, setTasteRules] = useState<ResolvedTasteRule[]>([]);
  const [mutedRules, setMutedRules] = useState<TasteRule[]>([]);
  const [bannerError, setBannerError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const refreshTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const updatePrefs = useCallback((updater: (prev: UiPrefs) => UiPrefs) => {
    setPrefs((prev) => {
      const next = updater(prev);
      try {
        localStorage.setItem(PREFS_KEY, JSON.stringify(next));
      } catch {
        // Ignore storage errors
      }
      return next;
    });
  }, []);

  const handleAuthError = useCallback((statusCode: number, detail: string) => {
    try {
      localStorage.removeItem(STORAGE_KEY);
    } catch {
      // Ignore storage errors
    }
    setConnection(null);
    setAuthError(`Authentication failed (${statusCode}): ${detail}`);
  }, []);

  const client = useMemo(
    () => (connection ? new DgateClient(connection, { onAuthError: handleAuthError }) : null),
    [connection, handleAuthError],
  );

  const refreshAll = useCallback(
    async (signal?: AbortSignal) => {
      if (!client) return;
      try {
        const [st, inbox, radar, taste] = await Promise.all([
          client.getStatus(signal),
          client.getInbox(undefined, signal),
          client.getRadar(signal),
          client.getTaste(undefined, signal),
        ]);
        if (signal?.aborted) return;
        setStatus(st);
        setDecisions(inbox.decisions);
        setApoApprovals(inbox.apo_approvals);
        setApoInboxError(inbox.apo_error ?? null);
        setBloomTags(inbox.bloom_tags ?? []);
        setBloomInboxError(inbox.bloom_error ?? null);
        setProposals(inbox.proposals);
        setPeers(radar.peers);
        setActiveHalts(radar.active_halts ?? []);
        setApoRadarError(radar.apo_error ?? null);
        setTasteRules(taste.effective);
        setMutedRules(taste.muted ?? []);
        setBannerError(null);
      } catch (err) {
        if (signal?.aborted) return;
        setBannerError(err instanceof Error ? err.message : 'Unable to reach Decision Gate hub.');
      }
    },
    [client],
  );

  useEffect(() => {
    if (!client) return;
    const ctrl = new AbortController();
    void refreshAll(ctrl.signal);

    const scheduleRefresh = () => {
      if (refreshTimerRef.current !== null) clearTimeout(refreshTimerRef.current);
      refreshTimerRef.current = setTimeout(() => {
        refreshTimerRef.current = null;
        void refreshAll();
      }, 200);
    };

    const unsubscribe = client.subscribeEvents(0, {
      onEvent: () => scheduleRefresh(),
      onStateChange: setSseState,
    });

    // Refetch immediately when returning to a backgrounded mobile PWA tab.
    const onVisible = () => {
      if (document.visibilityState === 'visible') {
        void refreshAll();
      }
    };
    const onFocus = () => void refreshAll();
    document.addEventListener('visibilitychange', onVisible);
    window.addEventListener('focus', onFocus);

    return () => {
      ctrl.abort();
      unsubscribe();
      document.removeEventListener('visibilitychange', onVisible);
      window.removeEventListener('focus', onFocus);
      if (refreshTimerRef.current !== null) clearTimeout(refreshTimerRef.current);
    };
  }, [client, refreshAll]);

  const handleConnect = (cfg: ConnectionConfig) => {
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(cfg));
    } catch {
      // Ignore storage errors
    }
    setAuthError(null);
    setConnection(cfg);
  };

  const handleDisconnect = () => {
    try {
      localStorage.removeItem(STORAGE_KEY);
    } catch {
      // Ignore storage errors
    }
    setConnection(null);
  };

  const handleMutated = useCallback(
    (msg: string) => {
      setNotice(msg);
      void refreshAll();
    },
    [refreshAll],
  );

  if (!connection || !client) {
    return (
      <ConnectGate initialBaseUrl="" authError={authError} onConnect={handleConnect} />
    );
  }

  const pendingTier2Count =
    decisions.filter((d) => d.state === 'pending_human').length +
    apoApprovals.length +
    bloomTags.length;
  const activeAgentCount = Math.max(
    peers.length,
    new Set(decisions.map((d) => d.apo_agent_id || d.id)).size,
  );

  const renderTabButtons = () => (
    <>
      <button
        type="button"
        role="tab"
        aria-selected={activeTab === 'decisions'}
        className="nav-tab"
        onClick={() => setActiveTab('decisions')}
      >
        Decisions
        <span className="tab-count">{pendingTier2Count}</span>
      </button>
      <button
        type="button"
        role="tab"
        aria-selected={activeTab === 'radar'}
        className="nav-tab"
        onClick={() => setActiveTab('radar')}
      >
        Radar
        <span className="tab-count">{activeAgentCount}</span>
      </button>
      <button
        type="button"
        role="tab"
        aria-selected={activeTab === 'rules'}
        className="nav-tab"
        onClick={() => setActiveTab('rules')}
      >
        Rules
        <span className="tab-count">{proposals.length}</span>
      </button>
    </>
  );

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="topbar-inner">
          <div className="brand-group">
            <span className="brand-name">Decision Gate</span>
            <span
              className={`pill ${
                sseState === 'live'
                  ? 'pill-ok'
                  : sseState === 'error'
                    ? 'pill-danger'
                    : 'pill-warn'
              }`}
              role="status"
              aria-live="polite"
            >
              {sseState === 'live'
                ? 'Live'
                : sseState === 'reconnecting'
                  ? 'Reconnecting'
                  : sseState === 'error'
                    ? 'Offline'
                    : 'Connecting'}
            </span>
          </div>

          <div className="desktop-tabs" role="tablist" aria-label="Primary sections">
            {renderTabButtons()}
          </div>

          <div className="topbar-actions">
            <button
              type="button"
              className="btn btn-quiet btn-compact"
              onClick={() => void refreshAll()}
            >
              Refresh
            </button>
            <button
              type="button"
              className="btn btn-quiet btn-compact"
              onClick={handleDisconnect}
            >
              Disconnect
            </button>
          </div>
        </div>
      </header>

      <main className="main-content">
        {bannerError && (
          <div className="banner banner-error" role="alert">
            <span>{bannerError}</span>
            <button
              type="button"
              className="btn btn-compact"
              onClick={() => void refreshAll()}
            >
              Retry
            </button>
          </div>
        )}

        {notice && (
          <div className="banner banner-info" role="status" aria-live="polite">
            <span>{notice}</span>
            <button
              type="button"
              className="btn btn-quiet btn-compact"
              onClick={() => setNotice(null)}
            >
              Dismiss
            </button>
          </div>
        )}

        {activeTab === 'decisions' && (
          <DecisionsView
            client={client}
            decisions={decisions}
            apoApprovals={apoApprovals}
            apoError={apoInboxError}
            bloomTags={bloomTags}
            bloomError={bloomInboxError}
            checkpointsFolded={prefs.checkpointsFolded}
            pinnedProjects={prefs.pinnedProjects}
            onToggleCheckpoints={() =>
              updatePrefs((p) => ({ ...p, checkpointsFolded: !p.checkpointsFolded }))
            }
            onTogglePinProject={(proj) =>
              updatePrefs((p) => ({
                ...p,
                pinnedProjects: p.pinnedProjects.includes(proj)
                  ? p.pinnedProjects.filter((x) => x !== proj)
                  : [...p.pinnedProjects, proj],
              }))
            }
            onMutated={handleMutated}
          />
        )}

        {activeTab === 'radar' && (
          <RadarView
            client={client}
            peers={peers}
            activeHalts={activeHalts}
            apoError={apoRadarError}
            activeDecisions={decisions}
            status={status}
            onMutated={handleMutated}
          />
        )}

        {activeTab === 'rules' && (
          <RulesView
            client={client}
            proposals={proposals}
            tasteRules={tasteRules}
            mutedRules={mutedRules}
            onMutated={handleMutated}
          />
        )}
      </main>

      <nav className="bottom-nav" role="tablist" aria-label="Primary sections">
        {renderTabButtons()}
      </nav>
    </div>
  );
}
