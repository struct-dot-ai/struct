import { Agent, type ClientRequest } from "node:http";
import { Socket } from "node:net";
import { expect, it, vi } from "vitest";
import { backgroundAgent } from "../src/exporters.js";

it("releases a returned socket again after the agent takes it from the pool", () => {
  const agent = new Agent();
  const connection = new Socket();
  const unref = vi.spyOn(connection, "unref");
  const ref = vi.spyOn(connection, "ref");
  agent.createConnection = () => connection;
  backgroundAgent(agent);
  expect(agent.createConnection({})).toBe(connection);
  expect(unref).toHaveBeenCalledTimes(1);
  agent.reuseSocket(connection, {} as ClientRequest);
  expect(ref).toHaveBeenCalledOnce();
  expect(unref).toHaveBeenCalledTimes(2);
  connection.destroy();
});

it("releases only successful callback sockets and preserves the callback protocol", () => {
  const agent = new Agent();
  const connection = new Socket();
  const unref = vi.spyOn(connection, "unref");
  let complete: Parameters<Agent["createConnection"]>[1];
  agent.createConnection = (_, callback) => {
    complete = callback;
    return undefined;
  };
  backgroundAgent(agent);
  const value = {};
  const target = {};
  const delivered = vi.fn(() => value);
  expect(agent.createConnection({}, delivered)).toBeUndefined();
  const failure = new Error("unable to connect");
  expect(complete!.call(target, failure, connection)).toBe(value);
  expect(unref).not.toHaveBeenCalled();
  expect(delivered.mock.calls[0]?.[0]).toBe(failure);
  expect(complete!.call(target, null, connection)).toBe(value);
  expect(delivered.mock.contexts).toEqual([target, target]);
  expect(delivered).toHaveBeenLastCalledWith(null, connection);
  expect(unref).toHaveBeenCalledOnce();
  connection.destroy();
});
