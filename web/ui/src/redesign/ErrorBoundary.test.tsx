import { fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ErrorBoundary } from './ErrorBoundary';

let broken = true;
function Page() {
  if (broken) throw new Error('Cannot read the chart');
  return <p>The page</p>;
}

afterEach(() => {
  broken = true;
  vi.restoreAllMocks();
});

describe('ErrorBoundary', () => {
  it('keeps a page error on its page, says what broke, and tries again', () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const onError = vi.fn();
    render(
      <ErrorBoundary level="page" onError={onError}>
        <Page />
      </ErrorBoundary>
    );
    expect(screen.getByRole('alert')).toHaveTextContent('Page Error');
    expect(screen.getByText('Cannot read the chart')).toBeInTheDocument();
    expect(onError).toHaveBeenCalledWith(expect.any(Error), expect.anything(), 'page');
    broken = false;
    fireEvent.click(screen.getByRole('button', { name: 'Try Again' }));
    expect(screen.getByText('The page')).toBeInTheDocument();
  });

  it('offers a reload when the whole app fails', () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    render(
      <ErrorBoundary level="app">
        <Page />
      </ErrorBoundary>
    );
    expect(screen.getByRole('alert')).toHaveTextContent('Application Error');
    expect(screen.getByRole('button', { name: 'Reload Application' })).toBeInTheDocument();
  });
});
