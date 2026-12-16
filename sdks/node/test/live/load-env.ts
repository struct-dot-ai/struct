/**
 * Loads live-test env vars (API keys) from a file path supplied via
 * `STRUCT_LIVE_ENV_FILE` — never from anything committed to the repo.
 *
 * Usage:
 *   STRUCT_LIVE_ENV_FILE=/path/to/.env npm run test:live
 *
 * Without the env var (e.g. plain `npm run test:live` in CI), `loadLiveEnv()` is
 * a no-op and `HAVE_ANTHROPIC()` returns false — every live test file must
 * gate its `describe` block on that so the suite skips cleanly and exits 0.
 */
import { readFileSync } from "node:fs";

export function loadLiveEnv(): void {
  const p = process.env.STRUCT_LIVE_ENV_FILE;
  if (!p) return;
  for (const line of readFileSync(p, "utf8").split("\n")) {
    const m = /^([A-Z0-9_]+)=("?)(.*)\2$/.exec(line.trim());
    if (m && !process.env[m[1]]) process.env[m[1]] = m[3];
  }
}

export const HAVE_ANTHROPIC = (): boolean => !!process.env.ANTHROPIC_API_KEY;

/** Cheapest current Anthropic model alias — keep live-suite spend minimal. */
export const LIVE_MODEL = "claude-haiku-4-5-20251001";

export const HAVE_OPENAI = (): boolean => !!process.env.OPENAI_API_KEY;

/** Cheap default OpenAI model for the live smoke; override via OPENAI_MODEL. */
export const OPENAI_MODEL = process.env.OPENAI_MODEL ?? "gpt-4o-mini";

/**
 * A real Struct ingest endpoint + key (e.g. from a Struct-instrumented service's
 * env). Present only for the full-pipeline e2e harness, which actually ships
 * telemetry to a real ingest rather than asserting purely in-memory. Read as
 * functions so they see values loaded by `loadLiveEnv()` at call time.
 */
export const HAVE_STRUCT_INGEST = (): boolean =>
  !!(process.env.STRUCT_INGEST_URL && process.env.STRUCT_INGEST_KEY);

export const structIngestUrl = (): string => process.env.STRUCT_INGEST_URL ?? "";
export const structIngestKey = (): string => process.env.STRUCT_INGEST_KEY ?? "";
