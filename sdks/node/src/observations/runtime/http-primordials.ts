/**
 * The primordials only `http.ts` uses, saved as the SDK loads like those in `primordials.ts`. They
 * have a file of their own because a worker thread never contacts Struct: its capture code loads
 * `primordials.ts`, and with it none of Node's network modules.
 */
import * as https from 'node:https';
import * as net from 'node:net';

import { httpModule as http } from './node-http.js';
import { getterOf } from './primordials.js';

export const savedHttp = Object.freeze({
  httpRequest: http.request,
  httpsRequest: https.request,
  clientRequestEnd: http.ClientRequest.prototype.end,
  clientRequestDestroy: http.ClientRequest.prototype.destroy,
  incomingMessageDestroy: http.IncomingMessage.prototype.destroy,
  incomingMessageHeaders: getterOf(http.IncomingMessage.prototype, 'headers') as (this: unknown) => unknown,
  socketUnref: net.Socket.prototype.unref,
});
