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
  /** The owner's subject id; `null` is a global alias. */
  owner: string | null;
  /** The owner's email for the administrator's table; `null` for a global. */
  owner_email: string | null;
  enabled: boolean;
  /** Computed at read time: false when the target no longer routes. */
  resolves: boolean;
  /** Whether the signed-in caller may edit or delete this row. */
  editable: boolean;
  created_at: string;
  updated_at: string;
}

/** The create/update body shared by `POST` and `PATCH /api/aliases`. */
export interface AliasInput {
  name: string;
  target: string;
  enabled: boolean;
  /** Administrator only: omit for a global alias, or name the owning user. */
  owner_user_id?: string;
}

/** The list envelope. */
export interface AliasListResponse {
  data: ModelAlias[];
}

/** The subset of a `GET /v1/models` entry the target picker needs. */
export interface TargetSource {
  id: string;
  name: string;
  /** Present on an alias entry; the target picker excludes those. */
  alias_of?: string | null;
}

/** The `GET /v1/models` envelope. */
export interface TargetSourceList {
  data: TargetSource[];
}
