export interface DecisionOption {
  id: string;
  label: string;
  description?: string | null;
}

export interface Decision {
  id: string;
  client_req_id: string | null;
  project_key: string | null;
  bloom_issue_key: string | null;
  bloom_tag_id: string | null;
  apo_agent_id: string | null;
  apo_thread_id: string | null;
  session_id: string | null;
  tainted: boolean;
  risk_tier: 0 | 1 | 2;
  escalation_reason: string;
  state:
    | 'evaluating'
    | 'auto_resolved'
    | 'checkpoint_open'
    | 'pending_human'
    | 'resolved'
    | 'overridden'
    | 'canceled';
  version: number;
  question: string;
  context_summary: string | null;
  options: DecisionOption[];
  recommended_option: string | null;
  lookup_meta: {
    degraded_sources?: string[];
    evidence_checked?: number;
  };
  resolution_source: string | null;
  resolution_choice: string | null;
  resolution_text: string | null;
  resolution_refs: string[];
  created_at: string;
  updated_at: string;
  resolved_at: string | null;
}

export type PreferenceScope = 'user' | 'context' | 'session';
export type PreferencePolarity = 'want' | 'avoid' | 'indifferent';
export type PreferenceStrength = 'must' | 'nice';

export interface SupersededSnapshot {
  revision: number;
  label: string;
  status: string;
  weight: number;
  polarity?: PreferencePolarity;
  strength?: PreferenceStrength;
  rule_summary?: string;
  quote?: string;
  superseded_at_ms: number;
}

export interface TasteRule {
  id: string;
  dim_key: string;
  label: string;
  kind: 'bool' | 'number' | 'enum';
  origin: 'seed' | 'discovered';
  status: 'candidate' | 'live' | 'superseded' | 'retired';
  scope: PreferenceScope;
  context_id: string | null;
  polarity: PreferencePolarity;
  strength: PreferenceStrength | null;
  rule_summary: string;
  weight: number;
  evidence_count: number;
  revision: number;
  last_action_seq: number;
  quotes: string[];
  superseded_history: SupersededSnapshot[];
  source_decision_id: string | null;
  created_at: string;
  updated_at: string;
  updated_at_ms: number;
}

export interface ResolvedTasteRule {
  rule: TasteRule;
  effective_weight: number;
  recency_factor: number;
  overridden_scopes: Array<{
    scope: PreferenceScope;
    polarity: PreferencePolarity;
    strength: PreferenceStrength | null;
    quote: string | null;
  }>;
}

export interface RuleProposal {
  id: string;
  source_decision_id: string;
  target_kind: 'taste_rule' | 'bloom_decision' | 'second_brain_capture' | 'skill_patch';
  scope: PreferenceScope;
  context_id: string | null;
  dim_key: string;
  label: string;
  proposed_rule: string;
  target_path: string | null;
  source_quote: string;
  status: 'pending' | 'approved' | 'dismissed' | 'failed';
  applied_ref: string | null;
  created_at: string;
  updated_at: string;
}

export interface ApoPeer {
  agent_id: string;
  addr: string;
  host_id: string;
  machine_label: string;
  tier: string;
  host_revoked: boolean;
  runtime: string;
  tainted: boolean;
  cwd: string | null;
  git_branch: string | null;
  status_summary: string | null;
  last_seen_at: string;
}

export interface ApoHalt {
  scope: string;
  reason: string;
  halted_at: string;
}

export interface ApoPendingApproval {
  approval: {
    approval_id: string;
    mode?: string;
    decision?: string;
    created_at?: string;
  };
  message?: {
    from_addr?: string;
    to_addr?: string;
    subject?: string | null;
    body?: string | null;
    tainted?: boolean;
  };
}

export interface BloomInboxTag {
  tag_id: number;
  issue_key: string;
  project_key: string;
  issue_title: string;
  person: string;
  role: string;
  note: string;
  created_at: string;
}

export interface StatusResponse {
  service: string;
  version: string;
  current_event_seq: number;
  pending_decisions: number;
  pending_proposals: number;
  outbox_pending: number;
  outbox_dead_letter: number;
  integrations: {
    apo: boolean;
    bloom: boolean;
    second_brain: boolean;
    telegram?: boolean;
  };
}

export interface InboxResponse {
  decisions: Decision[];
  apo_approvals: ApoPendingApproval[];
  apo_error?: string | null;
  bloom_tags?: BloomInboxTag[];
  bloom_error?: string | null;
  proposals: RuleProposal[];
}

export interface RadarResponse {
  peers: ApoPeer[];
  active_halts: ApoHalt[];
  apo_error?: string | null;
  active_decisions: Decision[];
  bloom_issues: unknown;
}

export interface TasteResponse {
  effective: ResolvedTasteRule[];
  muted: TasteRule[];
  raw: TasteRule[];
}

export interface StreamEvent {
  seq: number;
  event_type: string;
  entity_id: string;
  actor: string;
  payload: Record<string, unknown>;
  created_at: string;
}
