/**
 * Wire types for `GET /api/access-map` (D73/D74).
 *
 * The server resolves every account through the same candidates and grant
 * evaluator the request path uses, so these edges are the final verdict, not a
 * client-side reconstruction.
 */

export interface AccessMapUser {
  id: string;
  email: string;
  display_name: string;
  role: string;
}

export interface AccessMapModel {
  id: string;
  canonical_name: string;
  family: string | null;
}

export interface AccessMapCredential {
  id: string;
  label: string;
  provider_id: string;
  provider_name: string;
  /** The deciding rule, e.g. `allow grant on model acme/brain-1`. */
  reason: string;
}

export interface AccessMapEdge {
  user_id: string;
  model_id: string;
  credentials: AccessMapCredential[];
}

export interface AccessMapResponse {
  users: AccessMapUser[];
  /** Only models at least one returned account can reach. */
  models: AccessMapModel[];
  edges: AccessMapEdge[];
}
