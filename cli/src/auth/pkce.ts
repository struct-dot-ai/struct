/**
 * PKCE (Proof Key for Code Exchange) utilities for OAuth 2.0
 */

import crypto from 'crypto';

/**
 * Generate a cryptographically random code verifier
 */
export function generateCodeVerifier(): string {
  return base64URLEncode(crypto.randomBytes(32));
}

/**
 * Generate a code challenge from a code verifier using SHA256
 */
export function generateCodeChallenge(verifier: string): string {
  const hash = crypto.createHash('sha256').update(verifier).digest();
  return base64URLEncode(hash);
}

/**
 * Base64 URL encode (without padding)
 */
function base64URLEncode(buffer: Buffer): string {
  return buffer.toString('base64').replace(/\+/g, '-').replace(/\//g, '_').replace(/=/g, '');
}
