import { useQuery } from '@tanstack/react-query';
import { useEffect, useState } from 'react';
import {
  cn,
  fitsSpanList,
  listBox,
  readRawRows,
  SpanList,
  starterSpans,
  TextButton,
  type RawRow,
} from 'struct-web-ui';
import { ApiError, apiRequest, NOT_STRUCT } from '../api';
import { useSession } from '../session';
import { PageState, PageTitle } from '../states';

/** The one read this page makes: the Spans starter over the last hour. */
const DOCUMENT = starterSpans({ last: '1h' });
const LIMIT = DOCUMENT.queries[0].limit;

/** The fields of `POST /api/telemetry/query`'s answer that this page reads. */
type TelemetryAnswer = { ok?: unknown; error?: unknown; result?: unknown };

/** An answer that ran but holds no rows the span list can show. */
class UnusableAnswer extends Error {}

/** A time with its zone, as a raw read writes `timestamp`: `2026-12-13T21:41:44.239036Z`. */
const ZONED_TIME = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/;

/**
 * A row as the document's projection returns it: every selected field, any of them empty, null or
 * cut short, and a start that is a time.
 */
function projected({ fields }: RawRow) {
  const start = fields.timestamp;
  return (
    DOCUMENT.queries[0].select.every((field) => Object.hasOwn(fields, field)) &&
    typeof start === 'string' &&
    ZONED_TIME.test(start) &&
    Number.isFinite(Date.parse(start))
  );
}

/**
 * The newest spans of the last hour, and whether more matched: `truncated`, or a `nextCursor`
 * alone. An answer that names an `error` fails, even beside `ok: true`, and so does one that is
 * not `ok`; neither says why on the page. So does an answer whose rows are not the projection's,
 * or more than it asked for, or a cut with no rows.
 */
async function readRecentSpans(csrf: string, signal: AbortSignal) {
  const answer = await apiRequest<TelemetryAnswer>(csrf, '/telemetry/query', {
    method: 'POST',
    body: { document: DOCUMENT },
    signal,
  });
  if (answer.error || answer.ok !== true) {
    throw new Error('The read failed.');
  }
  const raw = readRawRows(answer.result);
  const cut = raw !== null && (raw.truncated || raw.cursor !== undefined);
  if (
    !raw ||
    raw.rows.length > LIMIT ||
    (cut && !raw.rows.length) ||
    !fitsSpanList(DOCUMENT, raw.rows) ||
    !raw.rows.every(projected)
  ) {
    throw new UnusableAnswer('The answer holds no span rows.');
  }
  return { rows: raw.rows, truncated: cut };
}

/** What a failed read says: never the server's own words, which can carry its internals. */
function failureText(error: unknown) {
  if (error instanceof ApiError) {
    if (error.retryAfter > 0) {
      return 'Struct is busy.';
    }
    if (error.status === 401) {
      return 'Your session has ended. Sign in again.';
    }
    if (error.status === 403) {
      return 'Your role does not allow this.';
    }
    if (error.code === NOT_STRUCT) {
      return 'The server at /api did not answer as a Struct server.';
    }
  }
  if (error instanceof UnusableAnswer) {
    return 'The server’s answer could not be read.';
  }
  return 'Struct could not read the recent spans.';
}

/** Whole seconds until `until` (ms since the epoch), counting down while the page shows them. */
function useSecondsUntil(until: number) {
  const [tick, setTick] = useState(0);
  const left = Math.max(0, Math.ceil((until - Date.now()) / 1000));
  useEffect(() => {
    if (!left) {
      return undefined;
    }
    const timer = setTimeout(
      () => setTick((count) => count + 1),
      (until - Date.now()) % 1000 || 1000
    );
    return () => clearTimeout(timer);
  }, [until, left, tick]);
  return left;
}

/**
 * `/explore/spans`: the newest spans of the last hour, 100 at most, read once when the page opens.
 * The rows only read. A read that fails offers Try again once any wait the server asked for has
 * passed. Nothing is kept once the page closes: opening it again reads again.
 */
export function SpansPage() {
  const { csrf } = useSession();
  const read = useQuery({
    queryKey: ['recent-spans'],
    staleTime: 0,
    gcTime: 0,
    queryFn: ({ signal }) => readRecentSpans(csrf, signal),
  });
  const hold = read.error instanceof ApiError ? read.error.retryAfter : 0;
  const wait = useSecondsUntil(hold ? read.errorUpdatedAt + hold * 1000 : 0);
  const failed = read.isError && !read.isFetching;
  const shown = read.isSuccess && !read.isFetching ? read.data : null;

  let body;
  if (failed) {
    const text = failureText(read.error);
    body = (
      <PageState
        title="Could not load recent spans"
        detail={wait ? `${text} Try again in ${wait} s.` : text}
        action={
          wait ? undefined : <TextButton onClick={() => void read.refetch()}>Try again</TextButton>
        }
      />
    );
  } else if (!shown) {
    body = <PageState busy title="Loading recent spans" />;
  } else if (!shown.rows.length) {
    body = <PageState title="No spans in the last hour" />;
  } else {
    body = <SpanList rows={shown.rows} />;
  }

  return (
    <>
      <PageTitle title="Recent spans" />
      <p className="text-ink-mid m-0 text-[12px]">
        Last hour, newest first, at most {LIMIT} spans. Times are UTC.
      </p>
      {shown?.truncated ? (
        <p className="text-ink m-0 text-[12px]">
          More spans matched in the last hour than the {shown.rows.length} shown here.
        </p>
      ) : null}
      <section aria-busy={!failed && !shown} className={cn(listBox, 'bg-sheet')}>
        {body}
      </section>
    </>
  );
}
