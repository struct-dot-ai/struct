import { setTimeout as timer } from "node:timers";

export const setTimeout = (...args) => timer(...args).unref();
