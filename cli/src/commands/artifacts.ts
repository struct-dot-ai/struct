/**
 * `struct agent artifacts list|show|versions|pdf|attachment|visibility|create|append`: the reports
 * (artifacts) Struct's agents and people save, over the typed `/api/artifacts` operations. The
 * server applies the same visibility as the web reader (team reports and your own private
 * ones); only a report's owner changes its visibility. A member's own login with write saves
 * new reports and versions.
 */

import { randomUUID } from 'node:crypto';
import { type FileHandle, lstat, open, rename, stat, unlink } from 'node:fs/promises';
import path from 'node:path';
import type { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import axios from 'axios';
import {
  appendArtifactVersion,
  createArtifact,
  exportArtifactPdf,
  getArtifact,
  getArtifactAttachmentDownload,
  listArtifacts,
  listArtifactVersions,
  updateArtifactVisibility,
} from '../generated/cloud.js';
import type {
  ArtifactDetail,
  ArtifactKind,
  ArtifactList,
  ArtifactVersionList,
} from '../generated/cloud.js';
import { maybeSavedError, writeMayHaveSaved } from '../api/errors.js';
import { callApi, withJsonErrorBody } from '../api/struct-api.js';
import { resolveCredential } from '../auth/credentials.js';
import { TIMEOUTS } from '../constants.js';
import { readTextInput, utf8Bytes } from '../cli/input.js';
import { CliError, info, isJsonOutput, result, shellArg, usageError } from '../cli/runtime.js';
import { integerOption, parseSince } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

export { parseSince } from '../cli/validation.js';

export const ARTIFACT_KINDS = [
  'investigation',
  'incident',
  'postmortem',
  'plan',
  'build_summary',
] as const satisfies readonly ArtifactKind[];

/** Artifact ids are path segments: refuse anything that could change the request path. */
const ARTIFACT_ID = /^[A-Za-z0-9_-]{1,128}$/;

/** A title on one text row: the server allows line breaks in titles; JSON and Markdown keep them. */
const oneLine = (title: string) => title.replace(/\s*[\r\n\u2028\u2029]+\s*/g, ' ');

export interface ArtifactsListOptions {
  search?: string;
  kind?: ArtifactKind;
  since?: string;
  limit?: string;
  cursor?: string;
}

export interface ArtifactsShowOptions {
  version?: string;
}

export interface ArtifactsVersionsOptions {
  before?: string;
  limit?: string;
}

export interface ArtifactsPdfOptions {
  version?: string;
  output?: string;
  force?: boolean;
}

export interface ArtifactsAttachmentOptions {
  output?: string;
  force?: boolean;
}

export const ARTIFACT_VISIBILITIES = ['team', 'private'] as const;
export type ArtifactVisibilityLevel = (typeof ARTIFACT_VISIBILITIES)[number];

export interface ArtifactsVisibilityOptions {
  expectedVersion?: string;
}

function artifactId(value: string): string {
  if (!ARTIFACT_ID.test(value)) {
    throw usageError(
      `"${value}" is not an artifact id. Run \`${terminalCommand()} agent artifacts list\` to find one.`
    );
  }
  return value;
}

/** Map HTTP errors to stable codes; auth and activation are already mapped by callApi. */
function readError(error: unknown, notFound: string): unknown {
  if (!axios.isAxiosError(error) || !error.response) return error;
  const { status, data } = error.response;
  const detail =
    data && typeof data === 'object' && typeof (data as { detail?: unknown }).detail === 'string'
      ? (data as { detail: string }).detail
      : undefined;
  if (status === 404) return new CliError('not_found', notFound);
  if (status === 403) {
    return new CliError(
      'forbidden',
      `Struct refused this request${detail ? `: ${detail}` : ''}. Saved reports need a member's own login.`
    );
  }
  if (status === 409) {
    const reason = (detail ?? 'The report changed').replace(/\.?$/, '.');
    return new CliError(
      'artifact_changed',
      /\b(read|reload)\b/i.test(reason)
        ? `${reason} \`${terminalCommand()} agent artifacts show\` reads the latest version.`
        : `${reason} Read the latest version with \`${terminalCommand()} agent artifacts show\`, then try again.`
    );
  }
  if (status === 422)
    return new CliError('invalid_request', detail ?? 'Struct rejected the request.');
  if (status >= 500) {
    return new CliError('server_error', detail ?? `Struct answered HTTP ${status}. Try again.`);
  }
  return error;
}

async function read<T>(call: () => Promise<T>, notFound: string): Promise<T> {
  try {
    return await call();
  } catch (error) {
    throw readError(error, notFound);
  }
}

/**
 * Fixed text: the id is not repeated, since a pasted secret can look like one. The version is
 * a whole number the CLI already checked.
 */
const notFoundMessage = (version?: number) =>
  version === undefined
    ? 'That artifact was not found, or you do not have access to it.'
    : `Version ${version} of that artifact was not found, or you do not have access to it.`;

const day = (iso: string) => iso.replace('T', ' ').slice(0, 16);

/**
 * The command for the next page. The cursor only marks a place, and the server applies the
 * filters on every request, so the same filters go along; a relative `--since` goes as the
 * cutoff it resolved to, so every page covers the same window.
 */
function nextListCommand(
  params: { search?: string; kind?: ArtifactKind; since?: string; limit: number },
  limitGiven: boolean,
  cursor: string
): string {
  return [
    `${selectedCommand()} agent artifacts list`,
    ...(params.search ? [`--search ${shellArg(params.search)}`] : []),
    ...(params.kind ? [`--kind ${params.kind}`] : []),
    ...(params.since ? [`--since ${shellArg(params.since)}`] : []),
    ...(limitGiven ? [`--limit ${params.limit}`] : []),
    `--cursor ${shellArg(cursor)}`,
  ].join(' ');
}

export async function artifactsListCommand(options: ArtifactsListOptions): Promise<void> {
  const search = options.search?.trim();
  if (options.search !== undefined && (!search || search.length > 200)) {
    throw usageError('--search must be 1 to 200 characters.');
  }
  if (options.cursor === '') throw usageError('--cursor cannot be empty.');
  const params = {
    ...(search ? { search } : {}),
    ...(options.kind ? { kind: options.kind } : {}),
    ...(options.since !== undefined ? { since: parseSince(options.since) } : {}),
    ...(options.cursor !== undefined ? { cursor: options.cursor } : {}),
    limit: integerOption('--limit', options.limit, 1, 100) ?? 25,
  };
  const page: ArtifactList = await read(
    () => callApi((request) => listArtifacts(params, request)),
    'Struct has no artifact list here. Check STRUCT_API_URL.'
  );
  const lines = page.artifacts.map((item) =>
    [
      item.id,
      day(item.updatedAt),
      item.kind,
      item.visibility,
      `v${item.latestVersion}`,
      oneLine(item.title),
    ].join('  ')
  );
  result(page, lines.length ? lines.join('\n') : undefined);
  if (!isJsonOutput()) {
    if (!lines.length) info('No artifacts found.');
    if (page.nextCursor)
      info(`More: ${nextListCommand(params, options.limit !== undefined, page.nextCursor)}`);
  }
}

export async function artifactsShowCommand(
  id: string,
  options: ArtifactsShowOptions
): Promise<void> {
  const artifact = artifactId(id);
  const version = integerOption('--version', options.version, 1, 1_000_000);
  const detail: ArtifactDetail = await read(
    () =>
      callApi((request) =>
        getArtifact(artifact, version === undefined ? undefined : { version }, request)
      ),
    notFoundMessage(version)
  );
  // Text mode: the Markdown is the data (stdout); the description is for the reader (stderr).
  result(detail, detail.version.markdown);
  if (!isJsonOutput()) {
    info(
      [
        `\n${oneLine(detail.version.title)}`,
        `${detail.kind}, ${detail.visibility}, version ${detail.version.version}, saved ${day(detail.version.createdAt)} UTC`,
        detail.url,
      ].join('\n')
    );
  }
}

export async function artifactsVersionsCommand(
  id: string,
  options: ArtifactsVersionsOptions
): Promise<void> {
  const artifact = artifactId(id);
  const before = integerOption('--before', options.before, 2, 1_000_000);
  const params = {
    ...(before === undefined ? {} : { before }),
    limit: integerOption('--limit', options.limit, 1, 100) ?? 25,
  };
  const page: ArtifactVersionList = await read(
    () => callApi((request) => listArtifactVersions(artifact, params, request)),
    notFoundMessage()
  );
  const lines = page.versions.map((item) =>
    [
      `v${item.version}`,
      day(item.createdAt),
      item.authorUserId ? `user ${item.authorUserId}` : `agent ${item.authorAgentId ?? 'unknown'}`,
      oneLine(item.title),
    ].join('  ')
  );
  result(page, lines.join('\n'));
  const last = page.versions.at(-1);
  if (!isJsonOutput() && page.hasMore && last) {
    const limit = options.limit === undefined ? '' : ` --limit ${params.limit}`;
    info(
      `More: ${selectedCommand()} agent artifacts versions ${artifact} --before ${last.version}${limit}`
    );
  }
}

const fileExists = (output: string) =>
  new CliError('file_exists', `${output} already exists. Pass --force to replace it.`);

const errnoCode = (error: unknown) => (error as NodeJS.ErrnoException).code;

/** The local file could not be checked or written: the system's own message. */
const fileWriteFailed = (output: string, error: unknown) =>
  new CliError(
    'file_write_failed',
    `Could not save the file to ${output}: ${error instanceof Error ? error.message : String(error)}`
  );

/**
 * Refuse a destination that cannot be written before a long export is requested: a missing
 * parent directory, a directory at the destination, or (without `force`) an existing file
 * or link. Any other failure checking it (no permission to search a directory, a link loop)
 * is `file_write_failed` with the system's message. The exclusive create when writing still
 * guards a race.
 */
async function checkDestination(output: string, force: boolean): Promise<void> {
  const dir = path.dirname(output);
  const dirStat = await stat(dir).catch((error: unknown) => {
    if (errnoCode(error) === 'ENOENT' || errnoCode(error) === 'ENOTDIR') return null;
    throw fileWriteFailed(output, error);
  });
  if (!dirStat?.isDirectory()) {
    throw new CliError(
      'output_dir_missing',
      `${dir} is not an existing directory. Create it or pass another --output.`
    );
  }
  const existing = await lstat(output).catch((error: unknown) => {
    if (errnoCode(error) === 'ENOENT') return null;
    throw fileWriteFailed(output, error);
  });
  if (existing?.isDirectory()) {
    throw new CliError(
      'output_is_directory',
      `${output} is a directory. Pass a file name with --output, such as ${path.join(output, 'report.pdf')}.`
    );
  }
  if (existing && !force) throw fileExists(output);
}

/**
 * Save to a file readable only by this user, filled by `fill`. Without `force`, an exclusive
 * create, so an existing file (or link) is never touched. With `force`, a fresh 0600 file in
 * the same directory renamed over the destination: an existing file's looser mode is not
 * kept, and a link at the destination is replaced, not followed. That temporary file has a
 * short name of its own (never derived from the destination's, which can be as long as the
 * system allows). On any failure the file this wrote is removed.
 */
async function writePrivateFile(
  output: string,
  fill: (file: FileHandle) => Promise<void>,
  force: boolean
): Promise<void> {
  const target = force
    ? path.join(path.dirname(output), `.struct-${randomUUID().slice(0, 8)}.tmp`)
    : output;
  let file;
  try {
    file = await open(target, 'wx', 0o600);
  } catch (error) {
    if (!force && (error as NodeJS.ErrnoException).code === 'EEXIST') throw fileExists(output);
    throw error;
  }
  try {
    try {
      await fill(file);
    } finally {
      await file.close();
    }
    if (force) await rename(target, output);
  } catch (error) {
    await unlink(target).catch(() => undefined);
    throw error;
  }
}

/**
 * Stream a download into a private file (`writePrivateFile`) and return its size. When `signal`
 * aborts (the deadline, or Ctrl-C), the transfer stops and the result is `transferFailed()`, as
 * for a failure of the transfer itself (the source broke or was cut off); a failure of the local
 * file (a full disk, no permission, a path that cannot be written) is `file_write_failed` with
 * the system's own message. Either way the partial file, or the `--force` temporary file, is
 * removed before this returns, and an existing destination is left as it was.
 */
export async function saveDownload(
  output: string,
  body: Readable,
  force: boolean,
  signal: AbortSignal,
  transferFailed: () => CliError
): Promise<number> {
  let bytes = 0;
  // pipeline destroys the other stream with whichever error came first, so the side that
  // failed is the one that reported an error first. Not a 'data' listener on the body: that
  // would start the flow before the file is open.
  let failed: { side: 'source' | 'sink'; error: Error } | undefined;
  body.on('error', (error) => {
    failed ??= { side: 'source', error };
  });
  try {
    await writePrivateFile(
      output,
      async (file) => {
        // The stream closes the handle when it finishes or fails (writePrivateFile's own
        // close is then a no-op); a handle kept open by a stream would make that close wait.
        const sink = file.createWriteStream();
        sink.on('error', (error) => {
          failed ??= { side: 'sink', error };
        });
        await pipeline(body, sink, { signal });
        bytes = sink.bytesWritten;
      },
      force
    );
  } catch (error) {
    body.destroy();
    if (error instanceof CliError) throw error;
    if (signal.aborted || failed?.side === 'source') throw transferFailed();
    // The local file: a write (a full disk), or opening or renaming it.
    throw fileWriteFailed(output, failed?.error ?? error);
  }
  return bytes;
}

export async function artifactsPdfCommand(id: string, options: ArtifactsPdfOptions): Promise<void> {
  const artifact = artifactId(id);
  const version = integerOption('--version', options.version, 1, 1_000_000);
  const output = path.resolve(options.output ?? `${artifact}${version ? `-v${version}` : ''}.pdf`);
  await checkDestination(output, options.force === true);
  const pdf = await read(
    () =>
      callApi((request) =>
        // The body is bytes, so a JSON error body is decoded before the shared error mapping.
        withJsonErrorBody(() =>
          exportArtifactPdf(
            artifact,
            // The CLI cannot draw Mermaid diagrams: the server puts a note in each one's place.
            { omitDiagrams: true },
            version === undefined ? undefined : { version },
            // Charts and the render can take longer than other requests (TIMEOUTS.PDF_EXPORT_MS).
            { ...request, responseType: 'arraybuffer', timeout: TIMEOUTS.PDF_EXPORT_MS }
          )
        )
      ),
    notFoundMessage(version)
  );
  const bytes = Buffer.from(pdf as ArrayBuffer);
  try {
    await writePrivateFile(output, (file) => file.writeFile(bytes), options.force === true);
  } catch (error) {
    if (error instanceof CliError) throw error;
    throw fileWriteFailed(output, error);
  }
  result(
    { artifactId: artifact, version: version ?? null, path: output, bytes: bytes.length },
    output
  );
}

/**
 * Save one attachment of a report version. Struct checks access and answers a short-lived
 * download URL; the file is then fetched from that URL with no Struct credentials and streamed
 * to a file readable only by this user (never held in memory whole). One login serves every
 * Struct call of the command.
 */
export async function artifactsAttachmentCommand(
  id: string,
  versionValue: string,
  attachmentId: string,
  options: ArtifactsAttachmentOptions
): Promise<void> {
  const artifact = artifactId(id);
  const version = integerOption('<version>', versionValue, 1, 1_000_000) as number;
  if (!ARTIFACT_ID.test(attachmentId)) {
    throw usageError(
      `That is not an attachment id. Run \`${terminalCommand()} agent artifacts show <id> --version <n> --json\` to see them.`
    );
  }
  const credential = await resolveCredential();
  const detail: ArtifactDetail = await read(
    () => callApi((request) => getArtifact(artifact, { version }, request), credential),
    notFoundMessage(version)
  );
  const attachment = detail.version.attachments?.find((item) => item.id === attachmentId);
  if (!attachment) {
    throw new CliError(
      'not_found',
      `Version ${version} of that report has no such attachment. Run \`${terminalCommand()} agent artifacts show ${artifact} --version ${version} --json\` to see its attachments.`
    );
  }
  // The attachment's own name, without any directory part (it comes from the report).
  const safeName =
    path.basename(attachment.filename).replace(/[^A-Za-z0-9._ -]/g, '_') || attachment.id;
  const output = path.resolve(options.output ?? safeName);
  await checkDestination(output, options.force === true);
  const link = await read(
    () =>
      callApi(
        (request) => getArtifactAttachmentDownload(artifact, version, attachmentId, request),
        credential
      ),
    notFoundMessage(version)
  );
  const url = new URL(link.url);
  const loopback = ['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname);
  if (url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback)) {
    throw new CliError('download_failed', 'Struct answered a download link that is not HTTPS.');
  }
  const downloadFailed = (status?: number) =>
    new CliError(
      'download_failed',
      `Could not download the attachment${status ? ` (HTTP ${status})` : ''}. The link is short-lived; try again.`
    );
  // One signal stops the download, the body included: the deadline, or Ctrl-C (SIGINT) or
  // SIGTERM while it runs. Stopping removes what was written (the partial file or the --force
  // temporary file) before the command ends; the listeners are removed when it ends.
  const stop = new AbortController();
  let interrupted = false;
  const onSignal = () => {
    interrupted = true;
    stop.abort();
  };
  const deadline = setTimeout(() => stop.abort(), TIMEOUTS.PDF_EXPORT_MS);
  deadline.unref();
  const failure = (status?: number) =>
    interrupted
      ? new CliError(
          'cancelled',
          options.force === true
            ? 'Download cancelled. The existing file was left as it was.'
            : 'Download cancelled. No file was saved.'
        )
      : downloadFailed(status);
  process.on('SIGINT', onSignal);
  process.on('SIGTERM', onSignal);
  let bytes: number;
  try {
    let body: Readable;
    try {
      // A fresh request: the link carries its own short-lived signature, never the Struct login.
      const response = await axios.get<Readable>(url.toString(), {
        responseType: 'stream',
        maxRedirects: 0,
        timeout: TIMEOUTS.PDF_EXPORT_MS,
        signal: stop.signal,
        headers: { Accept: '*/*' },
      });
      body = response.data;
    } catch (error) {
      // Axios leaves a rejected streaming response open: close it (and its socket) now.
      if (axios.isAxiosError<Readable>(error)) error.response?.data?.destroy();
      throw failure(axios.isAxiosError(error) ? error.response?.status : undefined);
    }
    bytes = await saveDownload(output, body, options.force === true, stop.signal, () => failure());
  } finally {
    clearTimeout(deadline);
    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);
  }
  result(
    {
      artifactId: artifact,
      version,
      attachmentId,
      mediaType: attachment.mediaType,
      path: output,
      bytes,
    },
    output
  );
}

