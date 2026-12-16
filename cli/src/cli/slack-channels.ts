/**
 * Slack channel helpers shared by `struct agent jobs triage` and `struct agent jobs triage channels`,
 * so both name a channel and put a typed reference in a URL the same way.
 */

import { usageError } from './runtime.js';

/** `#name` when the server gave a name, else the channel id. */
export function channelLabel(channel: { name?: string | null; channelId: string }): string {
  return channel.name ? `#${channel.name}` : channel.channelId;
}

/** A path segment for a channel id, #name or link ('#', '/' and spaces would break the URL). */
export function channelPath(channel: string): string {
  const ref = channel.trim();
  if (!ref) {
    throw usageError('Give a channel id or #name.');
  }
  return encodeURIComponent(ref);
}
