import { expect, it } from 'vitest';
import { criticalPath, traceLayout } from './trace-layout';

const at = (ms: number) => new Date(Date.UTC(2026, 10, 28, 10, 0, 0, ms)).toISOString();

function span(id: string, parent: string, startMs: number, duration: number) {
  return { id, parent, name: id, service: 'api', start: at(startMs), duration, status: 'ok' };
}

function path(...spans: Array<ReturnType<typeof span>>) {
  return [...criticalPath(traceLayout({ spans })?.spans ?? [])].sort();
}

it('walks back from the root’s end through the child that ends last, then the one before it', () => {
  expect(
    path(
      span('root', '', 0, 100),
      span('a', 'root', 0, 30),
      span('b', 'root', 10, 20),
      span('c', 'root', 40, 50),
      span('c1', 'c', 45, 10),
      span('c2', 'c', 60, 25)
    )
  ).toEqual(['a', 'c', 'c1', 'c2', 'root']);
});

it('counts a child running past its parent only up to the point reached, and skips later starts', () => {
  expect(
    path(
      span('root', '', 0, 100),
      span('late', 'root', 80, 60),
      span('after', 'root', 100, 5),
      span('early', 'root', 10, 60)
    )
  ).toEqual(['early', 'late', 'root']);
});

it('takes the first in server order when children or roots end at the same moment', () => {
  expect(
    path(span('root', '', 0, 100), span('x', 'root', 50, 50), span('y', 'root', 60, 40))
  ).toEqual(['root', 'x']);
  expect(path(span('one', '', 0, 50), span('two', '', 10, 40))).toEqual(['one']);
});

it('ties children running past the point reached at that point, the first in server order winning', () => {
  expect(
    path(span('root', '', 0, 100), span('x', 'root', 0, 120), span('y', 'root', 50, 100))
  ).toEqual(['root', 'x']);
  expect(
    path(
      span('root', '', 0, 100),
      span('q', 'root', 50, 80),
      span('p', 'root', 60, 40),
      span('r', 'root', 20, 30),
      span('s', 'root', 30, 40)
    )
  ).toEqual(['q', 'r', 'root']);
  expect(
    path(
      span('root', '', 0, 100),
      span('a', 'root', 40, 90),
      span('b', 'root', 10, 130),
      span('c', 'root', 0, 20)
    )
  ).toEqual(['a', 'b', 'c', 'root']);
});

it('starts from the root that ends last when the trace has several', () => {
  expect(path(span('first', '', 0, 50), span('orphan', 'gone', 20, 100))).toEqual(['orphan']);
});

it('has no path for an empty trace and keeps a lone root', () => {
  expect(criticalPath([])).toEqual(new Set());
  expect(path(span('root', '', 0, 0))).toEqual(['root']);
});

it('marks every span of a root with 50,000 serial children', () => {
  const spans = [span('root', '', 0, 50_000)];
  for (let i = 0; i < 50_000; i++) {
    spans.push(span(`c${i}`, 'root', i, 1));
  }
  expect(path(...spans)).toHaveLength(50_001);
});