/**
 * Share a report with the team or make it private again. Only its owner can. Struct changes
 * it only if the latest version is the one reviewed: `--expected-version`, or else the latest
 * version this command reads just before the change.
 */
export async function artifactsVisibilityCommand(
  id: string,
  level: ArtifactVisibilityLevel,
  options: ArtifactsVisibilityOptions
): Promise<void> {
  const artifact = artifactId(id);
  const expected = integerOption('--expected-version', options.expectedVersion, 1, 1_000_000);
  // One login for the read and the change: a workspace switch elsewhere mid-command
  // never sends the change under another workspace's login.
  const credential = await resolveCredential();
  const latest: ArtifactDetail = await read(
    () => callApi((request) => getArtifact(artifact, undefined, request), credential),
    notFoundMessage()
  );
  const updatedAt = latest.updatedAt;
  if (!updatedAt) {
    throw new CliError(
      'artifact_changed',
      'Struct could not tell when this report last changed. Try again.'
    );
  }
  const updated: ArtifactDetail = await read(
    () =>
      callApi(
        (request) =>
          updateArtifactVisibility(
            artifact,
            {
              visibility: level,
              expectedVersion: expected ?? latest.version.version,
              expectedUpdatedAt: updatedAt,
            },
            request
          ),
        credential
      ),
    'That artifact was not found, or you are not its owner.'
  );
  result(
    updated,
    updated.visibility === 'team'
      ? `Shared with your team from version ${updated.version.version}.`
      : 'Private to you.'
  );
}

