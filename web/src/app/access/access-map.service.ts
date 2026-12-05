import { Injectable } from '@angular/core';
import { requestJson } from '../api';
import type { AccessMapResponse } from './access-map.types';

/**
 * Reads the server-side access map. Both the Access map page and the per-user
 * drawer graph call this; neither re-evaluates grants or catalog filters.
 */
@Injectable({ providedIn: 'root' })
export class AccessMapService {
  /** Loads every account, or only `userId` when given. */
  load(userId?: string): Promise<AccessMapResponse> {
    const query = userId === undefined ? '' : `?user_id=${encodeURIComponent(userId)}`;
    return requestJson<AccessMapResponse>(`/api/access-map${query}`);
  }
}
