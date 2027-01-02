import type { Agent, ClientRequest, ClientRequestArgs, IncomingMessage } from 'node:http';
import type { Socket } from 'node:net';
import type { TLSSocket } from 'node:tls';

import {
  SavedSet,
  byteLength,
  execRegExp,
  lowerCase,
  on,
  saved,
  slice,
  startsWith,
  trim,
} from './observations/runtime/primordials.js';

type Address = { host: string; port: number; encrypted: boolean };
type Gateway = Address & { credentials?: string };

function literal(name: string): string {
  return name[0] === '[' && name[name.length - 1] === ']' ? slice(name, 1, -1) : name;
}

function address(url: URL): Address {
  const encrypted = saved.apply(saved.urlProtocol, url, []) === 'https:';
  return {
    host: literal(saved.apply(saved.urlHostname, url, [])),
    port: saved.Number(saved.apply(saved.urlPort, url, [])) || (encrypted ? 443 : 80),
    encrypted,
  };
}

function inNetwork(ip: string, rule: string, family: 'ipv4' | 'ipv6'): boolean {
  const list = new saved.BlockList();
  const parts = execRegExp(/^([^/-]+)([/-])(.+)$/, rule);
  try {
    if (!parts) {
      saved.apply(saved.blockAddress, list, [literal(rule), family]);
    } else if (parts[2] === '-') {
      saved.apply(saved.blockRange, list, [literal(parts[1]), literal(parts[3]), family]);
    } else if (execRegExp(/^\d+$/, parts[3])) {
      saved.apply(saved.blockSubnet, list, [literal(parts[1]), saved.Number(parts[3]), family]);
    } else return false;
    return saved.apply(saved.blocked, list, [ip, family]);
  } catch {
    return false;
  }
}

function dnsName(name: string): string {
  return name[name.length - 1] === '.' ? slice(name, 0, -1) : name;
}

function exempt({ host, port }: Address, exclusions: string): boolean {
  const token = /[^\s,]+/g;
  const rules = lowerCase(exclusions);
  const ip = saved.isIP(host);
  const name = dnsName(host);
  let match;
  while ((match = execRegExp(token, rules))) {
    const pair = execRegExp(/^(\[[^\]]+\]|[^:]+):(\d+)$/, match[0]);
    if (pair && saved.Number(pair[2]) !== port) continue;
    const rule = dnsName(pair ? pair[1] : match[0]);
    if (rule === '*' || rule === name) return true;
    if (ip) {
      if (inNetwork(host, rule, ip === 4 ? 'ipv4' : 'ipv6')) return true;
    } else {
      const tail = startsWith(rule, '*.') ? slice(rule, 1) : rule;
      if (tail[0] === '.' && slice(name, -tail.length) === tail) return true;
    }
  }
  return false;
}

export function selectGateway(destination: URL, env: NodeJS.ProcessEnv): Gateway | 'invalid' | undefined {
  const target = address(destination);
  const read = (key: string) => trim(env[lowerCase(key)] ?? '') || trim(env[key] ?? '');
  const configured = read(target.encrypted ? 'HTTPS_PROXY' : 'HTTP_PROXY') || read('ALL_PROXY');
  if (!configured || exempt(target, read('NO_PROXY'))) return;
  try {
    const url = new saved.URL(configured);
    const scheme = saved.apply(saved.urlProtocol, url, []);
    if (scheme !== 'http:' && scheme !== 'https:') return 'invalid';
    const gateway: Gateway = address(url);
    const user = saved.decodeURIComponent(saved.apply(saved.urlUsername, url, []));
    const pass = saved.decodeURIComponent(saved.apply(saved.urlPassword, url, []));
    if (user || pass) {
      const bytes = saved.apply(saved.bufferFrom, undefined, [`${user}:${pass}`]);
      gateway.credentials = `Basic ${saved.apply(saved.bufferToString, bytes, ['base64'])}`;
    }
    return gateway;
  } catch {
    return 'invalid';
  }
}

const setupOwner = Symbol('connecting request');
const cancel = Symbol('cancel pending connection');
type Outgoing = ClientRequest & { [cancel]?: () => void };
type ConnectOptions = ClientRequestArgs & { [setupOwner]?: Outgoing };
type RoutingAgent = Agent & { addRequest: (req: Outgoing, options: ConnectOptions) => void };

export function cancelSetup(request: Outgoing): void {
  request[cancel]?.();
}

function serverName(peer: Address): string {
  return saved.isIP(peer.host) ? '' : peer.host;
}

function useForwarding(agent: RoutingAgent, gateway: Gateway, origin: string): void {
  agent.addRequest = (req, options) => {
    req.path = origin + req.path;
    if (gateway.credentials) saved.apply(saved.setHeader, req, ['Proxy-Authorization', gateway.credentials]);
    saved.apply(saved.enqueueRequest, agent, [req, options]);
  };
  const { host, port } = gateway;
  agent.createConnection = () =>
    gateway.encrypted
      ? saved.tlsConnect({ host, port, servername: serverName(gateway) })
      : saved.tcpConnect({ host, port });
}

