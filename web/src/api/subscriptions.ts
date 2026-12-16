import { request } from './client';

export interface Subscription {
  ref: string;
  name: string;
}

export interface ReleaseNotification {
  ref: string;
  title: string;
  artist: string;
  artist_ref: string;
  release_date: string;
}

interface Notifications {
  items: ReleaseNotification[];
  partial: boolean;
  errors: string[];
}

export const subscriptionsApi = {
  list: (signal: AbortSignal) => request<{ items: Subscription[] }>('GET', '/api/releases/subscriptions', { signal }),
  set: (ref: string, subscribed: boolean, signal: AbortSignal) =>
    request<{ ref: string; subscribed: boolean }>('PUT', '/api/releases/subscriptions', { json: { ref, subscribed }, signal }),
  claim: (signal: AbortSignal) => request<Notifications>('POST', '/api/releases/notifications/claim', { signal }),
  history: (signal: AbortSignal) => request<Notifications>('GET', '/api/releases/notifications', { signal }),
};
