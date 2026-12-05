/**
 * Wire types for the OpenAI-compatible `GET /v1/models` listing.
 *
 * This is the one list a regular account reads: the server filters it with the
 * same grants the request path applies, so every `id` here names a model the
 * account may send as `model` to `/v1/chat/completions`. A combo appears as
 * `combo:<name>`.
 */

export interface V1Modalities {
  input: string[];
  output: string[];
}

export interface V1Reasoning {
  supported: boolean;
  efforts?: string[];
  default_effort?: string | null;
}

export interface V1Price {
  input_per_m: number | null;
  output_per_m: number | null;
  cache_read_per_m: number | null;
  cache_write_per_m: number | null;
  reasoning_per_m: number | null;
  request_fee: number | null;
  currency: string;
}

export interface V1Model {
  /** The exact string to send as `model`. */
  id: string;
  /** Human-readable display name. */
  name: string;
  context_length: number | null;
  max_output_tokens: number | null;
  modalities: V1Modalities;
  price: V1Price | null;
  reasoning: V1Reasoning | null;
}

export interface V1ModelList {
  data: V1Model[];
}