function useConnect(agent: RoutingAgent, gateway: Gateway, destination: Address, background: boolean): void {
  const { host, port } = destination;
  const authority = saved.isIP(host) === 6 ? `[${host}]:${port}` : `${host}:${port}`;
  const headers: Record<string, string> = { host: authority };
  if (gateway.credentials) headers['Proxy-Authorization'] = gateway.credentials;
  const opening = new SavedSet<() => void>();
  agent.addRequest = (req, options) => {
    const settings: ConnectOptions = { ...options, [setupOwner]: req };
    saved.apply(saved.enqueueRequest, agent, [req, settings]);
  };
  agent.destroy = () => {
    const stop = opening.items();
    for (let i = 0; i < stop.length; i++) stop[i]();
    saved.apply(saved.releaseAgent, agent, []);
  };
  agent.createConnection = (options: ConnectOptions, callback) => {
    const req = options[setupOwner];
    delete options[setupOwner];
    if (!req || !callback) throw new saved.Error('Missing tunnel request');
    const open = gateway.encrypted ? saved.httpsRequest : saved.httpRequest;
    const handshake = open({
      agent: false,
      host: gateway.host,
      port: gateway.port,
      servername: serverName(gateway),
      method: 'CONNECT',
      path: authority,
      headers,
    });
    let tls: TLSSocket | undefined;
    let budget = 0;
    const finish = (error?: Error) => {
      if (!opening.delete(abort)) return;
      delete req[cancel];
      if (tls) {
        saved.apply(saved.off, tls, ['error', finish]);
        saved.apply(saved.off, tls, ['timeout', expire]);
        saved.apply(saved.off, tls, ['secureConnect', ready]);
      }
      if (error) {
        if (tls) saved.apply(saved.destroySocket, tls, []);
        saved.apply(saved.clientRequestDestroy, handshake, []);
        callback(error, handshake.socket ?? new saved.Socket());
      } else if (tls) {
        saved.apply(saved.setSocketTimeout, tls, [0]);
        callback(null, tls);
      }
    };
    const abort = () => finish(new saved.Error('Tunnel cancelled'));
    const ready = () => finish();
    const expire = () => {
      const error: NodeJS.ErrnoException = new saved.Error('Tunnel timed out');
      error.code = 'ETIMEDOUT';
      finish(error);
    };
    opening.add(abort);
    req[cancel] = abort;
    if (background) {
      on(handshake, 'socket', (socket: Socket) => saved.apply(saved.socketUnref, socket, []));
    } else {
      on(handshake, 'timeout', expire);
      req.setTimeout = function (ms, listener) {
        if (opening.has(abort)) {
          budget = ms;
          if (tls) saved.apply(saved.setSocketTimeout, tls, [ms]);
          else saved.apply(saved.setRequestTimeout, handshake, [ms]);
        }
        return saved.apply(saved.setRequestTimeout, this, [ms, listener]);
      };
    }
    on(handshake, 'error', finish);
    on(handshake, 'connect', (res: IncomingMessage, socket: Socket, rest: Buffer) => {
      if (!opening.has(abort) || res.statusCode !== 200 || byteLength(rest)) {
        saved.apply(saved.destroySocket, socket, []);
        finish(new saved.Error('Proxy refused CONNECT'));
        return;
      }
      try {
        saved.apply(saved.setSocketTimeout, socket, [0]);
        tls = saved.tlsConnect({ socket, host, servername: serverName(destination) });
        on(tls, 'error', finish);
        on(tls, 'secureConnect', ready);
        on(tls, 'timeout', expire);
        saved.apply(saved.setSocketTimeout, tls, [budget]);
      } catch {
        saved.apply(saved.destroySocket, socket, []);
        finish(new saved.Error('Failed to secure tunnel'));
      }
    });
    saved.apply(saved.clientRequestEnd, handshake, []);
    return undefined;
  };
}

export function routeTo(url: URL, env = saved.process.env, background = false): (protocol?: string) => Agent {
  const target = address(url);
  const gateway = selectGateway(url, env);
  const origin = saved.apply(saved.urlOrigin, url, []);
  return () => {
    const AgentClass = target.encrypted ? saved.HttpsAgent : saved.HttpAgent;
    const agent = new AgentClass({ keepAlive: true, timeout: background ? 5000 : undefined }) as RoutingAgent;
    agent.destroy = () => saved.apply(saved.releaseAgent, agent, []);
    if (gateway === 'invalid') {
      agent.createConnection = () => {
        const failed = new saved.Socket();
        saved.nextTick(() =>
          saved.apply(saved.destroySocket, failed, [new saved.Error('Invalid proxy URL')]),
        );
        return failed;
      };
    } else if (gateway && target.encrypted) useConnect(agent, gateway, target, background);
    else if (gateway) useForwarding(agent, gateway, origin);
    return agent;
  };
}