/** `CreateArtifactRequest` and `AppendArtifactVersionRequest` limits on the server. */
const MAX_TITLE_CHARS = 255;
const MAX_MARKDOWN_CHARS = 500_000;
const characters = (text: string) => [...text].length;
const reportTooLong = () =>
  usageError(
    `The report is too long (at most ${MAX_MARKDOWN_CHARS.toLocaleString('en-US')} characters).`
  );

export interface ArtifactsCreateOptions {
  title?: string;
  file?: string;
  kind?: ArtifactKind;
  private?: boolean;
}

export interface ArtifactsAppendOptions {
  file?: string;
  expectedVersion?: string;
  expectedVisibility?: ArtifactVisibilityLevel;
  title?: string;
}

/**
 * Struct's refusal of an append whose audience wasn't confirmed: a report shared from private
 * needs `--expected-visibility team`, and a given visibility must still be the report's.
 * Another 409 is `readError`'s.
 */
function audienceError(
  artifact: string,
  given: ArtifactVisibilityLevel | undefined,
  detail: string | undefined
): CliError | undefined {
  if (!detail || !/\baudience\b/i.test(detail)) return undefined;
  const check = `Check who can read it with \`${terminalCommand()} agent artifacts show ${artifact}\``;
  return new CliError(
    'artifact_audience_changed',
    given
      ? `Nothing was saved: the report is no longer ${given}. ${check}, then pass --expected-visibility with its visibility.`
      : `Nothing was saved: this report is shared with your team, so the new version would be too. ${check}, then pass --expected-visibility team to confirm.`
  );
}

