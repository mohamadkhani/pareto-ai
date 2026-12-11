import { Injectable, inject } from '@angular/core';
import { requestJson, requestNoContent } from '../api';
import { AuthService } from '../auth/auth.service';
import type { UserView } from '../users/users.types';
import type { AliasInput, AliasListResponse, ModelAlias, TargetSourceList } from './aliases.types';

/**
 * The `/api/aliases` session API. An administrator sees every alias; a user
 * sees their own plus the globals. Mutations send the session cookie and the
 * CSRF token.
 *
 * Create and rename fail with 409 `alias_name_taken` when the name is already
 * callable, 400 `invalid_name` for a `combo:` prefix, and 400 `invalid_target`
 * when the target does not route to any offering. The mutations return no body
 * the console needs, so they are sent through the no-content helper.
 */
@Injectable({ providedIn: 'root' })
export class AliasesService {
  private readonly auth = inject(AuthService);

  /** Every alias, ordered by name (NOCASE) by the server. */
  async list(): Promise<ModelAlias[]> {
    const response = await requestJson<AliasListResponse>('/api/aliases');
    return response.data;
  }

  /** The callable ids the target picker offers: models and `combo:<name>` ids. */
  async targets(): Promise<TargetSourceList> {
    return requestJson<TargetSourceList>('/v1/models');
  }

  /** Administrator only: the accounts an alias can belong to. */
  async users(): Promise<UserView[]> {
    return requestJson<UserView[]>('/api/users');
  }

  create(input: AliasInput): Promise<void> {
    return requestNoContent('/api/aliases', {
      method: 'POST',
      body: input,
      csrfToken: this.auth.csrfToken(),
    });
  }

  update(id: string, input: AliasInput): Promise<void> {
    return requestNoContent(`/api/aliases/${id}`, {
      method: 'PATCH',
      body: input,
      csrfToken: this.auth.csrfToken(),
    });
  }

  remove(id: string): Promise<void> {
    return requestNoContent(`/api/aliases/${id}`, {
      method: 'DELETE',
      csrfToken: this.auth.csrfToken(),
    });
  }
}
