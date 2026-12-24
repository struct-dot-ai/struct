import { ThemeProvider } from 'next-themes';
import { ErrorBoundary } from 'struct-web-ui/redesign/ErrorBoundary';
import { installLeaveGuard } from 'struct-web-ui/redesign/useLeaveGuard';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { App } from './App';
import './index.css';

const removeLeaveGuard = installLeaveGuard();
if (import.meta.hot) import.meta.hot.dispose(removeLeaveGuard);

const root = document.getElementById('root');
if (root) {
  createRoot(root).render(
    <StrictMode>
      <ThemeProvider
        attribute="class"
        defaultTheme="system"
        enableSystem
        scriptProps={{ src: '/theme.js' }}
      >
        <ErrorBoundary level="app">
          <App />
        </ErrorBoundary>
      </ThemeProvider>
    </StrictMode>
  );
}
