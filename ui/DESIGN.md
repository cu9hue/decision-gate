# DESIGN.md — Decision Gate (`dgate`) UI

## 1. Brief

- **User's job:** Triage unresolved Tier-2 agent decisions in seconds on a phone or laptop, monitor fleet health without opening chats, and promote grounded answers into durable taste rules.
- **Customer & existing tools:** Solo technical founder running parallel coding agents (Claude Code, Antigravity) alongside `bloom` (project workbench), `apo` (agent transport), and `second-brain`. Expects fast keyboard-friendly tools, tabular numbers, clear state badges, and zero decorative fluff.
- **Screen & component inventory:**
  - `ConnectGate`: Token + hub URL sign-in form with accessible labels and error messaging.
  - `AppShell`: Top status bar (connection health, live SSE pill, undo chip when `liquid-core` mutates attention layout) + mobile bottom tab bar / desktop top tabs (`Decisions`, `Radar`, `Rules`).
  - `DecisionsView`: Urgency-ordered Decision Strips (Tier-2 pending cards, `apo` approvals, collapsible Tier-1 checkpoint strip) + project filter pills with `liquid-core` pin/fold physics.
  - `RadarView`: Compact fleet list (live `apo` peers + active decision-bearing agents) with branch, taint/halted indicators, and two-step Halt / Resume confirmation.
  - `RulesView`: Two sections: pending Ghost Proposals (verbatim operator quote + scope selector + Promote / Dismiss) and Active Taste Rules (resolved effective weights, scope tags, Supersede / LIFO Undo).
- **Personality:**
  - Calm, not sterile (warm-cool paper surface `#f6f7f9`, crisp ink `#11161d`)
  - Operational, not military-larp (real status labels and tabular timestamps, no HUD scanlines or neon)
  - Decisive, not pushy (one clear recommended option per card; destructive Halt requires explicit arm-and-confirm)
  - Stable, not fidgety (`liquid-core` may fold quiet projects or propose mutes, never move triage buttons under the thumb)
- **Product world & signature:** Derived from **flight dispatch strips and engineering lab instruments**: crisp left-aligned F-pattern strips, monospace ticket keys (`ABR-14`), explicit tier tags (`T2`, `T1`), and verbatim quote chips proving provenance. **Signature element:** the **Decision Strip** with its 1-tap recommended action paired with a collapsible reply composer that locks `liquid-core` mutations on focus.

## 2. Scales & Tokens

### Color (OKLCH-calibrated cool paper + slate ink)
- `--bg`: `#f5f6f8` (page canvas, cool-tinted neutral)
- `--surface`: `#ffffff` (strip & card surface)
- `--surface-subtle`: `#eef0f4` (secondary fill, quote chips, tab track)
- `--ink`: `#12161c` (primary text, contrast > 14:1 on `--surface`)
- `--ink-secondary`: `#475160` (secondary metadata, contrast > 7:1)
- `--ink-muted`: `#667085` (timestamps, placeholders, contrast >= 4.6:1)
- `--border`: `#dde1e8` (1px hairline structural divider)
- `--border-strong`: `#c5ccd7` (interactive control borders)
- `--action`: `#1453b8` (primary cobalt-slate button, contrast > 7:1 with white text)
- `--action-hover`: `#0f4294`
- `--action-soft`: `#ebf2fd`
- `--action-ink`: `#0f3a80`
- `--ok`: `#0f766e` (live taste rule, connected SSE, promoted)
- `--ok-soft`: `#e6f6f4`
- `--ok-ink`: `#0d5c56`
- `--warn`: `#b45309` (Tier-1 checkpoint, degraded source badge, Ghost Proposal)
- `--warn-soft`: `#fef5e7`
- `--warn-ink`: `#8c3f06`
- `--danger`: `#b91c1c` (Tier-2 irreversible, tainted session, Halt control)
- `--danger-soft`: `#fdecec`
- `--danger-ink`: `#991b1b`

### Typography (`rem` units, 16px body floor, tabular numbers)
- `--font-sans`: `"IBM Plex Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif`
- `--font-mono`: `"IBM Plex Mono", ui-monospace, SFMono-Regular, Menlo, monospace`
- Scale: `--text-xs: 0.75rem` (badges), `--text-sm: 0.875rem` (metadata/labels), `--text-base: 1rem` (body/questions), `--text-lg: 1.1875rem` (view title), `--text-xl: 1.375rem` (connect title).
- Weights: `400` regular, `500` medium (controls), `600` semibold (questions, titles).

### Spacing, Radius, Elevation, Motion
- Spacing roles: inside group `0.5rem` (8px), between groups `1rem` (16px), between sections `1.75rem` (28px).
- Touch target floor: `min-height: 2.75rem` (44px) for all interactive buttons and tabs.
- Radius: `--radius-sm: 0.375rem` (6px controls), `--radius-md: 0.5rem` (8px strips), `--radius-pill: 999px` (status pills).
- Elevation: flat `1px solid var(--border)` for strips (never border + wide shadow together); `--shadow-float: 0 2px 6px rgba(18, 22, 28, 0.08), 0 12px 24px rgba(18, 22, 28, 0.06)` exclusively for floating undo toast and sticky mobile nav.
- Motion: `--dur-fast: 120ms`, `--dur-med: 180ms`, `cubic-bezier(0.2, 0, 0, 1)`; animate `opacity` and `transform` only; disabled under `prefers-reduced-motion: reduce`.
