/**
 * The Anthropic model ids offered as one-click alias suggestions.
 *
 * These are the public ids a Claude Code install or an Anthropic SDK sends in
 * `model`; mapping one to a catalog model or combo is what lets those clients
 * reach this gateway unchanged. The list is static on purpose: the console
 * never calls Anthropic, and an operator can still type any other name.
 *
 * Source: https://platform.claude.com/docs/en/models/overview (current model
 * table, mirrored in anthropics/skills `claude-api/shared/models.md`).
 */
export interface AnthropicModelSuggestion {
  /** The exact `model` string Anthropic clients send. */
  readonly id: string;
  /** The human name from Anthropic's model table. */
  readonly displayName: string;
  /** Context window in tokens. */
  readonly contextWindow: number;
}

// Dated 2026-12-09 — update when Anthropic ships models
export const ANTHROPIC_MODEL_SUGGESTIONS: readonly AnthropicModelSuggestion[] = [
  { id: 'claude-fable-5-2', displayName: 'Claude Fable 5.2', contextWindow: 1_000_000 },
  { id: 'claude-opus-5-5', displayName: 'Claude Opus 5.5', contextWindow: 1_000_000 },
  { id: 'claude-opus-5', displayName: 'Claude Opus 5', contextWindow: 1_000_000 },
  { id: 'claude-opus-4-8', displayName: 'Claude Opus 4.8', contextWindow: 1_000_000 },
  { id: 'claude-sonnet-5-5', displayName: 'Claude Sonnet 5.5', contextWindow: 1_000_000 },
  { id: 'claude-sonnet-5', displayName: 'Claude Sonnet 5', contextWindow: 1_000_000 },
  { id: 'claude-sonnet-4-6', displayName: 'Claude Sonnet 4.6', contextWindow: 1_000_000 },
  { id: 'claude-haiku-5-5', displayName: 'Claude Haiku 5.5', contextWindow: 1_000_000 },
  { id: 'claude-haiku-4-5', displayName: 'Claude Haiku 4.5', contextWindow: 200_000 },
];
