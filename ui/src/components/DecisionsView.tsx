import { useId, useMemo, useState } from 'react';
import type { DgateClient } from '../api';
import type { ApoPendingApproval, BloomInboxTag, Decision } from '../types';

interface Props {
  client: DgateClient;
  decisions: Decision[];
  apoApprovals: ApoPendingApproval[];
  apoError: string | null;
  bloomTags: BloomInboxTag[];
  bloomError: string | null;
  checkpointsFolded: boolean;
  pinnedProjects: string[];
  onToggleCheckpoints: () => void;
  onTogglePinProject: (project: string) => void;
  onMutated: (notice: string) => void;
}

function relativeTime(iso: string): string {
  const diffSec = Math.max(0, Math.floor((Date.now() - Date.parse(iso)) / 1000));
  if (diffSec < 60) return `${diffSec}s ago`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h ago`;
  return `${Math.floor(diffHr / 24)}d ago`;
}

export function DecisionsView({
  client,
  decisions,
  apoApprovals,
  apoError,
  bloomTags,
  bloomError,
  checkpointsFolded,
  pinnedProjects,
  onToggleCheckpoints,
  onTogglePinProject,
  onMutated,
}: Props) {
  const [selectedProject, setSelectedProject] = useState<string | null>(null);
  const [openReplyId, setOpenReplyId] = useState<string | null>(null);
  const [replyDrafts, setReplyDrafts] = useState<Record<string, string>>({});
  const [busyId, setBusyId] = useState<string | null>(null);
  const [errorMap, setErrorMap] = useState<Record<string, string>>({});
  const checkpointPanelId = useId();

  const projects = useMemo(() => {
    const set = new Set<string>();
    for (const d of decisions) {
      if (d.project_key) set.add(d.project_key);
    }
    for (const t of bloomTags) {
      if (t.project_key) set.add(t.project_key);
    }
    return Array.from(set).sort((a, b) => {
      const aPin = pinnedProjects.includes(a) ? 1 : 0;
      const bPin = pinnedProjects.includes(b) ? 1 : 0;
      return bPin - aPin || a.localeCompare(b);
    });
  }, [decisions, bloomTags, pinnedProjects]);

  const filtered = useMemo(() => {
    return decisions.filter((d) => !selectedProject || d.project_key === selectedProject);
  }, [decisions, selectedProject]);

  const filteredBloomTags = useMemo(() => {
    return bloomTags.filter((t) => !selectedProject || t.project_key === selectedProject);
  }, [bloomTags, selectedProject]);

  const pendingTier2 = filtered.filter((d) => d.state === 'pending_human');
  const openCheckpoints = filtered.filter((d) => d.state === 'checkpoint_open');

  // Option button taps send `reply_text: ''` so agent-written option labels are never
  // treated as verbatim operator quotes for rule extraction.
  const handleResolveOption = async (d: Decision, optionId: string) => {
    setBusyId(d.id);
    setErrorMap((m) => {
      const next = { ...m };
      delete next[d.id];
      return next;
    });
    try {
      await client.resolveDecision(d.id, {
        version: d.version,
        choice: optionId,
        reply_text: '',
      });
      setOpenReplyId(null);
      onMutated(`Resolved ${d.bloom_issue_key ?? d.id} (${optionId}).`);
    } catch (err) {
      setErrorMap((m) => ({
        ...m,
        [d.id]: err instanceof Error ? err.message : 'Failed to resolve decision.',
      }));
    } finally {
      setBusyId(null);
    }
  };

  const handleResolveCustom = async (d: Decision) => {
    const replyText = (replyDrafts[d.id] ?? '').trim();
    if (!replyText) {
      setErrorMap((m) => ({ ...m, [d.id]: 'Type a decision reply before submitting.' }));
      return;
    }
    setBusyId(d.id);
    setErrorMap((m) => {
      const next = { ...m };
      delete next[d.id];
      return next;
    });
    try {
      const res = await client.resolveDecision(d.id, {
        version: d.version,
        choice: 'custom',
        reply_text: replyText,
      });
      setOpenReplyId(null);
      const propCount = res.proposals?.length ?? 0;
      onMutated(
        propCount > 0
          ? `Resolved ${d.bloom_issue_key ?? d.id}. Queued ${propCount} rule proposal.`
          : `Resolved ${d.bloom_issue_key ?? d.id}.`,
      );
    } catch (err) {
      setErrorMap((m) => ({
        ...m,
        [d.id]: err instanceof Error ? err.message : 'Failed to resolve decision.',
      }));
    } finally {
      setBusyId(null);
    }
  };

  const handleOverride = async (d: Decision, haltAgent: boolean) => {
    const instruction = (replyDrafts[d.id] ?? '').trim();
    if (!instruction) {
      setErrorMap((m) => ({ ...m, [d.id]: 'Enter override guidance before submitting.' }));
      return;
    }
    setBusyId(d.id);
    try {
      await client.overrideDecision(d.id, {
        version: d.version,
        instruction,
        halt_agent: haltAgent,
      });
      setOpenReplyId(null);
      onMutated(`Overrode checkpoint ${d.bloom_issue_key ?? d.id}.`);
    } catch (err) {
      setErrorMap((m) => ({
        ...m,
        [d.id]: err instanceof Error ? err.message : 'Failed to override checkpoint.',
      }));
    } finally {
      setBusyId(null);
    }
  };

  const handleApoApproval = async (approvalId: string, approve: boolean) => {
    setBusyId(approvalId);
    try {
      await client.decideApoApproval(approvalId, approve);
      onMutated(approve ? `Approved APO item ${approvalId}.` : `Rejected APO item ${approvalId}.`);
    } catch (err) {
      setErrorMap((m) => ({
        ...m,
        [approvalId]: err instanceof Error ? err.message : 'Failed updating APO approval.',
      }));
    } finally {
      setBusyId(null);
    }
  };

  const handleResolveBloomTag = async (tag: BloomInboxTag, withNote: boolean) => {
    const key = `bloom-tag-${tag.tag_id}`;
    const note = withNote ? (replyDrafts[key] ?? '').trim() : '';
    setBusyId(key);
    try {
      await client.resolveBloomTag(tag.tag_id, {
        issue_key: tag.issue_key,
        ...(note ? { note } : {}),
      });
      setOpenReplyId(null);
      onMutated(`Resolved bloom ${tag.role} tag on ${tag.issue_key}.`);
    } catch (err) {
      setErrorMap((m) => ({
        ...m,
        [key]: err instanceof Error ? err.message : 'Failed resolving bloom tag.',
      }));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <div>
      {apoError && (
        <div className="banner banner-error" role="alert">
          <span>APO approvals unavailable: {apoError}</span>
        </div>
      )}
      {bloomError && (
        <div className="banner banner-error" role="alert">
          <span>Bloom inbox tags unavailable: {bloomError}</span>
        </div>
      )}

      {projects.length > 0 && (
        <div className="filter-row" role="group" aria-label="Filter by project">
          <button
            type="button"
            className="project-chip"
            aria-pressed={selectedProject === null}
            onClick={() => setSelectedProject(null)}
          >
            All ({decisions.length})
          </button>
          {projects.map((proj) => {
            const isPinned = pinnedProjects.includes(proj);
            return (
              <span key={proj} style={{ display: 'inline-flex', gap: '0.25rem' }}>
                <button
                  type="button"
                  className="project-chip mono"
                  aria-pressed={selectedProject === proj}
                  onClick={() => setSelectedProject(selectedProject === proj ? null : proj)}
                >
                  {proj}
                  {isPinned ? ' [Pinned]' : ''}
                </button>
                <button
                  type="button"
                  className="btn btn-quiet btn-compact"
                  aria-label={isPinned ? `Unpin project ${proj}` : `Pin project ${proj}`}
                  onClick={() => onTogglePinProject(proj)}
                >
                  {isPinned ? 'Unpin' : 'Pin'}
                </button>
              </span>
            );
          })}
        </div>
      )}

      <section className="section-group" aria-labelledby="t2-heading">
        <div className="section-header">
          <h2 id="t2-heading" className="section-title">
            Needs your decision
          </h2>
          <span className="pill pill-neutral num">{pendingTier2.length}</span>
        </div>

        {pendingTier2.length === 0 ? (
          <div className="empty-state">
            <strong>Queue clear</strong>
            Agents are running within their autonomy budget. Tier-2 escalations appear here oldest-first.
          </div>
        ) : (
          <div className="strip-list">
            {pendingTier2.map((d) => {
              const degraded = d.lookup_meta?.degraded_sources ?? [];
              const isBusy = busyId === d.id;
              const isReplyOpen = openReplyId === d.id;
              const errMsg = errorMap[d.id];
              const inputId = `reply-${d.id}`;

              return (
                <article key={d.id} className="decision-strip decision-strip-t2">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-danger mono">T2</span>
                      {d.project_key && <span className="pill pill-neutral mono">{d.project_key}</span>}
                      {d.bloom_issue_key && (
                        <span className="pill pill-action mono">{d.bloom_issue_key}</span>
                      )}
                      {d.apo_agent_id && (
                        <span className="pill pill-neutral mono">{d.apo_agent_id}</span>
                      )}
                      {d.tainted && <span className="pill pill-danger">Tainted</span>}
                      {degraded.map((src) => (
                        <span key={src} className="pill pill-warn">
                          {src} unavailable
                        </span>
                      ))}
                    </div>
                    <span className="mono" style={{ fontSize: 'var(--text-xs)', color: 'var(--ink-muted)' }}>
                      {relativeTime(d.created_at)}
                    </span>
                  </div>

                  <p className="strip-question">{d.question}</p>
                  {d.context_summary && <p className="strip-context">{d.context_summary}</p>}

                  {d.options.length > 0 && (
                    <div className="option-grid">
                      {d.options.map((opt) => {
                        const isRec = d.recommended_option === opt.id;
                        return (
                          <button
                            key={opt.id}
                            type="button"
                            disabled={isBusy}
                            className={`btn ${isRec ? 'btn-primary' : ''}`}
                            onClick={() => void handleResolveOption(d, opt.id)}
                          >
                            {isBusy ? 'Sending...' : opt.label}
                            {isRec ? ' (Recommended)' : ''}
                          </button>
                        );
                      })}
                      <button
                        type="button"
                        disabled={isBusy}
                        className="btn btn-quiet"
                        aria-expanded={isReplyOpen}
                        onClick={() => setOpenReplyId(isReplyOpen ? null : d.id)}
                      >
                        {isReplyOpen ? 'Close reply' : 'Custom reply'}
                      </button>
                    </div>
                  )}

                  {(d.options.length === 0 || isReplyOpen) && (
                    <div className="reply-drawer">
                      <div className="field" style={{ marginBottom: 0 }}>
                        <label htmlFor={inputId}>Decision reply</label>
                        <textarea
                          id={inputId}
                          rows={2}
                          value={replyDrafts[d.id] ?? ''}
                          onChange={(e) =>
                            setReplyDrafts((prev) => ({ ...prev, [d.id]: e.target.value }))
                          }
                          aria-invalid={!!errMsg}
                          aria-describedby={errMsg ? `${inputId}-err` : undefined}
                        />
                        {errMsg && (
                          <span id={`${inputId}-err`} className="field-error" role="alert">
                            {errMsg}
                          </span>
                        )}
                      </div>
                      <div className="reply-row">
                        <button
                          type="button"
                          disabled={isBusy}
                          className="btn btn-primary"
                          onClick={() => void handleResolveCustom(d)}
                        >
                          {isBusy ? 'Sending...' : 'Send decision'}
                        </button>
                      </div>
                    </div>
                  )}
                </article>
              );
            })}
          </div>
        )}
      </section>

      {filteredBloomTags.length > 0 && (
        <section className="section-group" aria-labelledby="bloom-heading">
          <div className="section-header">
            <h2 id="bloom-heading" className="section-title">
              Bloom decision &amp; review tags
            </h2>
            <span className="pill pill-action num">{filteredBloomTags.length}</span>
          </div>
          <div className="strip-list">
            {filteredBloomTags.map((tag) => {
              const key = `bloom-tag-${tag.tag_id}`;
              const isBusy = busyId === key;
              const isReplyOpen = openReplyId === key;
              const inputId = `bloom-note-${tag.tag_id}`;
              const errMsg = errorMap[key];
              return (
                <article key={key} className="decision-strip decision-strip-t2">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-action mono">{tag.issue_key}</span>
                      {tag.project_key && (
                        <span className="pill pill-neutral mono">{tag.project_key}</span>
                      )}
                      <span className="pill pill-warn mono">{tag.role}</span>
                    </div>
                    {tag.created_at && (
                      <span className="mono" style={{ fontSize: 'var(--text-xs)', color: 'var(--ink-muted)' }}>
                        {relativeTime(tag.created_at)}
                      </span>
                    )}
                  </div>
                  <p className="strip-question">{tag.issue_title}</p>
                  {tag.note && <p className="strip-context">{tag.note}</p>}
                  <div className="option-grid">
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-primary"
                      onClick={() => void handleResolveBloomTag(tag, false)}
                    >
                      {isBusy ? 'Resolving...' : 'Resolve tag'}
                    </button>
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-quiet"
                      aria-expanded={isReplyOpen}
                      onClick={() => setOpenReplyId(isReplyOpen ? null : key)}
                    >
                      {isReplyOpen ? 'Close note' : 'Reply with note'}
                    </button>
                  </div>
                  {isReplyOpen && (
                    <div className="reply-drawer">
                      <div className="field" style={{ marginBottom: 0 }}>
                        <label htmlFor={inputId}>Comment on {tag.issue_key}</label>
                        <textarea
                          id={inputId}
                          rows={2}
                          value={replyDrafts[key] ?? ''}
                          onChange={(e) =>
                            setReplyDrafts((prev) => ({ ...prev, [key]: e.target.value }))
                          }
                        />
                      </div>
                      <div className="reply-row">
                        <button
                          type="button"
                          disabled={isBusy}
                          className="btn btn-primary"
                          onClick={() => void handleResolveBloomTag(tag, true)}
                        >
                          {isBusy ? 'Sending...' : 'Post note & resolve tag'}
                        </button>
                      </div>
                    </div>
                  )}
                  {errMsg && (
                    <span className="field-error" role="alert">
                      {errMsg}
                    </span>
                  )}
                </article>
              );
            })}
          </div>
        </section>
      )}

      {apoApprovals.length > 0 && (
        <section className="section-group" aria-labelledby="apo-heading">
          <div className="section-header">
            <h2 id="apo-heading" className="section-title">
              APO outbound approvals
            </h2>
            <span className="pill pill-warn num">{apoApprovals.length}</span>
          </div>
          <div className="strip-list">
            {apoApprovals.map((item) => {
              const id = item.approval.approval_id;
              const isBusy = busyId === id;
              return (
                <article key={id} className="decision-strip decision-strip-t2">
                  <div className="strip-meta">
                    <div className="strip-meta-left">
                      <span className="pill pill-warn mono">APO</span>
                      {item.approval.mode && (
                        <span className="pill pill-neutral mono">{item.approval.mode}</span>
                      )}
                      {item.message?.tainted && <span className="pill pill-danger">Tainted</span>}
                    </div>
                    <span className="mono" style={{ fontSize: 'var(--text-xs)', color: 'var(--ink-muted)' }}>
                      {item.message?.from_addr ?? 'peer'} {'->'} {item.message?.to_addr ?? 'external'}
                    </span>
                  </div>
                  <p className="strip-question">{item.message?.subject || 'Pending APO approval'}</p>
                  {item.message?.body && <p className="strip-context">{item.message.body}</p>}
                  <div className="option-grid">
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-primary"
                      onClick={() => void handleApoApproval(id, true)}
                    >
                      Approve send
                    </button>
                    <button
                      type="button"
                      disabled={isBusy}
                      className="btn btn-danger"
                      onClick={() => void handleApoApproval(id, false)}
                    >
                      Reject send
                    </button>
                  </div>
                  {errorMap[id] && (
                    <span className="field-error" role="alert">
                      {errorMap[id]}
                    </span>
                  )}
                </article>
              );
            })}
          </div>
        </section>
      )}

      {openCheckpoints.length > 0 && (
        <section className="section-group" aria-labelledby="t1-heading">
          <div className="section-header">
            <h2 id="t1-heading" className="section-title">
              Tier-1 revertible checkpoints
            </h2>
            <button
              type="button"
              className="btn btn-quiet btn-compact"
              aria-expanded={!checkpointsFolded}
              aria-controls={checkpointPanelId}
              onClick={onToggleCheckpoints}
            >
              {checkpointsFolded ? `Show ${openCheckpoints.length} open` : 'Fold strip'}
            </button>
          </div>

          <div id={checkpointPanelId} hidden={checkpointsFolded}>
            <div className="strip-list">
              {openCheckpoints.map((d) => {
                const isOpen = openReplyId === d.id;
                const isBusy = busyId === d.id;
                const inputId = `override-${d.id}`;
                const errMsg = errorMap[d.id];
                return (
                  <article key={d.id} className="decision-strip decision-strip-t1">
                    <div className="strip-meta">
                      <div className="strip-meta-left">
                        <span className="pill pill-warn mono">T1 Checkpoint</span>
                        {d.project_key && (
                          <span className="pill pill-neutral mono">{d.project_key}</span>
                        )}
                        {d.bloom_issue_key && (
                          <span className="pill pill-action mono">{d.bloom_issue_key}</span>
                        )}
                      </div>
                      <span className="mono" style={{ fontSize: 'var(--text-xs)', color: 'var(--ink-muted)' }}>
                        {relativeTime(d.created_at)}
                      </span>
                    </div>
                    <p className="strip-question">{d.question}</p>
                    {d.context_summary && <p className="strip-context">{d.context_summary}</p>}
                    <div className="option-grid">
                      <button
                        type="button"
                        className="btn"
                        aria-expanded={isOpen}
                        onClick={() => setOpenReplyId(isOpen ? null : d.id)}
                      >
                        {isOpen ? 'Cancel override' : 'Override or revert'}
                      </button>
                    </div>
                    {isOpen && (
                      <div className="reply-drawer">
                        <div className="field" style={{ marginBottom: 0 }}>
                          <label htmlFor={inputId}>Override instruction</label>
                          <textarea
                            id={inputId}
                            rows={2}
                            value={replyDrafts[d.id] ?? ''}
                            onChange={(e) =>
                              setReplyDrafts((prev) => ({ ...prev, [d.id]: e.target.value }))
                            }
                            aria-invalid={!!errMsg}
                            aria-describedby={errMsg ? `${inputId}-err` : undefined}
                          />
                          {errMsg && (
                            <span id={`${inputId}-err`} className="field-error" role="alert">
                              {errMsg}
                            </span>
                          )}
                        </div>
                        <div className="reply-row">
                          <button
                            type="button"
                            disabled={isBusy}
                            className="btn btn-primary"
                            onClick={() => void handleOverride(d, false)}
                          >
                            Send override
                          </button>
                          <button
                            type="button"
                            disabled={isBusy}
                            className="btn btn-danger"
                            onClick={() => void handleOverride(d, true)}
                          >
                            Override and halt agent
                          </button>
                        </div>
                      </div>
                    )}
                  </article>
                );
              })}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
