import { useMemo, useState } from 'react';
import type { DgateClient } from '../api';
import type { ApoHalt, ApoPeer, Decision, StatusResponse } from '../types';

interface Props {
  client: DgateClient;
  peers: ApoPeer[];
  activeHalts: ApoHalt[];
  apoError: string | null;
  activeDecisions: Decision[];
  status: StatusResponse | null;
  onMutated: (notice: string) => void;
}

export function RadarView({
  client,
  peers,
  activeHalts,
  apoError,
  activeDecisions,
  status,
  onMutated,
}: Props) {
  const [armedScope, setArmedScope] = useState<string | null>(null);
  const [busyScope, setBusyScope] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const haltedScopes = useMemo(() => new Set(activeHalts.map((h) => h.scope)), [activeHalts]);
  const isGlobalHalted = haltedScopes.has('global');

  const fleetRows = useMemo(() => {
    const byAgent = new Map<
      string,
      {
        agentId: string;
        machine: string;
        branch: string | null;
        tainted: boolean;
        source: 'apo' | 'dgate';
        openDecisions: Decision[];
        summary: string | null;
      }
    >();

    for (const p of peers) {
      byAgent.set(p.agent_id, {
        agentId: p.agent_id,
        machine: p.machine_label,
        branch: p.git_branch,
        tainted: p.tainted,
        source: 'apo',
        openDecisions: [],
        summary: p.status_summary,
      });
    }

    for (const d of activeDecisions) {
      const id = d.apo_agent_id || `session:${d.session_id || d.id.slice(-6)}`;
      const existing = byAgent.get(id);
      if (existing) {
        existing.openDecisions.push(d);
        if (d.tainted) existing.tainted = true;
      } else {
        byAgent.set(id, {
          agentId: id,
          machine: d.project_key ?? 'local',
          branch: null,
          tainted: d.tainted,
          source: 'dgate',
          openDecisions: [d],
          summary: d.question,
        });
      }
    }

    return Array.from(byAgent.values()).sort((a, b) => {
      const aBlocked = a.openDecisions.some((d) => d.state === 'pending_human') ? 1 : 0;
      const bBlocked = b.openDecisions.some((d) => d.state === 'pending_human') ? 1 : 0;
      return bBlocked - aBlocked || a.agentId.localeCompare(b.agentId);
    });
  }, [peers, activeDecisions]);

  const apoConnected = status?.integrations.apo ?? false;

  const confirmHalt = async (scope: string) => {
    setBusyScope(scope);
    setErr(null);
    try {
      await client.haltAgent(scope, 'Halted from Decision Gate Fleet Radar');
      setArmedScope(null);
      onMutated(`Halted scope ${scope}.`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to halt scope.');
    } finally {
      setBusyScope(null);
    }
  };

  const handleResume = async (scope: string) => {
    setBusyScope(scope);
    setErr(null);
    try {
      await client.resumeAgent(scope);
      onMutated(`Resumed scope ${scope}.`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to resume scope.');
    } finally {
      setBusyScope(null);
    }
  };

  return (
    <div>
      {!apoConnected && (
        <div className="banner banner-info" role="status">
          <span>
            APO hub is not configured yet. Showing agents inferred from open Decision Gate cards.
          </span>
        </div>
      )}

      {apoError && (
        <div className="banner banner-error" role="alert">
          <span>APO radar unreachable: {apoError}</span>
        </div>
      )}

      {isGlobalHalted && (
        <div className="banner banner-error" role="alert">
          <span>Global APO halt is active.</span>
          <button
            type="button"
            disabled={busyScope === 'global'}
            className="btn btn-compact"
            onClick={() => void handleResume('global')}
          >
            Resume global
          </button>
        </div>
      )}

      {err && (
        <div className="banner banner-error" role="alert">
          <span>{err}</span>
        </div>
      )}

      <section className="section-group" aria-labelledby="radar-heading">
        <div className="section-header">
          <h2 id="radar-heading" className="section-title">
            Fleet radar
          </h2>
          <span className="pill pill-neutral num">{fleetRows.length} active</span>
        </div>

        {fleetRows.length === 0 ? (
          <div className="empty-state">
            <strong>No active agents reported</strong>
            Agents appear here once they enroll on APO or submit a decision or checkpoint to dgate.
          </div>
        ) : (
          <div className="strip-list">
            {fleetRows.map((row) => {
              const needsHuman = row.openDecisions.some((d) => d.state === 'pending_human');
              const hasCheckpoint = row.openDecisions.some((d) => d.state === 'checkpoint_open');
              const haltScope = `agent:${row.agentId}`;
              const isHalted = isGlobalHalted || haltedScopes.has(haltScope);
              const isArmed = armedScope === haltScope;
              const isBusy = busyScope === haltScope;

              return (
                <article key={row.agentId} className="radar-row">
                  <div className="radar-main">
                    <div className="radar-title">
                      <span className="mono">{row.agentId}</span>
                      {isHalted ? (
                        <span className="pill pill-danger">Halted</span>
                      ) : needsHuman ? (
                        <span className="pill pill-danger">Needs you</span>
                      ) : hasCheckpoint ? (
                        <span className="pill pill-warn">Checkpoint open</span>
                      ) : (
                        <span className="pill pill-ok">Running</span>
                      )}
                      {row.tainted && <span className="pill pill-danger">Tainted</span>}
                    </div>
                    <div className="radar-sub">
                      <span className="mono">{row.machine}</span>
                      {row.branch ? ` / ${row.branch}` : ''}
                      {row.summary ? ` : ${row.summary}` : ''}
                    </div>
                  </div>

                  {apoConnected && row.source === 'apo' && (
                    <div style={{ display: 'flex', gap: '0.5rem' }}>
                      {haltedScopes.has(haltScope) ? (
                        <button
                          type="button"
                          disabled={isBusy}
                          className="btn btn-primary btn-compact"
                          onClick={() => void handleResume(haltScope)}
                        >
                          {isBusy ? 'Resuming...' : 'Resume agent'}
                        </button>
                      ) : !isArmed ? (
                        <button
                          type="button"
                          className="btn btn-compact"
                          onClick={() => setArmedScope(haltScope)}
                        >
                          Halt agent
                        </button>
                      ) : (
                        <>
                          <button
                            type="button"
                            disabled={isBusy}
                            className="btn btn-danger btn-compact"
                            onClick={() => void confirmHalt(haltScope)}
                          >
                            {isBusy ? 'Halting...' : 'Confirm halt'}
                          </button>
                          <button
                            type="button"
                            className="btn btn-quiet btn-compact"
                            onClick={() => setArmedScope(null)}
                          >
                            Cancel
                          </button>
                        </>
                      )}
                    </div>
                  )}
                </article>
              );
            })}
          </div>
        )}
      </section>
    </div>
  );
}