function checkTitle(title: string | undefined): string | undefined {
  if (title === undefined) return undefined;
  const trimmed = title.trim();
  if (!trimmed) throw usageError('--title needs a value.');
  if (characters(trimmed) > MAX_TITLE_CHARS) {
    throw usageError(`--title is too long (at most ${MAX_TITLE_CHARS} characters).`);
  }
  return trimmed;
}

/** The report's Markdown from `--file`, checked against Struct's limits before any request. */
async function readMarkdown(file: string | undefined, command: string): Promise<string> {
  if (!file) {
    throw usageError(`${command} needs --file <path> (or --file - for stdin) with the Markdown.`);
  }
  const markdown = await readTextInput(file, {
    maxBytes: utf8Bytes(MAX_MARKDOWN_CHARS),
    tooLarge: reportTooLong,
  });
  if (!markdown.trim()) {
    throw usageError('The report file is empty. Write the report in Markdown.', 'file_empty');
  }
  if (characters(markdown) > MAX_MARKDOWN_CHARS) throw reportTooLong();
  return markdown;
}

/**
 * A save with no answer may still have been saved, so say how to check (`check`) instead of a
 * bare network error; the CLI never sends it again by itself.
 */
async function write(
  operation: () => Promise<ArtifactDetail>,
  notFound: string,
  check: string,
  conflict?: (detail: string | undefined) => CliError | undefined
): Promise<ArtifactDetail> {
  try {
    return await operation();
  } catch (error) {
    if (writeMayHaveSaved(error)) throw maybeSavedError(error, 'the report', check);
    if (conflict && axios.isAxiosError(error) && error.response?.status === 409) {
      const detail = (error.response.data as { detail?: unknown } | undefined)?.detail;
      const refined = conflict(typeof detail === 'string' ? detail : undefined);
      if (refined) throw refined;
    }
    throw readError(error, notFound);
  }
}

