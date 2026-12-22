import { useState } from 'react';
import type { DgateClient } from '../api';
import type { PreferenceScope, ResolvedTasteRule, RuleProposal, TasteRule } from '../types';

interface Props {
  client: DgateClient;
  proposals: RuleProposal[];
  tasteRules: ResolvedTasteRule[];
  mutedRules: TasteRule[];
  onMutated: (notice: string) => void;
}

export function RulesView({ client, proposals, tasteRules, mutedRules, onMutated }: Props) {
  const [scopeOverrides, setScopeOverrides] = useState<Record<string, PreferenceScope>>({});
  const [targetOverrides, setTargetOverrides] = useState<Record<string, string>>({});
  const [busyId, setBusyId] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const handleApprove = async (p: RuleProposal) => {
    setBusyId(p.id);
    setErr(null);
    try {
      await client.approveProposal(p.id, {
        scope: scopeOverrides[p.id] ?? p.scope,
        target_kind: targetOverrides[p.id] ?? p.target_kind,
      });
      onMutated(`Promoted rule "${p.label}".`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to promote rule.');
    } finally {
      setBusyId(null);
    }
  };

  const handleDismiss = async (p: RuleProposal) => {
    setBusyId(p.id);
    setErr(null);
    try {
      await client.dismissProposal(p.id);
      onMutated(`Dismissed proposal "${p.label}".`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to dismiss proposal.');
    } finally {
      setBusyId(null);
    }
  };

  const handleMuteRule = async (r: ResolvedTasteRule) => {
    setBusyId(r.rule.id);
    setErr(null);
    try {
      await client.supersedeTaste(r.rule.id, {
        polarity: 'indifferent',
        rule_summary: `Muted ${r.rule.label}`,
      });
      onMutated(`Muted rule "${r.rule.label}". Restore it anytime below.`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to mute rule.');
    } finally {
      setBusyId(null);
    }
  };

  const handleUndoRule = async (ruleId: string, label: string) => {
    setBusyId(ruleId);
    setErr(null);
    try {
      await client.restoreTaste(ruleId);
      onMutated(`Restored previous revision of "${label}".`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : 'Failed to restore rule.');
    } finally {
      setBusyId(null);
    }
  };

  return (
    <div>
      {err && (
        <div className="banner banner-error" role="alert">
          <span>{err}</span>
        </div>
      )}

      <section className="section-group" aria-labelledby="proposals-heading">
        <div className="section-header">
          <h2 id="proposals-heading" className="section-title">
            Ghost proposals
          </h2>
          <span className="pill pill-warn num">{proposals.length} pending</span>
        </div>

        {proposals.length === 0 ? (
          <div className="empty-state">
            <strong>No pending proposals</strong>
            When you type a custom reply to a decision or override a checkpoint, quote-grounded candidate rules appear here for one-tap promotion.
          </div>
        ) : (
          <div className="strip-list">
            {proposals.map((p) => {
              const isBusy = busyId === p.id;
              const scopeId = `scope-${p.id}`;
              const targetId = `target-${p.id}`;
              return (
                <article key={p.id} className="decision-strip decision-strip-t1">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-warn">Proposal</span>
                      <span className="pill pill-neutral mono">{p.dim_key}</span>
                      {p.context_id && (
                        <span className="pill pill-action mono">{p.context_id}</span>
                      )}
                    </div>
                  </div>

                  <p className="strip-question">{p.proposed_rule}</p>
                  <div className="quote-chip">
                    Verbatim quote: &ldquo;{p.source_quote}&rdquo;
                  </div>

                  <div className="reply-row" style={{ marginBottom: '0.75rem' }}>
                    <div className="field" style={{ marginBottom: 0, minWidth: '8.5rem' }}>
                      <label htmlFor={scopeId}>Scope</label>
                      <select
                        id={scopeId}
                        value={scopeOverrides[p.id] ?? p.scope}
                        onChange={(e) =>
                          setScopeOverrides((prev) => ({
                            ...prev,
                            [p.id]: e.target.value as PreferenceScope,
                          }))
                        }
                      >
                        <option value="session">Session</option>
                        <option value="context">Project</option>
                        <option value="user">User-wide</option>
                      </select>
                    </div>

                    <div className="field" style={{ marginBottom: 0, minWidth: '11rem' }}>
                      <label htmlFor={targetId}>Destination</label>
                      <select
                        id={targetId}
                        value={targetOverrides[p.id] ?? p.target_kind}
                        onChange={(e) =>
                          setTargetOverrides((prev) => ({
                            ...prev,
                            [p.id]: e.target.value,
                          }))
                        }
                      >
                        <option value="taste_rule">Taste Store</option>
                        <option value="bloom_decision">bloom decision</option>
                        <option value="second_brain_capture">second-brain draft</option>
                        <option value="skill_patch">Skill branch PR</option>
                      </select>
                    </div>
                  </div>

                  <div className="option-grid">
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-primary"
                      onClick={() => void handleApprove(p)}
                    >
                      {isBusy ? 'Promoting...' : 'Promote rule'}
                    </button>
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-quiet"
                      onClick={() => void handleDismiss(p)}
                    >
                      Dismiss
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      <section className="section-group" aria-labelledby="taste-heading">
        <div className="section-header">
          <h2 id="taste-heading" className="section-title">
            Active taste rules
          </h2>
          <span className="pill pill-ok num">{tasteRules.length} live</span>
        </div>

        {tasteRules.length === 0 ? (
          <div className="empty-state">
            <strong>No live rules yet</strong>
            Promote a Ghost Proposal above so future agents resolve matching questions without paging you.
          </div>
        ) : (
          <div className="strip-list">
            {tasteRules.map((item) => {
              const r = item.rule;
              const isBusy = busyId === r.id;
              return (
                <article key={r.id} className="decision-strip decision-strip-rule">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-ok mono">{r.scope}</span>
                      {r.context_id && <span className="pill pill-action mono">{r.context_id}</span>}
                      <span className="pill pill-neutral mono">{r.polarity}</span>
                      {r.strength && <span className="pill pill-neutral mono">{r.strength}</span>}
                    </div>
                    <span className="mono" style={{ fontSize: 'var(--text-xs)', color: 'var(--ink-muted)' }}>
                      w={item.effective_weight.toFixed(2)} rev {r.revision}
                    </span>
                  </div>

                  <p className="strip-question">{r.rule_summary}</p>
                  {r.quotes[0] && (
                    <div className="quote-chip">Grounded in: &ldquo;{r.quotes[0]}&rdquo;</div>
                  )}

                  <div className="option-grid">
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-compact"
                      onClick={() => void handleMuteRule(item)}
                    >
                      Mute rule
                    </button>
                    {r.superseded_history.length > 0 && (
                      <button
                        type="button"
                        disabled={isBusy}
                        className="btn btn-quiet btn-compact"
                        onClick={() => void handleUndoRule(r.id, r.label)}
                      >
                        Restore previous
                      </button>
                    )}
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      {mutedRules.length > 0 && (
        <section className="section-group" aria-labelledby="muted-heading">
          <div className="section-header">
            <h2 id="muted-heading" className="section-title">
              Muted rules
            </h2>
            <span className="pill pill-neutral num">{mutedRules.length}</span>
          </div>
          <div className="strip-list">
            {mutedRules.map((r) => {
              const isBusy = busyId === r.id;
              return (
                <article key={r.id} className="decision-strip">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-neutral mono">{r.scope}</span>
                      {r.context_id && <span className="pill pill-action mono">{r.context_id}</span>}
                      <span className="pill pill-neutral">Muted</span>
                    </div>
                  </div>
                  <p className="strip-question">{r.label}</p>
                  <div className="option-grid">
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-compact"
                      onClick={() => void handleUndoRule(r.id, r.label)}
                    >
                      Restore rule
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        </section>
      )}
    </div>
  );
}
