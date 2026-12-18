import { Component, type ErrorInfo, type ReactNode } from 'react';
import { AlertCircle, RefreshCw } from 'lucide-react';
import { Button } from './button';

type ErrorBoundaryProps = {
  children: ReactNode;
  fallback?: ReactNode;
  onReset?: () => void;
  /** What an app does with a caught error besides showing it, such as reporting it. */
  onError?: (error: Error, info: ErrorInfo, level: ErrorBoundaryLevel) => void;
  level?: ErrorBoundaryLevel;
};

type ErrorBoundaryLevel = 'app' | 'page' | 'component';

type ErrorBoundaryState = {
  hasError: boolean;
  error: Error | null;
};

const card = 'border-edge bg-sheet w-full rounded-[8px] border p-6';

/**
 * A render error stays in its part of the app: the whole app, one page (each route has its own), or
 * one component. It shows what went wrong and a way on: reload, try again or go back.
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  constructor(props: ErrorBoundaryProps) {
    super(props);
    this.state = { hasError: false, error: null };
  }

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { hasError: true, error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    this.props.onError?.(error, info, this.props.level ?? 'component');
  }

  handleReset = () => {
    this.setState({ hasError: false, error: null });
    this.props.onReset?.();
  };

  render() {
    if (!this.state.hasError) {
      return this.props.children;
    }
    if (this.props.fallback) {
      return this.props.fallback;
    }
    const { level = 'component' } = this.props;
    const { error } = this.state;
    const message = error ? (
      <div className="bg-shell rounded-[6px] p-3">
        <p className="text-ink-mid m-0 font-mono text-xs">{error.message}</p>
      </div>
    ) : null;

    if (level === 'app') {
      return (
        <div className="bg-shell flex min-h-screen items-center justify-center p-4">
          <div role="alert" className={`${card} flex max-w-lg flex-col gap-4`}>
            <h1 className="text-status m-0 flex items-center gap-2 text-[16px] font-medium">
              <AlertCircle className="size-6" aria-hidden />
              Application Error
            </h1>
            <p className="text-ink-mid m-0 text-sm">
              Something went wrong and the application couldn&apos;t recover. Please refresh the
              page to try again.
            </p>
            {message}
            <Button onClick={() => window.location.reload()} className="w-full">
              <RefreshCw className="mr-2 size-4" aria-hidden />
              Reload Application
            </Button>
          </div>
        </div>
      );
    }

    if (level === 'page') {
      return (
        <div className="flex min-h-[400px] items-center justify-center p-4">
          <div role="alert" className={`${card} flex max-w-md flex-col gap-4`}>
            <h1 className="text-status m-0 flex items-center gap-2 text-[16px] font-medium">
              <AlertCircle className="size-5" aria-hidden />
              Page Error
            </h1>
            <p className="text-ink-mid m-0 text-sm">
              This page encountered an error. You can try again or go back to the previous page.
            </p>
            {message}
            <div className="flex gap-2">
              <Button onClick={this.handleReset} variant="outline" className="flex-1">
                <RefreshCw className="mr-2 size-4" aria-hidden />
                Try Again
              </Button>
              <Button onClick={() => window.history.back()} variant="secondary" className="flex-1">
                Go Back
              </Button>
            </div>
          </div>
        </div>
      );
    }

    return (
      <div role="alert" className="border-edge rounded-[8px] border p-4">
        <div className="flex items-start gap-3">
          <AlertCircle className="text-status size-5 shrink-0" aria-hidden />
          <div className="flex flex-1 flex-col gap-2">
            <p className="text-status m-0 text-sm font-medium">Component Error</p>
            <p className="text-ink-mid m-0 text-xs">
              This section couldn&apos;t load properly.
              {error ? ` Error: ${error.message}` : null}
            </p>
            <Button onClick={this.handleReset} variant="outline" size="sm" className="self-start">
              <RefreshCw className="mr-2 size-3" aria-hidden />
              Retry
            </Button>
          </div>
        </div>
      </div>
    );
  }
}