function savedText(detail: ArtifactDetail, created: boolean): string {
  const what = created ? 'Created' : `Saved version ${detail.version.version} of`;
  return `${what} report "${oneLine(detail.version.title)}" (${detail.id}, ${detail.kind}, ${detail.visibility}).\n${detail.url}`;
}

export async function artifactsCreateCommand(options: ArtifactsCreateOptions): Promise<void> {
  const title = checkTitle(options.title);
  if (!title) throw usageError('--title is required.');
  const markdown = await readMarkdown(options.file, `${terminalCommand()} agent artifacts create`);
  const detail = await write(
    () =>
      callApi((request) =>
        createArtifact(
          {
            title,
            markdown,
            kind: options.kind ?? 'investigation',
            visibility: options.private ? 'private' : 'team',
            idempotencyKey: randomUUID(),
          },
          request
        )
      ),
    'Struct is not saving new reports in this workspace.',
    `check with \`${terminalCommand()} agent artifacts list\``
  );
  result(detail, savedText(detail, true));
}

/**
 * Save a new version of a report. Struct saves it only over `--expected-version`, the latest
 * version reviewed, and, with `--expected-visibility`, only while the report has that
 * visibility. A report shared from private needs `--expected-visibility team`: the CLI never
 * infers it from a read, since sharing doesn't change the version. Without `--title` the
 * version keeps the latest one's title, read with the same login just before.
 */
