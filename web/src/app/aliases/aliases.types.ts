/** The kind of resource an alias points at; `combo` when the target starts with `combo:`. */
export type AliasTargetKind = 'model' | 'combo';

/** One model alias as `GET /api/aliases` returns it. */
export interface ModelAlias {
  id: string;
  /** The public id clients send; unique NOCASE against every callable id. */
  name: string;
  /** A model id or a `combo:<name>` id. */
  target: string;
  target_kind: AliasTargetKind;
  enabled: boolean;
  /** Computed at read time: false when the target no longer routes. */
  resolves: boolean;
  created_at: string;
  updated_at: string;
}

/** The create/update body shared by `POST` and `PATCH /api/aliases`. */
export interface AliasInput {
  name: string;
  target: string;
  enabled: boolean;
}

/** The list envelope. */
export interface AliasListResponse {
  data: ModelAlias[];
}

/** The subset of a `GET /v1/models` entry the target picker needs. */
export interface TargetSource {
  id: string;
  name: string;
}

/** The `GET /v1/models` envelope. */
export interface TargetSourceList {
  data: TargetSource[];
}
