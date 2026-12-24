/**
 * One HTTP request for the Observations runtime, through `node:http`/`node:https` directly.
 *
 * Not `fetch`: Next.js patches the global `fetch` with its data cache. Tracing is suppressed for
 * the request (`suppressTracing`, and `untraced` for dd-trace, which ignores it), so an app's HTTP
 * instrumentation records no span per poll or batch and adds no trace headers. Redirects are never
 * followed, so the key goes only to the configured host. Bodies are read up to a limit, and the
 * whole request has a deadline.
 */
import { context } from '@opentelemetry/api';
import { suppressTracing } from '@opentelemetry/core';
import type * as http from 'node:http';

import { cancelSetup, routeTo } from '../../network-route.js';
import { untraced } from '../../untraced.js';
import { append, byteLength, defineValue, hasOwn, matches, on, saved, slice, startTimer, startsWith, stopTimer, trim } from './primordials.js';

export interface HttpResponse {
  status: number;
  headers: http.IncomingHttpHeaders;
  body: Buffer;
  /** True when the body ran past `maxBytes` (it holds `maxBytes + 1` bytes then). */
  overflow: boolean;
}

export interface HttpRequest {
  method: 'GET' | 'POST';
  url: string;
  agent?: http.Agent;
  headers: Record<string, string>;
  body?: Buffer;
  timeoutMs: number;
  maxBytes: number;
  /** Keep the process alive while this request runs: only for a flush someone awaits. */
  holdProcess?: boolean;
  /** Cancels the request: it is destroyed and the promise rejects with `aborted`. */
  signal?: AbortSignal;
}

export class HttpFailure extends Error {
  constructor(readonly code: string) {
    super(code);
  }
}

export type HttpSend = (request: HttpRequest) => Promise<HttpResponse>;

/** A URL getter's value, through the saved getter. */
const urlPart = (url: URL, getter: (this: unknown) => string): string => saved.apply(getter, url, []) as string;

/** A response's headers: `IncomingMessage#headers` is a prototype getter. */
const responseHeaders = (res: http.IncomingMessage): http.IncomingHttpHeaders =>
  saved.incomingMessageHeaders !== undefined
    ? (saved.apply(saved.incomingMessageHeaders, res, []) as http.IncomingHttpHeaders)
    : res.headers; // primordials: a Node without the getter keeps headers as an own property

export function observationTransport(apiUrl: string, endpoint: string, env?: NodeJS.ProcessEnv): HttpSend {
  const reads = routeTo(new saved.URL(apiUrl), env, true)();
  const writes = routeTo(new saved.URL(endpoint), env, true)();
  return (request) => nodeHttp(request, request.method === 'GET' ? reads : writes);
}