export async function artifactsAppendCommand(
  id: string,
  options: ArtifactsAppendOptions
): Promise<void> {
  const artifact = artifactId(id);
  const expectedVersion = integerOption(
    '--expected-version',
    options.expectedVersion,
    1,
    1_000_000
  );
  if (expectedVersion === undefined) {
    throw usageError(
      `--expected-version is required: the latest version you reviewed (\`${terminalCommand()} agent artifacts show <id> --json\` shows it).`
    );
  }
  const given = checkTitle(options.title);
  const markdown = await readMarkdown(options.file, `${terminalCommand()} agent artifacts append`);
  const credential = await resolveCredential();
  const title =
    given ??
    (
      await read(
        () => callApi((request) => getArtifact(artifact, undefined, request), credential),
        notFoundMessage()
      )
    ).version.title;
  const detail = await write(
    () =>
      callApi(
        (request) =>
          appendArtifactVersion(
            artifact,
            {
              title,
              markdown,
              expectedVersion,
              ...(options.expectedVisibility
                ? { expectedVisibility: options.expectedVisibility }
                : {}),
              idempotencyKey: randomUUID(),
            },
            request
          ),
        credential
      ),
    notFoundMessage(),
    `check with \`${terminalCommand()} agent artifacts versions ${artifact}\``,
    (detail) => audienceError(artifact, options.expectedVisibility, detail)
  );
  result(detail, savedText(detail, false));
}