export const nodeHttp = (request: HttpRequest, agent?: http.Agent): Promise<HttpResponse> =>
  new saved.SafePromise<HttpResponse>((resolve, reject) => {
    let url: URL;
    try {
      url = new saved.URL(request.url);
    } catch {
      reject(new HttpFailure('invalid_url'));
      return;
    }
    const protocol = urlPart(url, saved.urlProtocol);
    const send = protocol === 'https:' ? saved.httpsRequest : protocol === 'http:' ? saved.httpRequest : undefined;
    if (send === undefined || urlPart(url, saved.urlUsername) !== '' || urlPart(url, saved.urlPassword) !== '') {
      reject(new HttpFailure('invalid_url'));
      return;
    }
    // Plain options, so Node reads no URL getter of ours: an IPv6 host loses its brackets as
    // `url.urlToHttpOptions` does.
    const hostname = urlPart(url, saved.urlHostname);
    const port = urlPart(url, saved.urlPort);
    const target = {
      agent,
      protocol,
      hostname: startsWith(hostname, '[') ? slice(hostname, 1, hostname.length - 1) : hostname,
      port: port === '' ? undefined : port,
      path: urlPart(url, saved.urlPathname) + urlPart(url, saved.urlSearch),
    };
    let settled = false;
    let req: http.ClientRequest | undefined;
    let deadline: NodeJS.Timeout | undefined;
    const finish = (error: HttpFailure | null, response?: HttpResponse): void => {
      if (settled) return;
      settled = true;
      stopTimer(deadline);
      if (error) reject(error);
      else resolve(response as HttpResponse);
    };
    const headers: Record<string, string> = { ...request.headers };
    if (request.body !== undefined) headers['content-length'] = `${byteLength(request.body)}`;
    // Created at most once, and owned (with its error handler) the moment it exists: a host
    // context manager may call this twice, or call it and then throw.
    const create = (): http.ClientRequest => {
      if (req !== undefined) return req;
      const options = { ...target, method: request.method, headers };
      if (hasOwn(request, 'agent')) defineValue(options, 'agent', request.agent, { enumerable: true });
      const created = saved.apply(send, undefined, [options, (res: http.IncomingMessage) => {
          const chunks: Buffer[] = [];
          let size = 0;
          let overflow = false;
          // The whole setup and both listeners are failure boundaries: a fault settles the request
          // as a transport failure and closes it, never throwing into Node.
          const destroyResponse = (): void => {
            saved.apply(saved.incomingMessageDestroy, res, []);
          };
          const fail = (): void => {
            finish(new HttpFailure('transport_error'));
            // Each teardown on its own: one that fails doesn't keep the other from running.
            try {
              destroyResponse();
            } catch {
              // Already closed.
            }
            try {
              if (req !== undefined) saved.apply(saved.clientRequestDestroy, req, []);
            } catch {
              // Already closed.
            }
          };
          try {
            // Error handlers first, so a failure while the flow starts is seen.
            on(res, 'error', () => finish(new HttpFailure('transport_error')));
            on(res, 'aborted', () => finish(new HttpFailure('transport_error')));
            // `data` through the saved `EventEmitter.prototype.on`, then the saved `resume`:
            // `Readable.prototype.on('data')` would call the response's live `resume`.
            on(res, 'data', (chunk: Buffer) => {
              try {
                if (overflow) return;
                size += byteLength(chunk);
                append(chunks, chunk);
                if (size > request.maxBytes) {
                  overflow = true;
                  const whole = saved.apply(saved.bufferConcat, undefined, [chunks]) as Buffer;
                  // Settle first: destroying an unfinished response emits `aborted` synchronously,
                  // which would lose its status.
                  finish(null, {
                    status: res.statusCode ?? 0,
                    headers: responseHeaders(res),
                    body: saved.apply(saved.bufferSubarray, whole, [0, request.maxBytes + 1]) as Buffer,
                    overflow: true,
                  });
                  destroyResponse();
                }
              } catch {
                fail();
              }
            });
            on(res, 'end', () => {
              try {
                finish(null, {
                  status: res.statusCode ?? 0,
                  headers: responseHeaders(res),
                  body: saved.apply(saved.bufferConcat, undefined, [chunks]) as Buffer,
                  overflow,
                });
              } catch {
                fail();
              }
            });
            saved.apply(saved.readableResume, res, []);
          } catch {
            fail();
          }
        }]) as http.ClientRequest;
      req = created;
      on(created, 'error', () => finish(new HttpFailure('transport_error')));
      return created;
    };
    try {
      context.with(suppressTracing(context.active()), () => untraced(create));
    } catch {
      // Node validates headers while building the request (a key with a newline throws here), or
      // the context manager threw. A request that exists is kept and set up below; none is made
      // after the throw.
    }
    if (req === undefined) {
      finish(new HttpFailure('invalid_request'));
      return;
    }
    const started: http.ClientRequest = req;
    const destroy = (): void => {
      try {
        saved.apply(saved.clientRequestDestroy, started, []);
        cancelSetup(started);
      } catch {
        // Already gone.
      }
    };
    // Everything after the request exists is contained: a failure settles the call and closes
    // the request, so no socket outlives it.
    try {
      const signal = request.signal;
      if (signal !== undefined) {
        const abort = (): void => {
          finish(new HttpFailure('aborted'));
          destroy();
        };
        if (saved.apply(saved.abortSignalAborted, signal, [])) abort();
        else saved.apply(saved.addEventListener, signal, ['abort', abort, { once: true }]);
      }
      // An agent's own socket timeout ends the request as the deadline would.
      on(started, 'timeout', () => {
        finish(new HttpFailure('timeout'));
        destroy();
      });
      // A background poll or send never keeps the process from exiting.
      if (request.holdProcess !== true) {
        on(started, 'socket', (socket: object) => {
          try {
            saved.apply(saved.socketUnref, socket, []);
          } catch {
            // The socket still closes with the request.
          }
        });
      }
      // Settled already (an aborted signal): no deadline timer to keep the request alive.
      if (settled) return;
      deadline = startTimer(
        () => {
          finish(new HttpFailure('timeout'));
          destroy();
        },
        request.timeoutMs,
        { unref: request.holdProcess !== true }
      );
      saved.apply(saved.clientRequestEnd, started, [request.body]);
    } catch {
      finish(new HttpFailure('transport_error'));
      destroy();
    }
  });

const DIGITS = /^\d+$/;

/** A `Retry-After` header's wait in milliseconds, at most `maxMs`; undefined when unreadable. */
export function retryAfterMs(value: string | string[] | undefined, maxMs: number, now: number = saved.dateNow()): number | undefined {
  const raw = saved.isArray(value) ? value[0] : value;
  if (raw === undefined) return undefined;
  const text = trim(raw);
  if (text === '') return undefined;
  if (matches(DIGITS, text)) {
    const seconds = (saved.Number(text) as number) * 1000;
    return seconds < maxMs ? seconds : maxMs;
  }
  const when = saved.dateParse(raw);
  if (when !== when) return undefined;
  const wait = when - now > 0 ? when - now : 0;
  return wait < maxMs ? wait : maxMs;
}
